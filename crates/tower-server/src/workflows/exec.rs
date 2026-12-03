//! Exec steps (decision: workflows §2, D§9.7): tower runs a node's argv on
//! its own host, outside `workflow_lock`, with a timeout. When the command
//! ends the runner writes the step's record job (and its `stdout`
//! artifact); the consumer then closes the step from the job's terminal
//! event like any job step. The runner is registered in `AppState::execs`
//! from spawn until after its writes, so run cancel can abort it and
//! reconcile can tell a live exec from one a restart orphaned.

use std::collections::BTreeMap;
use std::process::Stdio;
use std::time::Duration;

use serde_json::{json, Map, Value};
use tokio::io::{AsyncRead, AsyncReadExt};
use tower_core::{RunId, StepId, TaskId, TaskState};

use super::def::{DATA_MAX_BYTES, SUMMARY_MAX_CHARS};
use crate::artifacts::ARTIFACT_MAX_BYTES;
use crate::state::AppState;

/// How much of stderr's end the step error keeps.
const STDERR_TAIL_BYTES: usize = 4 * 1024;

/// A rendered exec step, ready to run.
pub(super) struct ExecSpec {
    pub step: StepId,
    pub run: RunId,
    pub task: TaskId,
    pub title: String,
    pub argv: Vec<String>,
    pub cwd: Option<String>,
    pub env: BTreeMap<String, String>,
    pub timeout_s: u64,
    pub exit_outcomes: BTreeMap<String, String>,
    pub started_at: i64,
}

/// What the command left: the record job's state and result, and stdout.
struct Ended {
    state: TaskState,
    result: Value,
    stdout: String,
}

/// Start the runner and register it under the step. The registry lock is
/// held across the spawn, so the runner cannot leave before it is in.
pub(super) fn spawn(state: &AppState, spec: ExecSpec) {
    let mut live = lock(state);
    let step = spec.step.clone();
    let task = tokio::spawn(run(state.clone(), spec));
    live.insert(step, task.abort_handle());
}

/// Whether the step's runner is still live.
pub(super) fn is_live(state: &AppState, step: &StepId) -> bool {
    lock(state).contains_key(step)
}

/// Take the step's runner out of the registry and abort it: dropping the
/// child kills the process, and an aborted runner writes nothing.
pub(super) fn kill(state: &AppState, step: &StepId) {
    if let Some(handle) = lock(state).remove(step) {
        handle.abort();
    }
}

fn lock(
    state: &AppState,
) -> std::sync::MutexGuard<'_, std::collections::HashMap<StepId, tokio::task::AbortHandle>> {
    state.execs.lock().unwrap_or_else(|e| e.into_inner())
}

async fn run(state: AppState, spec: ExecSpec) {
    let ended = execute(&spec).await;
    // `kill` removes the entry before it aborts: a step canceled while the
    // command ended writes nothing
    if is_live(&state, &spec.step) {
        let job = crate::tasks::RecordJob {
            id: &spec.task,
            run: &spec.run,
            title: spec.title.clone(),
            description: describe(&spec),
            state: ended.state,
            result: ended.result,
            started_at: spec.started_at,
        };
        let now = tower_core::now_ms();
        if let Err(e) = crate::tasks::record_exec_job(&state, job, Some(&ended.stdout), now).await {
            tracing::warn!(error = %e, step = %spec.step.0, "workflows: exec record job failed");
        }
    }
    // last, so reconcile never sees "no job and not live" for a live exec
    lock(&state).remove(&spec.step);
}

/// The record job's description: the argv on one line, and the env names
/// (never their values).
fn describe(spec: &ExecSpec) -> String {
    let mut s = spec
        .argv
        .iter()
        .map(|a| quote(a))
        .collect::<Vec<_>>()
        .join(" ");
    if !spec.env.is_empty() {
        let names = spec.env.keys().cloned().collect::<Vec<_>>().join(", ");
        s.push_str(&format!("  (env: {names})"));
    }
    s
}

