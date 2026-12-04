//! Tasks module (D§5.2.1, D§9.4, plan T3.1-T3.3): the assignment-only job
//! queue.
//!
//! - **Assign** (operator; orchestrator later) is the only way a job gains
//!   an owner. It first sweeps the job's expired lease, then CASes
//!   `owner_id IS NULL AND state='queued'` and a **free** agent (D§5.2.2:
//!   row `idle`/`done`, no open job, no post-run prompt, no other run's
//!   claim) — a live-owned job can never be assigned to another agent, and
//!   a job is never typed into a busy agent. An agent that is not free gets
//!   a reservation instead. There is no claim/pull operation.
//! - **Owner writes** (start/heartbeat/status/release) CAS on
//!   `owner_id = :as`. Ownership ends only when a lease is swept (sweeper
//!   tick or assign-time sweep), so a late but un-swept owner can still
//!   finish instead of the work being redone.
//! - **Leases**: every assign/start/heartbeat/non-terminal status extends
//!   `lease_expires_at` by the task's `lease_s`. Expiry requeues with an
//!   attempt bump, or fails with `lease_exhausted` at `max_attempts`.
//!   `input-required` pauses expiry (D§5.2). Heartbeats write no events —
//!   the row is the truth; the log records transitions only.
//!
//! Every service fn takes `now` (ms) so tests inject the clock.

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use sqlx::Row;
use tower_core::{
    Agent, AgentId, AgentState, EventKind, HookPhase, MessageKind, Part, PartyKind, RunId, Task,
    TaskId, TaskState, TowerError,
};

use crate::http::{error_response, present};
use crate::state::AppState;
use crate::storage::{enum_str, parse_enum};

/// Default lease window (D§5.2.1).
pub const DEFAULT_LEASE_S: i64 = 60;

/// Owner-writable (non-terminal, owned) states.
const OWNED: &str = "('assigned','working','input-required')";
/// Leases that can expire: `input-required` pauses expiry, and so does a
/// running pre-run prompt (`hook = 'pre'`, D§5.2.3).
const EXPIRABLE: &str = "state IN ('assigned','working') AND hook IS NULL";
const TERMINAL: &str = "('completed','failed','canceled','rejected')";

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/v1/tasks", get(list_route).post(create_route))
        .route("/v1/tasks/{id}", get(show_route).patch(update_route))
        .route("/v1/tasks/{id}/assign", post(assign_route))
        .route("/v1/tasks/{id}/start", post(start_route))
        .route("/v1/tasks/{id}/heartbeat", post(heartbeat_route))
        .route("/v1/tasks/{id}/status", post(status_route))
        .route("/v1/tasks/{id}/release", post(release_route))
        .route("/v1/tasks/{id}/cancel", post(cancel_route))
}

// ---- request shapes ------------------------------------------------------

#[derive(Deserialize)]
pub struct CreateTask {
    pub title: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub priority: Option<i64>,
    #[serde(default)]
    pub tags: Vec<String>,
    /// Assign to this agent (name or id) at once: delivered when it is
    /// free, else reserved for it (D§5.2.2).
    #[serde(default)]
    pub assign: Option<String>,
    /// With `assign`: reserve, and hold back from dispatch until this time
    /// (ms).
    #[serde(default)]
    pub not_before: Option<i64>,
    #[serde(default)]
    pub lease_s: Option<i64>,
    #[serde(default)]
    pub max_attempts: Option<i64>,
    /// Lifecycle prompts (D§5.2.3): typed before the job prompt on every
    /// delivery / after the owner closes the job. Blank → none.
    #[serde(default)]
    pub pre_run: Option<String>,
    #[serde(default)]
    pub post_run: Option<String>,
}

/// `PATCH /v1/tasks/{id}` (D§5.2.3): an absent field is unchanged; `null`
/// or `""` clears an optional one.
#[derive(Deserialize, Default)]
pub struct UpdateTask {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default, deserialize_with = "present")]
    pub description: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    pub pre_run: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    pub post_run: Option<Option<String>>,
    /// Reserved jobs only: the dispatcher holds the job until this time (ms).
    #[serde(default, deserialize_with = "present")]
    pub not_before: Option<Option<i64>>,
}

#[derive(Deserialize)]
pub struct AssignBody {
    pub to: String,
    #[serde(default)]
    pub lease_s: Option<i64>,
}

#[derive(Deserialize)]
pub struct OwnerBody {
    /// The owning agent (name or id) making the call.
    #[serde(rename = "as")]
    pub as_agent: String,
}

#[derive(Deserialize)]
pub struct StatusBody {
    #[serde(rename = "as")]
    pub as_agent: String,
    #[serde(default)]
    pub state: Option<TaskState>,
    #[serde(default)]
    pub result: Option<serde_json::Value>,
}

#[derive(Deserialize)]
pub struct ReleaseBody {
    #[serde(rename = "as")]
    pub as_agent: String,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Deserialize, Default)]
pub struct ListFilter {
    #[serde(default)]
    pub state: Option<TaskState>,
    /// Comma-separated; a task matches when it carries every tag.
    #[serde(default)]
    pub tags: Option<String>,
    /// Owner (name or id), any state.
    #[serde(default)]
    pub owner: Option<String>,
    /// Owner (name or id), open jobs only — the agent's work-loop view.
    #[serde(default)]
    pub mine: Option<String>,
    /// `updated_at > since` (ms).
    #[serde(default)]
    pub since: Option<i64>,
}

// ---- service -------------------------------------------------------------

pub async fn create(state: &AppState, req: CreateTask, now: i64) -> anyhow::Result<Task> {
    if req.title.trim().is_empty() {
        return Err(TowerError::invalid("title must not be empty").into());
    }
    let lease_s = req.lease_s.unwrap_or(DEFAULT_LEASE_S);
    let max_attempts = req.max_attempts.unwrap_or(3);
    if lease_s <= 0 || max_attempts < 1 {
        return Err(TowerError::invalid("lease_s must be > 0 and max_attempts >= 1").into());
    }
    // validate the assignee before writing anything (a reservation may
    // wait for a dead agent)
    match &req.assign {
        Some(to) => {
            resolve_agent(state, to).await?;
        }
        None if req.not_before.is_some() => {
            return Err(TowerError::invalid(
                "not_before needs an `assign` target (nothing else dispatches it)",
            )
            .into());
        }
        None => {}
    }

    let id = TaskId::new();
    sqlx::query(
        "INSERT INTO tasks (id, title, description, state, priority, tags, max_attempts, lease_s,
                            pre_run, post_run, created_at, updated_at)
         VALUES (?1, ?2, ?3, 'queued', ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10)",
    )
    .bind(id.0.as_str())
    .bind(&req.title)
    .bind(&req.description)
    .bind(req.priority.unwrap_or(0))
    .bind(serde_json::to_string(&req.tags)?)
    .bind(max_attempts)
    .bind(lease_s)
    .bind(crate::hooks::prompt_text(req.pre_run.as_deref()))
    .bind(crate::hooks::prompt_text(req.post_run.as_deref()))
    .bind(now)
    .execute(&state.pool)
    .await?;
    event(
        state,
        EventKind::TaskCreated,
        &id,
        serde_json::json!({
            "task_id": id, "title": req.title,
            "priority": req.priority.unwrap_or(0), "tags": req.tags,
        }),
    )
    .await?;

    match req.assign {
        Some(to) if req.not_before.is_some() => {
            reserve(state, &id, &to, req.not_before, "me", now).await
        }
        Some(to) => assign(state, &id, &to, None, "me", now).await,
        None => require(state, &id).await,
    }
}

/// Materialize one schedule occurrence as an ordinary job (D§5.2.2).
/// Exactly-once: `(schedule_id, occurrence_at)` is unique, so a duplicate
/// firing inserts nothing and returns `None`. Reserved for the schedule's
/// target when it has one (and delivered right away if it's available).
pub async fn create_occurrence(
    state: &AppState,
    s: &tower_core::Schedule,
    occurrence_at: i64,
    now: i64,
) -> anyhow::Result<Option<Task>> {
    let id = TaskId::new();
    let res = sqlx::query(
        "INSERT INTO tasks (id, title, description, state, priority, tags, max_attempts, lease_s,
                            origin, target_agent_id, not_before, schedule_id, occurrence_at,
                            pre_run, post_run, created_at, updated_at)
         VALUES (?1, ?2, ?3, 'queued', ?4, ?5, ?6, ?7, 'schedule', ?8, ?9, ?10, ?9, ?11, ?12, ?13, ?13)
         ON CONFLICT(schedule_id, occurrence_at) DO NOTHING",
    )
    .bind(id.0.as_str())
    .bind(&s.title)
    .bind(&s.description)
    .bind(s.priority)
    .bind(serde_json::to_string(&s.tags)?)
    .bind(s.max_attempts)
    .bind(s.lease_s)
    .bind(s.target_agent_id.as_ref().map(|a| a.0.as_str()))
    .bind(occurrence_at)
    .bind(s.id.0.as_str())
    .bind(&s.pre_run)
    .bind(&s.post_run)
    .bind(now)
    .execute(&state.pool)
    .await?;
    if res.rows_affected() == 0 {
        return Ok(None);
    }
    event(
        state,
        EventKind::TaskCreated,
        &id,
        serde_json::json!({
            "task_id": id, "title": s.title, "priority": s.priority, "tags": s.tags,
            "schedule_id": s.id, "occurrence_at": occurrence_at,
        }),
    )
    .await?;
    if let Some(target) = &s.target_agent_id {
        event(
            state,
            EventKind::TaskReserved,
            &id,
            serde_json::json!({
                "task_id": id, "target": target, "not_before": occurrence_at,
                "by": format!("schedule:{}", s.id),
            }),
        )
        .await?;
        dispatch_for(state, target, now).await?;
    }
    Ok(Some(require(state, &id).await?))
}

/// A workflow step's job (D§5.6, D§9.7): an ordinary job reserved for the
/// step's agent, with origin `workflow` and the run id as `context_id`.
pub struct WorkflowJob<'a> {
    /// Chosen by the step before the job exists.
    pub id: &'a TaskId,
    pub run: &'a tower_core::RunId,
    pub title: String,
    pub description: String,
    pub target: &'a AgentId,
    pub priority: Option<i64>,
    pub lease_s: Option<i64>,
    pub max_attempts: Option<i64>,
    pub pre_run: Option<&'a str>,
    pub post_run: Option<&'a str>,
    /// The node's `model`: recorded on the job, switched at delivery when
    /// it differs from the agent's (#75).
    pub model: Option<&'a str>,
    /// The node's `args`: recorded for per-job sessions (#72).
    pub args: &'a [String],
}

/// Insert a workflow step's job unless one with its id exists (a step
/// restarted by reconciliation never gets a second job), then deliver it if
/// the agent is available. Returns true when this call inserted it.
pub async fn create_workflow_job(
    state: &AppState,
    job: WorkflowJob<'_>,
    now: i64,
) -> anyhow::Result<bool> {
    let res = sqlx::query(
        "INSERT INTO tasks (id, title, description, state, priority, tags, max_attempts, lease_s,
                            origin, context_id, target_agent_id, pre_run, post_run,
                            model, args, created_at, updated_at)
         VALUES (?1, ?2, ?3, 'queued', ?4, '[]', ?5, ?6, 'workflow', ?7, ?8, ?9, ?10,
                 ?11, ?12, ?13, ?13)
         ON CONFLICT(id) DO NOTHING",
    )
    .bind(job.id.0.as_str())
    .bind(&job.title)
    .bind(&job.description)
    .bind(job.priority.unwrap_or(0))
    .bind(job.max_attempts.unwrap_or(3))
    .bind(job.lease_s.unwrap_or(DEFAULT_LEASE_S))
    .bind(job.run.0.as_str())
    .bind(job.target.0.as_str())
    .bind(crate::hooks::prompt_text(job.pre_run))
    .bind(crate::hooks::prompt_text(job.post_run))
    .bind(job.model)
    .bind(serde_json::to_string(job.args)?)
    .bind(now)
    .execute(&state.pool)
    .await?;
    if res.rows_affected() == 0 {
        return Ok(false);
    }
    let by = format!("workflow:{}", job.run);
    event(
        state,
        EventKind::TaskCreated,
        job.id,
        serde_json::json!({
            "task_id": job.id, "title": job.title, "priority": job.priority.unwrap_or(0),
            "tags": [], "run_id": job.run,
        }),
    )
    .await?;
    event(
        state,
        EventKind::TaskReserved,
        job.id,
        serde_json::json!({ "task_id": job.id, "target": job.target, "not_before": null, "by": by }),
    )
    .await?;
    dispatch_for(state, job.target, now).await?;
    Ok(true)
}

/// The closed job that records an exec step's result (decision: workflows
/// §2): artifacts need a task row, and the consumer closes the step from
/// the job's terminal event like any job step.
pub struct RecordJob<'a> {
    /// Chosen by the step before the command ran.
    pub id: &'a TaskId,
    pub run: &'a tower_core::RunId,
    pub title: String,
    /// The rendered argv on one line (env names only, never values).
    pub description: String,
    /// `Completed` or `Failed`.
    pub state: TaskState,
    pub result: serde_json::Value,
    /// When the command started (the row's `created_at`).
    pub started_at: i64,
}

/// Insert the record job already closed, with no owner and no target (so
/// it is never dispatched), then its `stdout` artifact when given, then
/// `task.created` and `task.completed`/`task.failed` with the payload keys
/// `report` uses. A duplicate id writes nothing. Returns true when this
/// call inserted it.
pub async fn record_exec_job(
    state: &AppState,
    job: RecordJob<'_>,
    stdout: Option<&str>,
    now: i64,
) -> anyhow::Result<bool> {
    let result_json = serde_json::to_string(&job.result)?;
    let res = sqlx::query(
        "INSERT INTO tasks (id, title, description, state, priority, tags, result, origin,
                            context_id, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, 0, '[]', ?5, 'workflow', ?6, ?7, ?8)
         ON CONFLICT(id) DO NOTHING",
    )
    .bind(job.id.0.as_str())
    .bind(&job.title)
    .bind(&job.description)
    .bind(enum_str(job.state))
    .bind(&result_json)
    .bind(job.run.0.as_str())
    .bind(job.started_at)
    .bind(now)
    .execute(&state.pool)
    .await?;
    if res.rows_affected() == 0 {
        return Ok(false);
    }
    event(
        state,
        EventKind::TaskCreated,
        job.id,
        serde_json::json!({
            "task_id": job.id, "title": job.title, "priority": 0, "tags": [],
            "run_id": job.run,
        }),
    )
    .await?;
    if let Some(content) = stdout.filter(|s| !s.is_empty()) {
        crate::artifacts::insert_exec_stdout(state, job.id, content, now).await?;
    }
    let kind = match job.state {
        TaskState::Completed => EventKind::TaskCompleted,
        _ => EventKind::TaskFailed,
    };
    event(
        state,
        kind,
        job.id,
        serde_json::json!({
            "task_id": job.id, "owner_id": null, "title": job.title,
            "tags": [], "result": job.result,
        }),
    )
    .await?;
    Ok(true)
}