/// One shell-like word, single-quoted only when it needs to be (display
/// only; the argv never goes through a shell).
fn quote(s: &str) -> String {
    let plain = !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./=:,+@%".contains(c));
    if plain {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

async fn execute(spec: &ExecSpec) -> Ended {
    let failed = |error: String, stdout: String| Ended {
        state: TaskState::Failed,
        result: json!({ "error": error }),
        stdout,
    };
    let mut cmd = tokio::process::Command::new(&spec.argv[0]);
    cmd.args(&spec.argv[1..])
        .envs(&spec.env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(cwd) = &spec.cwd {
        cmd.current_dir(cwd);
    }
    // its own process group, so timeout and cancel reach a shell's children
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return failed(format!("spawn failed: {e}"), String::new()),
    };
    // declared after `child`, so an abort (run cancel) drops it first
    let mut group = GroupKill(child.id());
    let (Some(out), Some(err)) = (child.stdout.take(), child.stderr.take()) else {
        return failed("spawn failed: no pipes".into(), String::new());
    };
    let limit = Duration::from_secs(spec.timeout_s);
    let waited = tokio::time::timeout(limit, async {
        // read both pipes while waiting, so a full pipe never blocks the child
        tokio::join!(
            read_capped(out, ARTIFACT_MAX_BYTES),
            read_tail(err, STDERR_TAIL_BYTES),
            child.wait()
        )
    })
    .await;
    let ((stdout, cut), stderr, status) = match waited {
        Ok(done) => {
            group.disarm();
            done
        }
        Err(_) => {
            drop(group);
            let _ = child.kill().await;
            return failed(
                format!("timed out after {} s", spec.timeout_s),
                String::new(),
            );
        }
    };
    let mut stdout = String::from_utf8_lossy(&stdout).into_owned();
    if cut {
        stdout.push_str("\n[stdout cut at 1 MiB]\n");
    }
    let tail = String::from_utf8_lossy(&stderr).trim().to_string();
    let with_tail = |head: String| {
        if tail.is_empty() {
            head
        } else {
            format!("{head}: {tail}")
        }
    };
    let status = match status {
        Ok(s) => s,
        Err(e) => return failed(format!("wait failed: {e}"), stdout),
    };
    let Some(code) = status.code() else {
        return failed(with_tail(signal_text(&status)), stdout);
    };
    let outcome = spec.exit_outcomes.get(&code.to_string()).cloned();
    if outcome.is_none() && code != 0 {
        return failed(with_tail(format!("exit {code}")), stdout);
    }
    let mut result = parse_stdout(&stdout);
    if let (Some(o), Value::Object(m)) = (outcome, &mut result) {
        m.insert("outcome".into(), Value::String(o));
    }
    Ended {
        state: TaskState::Completed,
        result,
        stdout,
    }
}

/// Kills the command's process group (its id is the child's pid) when
/// dropped armed: on timeout, and when the runner is aborted by run cancel.
/// Disarmed once the command ended within its time.
struct GroupKill(Option<u32>);

impl GroupKill {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for GroupKill {
    fn drop(&mut self) {
        if let Some(pgid) = self.0.take() {
            kill_group(pgid);
        }
    }
}

#[cfg(unix)]
fn kill_group(pgid: u32) {
    use nix::sys::signal::{killpg, Signal};
    use nix::unistd::Pid;
    let Ok(pgid) = i32::try_from(pgid) else {
        return;
    };
    // ESRCH (the group is already gone) is fine
    let _ = killpg(Pid::from_raw(pgid), Signal::SIGKILL);
}

#[cfg(not(unix))]
fn kill_group(_pgid: u32) {}

#[cfg(unix)]
fn signal_text(status: &std::process::ExitStatus) -> String {
    use std::os::unix::process::ExitStatusExt;
    match status.signal() {
        Some(sig) => format!("killed by signal {sig}"),
        None => "killed by signal".into(),
    }
}

#[cfg(not(unix))]
fn signal_text(_status: &std::process::ExitStatus) -> String {
    "killed by signal".into()
}

/// stdout → `{summary, data?}` (decision §2): a JSON object with a string
/// `summary` gives both (its `data` when within the cap); other stdout
/// gives `summary` = stdout cut to the cap, and JSON with no `summary`
/// becomes `data` when within the cap. A JSON `outcome` is ignored: the
/// exit code decides.
pub(super) fn parse_stdout(stdout: &str) -> Value {
    let text = stdout.trim();
    let parsed = serde_json::from_str::<Value>(text).ok();
    let fits = |v: &Value| v.to_string().len() <= DATA_MAX_BYTES;
    let mut out = Map::new();
    match parsed {
        Some(Value::Object(m)) if m.get("summary").is_some_and(Value::is_string) => {
            let summary = m.get("summary").and_then(Value::as_str).unwrap_or_default();
            out.insert("summary".into(), Value::String(cut_chars(summary)));
            if let Some(data) = m.get("data").filter(|d| fits(d)) {
                out.insert("data".into(), data.clone());
            }
        }
        other => {
            out.insert("summary".into(), Value::String(cut_chars(text)));
            if let Some(data) = other.filter(|d| fits(d)) {
                out.insert("data".into(), data);
            }
        }
    }
    Value::Object(out)
}

/// At most `SUMMARY_MAX_CHARS` characters, cut on a char boundary.
fn cut_chars(s: &str) -> String {
    match s.char_indices().nth(SUMMARY_MAX_CHARS) {
        Some((at, _)) => s[..at].to_string(),
        None => s.to_string(),
    }
}

/// Read to the end, keeping the first `cap` bytes; true when more came.
async fn read_capped(mut r: impl AsyncRead + Unpin, cap: usize) -> (Vec<u8>, bool) {
    let mut kept = Vec::new();
    let mut cut = false;
    let mut buf = [0u8; 8192];
    loop {
        match r.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let room = cap.saturating_sub(kept.len());
                kept.extend_from_slice(&buf[..n.min(room)]);
                cut |= n > room;
            }
        }
    }
    (kept, cut)
}

/// Read to the end, keeping the last `cap` bytes.
async fn read_tail(mut r: impl AsyncRead + Unpin, cap: usize) -> Vec<u8> {
    let mut kept = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match r.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                kept.extend_from_slice(&buf[..n]);
                if kept.len() > 2 * cap {
                    kept.drain(..kept.len() - cap);
                }
            }
        }
    }
    if kept.len() > cap {
        kept.drain(..kept.len() - cap);
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stdout_contract() {
        let r = parse_stdout("{\"summary\": \"hi\", \"data\": {\"n\": 1}, \"outcome\": \"x\"}\n");
        assert_eq!(r, json!({"summary": "hi", "data": {"n": 1}}));
        let r = parse_stdout("[1, 2]");
        assert_eq!(r, json!({"summary": "[1, 2]", "data": [1, 2]}));
        let r = parse_stdout("plain text\n");
        assert_eq!(r, json!({"summary": "plain text"}));
        let long = "é".repeat(SUMMARY_MAX_CHARS + 5);
        let r = parse_stdout(&long);
        assert_eq!(
            r["summary"].as_str().unwrap().chars().count(),
            SUMMARY_MAX_CHARS
        );
        let big = format!("{{\"k\": \"{}\"}}", "x".repeat(DATA_MAX_BYTES));
        assert!(parse_stdout(&big).get("data").is_none());
    }

    #[test]
    fn description_quotes_only_what_needs_it_and_hides_env_values() {
        let spec = ExecSpec {
            step: StepId::new(),
            run: RunId::new(),
            task: TaskId::new(),
            title: "t".into(),
            argv: vec!["sh".into(), "-c".into(), "echo 'hi'".into()],
            cwd: None,
            env: BTreeMap::from([("TOKEN".into(), "s3cret".into())]),
            timeout_s: 1,
            exit_outcomes: BTreeMap::new(),
            started_at: 0,
        };
        let d = describe(&spec);
        assert_eq!(d, r"sh -c 'echo '\''hi'\'''  (env: TOKEN)");
        assert!(!d.contains("s3cret"));
    }
}