/// The schedule's newest job that is still open, if any (at most one by
/// the policies: skip while running, replace while undelivered).
pub async fn open_occurrence(
    state: &AppState,
    schedule: &tower_core::ScheduleId,
) -> anyhow::Result<Option<Task>> {
    let row = sqlx::query(&format!(
        "SELECT * FROM tasks WHERE schedule_id = ?1 AND state NOT IN {TERMINAL}
         ORDER BY occurrence_at DESC LIMIT 1"
    ))
    .bind(schedule.0.as_str())
    .fetch_optional(&state.pool)
    .await?;
    Ok(row.as_ref().map(row_to_task))
}

/// Cancel an occurrence nobody picked up before the next one fired
/// (decision: undelivered → `occurrence_expired`). CAS on still-queued, so
/// a delivery racing the firing wins cleanly. Returns true when expired.
pub async fn expire_occurrence(state: &AppState, id: &TaskId, now: i64) -> anyhow::Result<bool> {
    let res = sqlx::query(
        "UPDATE tasks SET state = 'canceled', result = '{\"error\":\"occurrence_expired\"}', updated_at = ?1
         WHERE id = ?2 AND state = 'queued' AND owner_id IS NULL",
    )
    .bind(now)
    .bind(id.0.as_str())
    .execute(&state.pool)
    .await?;
    if res.rows_affected() == 0 {
        return Ok(false);
    }
    let task = require(state, id).await?;
    event(
        state,
        EventKind::TaskStatus,
        id,
        serde_json::json!({
            "task_id": id, "state": task.state, "result": task.result,
            "reason": "occurrence_expired",
        }),
    )
    .await?;
    Ok(true)
}

/// Reserve a queued job for an agent (D§5.2.2): it stays `queued` and the
/// dispatcher assigns it when the agent is available (and `not_before` has
/// passed). Re-reserving re-targets. Delivery is attempted right away.
pub async fn reserve(
    state: &AppState,
    id: &TaskId,
    to: &str,
    not_before: Option<i64>,
    by: &str,
    now: i64,
) -> anyhow::Result<Task> {
    let agent = resolve_agent(state, to).await?;
    let res = sqlx::query(
        "UPDATE tasks SET target_agent_id = ?1, not_before = COALESCE(?2, not_before), updated_at = ?3
         WHERE id = ?4 AND owner_id IS NULL AND state = 'queued'",
    )
    .bind(agent.id.0.as_str())
    .bind(not_before)
    .bind(now)
    .bind(id.0.as_str())
    .execute(&state.pool)
    .await?;
    if res.rows_affected() == 0 {
        return Err(conflict_reason(state, id, None).await);
    }
    let task = require(state, id).await?;
    event(
        state,
        EventKind::TaskReserved,
        id,
        serde_json::json!({
            "task_id": id, "target": agent.id,
            "not_before": task.not_before, "by": by,
        }),
    )
    .await?;
    dispatch_for(state, &agent.id, now).await?;
    require(state, id).await
}

/// Deliver the next reserved job to `agent` if it is free (D§5.2.2): row
/// `idle`/`done`, no open job, and — while a run claims it — only that
/// run's jobs. Highest priority, then oldest, first; `not_before` must have
/// passed. The free check is repeated atomically by `deliver`, so racing
/// dispatch paths can't double-book the agent.
pub async fn dispatch_for(
    state: &AppState,
    agent: &AgentId,
    now: i64,
) -> anyhow::Result<Option<Task>> {
    let Some(a) = crate::inventory::get_agent(state, &agent.0).await? else {
        return Ok(None);
    };
    if !matches!(a.state, AgentState::Idle | AgentState::Done) {
        return Ok(None);
    }
    let due: Vec<(String, Option<String>)> = sqlx::query_as(&format!(
        "SELECT id, schedule_id FROM tasks
         WHERE target_agent_id = ?1 AND state = 'queued' AND owner_id IS NULL
           AND (not_before IS NULL OR not_before <= ?2)
           AND NOT EXISTS ({OTHER_CLAIM})
         ORDER BY priority DESC, created_at ASC"
    ))
    .bind(agent.0.as_str())
    .bind(now)
    .fetch_all(&state.pool)
    .await?;
    for (id, schedule) in due {
        let by = match &schedule {
            Some(s) => format!("schedule:{s}"),
            None => "dispatch".to_string(),
        };
        let id = TaskId::from(id);
        // a job whose model the agent's kind cannot switch is skipped,
        // not failed: it stays reserved (the refusal is only an error
        // for an explicit assign, which names it)
        if let Some(t) = get_task(state, &id).await? {
            if needs_switch(&a, &t).is_refusal() {
                tracing::warn!(task = %id, agent = %a.name, "job waits: no model-switch command");
                continue;
            }
        }
        if let Some(t) = deliver(state, &id, &a, None, &by, now).await? {
            return Ok(Some(t));
        }
        // the agent stopped being free, or this job was just taken: stop / next
        if !is_free(state, agent).await? {
            return Ok(None);
        }
    }
    Ok(None)
}

/// Dispatcher sweep: try every agent that has reserved jobs due.
pub async fn dispatch_all(state: &AppState, now: i64) -> anyhow::Result<usize> {
    let targets: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT target_agent_id FROM tasks
         WHERE target_agent_id IS NOT NULL AND state = 'queued' AND owner_id IS NULL
           AND (not_before IS NULL OR not_before <= ?1)",
    )
    .bind(now)
    .fetch_all(&state.pool)
    .await?;
    let mut delivered = 0;
    for t in targets {
        if dispatch_for(state, &AgentId::from(t), now).await?.is_some() {
            delivered += 1;
        }
    }
    Ok(delivered)
}

/// A run other than the job's own claims the agent (`?1`) — a subquery
/// correlated with the outer `tasks` row (D§5.6: a claimed agent gets only
/// its run's jobs).
const OTHER_CLAIM: &str = "SELECT 1 FROM run_claims c WHERE c.agent_id = ?1
       AND NOT (tasks.origin = 'workflow' AND tasks.context_id = c.run_id)";

/// Row `idle`/`done` and nothing keeps it busy (claims aside: they depend
/// on the job).
async fn is_free(state: &AppState, agent: &AgentId) -> anyhow::Result<bool> {
    let idle = crate::inventory::get_agent(state, &agent.0)
        .await?
        .is_some_and(|a| matches!(a.state, AgentState::Idle | AgentState::Done));
    Ok(idle && busy_with(state, agent).await?.is_none())
}

/// What keeps an agent busy (one job per agent, D§5.2.2): the open job it
/// owns, or a closed job whose post-run prompt still runs (D§5.2.3, `true`).
async fn busy_with(state: &AppState, agent: &AgentId) -> anyhow::Result<Option<(TaskId, bool)>> {
    let row: Option<(String, Option<String>)> = sqlx::query_as(&format!(
        "SELECT id, hook FROM tasks
         WHERE owner_id = ?1 AND (state IN {OWNED} OR hook IS NOT NULL) LIMIT 1"
    ))
    .bind(agent.0.as_str())
    .fetch_optional(&state.pool)
    .await?;
    Ok(row.map(|(id, hook)| (TaskId::from(id), hook.as_deref() == Some("post"))))
}

/// The run claiming `agent`, with its workflow name.
async fn claimed_by(state: &AppState, agent: &AgentId) -> anyhow::Result<Option<(RunId, String)>> {
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT c.run_id, r.workflow_name FROM run_claims c
         JOIN workflow_runs r ON r.id = c.run_id WHERE c.agent_id = ?1",
    )
    .bind(agent.0.as_str())
    .fetch_optional(&state.pool)
    .await?;
    Ok(row.map(|(r, w)| (RunId::from(r), w)))
}

/// What a job's `model` means at delivery against the agent's own (#75):
/// no switch, a switch command to type (D§8.6), or a refusal — the kind
/// has no switch command and the model differs.
pub enum ModelSwitch {
    None,
    Switch(String),
    Refusal,
}

impl ModelSwitch {
    pub fn is_refusal(&self) -> bool {
        matches!(self, ModelSwitch::Refusal)
    }
}

pub fn needs_switch(agent: &Agent, task: &Task) -> ModelSwitch {
    let Some(model) = task.model.as_deref() else {
        return ModelSwitch::None;
    };
    if agent.model.as_deref() == Some(model) {
        return ModelSwitch::None;
    }
    match crate::sessions::switch_command(&agent.kind, model) {
        Some(cmd) => ModelSwitch::Switch(cmd),
        None => ModelSwitch::Refusal,
    }
}

/// Why a reserved job is not delivered yet (D§5.2.2), for the operator.
#[derive(Debug, Clone, Serialize)]
pub struct Waiting {
    pub reason: String,
    pub agent_state: AgentState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub busy_with: Option<TaskId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub held_by: Option<RunId>,
}

/// Why `task` still waits for the agent it is reserved for; `None` when it
/// is not a waiting reservation (delivered, unreserved, or closed).
pub async fn waiting(state: &AppState, task: &Task) -> anyhow::Result<Option<Waiting>> {
    if task.state != TaskState::Queued || task.owner_id.is_some() {
        return Ok(None);
    }
    let Some(target) = &task.target_agent_id else {
        return Ok(None);
    };
    let Some(agent) = crate::inventory::get_agent(state, &target.0).await? else {
        return Ok(None);
    };
    let name = &agent.name;
    let mut w = Waiting {
        reason: String::new(),
        agent_state: agent.state,
        busy_with: None,
        held_by: None,
    };
    if let Some((run, workflow)) = claimed_by(state, &agent.id).await? {
        let own = task.origin == "workflow" && task.context_id.as_deref() == Some(run.0.as_str());
        if !own {
            w.reason = format!("{name} is claimed by run {run} ({workflow}) until it ends");
            w.held_by = Some(run);
            return Ok(Some(w));
        }
    }
    if let Some((busy, post_run)) = busy_with(state, &agent.id).await? {
        w.reason = if post_run {
            format!("{name} is running the post-run prompt of job {busy}")
        } else {
            format!("{name} is busy with job {busy}")
        };
        w.busy_with = Some(busy);
        return Ok(Some(w));
    }
    w.reason = match agent.state {
        AgentState::Dead => {
            format!("{name} is dead: resume it with `tower spawn {name} --continue`")
        }
        AgentState::Working => format!("{name} is working"),
        AgentState::Blocked => format!("{name} is waiting for input"),
        AgentState::Unknown => format!("{name} has no known state yet"),
        AgentState::Idle | AgentState::Done => match task.not_before {
            Some(t) if t > tower_core::now_ms() => format!("held until {}", utc(t)),
            _ => format!("{name} has other jobs first"),
        },
        other => format!("{name} is {}", other.as_str()),
    };
    Ok(Some(w))
}

fn utc(ms: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms)
        .map(|d| d.format("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_else(|| ms.to_string())
}

/// Assign a queued job to an agent (D§5.2.1-5.2.2): delivered at once when
/// the agent is free, else reserved for it — the dispatcher delivers it
/// when the agent becomes free. An explicit assign re-targets a job
/// reserved for someone else and clears its `not_before`. `by` is the
/// assigning principal (operator `me`; the orchestrator later).
pub async fn assign(
    state: &AppState,
    id: &TaskId,
    to: &str,
    lease_s: Option<i64>,
    by: &str,
    now: i64,
) -> anyhow::Result<Task> {
    let agent = resolve_agent(state, to).await?;
    if lease_s.is_some_and(|s| s <= 0) {
        return Err(TowerError::invalid("lease_s must be > 0").into());
    }
    // one expiry code path: an expired lease is swept before the CAS
    expire_lease(state, id, now).await?;
    if let Some(t) = deliver(state, id, &agent, lease_s, by, now).await? {
        return Ok(t);
    }
    // not free (or the job is not assignable: the reservation CAS says which)
    let res = sqlx::query(
        "UPDATE tasks SET target_agent_id = ?1, not_before = NULL,
                lease_s = COALESCE(?2, lease_s), updated_at = ?3
         WHERE id = ?4 AND owner_id IS NULL AND state = 'queued'",
    )
    .bind(agent.id.0.as_str())
    .bind(lease_s)
    .bind(now)
    .bind(id.0.as_str())
    .execute(&state.pool)
    .await?;
    if res.rows_affected() == 0 {
        return Err(conflict_reason(state, id, None).await);
    }
    event(
        state,
        EventKind::TaskReserved,
        id,
        serde_json::json!({ "task_id": id, "target": agent.id, "not_before": null, "by": by }),
    )
    .await?;
    // the agent may have become free since the first try
    dispatch_for(state, &agent.id, now).await?;
    require(state, id).await
}

/// The assignment CAS (D§5.2.1): the job is queued and unowned AND the
/// agent is free — row `idle`/`done`, no other open job, no post-run prompt
/// running (D§5.2.2-5.2.3), and no run but the job's own claims it (D§5.6).
/// One statement, one atomic check. A job reserved for someone else loses
/// the reservation. A pre-run prompt marks the job `hook = 'pre'` here, so
/// its lease never ticks unpaused. `None`: nothing changed.
async fn deliver(
    state: &AppState,
    id: &TaskId,
    agent: &Agent,
    lease_s: Option<i64>,
    by: &str,
    now: i64,
) -> anyhow::Result<Option<Task>> {
    // A job that needs a model switch the kind cannot type is never
    // delivered (D§5.2.4): apply refuses it up front; a kind changed
    // since keeps the job queued instead of typing nothing.
    let task = get_task(state, id)
        .await?
        .ok_or_else(|| TowerError::not_found(format!("task {id} not found")))?;
    if needs_switch(agent, &task).is_refusal() {
        return Err(TowerError::conflict(format!(
            "agent {} ({}) has no model-switch command; the job needs {}",
            agent.name,
            agent.kind,
            task.model.as_deref().unwrap_or_default()
        ))
        .into());
    }
    let res = sqlx::query(&format!(
        "UPDATE tasks SET owner_id = ?1, state = 'assigned',
                lease_s = COALESCE(?2, lease_s),
                lease_expires_at = ?3 + COALESCE(?2, lease_s) * 1000,
                target_agent_id = CASE WHEN target_agent_id = ?1 THEN target_agent_id END,
                hook = CASE
                    WHEN pre_run IS NOT NULL THEN 'pre'
                    WHEN model IS NOT NULL AND model <> ?5 THEN 'switch'
                END,
                updated_at = ?3
         WHERE id = ?4 AND owner_id IS NULL AND state = 'queued'
           AND EXISTS (SELECT 1 FROM agents a WHERE a.id = ?1 AND a.state IN ('idle','done'))
           AND NOT EXISTS (SELECT 1 FROM tasks o WHERE o.owner_id = ?1
                             AND (o.state IN {OWNED} OR o.hook IS NOT NULL))
           AND NOT EXISTS ({OTHER_CLAIM})"
    ))
    .bind(agent.id.0.as_str())
    .bind(lease_s)
    .bind(now)
    .bind(id.0.as_str())
    .bind(agent.model.as_deref())
    .execute(&state.pool)
    .await?;
    if res.rows_affected() == 0 {
        return Ok(None);
    }
    let task = require(state, id).await?;
    event(
        state,
        EventKind::TaskAssigned,
        id,
        serde_json::json!({
            "task_id": id, "owner_id": agent.id,
            "lease_expires_at": task.lease_expires_at, "by": by,
        }),
    )
    .await?;
    crate::hooks::deliver(state, agent, &task, by).await;
    Ok(Some(task))
}

/// Owner declares work started: `assigned` → `working`, lease renewed.
pub async fn start(
    state: &AppState,
    id: &TaskId,
    as_agent: &str,
    now: i64,
) -> anyhow::Result<Task> {
    let owner = resolve_agent(state, as_agent).await?;
    owner_cas(
        state,
        id,
        &owner.id,
        "state IN ('assigned','working')",
        "state = 'working', lease_expires_at = ?3 + lease_s * 1000",
        now,
    )
    .await?;
    let task = require(state, id).await?;
    status_event(state, &task).await?;
    Ok(task)
}

/// Owner renews its lease. No event (row is the truth).
pub async fn heartbeat(
    state: &AppState,
    id: &TaskId,
    as_agent: &str,
    now: i64,
) -> anyhow::Result<Task> {
    let owner = resolve_agent(state, as_agent).await?;
    owner_cas(
        state,
        id,
        &owner.id,
        &format!("state IN {OWNED}"),
        "lease_expires_at = ?3 + lease_s * 1000",
        now,
    )
    .await?;
    require(state, id).await
}

/// Owner status report (D§5.2.1): `working | input-required` renew the
/// lease; `completed | failed` close the task (lease cleared, result kept)
/// and, with a post-run prompt, keep the owner busy until it settles
/// (`hook = 'post'` in the same statement, D§5.2.3).
pub async fn report(
    state: &AppState,
    id: &TaskId,
    as_agent: &str,
    new_state: Option<TaskState>,
    result: Option<serde_json::Value>,
    now: i64,
) -> anyhow::Result<Task> {
    let owner = resolve_agent(state, as_agent).await?;
    // a workflow job's close carries the step's result contract (D§5.6)
    let result = match new_state {
        Some(TaskState::Completed) => {
            crate::workflows::check_report(state, id, &owner.id, result).await?
        }
        _ => result,
    };
    let result_json = result.as_ref().map(serde_json::to_string).transpose()?;
    let set = match new_state {
        None => "result = COALESCE(?4, result), lease_expires_at = ?3 + lease_s * 1000",
        Some(TaskState::Working | TaskState::InputRequired) => {
            "state = ?5, result = COALESCE(?4, result), lease_expires_at = ?3 + lease_s * 1000"
        }
        Some(TaskState::Completed | TaskState::Failed) => {
            "state = ?5, result = COALESCE(?4, result), lease_expires_at = NULL,
             hook = CASE WHEN post_run IS NOT NULL THEN 'post' END"
        }
        Some(other) => {
            return Err(TowerError::invalid(format!(
                "owners report working|input-required|completed|failed, not {}",
                enum_str(other)
            ))
            .into())
        }
    };
    let sql = format!(
        "UPDATE tasks SET {set}, updated_at = ?3
         WHERE id = ?1 AND owner_id = ?2 AND state IN {OWNED}"
    );
    let res = sqlx::query(&sql)
        .bind(id.0.as_str())
        .bind(owner.id.0.as_str())
        .bind(now)
        .bind(result_json)
        .bind(new_state.map(enum_str))
        .execute(&state.pool)
        .await?;
    if res.rows_affected() == 0 {
        return Err(conflict_reason(state, id, Some(&owner.id)).await);
    }

    let task = require(state, id).await?;
    status_event(state, &task).await?;
    let closing = match task.state {
        TaskState::Completed => Some(EventKind::TaskCompleted),
        TaskState::Failed => Some(EventKind::TaskFailed),
        _ => None,
    };
    if let Some(kind) = closing {
        event(
            state,
            kind,
            id,
            serde_json::json!({
                "task_id": id, "owner_id": owner.id, "title": task.title,
                "tags": task.tags, "result": task.result,
            }),
        )
        .await?;
        crate::hooks::closed(state, &owner, &task);
        // the owner is free (unless its post-run prompt holds it): its next
        // reserved job may go (if it's idle)
        dispatch_for(state, &owner.id, now).await?;
    }
    Ok(task)
}

/// Owner voluntarily gives the job back to the queue (no attempt bump).
pub async fn release(
    state: &AppState,
    id: &TaskId,
    as_agent: &str,
    reason: Option<String>,
    now: i64,
) -> anyhow::Result<Task> {
    let owner = resolve_agent(state, as_agent).await?;
    owner_cas(
        state,
        id,
        &owner.id,
        &format!("state IN {OWNED}"),
        // a job reserved for the releaser would be dispatched straight back:
        // releasing it drops that reservation (general queue); a pre-run
        // prompt still in flight no longer leads to this delivery
        "owner_id = NULL, state = 'queued', lease_expires_at = NULL, hook = NULL,
         target_agent_id = CASE WHEN target_agent_id = ?2 THEN NULL ELSE target_agent_id END",
        now,
    )
    .await?;
    let task = require(state, id).await?;
    event(
        state,
        EventKind::TaskStatus,
        id,
        serde_json::json!({
            "task_id": id, "state": task.state,
            "released_by": owner.id, "reason": reason,
        }),
    )
    .await?;
    dispatch_for(state, &owner.id, now).await?;
    Ok(task)
}

/// Operator cancel: any non-terminal job → `canceled`; the owning agent
/// (if any) is interrupted (D§7). A pre-run prompt in flight then sends no
/// delegation (its mark is cleared here).
pub async fn cancel(state: &AppState, id: &TaskId, now: i64) -> anyhow::Result<Task> {
    let before = require(state, id).await?;
    let res = sqlx::query(&format!(
        "UPDATE tasks SET state = 'canceled', lease_expires_at = NULL, hook = NULL, updated_at = ?1
         WHERE id = ?2 AND state NOT IN {TERMINAL}"
    ))
    .bind(now)
    .bind(id.0.as_str())
    .execute(&state.pool)
    .await?;
    if res.rows_affected() == 0 {
        return Err(conflict_reason(state, id, None).await);
    }
    if let Some(owner) = &before.owner_id {
        if let Some(agent) = crate::inventory::get_agent(state, &owner.0).await? {
            if let Err(e) = state.driver.interrupt(&agent.name).await {
                tracing::warn!(error = %e, agent = %agent.name, "cancel: interrupt failed");
            }
        }
    }
    let task = require(state, id).await?;
    status_event(state, &task).await?;
    if let Some(owner) = &before.owner_id {
        dispatch_for(state, owner, now).await?;
    }
    Ok(task)
}

/// Operator edit (D§5.2.3): a queued job takes every field; a delivered one
/// (`assigned`/`working`/`input-required`) only `post_run` — the rest
/// already reached the agent; a closed one nothing. The `UPDATE` is a CAS
/// on the state the checks saw, so a job assigned meanwhile conflicts. A
/// new `not_before` on a reserved job re-runs delivery at once.
pub async fn update(
    state: &AppState,
    id: &TaskId,
    req: UpdateTask,
    now: i64,
) -> anyhow::Result<Task> {
    let before = require(state, id).await?;
    let fields: Vec<&str> = [
        ("title", req.title.is_some()),
        ("description", req.description.is_some()),
        ("pre_run", req.pre_run.is_some()),
        ("post_run", req.post_run.is_some()),
        ("not_before", req.not_before.is_some()),
    ]
    .into_iter()
    .filter_map(|(f, given)| given.then_some(f))
    .collect();
    if fields.is_empty() {
        return Err(TowerError::invalid(
            "nothing to change: give title, description, pre_run, post_run, or not_before",
        )
        .into());
    }
    if req.title.as_deref().is_some_and(|t| t.trim().is_empty()) {
        return Err(TowerError::invalid("title must not be empty").into());
    }
    if before.state.is_terminal() {
        return Err(TowerError::conflict(format!(
            "job {id} is {}: a closed job can't be edited",
            enum_str(before.state)
        ))
        .into());
    }
    let post_run_only = fields == ["post_run"];
    if before.state != TaskState::Queued && !post_run_only {
        return Err(TowerError::conflict(format!(
            "job {id} is already delivered ({}): only its post_run prompt can change",
            enum_str(before.state)
        ))
        .into());
    }
    if matches!(req.not_before, Some(Some(_))) && before.target_agent_id.is_none() {
        return Err(TowerError::invalid(
            "not_before needs a reservation: a job assigned to an agent that is \
             not free yet, or created with `--assign <agent> --at <time>`",
        )
        .into());
    }

    let guard = if post_run_only {
        format!("state NOT IN {TERMINAL}")
    } else {
        "state = 'queued' AND owner_id IS NULL".to_string()
    };
    let description = req.description.map(|d| d.filter(|d| !d.trim().is_empty()));
    let res = sqlx::query(&format!(
        "UPDATE tasks SET
            title       = CASE WHEN ?3 THEN ?4 ELSE title END,
            description = CASE WHEN ?5 THEN ?6 ELSE description END,
            pre_run     = CASE WHEN ?7 THEN ?8 ELSE pre_run END,
            post_run    = CASE WHEN ?9 THEN ?10 ELSE post_run END,
            not_before  = CASE WHEN ?11 THEN ?12 ELSE not_before END,
            updated_at  = ?2
         WHERE id = ?1 AND {guard}"
    ))
    .bind(id.0.as_str())
    .bind(now)
    .bind(req.title.is_some())
    .bind(&req.title)
    .bind(description.is_some())
    .bind(description.flatten())
    .bind(req.pre_run.is_some())
    .bind(crate::hooks::prompt_text(req.pre_run.flatten().as_deref()))
    .bind(req.post_run.is_some())
    .bind(crate::hooks::prompt_text(req.post_run.flatten().as_deref()))
    .bind(req.not_before.is_some())
    .bind(req.not_before.flatten())
    .execute(&state.pool)
    .await?;
    if res.rows_affected() == 0 {
        return Err(conflict_reason(state, id, None).await);
    }
    event(
        state,
        EventKind::TaskUpdated,
        id,
        serde_json::json!({ "task_id": id, "fields": fields }),
    )
    .await?;
    if fields.contains(&"not_before") {
        if let Some(target) = &before.target_agent_id {
            dispatch_for(state, target, now).await?;
        }
    }
    require(state, id).await
}

/// Sweep one task's lease if it expired (D§5.2.1): requeue with an attempt
/// bump, or `failed` with `lease_exhausted` once attempts hit
/// `max_attempts`. CAS on the observed owner + lease so a concurrent
/// heartbeat or sweep wins cleanly. Returns true when this call swept it.
pub async fn expire_lease(state: &AppState, id: &TaskId, now: i64) -> anyhow::Result<bool> {
    let row = sqlx::query(&format!(
        "SELECT owner_id, attempt_count, max_attempts, lease_expires_at, title, tags FROM tasks
         WHERE id = ?1 AND owner_id IS NOT NULL AND {EXPIRABLE}
           AND lease_expires_at < ?2"
    ))
    .bind(id.0.as_str())
    .bind(now)
    .fetch_optional(&state.pool)
    .await?;
    let Some(row) = row else { return Ok(false) };
    let owner: String = row.get("owner_id");
    let attempts: i64 = row.get::<i64, _>("attempt_count") + 1;
    let max: i64 = row.get("max_attempts");
    let lease: i64 = row.get("lease_expires_at");
    let title: String = row.get("title");
    let tags: Vec<String> = serde_json::from_str(&row.get::<String, _>("tags")).unwrap_or_default();
    let exhausted = attempts >= max;

    let set = if exhausted {
        "state = 'failed', lease_expires_at = NULL, result = '{\"error\":\"lease_exhausted\"}'"
    } else {
        "owner_id = NULL, state = 'queued', lease_expires_at = NULL"
    };
    let res = sqlx::query(&format!(
        "UPDATE tasks SET {set}, attempt_count = ?1, updated_at = ?2
         WHERE id = ?3 AND owner_id = ?4 AND lease_expires_at = ?5 AND {EXPIRABLE}"
    ))
    .bind(attempts)
    .bind(now)
    .bind(id.0.as_str())
    .bind(&owner)
    .bind(lease)
    .execute(&state.pool)
    .await?;
    if res.rows_affected() == 0 {
        return Ok(false);
    }

    let new_state = if exhausted { "failed" } else { "queued" };
    event(
        state,
        EventKind::TaskLeasedOut,
        id,
        serde_json::json!({
            "task_id": id, "prior_owner": owner,
            "attempt_count": attempts, "max_attempts": max, "state": new_state,
        }),
    )
    .await?;
    if exhausted {
        event(
            state,
            EventKind::TaskFailed,
            id,
            serde_json::json!({
                "task_id": id, "owner_id": owner, "title": title, "tags": tags,
                "result": {"error": "lease_exhausted"},
            }),
        )
        .await?;
    }
    Ok(true)
}

/// Lease sweeper pass (D§9.4): sweep every expired lease; returns the count.
pub async fn sweep_leases(state: &AppState, now: i64) -> anyhow::Result<usize> {
    let ids: Vec<String> = sqlx::query_scalar(&format!(
        "SELECT id FROM tasks
         WHERE owner_id IS NOT NULL AND {EXPIRABLE} AND lease_expires_at < ?1"
    ))
    .bind(now)
    .fetch_all(&state.pool)
    .await?;
    let mut swept = 0;
    for id in ids {
        if expire_lease(state, &TaskId::from(id), now).await? {
            swept += 1;
        }
    }
    Ok(swept)
}

/// Agent removal (D§5.2.1 "reassign, not orphan"): release its open jobs
/// back to the queue (no attempt bump) and detach its finished ones so the
/// agent row can be deleted. History stays in the event log. Returns the
/// number of jobs released.
pub async fn detach_agent(state: &AppState, agent: &Agent, now: i64) -> anyhow::Result<usize> {
    // schedules targeting it pause (and drop the target: the FK must go)
    crate::schedules::on_target_removed(state, &agent.id, now).await?;
    // its run claim goes (the FK must go; the run's steps for it then fail)
    sqlx::query("DELETE FROM run_claims WHERE agent_id = ?1")
        .bind(agent.id.0.as_str())
        .execute(&state.pool)
        .await?;
    // then: jobs reserved for it fall back to the general queue (decision
    // table) — before releasing, so a departing agent is never offered work
    let reserved: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM tasks WHERE target_agent_id = ?1 AND state NOT IN ('completed','failed','canceled','rejected')",
    )
    .bind(agent.id.0.as_str())
    .fetch_all(&state.pool)
    .await?;
    sqlx::query("UPDATE tasks SET target_agent_id = NULL WHERE target_agent_id = ?1")
        .bind(agent.id.0.as_str())
        .execute(&state.pool)
        .await?;
    for id in reserved {
        event(
            state,
            EventKind::TaskReserved,
            &TaskId::from(id.clone()),
            serde_json::json!({"task_id": id, "target": null, "reason": "target_removed"}),
        )
        .await?;
    }
    let open: Vec<String> = sqlx::query_scalar(&format!(
        "SELECT id FROM tasks WHERE owner_id = ?1 AND state IN {OWNED}"
    ))
    .bind(agent.id.0.as_str())
    .fetch_all(&state.pool)
    .await?;
    let mut released = 0;
    for id in open {
        let id = TaskId::from(id);
        match release(state, &id, &agent.id.0, Some("agent removed".into()), now).await {
            Ok(_) => released += 1,
            // a concurrent sweep/cancel got there first — nothing to release
            Err(e) if e.downcast_ref::<TowerError>().is_some() => {}
            Err(e) => return Err(e),
        }
    }
    sqlx::query("UPDATE tasks SET owner_id = NULL WHERE owner_id = ?1")
        .bind(agent.id.0.as_str())
        .execute(&state.pool)
        .await?;
    sqlx::query("UPDATE tasks SET agent_id = NULL WHERE agent_id = ?1")
        .bind(agent.id.0.as_str())
        .execute(&state.pool)
        .await?;
    Ok(released)
}

/// Agent-state → task-state mapping (D§5.2): an owner going `blocked` puts
/// its working job in `input-required` (pausing lease expiry); leaving
/// `blocked` for `working` resumes it with a fresh lease.
pub async fn sync_agent_state(
    state: &AppState,
    agent: &AgentId,
    agent_state: AgentState,
    now: i64,
) -> anyhow::Result<()> {
    let (from, set) = match agent_state {
        AgentState::Blocked => ("working", "state = 'input-required'"),
        AgentState::Working => (
            "input-required",
            "state = 'working', lease_expires_at = ?2 + lease_s * 1000",
        ),
        _ => return Ok(()),
    };
    let ids: Vec<String> =
        sqlx::query_scalar("SELECT id FROM tasks WHERE owner_id = ?1 AND state = ?2")
            .bind(agent.0.as_str())
            .bind(from)
            .fetch_all(&state.pool)
            .await?;
    for id in ids {
        let res = sqlx::query(&format!(
            "UPDATE tasks SET {set}, updated_at = ?2 WHERE id = ?1 AND owner_id = ?3 AND state = ?4"
        ))
        .bind(&id)
        .bind(now)
        .bind(agent.0.as_str())
        .bind(from)
        .execute(&state.pool)
        .await?;
        if res.rows_affected() == 1 {
            let task = require(state, &TaskId::from(id)).await?;
            status_event(state, &task).await?;
        }
    }
    Ok(())
}

/// Queue / inventory query (D§7): `priority DESC, created_at ASC`.
pub async fn list(state: &AppState, f: &ListFilter) -> anyhow::Result<Vec<Task>> {
    let owner = match f.mine.as_deref().or(f.owner.as_deref()) {
        Some(o) => Some(resolve_agent(state, o).await?.id),
        None => None,
    };
    let tags: Vec<&str> = f
        .tags
        .as_deref()
        .map(|t| {
            t.split(',')
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let rows = sqlx::query(&format!(
        "SELECT * FROM tasks
         WHERE (?1 IS NULL OR state = ?1)
           AND (?2 IS NULL OR owner_id = ?2)
           AND (?3 = 0 OR state NOT IN {TERMINAL})
           AND (?4 IS NULL OR updated_at > ?4)
           AND NOT EXISTS (
             SELECT 1 FROM json_each(?5) want
             WHERE want.value NOT IN (SELECT value FROM json_each(tasks.tags)))
         ORDER BY priority DESC, created_at ASC"
    ))
    .bind(f.state.map(enum_str))
    .bind(owner.as_ref().map(|o| o.0.as_str()))
    .bind(f.mine.is_some())
    .bind(f.since)
    .bind(serde_json::to_string(&tags)?)
    .fetch_all(&state.pool)
    .await?;
    Ok(rows.iter().map(row_to_task).collect())
}

/// Every job not yet terminal (the web UI's queue bar and lease view).
pub async fn open_jobs(state: &AppState) -> anyhow::Result<Vec<Task>> {
    let rows = sqlx::query(&format!(
        "SELECT * FROM tasks WHERE state NOT IN {TERMINAL} ORDER BY priority DESC, created_at ASC"
    ))
    .fetch_all(&state.pool)
    .await?;
    Ok(rows.iter().map(row_to_task).collect())
}

pub async fn get_task(state: &AppState, id: &TaskId) -> anyhow::Result<Option<Task>> {
    let row = sqlx::query("SELECT * FROM tasks WHERE id = ?1")
        .bind(id.0.as_str())
        .fetch_optional(&state.pool)
        .await?;
    Ok(row.as_ref().map(row_to_task))
}

/// Assignment/lease/status trail: the task's events, oldest first.
pub async fn trail(state: &AppState, id: &TaskId) -> anyhow::Result<Vec<tower_core::Event>> {
    let seqs: Vec<i64> = sqlx::query_scalar(
        "SELECT seq FROM events WHERE subject_type = 'task' AND subject_id = ?1 ORDER BY seq",
    )
    .bind(id.0.as_str())
    .fetch_all(&state.pool)
    .await?;
    let mut out = Vec::with_capacity(seqs.len());
    for seq in seqs {
        out.extend(state.events.since(seq - 1, 1).await?);
    }
    Ok(out)
}

pub fn row_to_task(r: &sqlx::sqlite::SqliteRow) -> Task {
    let tags: String = r.get("tags");
    let result: Option<String> = r.get("result");
    let agent_id: Option<String> = r.get("agent_id");
    let owner_id: Option<String> = r.get("owner_id");
    Task {
        id: TaskId::from(r.get::<String, _>("id")),
        agent_id: agent_id.map(AgentId::from),
        owner_id: owner_id.map(AgentId::from),
        origin: r.get("origin"),
        external_ref: r.get("external_ref"),
        context_id: r.get("context_id"),
        title: r.get("title"),
        description: r.get("description"),
        state: parse_enum(r.get("state")),
        priority: r.get("priority"),
        tags: serde_json::from_str(&tags).unwrap_or_default(),
        attempt_count: r.get("attempt_count"),
        max_attempts: r.get("max_attempts"),
        lease_expires_at: r.get("lease_expires_at"),
        lease_s: r.get("lease_s"),
        target_agent_id: r
            .get::<Option<String>, _>("target_agent_id")
            .map(AgentId::from),
        not_before: r.get("not_before"),
        schedule_id: r
            .get::<Option<String>, _>("schedule_id")
            .map(tower_core::ScheduleId::from),
        occurrence_at: r.get("occurrence_at"),
        pre_run: r.get("pre_run"),
        post_run: r.get("post_run"),
        hook: r
            .get::<Option<String>, _>("hook")
            .map(parse_enum::<HookPhase>),
        result: result.and_then(|s| serde_json::from_str(&s).ok()),
        model: r.get("model"),
        args: {
            let s: Option<String> = r.get("args");
            s.and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default()
        },
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    }
}

// ---- helpers -------------------------------------------------------------

async fn require(state: &AppState, id: &TaskId) -> anyhow::Result<Task> {
    get_task(state, id)
        .await?
        .ok_or_else(|| TowerError::not_found(format!("task {id} not found")).into())
}

async fn resolve_agent(state: &AppState, name_or_id: &str) -> anyhow::Result<Agent> {
    crate::inventory::get_agent(state, name_or_id)
        .await?
        .ok_or_else(|| TowerError::not_found(format!("agent {name_or_id} not found")).into())
}

/// Owner-only CAS: `SET {set}` where `owner_id = owner AND {cond}`.
/// Bind order: ?1 id, ?2 owner, ?3 now.
async fn owner_cas(
    state: &AppState,
    id: &TaskId,
    owner: &AgentId,
    cond: &str,
    set: &str,
    now: i64,
) -> anyhow::Result<()> {
    let sql = format!(
        "UPDATE tasks SET {set}, updated_at = ?3 WHERE id = ?1 AND owner_id = ?2 AND {cond}"
    );
    let res = sqlx::query(&sql)
        .bind(id.0.as_str())
        .bind(owner.0.as_str())
        .bind(now)
        .execute(&state.pool)
        .await?;
    if res.rows_affected() == 0 {
        return Err(conflict_reason(state, id, Some(owner)).await);
    }
    Ok(())
}

/// Explain a failed CAS: `not_found`, or `conflict` naming the reason.
async fn conflict_reason(
    state: &AppState,
    id: &TaskId,
    as_owner: Option<&AgentId>,
) -> anyhow::Error {
    let task = match get_task(state, id).await {
        Ok(Some(t)) => t,
        Ok(None) => return TowerError::not_found(format!("task {id} not found")).into(),
        Err(e) => return e,
    };
    let owner_name = match &task.owner_id {
        Some(o) => match crate::inventory::get_agent(state, &o.0).await {
            Ok(Some(a)) => a.name,
            _ => o.0.clone(),
        },
        None => String::new(),
    };
    let msg = if task.state.is_terminal() {
        format!("task {id} is {}", enum_str(task.state))
    } else {
        match (&task.owner_id, as_owner) {
            (Some(o), Some(me)) if o != me => format!("task {id} is owned by {owner_name}"),
            (None, Some(_)) => {
                format!("task {id} is not assigned (state {})", enum_str(task.state))
            }
            (Some(_), None) => format!("task {id} is already owned by {owner_name}"),
            _ => format!("task {id} is {}", enum_str(task.state)),
        }
    };
    let mut err = TowerError::conflict(msg);
    err.detail = Some(serde_json::json!({
        "state": task.state, "owner_id": task.owner_id,
        "lease_expires_at": task.lease_expires_at,
    }));
    err.into()
}

async fn event(
    state: &AppState,
    kind: EventKind,
    id: &TaskId,
    payload: serde_json::Value,
) -> anyhow::Result<()> {
    state
        .events
        .append(kind, Some("task"), Some(id.0.as_str()), payload)
        .await?;
    Ok(())
}

async fn status_event(state: &AppState, task: &Task) -> anyhow::Result<()> {
    event(
        state,
        EventKind::TaskStatus,
        &task.id,
        serde_json::json!({"task_id": task.id, "state": task.state, "owner_id": task.owner_id}),
    )
    .await
}

/// Assignment notice (D§5.2.1): a `delegation` message prompts the owner.
/// Failure is logged, never fatal — the lease covers an agent that never
/// starts. A job with a pre-run prompt gets it from the hooks runner, after
/// that prompt settled (D§5.2.3).
pub(crate) async fn notify_assignee(state: &AppState, agent: &Agent, task: &Task, by: &str) {
    let mut text = format!("Job {} is assigned to you: {}", task.id, task.title);
    if let Some(d) = &task.description {
        text.push_str(&format!("\n\n{d}"));
    }
    text.push_str(&format!(
        "\n\nYou own this job exclusively — never take other work from the queue. \
         Declare start, heartbeat at least every {}s, and report the outcome \
         (completed|failed); release it if you cannot do it. MCP: tower_task_start / \
         tower_task_heartbeat / tower_task_status / tower_task_release. Shell: \
         `tower task start|heartbeat|status|release {}`. Full contract: run \
         `tower contract`.",
        (task.lease_s / 3).max(1),
        task.id
    ));
    let parts = [
        Part::text(text),
        Part::data(serde_json::json!({ "task_id": task.id })),
    ];
    let sent = async {
        let id = crate::messaging::insert(
            state,
            crate::messaging::NewMessage {
                task_id: Some(&task.id),
                from_kind: PartyKind::Human,
                from_id: by,
                to_kind: PartyKind::Agent,
                to_id: &agent.name,
                kind: MessageKind::Delegation,
                parts: &parts,
                deadline_s: None,
            },
        )
        .await?;
        if let Err(e) = crate::messaging::deliver_prompt(state, &agent.name, &parts).await {
            crate::messaging::set_status(state, &id, tower_core::MessageStatus::Failed).await?;
            return Err(e);
        }
        anyhow::Ok(())
    };
    if let Err(e) = sent.await {
        tracing::warn!(error = %e, task = %task.id, agent = %agent.name, "assignment notice failed");
    }
}

// ---- route handlers ------------------------------------------------------

fn task_json(r: anyhow::Result<Task>) -> Response {
    match r {
        Ok(t) => Json(serde_json::json!({ "task": t })).into_response(),
        Err(e) => error_response(e),
    }
}

async fn create_route(State(s): State<AppState>, Json(b): Json<CreateTask>) -> Response {
    let res = async {
        let t = create(&s, b, tower_core::now_ms()).await?;
        assignment_json(&s, t).await
    };
    match res.await {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => error_response(e),
    }
}

/// `{task, waiting}` (D§7): `waiting` says why a reserved job is not
/// delivered yet, `null` when it was (or has no target).
pub async fn assignment_json(state: &AppState, task: Task) -> anyhow::Result<serde_json::Value> {
    let waiting = waiting(state, &task).await?;
    Ok(serde_json::json!({ "task": task, "waiting": waiting }))
}

async fn list_route(State(s): State<AppState>, Query(f): Query<ListFilter>) -> Response {
    match list(&s, &f).await {
        Ok(tasks) => Json(serde_json::json!({ "tasks": tasks })).into_response(),
        Err(e) => error_response(e),
    }
}

async fn update_route(
    State(s): State<AppState>,
    Path(id): Path<String>,
    Json(b): Json<UpdateTask>,
) -> Response {
    task_json(update(&s, &TaskId::from(id), b, tower_core::now_ms()).await)
}

async fn show_route(State(s): State<AppState>, Path(id): Path<String>) -> Response {
    let id = TaskId::from(id);
    let res = async {
        let task = require(&s, &id).await?;
        let trail = trail(&s, &id).await?;
        let messages: Vec<tower_core::Message> =
            sqlx::query("SELECT * FROM messages WHERE task_id = ?1 ORDER BY created_at")
                .bind(id.0.as_str())
                .fetch_all(&s.pool)
                .await?
                .iter()
                .map(crate::messaging::row_to_message)
                .collect();
        let artifacts = crate::artifacts::list_for_task(&s, &id).await?;
        anyhow::Ok(serde_json::json!({
            "task": task, "trail": trail, "messages": messages, "artifacts": artifacts,
        }))
    };
    match res.await {
        Ok(v) => Json(v).into_response(),
        Err(e) => error_response(e),
    }
}

async fn assign_route(
    State(s): State<AppState>,
    Path(id): Path<String>,
    Json(b): Json<AssignBody>,
) -> Response {
    let (id, now) = (TaskId::from(id), tower_core::now_ms());
    let res = async {
        let t = assign(&s, &id, &b.to, b.lease_s, "me", now).await?;
        assignment_json(&s, t).await
    };
    match res.await {
        Ok(v) => Json(v).into_response(),
        Err(e) => error_response(e),
    }
}

async fn start_route(
    State(s): State<AppState>,
    Path(id): Path<String>,
    Json(b): Json<OwnerBody>,
) -> Response {
    task_json(start(&s, &TaskId::from(id), &b.as_agent, tower_core::now_ms()).await)
}

async fn heartbeat_route(
    State(s): State<AppState>,
    Path(id): Path<String>,
    Json(b): Json<OwnerBody>,
) -> Response {
    task_json(heartbeat(&s, &TaskId::from(id), &b.as_agent, tower_core::now_ms()).await)
}

async fn status_route(
    State(s): State<AppState>,
    Path(id): Path<String>,
    Json(b): Json<StatusBody>,
) -> Response {
    task_json(
        report(
            &s,
            &TaskId::from(id),
            &b.as_agent,
            b.state,
            b.result,
            tower_core::now_ms(),
        )
        .await,
    )
}

async fn release_route(
    State(s): State<AppState>,
    Path(id): Path<String>,
    Json(b): Json<ReleaseBody>,
) -> Response {
    task_json(
        release(
            &s,
            &TaskId::from(id),
            &b.as_agent,
            b.reason,
            tower_core::now_ms(),
        )
        .await,
    )
}

async fn cancel_route(State(s): State<AppState>, Path(id): Path<String>) -> Response {
    task_json(cancel(&s, &TaskId::from(id), tower_core::now_ms()).await)
}
