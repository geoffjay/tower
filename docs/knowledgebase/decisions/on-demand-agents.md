---
type: Decision
title: On-demand agents — define without launching, dispatcher starts and stops
description: "Accepted: an agent can be defined without launching it (desired_state = stopped, written for the first time). The dispatcher launches a stopped target when a reserved job for it is due, via a per-agent starting mark, and delivers when it reaches idle; failed launches charge the job's max_attempts. Direct prompts start a stopped agent first. A per-agent idle_stop_s stops a settled agent with nothing reserved. Operator decisions 1-2 settled 2026-12-18; 3-5 recommended, ratification pending. launch_mode, pre-warm, and remote-machine launch are follow-ups."
tags:
  - decision
  - agents
  - dispatch
  - lifecycle
  - job-queue
status: accepted
generated:
  by: omp/claude-opus-5-5
  at: "2026-12-18T12:00:00Z"
sources:
  - resource: docs/knowledgebase/concepts/on-demand-agents.md
    title: the open question, fleet data, sub-questions
  - resource: docs/knowledgebase/decisions/workflows.md
    title: workflows decision (§11.5 names on-demand as the next iteration)
  - resource: docs/knowledgebase/decisions/scheduled-jobs.md
    title: reserved-delivery semantics
  - resource: crates/tower-server/migrations/
    title: migrations 0001-0008; the agents table and its unused desired_state
  - resource: git:cb1c59d:v0.10.0
    title: workflows complete and shipped (phase 7)
---

# On-demand agents

Date: 2026-12-18. Status: **accepted** (operator answers in
[§10](#10-operator-decisions-2026-12-18); items 3-5 recommended,
ratification pending). Resolves the
[on-demand open question](../concepts/on-demand-agents.md). Amends
[§5](../concepts/design/05-core-objects.md), [§6](../concepts/design/06-data-model.md),
[§9](../concepts/design/09-server-modules.md),
[§10](../concepts/design/10-client-cli.md),
[§17](../concepts/design/17-open-questions.md),
[§18](../concepts/design/18-phase-mapping.md), and item 5 of the
[workflows decision](workflows.md) (§11: "The next iteration extends
workflows into on-demand agents"). Plan:
[phase 8](../plans/phase-8-on-demand-agents.md).

## Context

The [concept doc](../concepts/on-demand-agents.md) records the question
and the fleet data (2026-11-03): 8 agents, all idle at the time of
writing; 5 schedules firing five times each per weekday; 284 completed
jobs with median 2.2 minutes from creation to last update. A typical
agent works for minutes, five times a day, and sits for the rest of it —
a harness process and a herdr pane per agent, 40 `omp` processes using
5.4 GB RSS together across all sessions (idle cost per agent unmeasured).

What tower does today (v0.10.0, cb1c59d):

- **Definition and launch are one step.** `tower spawn` inserts the
  agent row and starts the harness in the same call. There is no way to
  create a named agent that is not running.
- **A stopped agent keeps its identity but nothing restarts it.**
  `tower stop` (without `--remove`) marks the row `dead` and clears the
  pane; the row keeps its id, jobs, and schedules. Reserved jobs for it
  wait — "dead / blocked / busy → waits"
  ([scheduled jobs](scheduled-jobs.md)) — and only a manual
  `tower spawn <name> --continue` / `--resume` brings it back.
- **`desired_state` is unused.** The `agents` table has had
  `desired_state TEXT NOT NULL DEFAULT 'running'` since migration 0001,
  and no server code writes `stopped` and no path reads the field.

So most of the parts already exist: a `dead` row that keeps its jobs,
`resume`/`continue` that relaunch in place, and reserved jobs that
wait. The missing part is the dispatcher starting the agent itself, and
a definition that exists before the first launch.

The workflows decision (§11.5) settled "already-running agents first"
for phase 7 and named this as the next iteration. Phase 7 is complete
and shipped (v0.10.0), so this decision is that iteration.

## Decision

### 1. Define without launch

An agent is a row with a launch spec, independent of whether a harness
is running. A new define verb writes the row — kind, model, args,
workdir, worktree, permissions, everything `spawn` takes — with
`desired_state = 'stopped'` and `state = 'dead'`, and starts nothing.
The row is a full agent: it can hold reservations, own schedules, be
named by a workflow, receive direct prompts, be shown in `ps` with its
launch state.

`desired_state` becomes a real field, written for the first time:

- `running` — the default and today's implicit meaning: tower wants a
  harness up for this agent.
- `stopped` — tower wants no harness up; it launches one only to do
  work.

`tower spawn` writes `desired_state = 'running'` (it always did,
implicitly). `tower stop` (without `--remove`) now sets
`desired_state = 'stopped'` as well as `state = 'dead'` — stopping an
agent is a statement that it should stay down, not just an observation
that it is. Resuming or continuing a stopped agent
(`spawn --resume`/`--continue`, or a dispatcher launch) sets it back to
`running`. A `dead` row with `desired_state = 'running'` — an agent
that crashed or was killed — is unchanged: still not auto-restarted;
`desired_state` is a launch policy for on-demand, not a supervision
guarantee.

### 2. The dispatcher launches

One rule, one place. **Every reserved job whose target is stopped gets
its target started** — a workflow step's job, a schedule firing, a
manual `--when-available` reservation. The dispatcher runs
([D§5.2.2](../concepts/design/05-core-objects.md)) at the same
triggers as today: the target's row entering `idle`/`done`, its job
closing, a run releasing it, the ~10 s sweep. It gains one step before
its availability check: a due reserved job (past `not_before`, not
held) whose target row is `dead` with `desired_state = 'stopped'`
launches the target.

- **Launch once, via a starting mark.** The launch is a fresh session
  spawn (item 1 of the operator decisions: never resume). A per-agent
  "starting" mark — the same shape as the `hook` mark on tasks — makes
  the step idempotent: the sweep, a job-closing trigger, and a
  `prompt` that arrived at the same moment all see "starting" and none
  launches twice. The mark is cleared when the row reaches a live
  state or the launch fails; boot clears marks a crash left behind,
  like boot clears `hook`.
- **Deliver at `idle`.** Once the harness reaches `idle` (or `done`),
  the agent is available by today's rule and the normal assignment
  `UPDATE` runs. Nothing about delivery changes.
- **Launch time does not burn the lease.** The lease starts at
  delivery, as it does today for every reserved job
  ([scheduled jobs](scheduled-jobs.md) §1). Launch time is queue wait,
  the same as waiting for a busy agent.
- **Untargeted jobs are unchanged.** A queued job with no target is
  never auto-assigned and never starts anything; picking an agent
  remains the orchestrator question ([D§17.8](../concepts/design/17-open-questions.md)).

The workflows engine needs no change: a workflow job for a defined
agent is an ordinary reserved job, and the dispatcher starts the
agent underneath it. A run that claims a stopped agent claims its row
as today; the row's liveness is not part of the claim.

### 3. Launch failure accounting

A launch can fail (herdr error, workdir gone, harness missing). A due
reserved job must not wait forever on an agent that never comes up.

- **Failed launches charge the job's `max_attempts`.** A launch that
  fails (or an agent that stays past a launch timeout without reaching
  a live state) bumps the reserved job's `attempt_count` exactly as a
  lease expiry does. Requeue semantics are the existing ones: with
  attempts left, the job stays reserved for the agent and the
  dispatcher tries again on its next trigger; at `max_attempts` the
  job moves to `failed` with a `launch_failed` result.
- **Exhaustion is loud.** Failing a reserved job on exhausted launch
  attempts raises an inbox item for the operator, like a blocked
  agent's — the queue must not fail silently while the agent looks
  merely stopped. The event is `task.failed` as today; the trail
  records each launch attempt.

Charging the job's own `max_attempts` (rather than a separate
launch-attempt limit) keeps one counter per job, matches the
lease-expiry story, and needs no new column.

### 4. Idle-stop: stop after, per policy

The mirror of the launch step. After an agent's job closes and its
`post_run` settles, with **nothing else reserved for it** and **no
open job** — and not `blocked`, see below — the sweeper stops the
harness and keeps the row (`state = 'dead'`,
`desired_state = 'stopped'`).

- **Per-agent `idle_stop_s`** (recommended, ratification pending —
  item 3 of the operator decisions): seconds of idleness with nothing
  reserved before the stop. `never` (the default, preserving today's
  behavior) is an always-on desk agent; `0` stops the moment work
  settles; a value between is a warm window — closely spaced jobs
  (the five-a-day schedule cadence) reuse a warm harness instead of
  paying launch latency each time. One setting covers both models;
  there is no separate "this agent is on-demand" flag —
  `idle_stop_s = never` *is* always-on.
- **Blocked-hold.** An agent waiting on an inbox answer is never
  idle-stopped, whatever its `idle_stop_s`. `blocked` means a human is
  in the loop; stopping the agent would strand the question. The
  blocked-hold holds as long as the agent is `blocked` (its job is in
  `input-required`, whose lease already pauses — the agent is held
  indefinitely, answering concept question 4). The stop check runs
  only when the agent is `idle`/`done`.
- Stopping is the sweeper's check, on the same 10 s tick, reading
  `desired_state`, the reservation queue, and the agent's state — no
  new loop.

### 5. Direct prompts start the agent

`tower prompt` (and `ask`, `send`, and the MCP prompt paths) typed
into a stopped agent with `desired_state = 'stopped'` **starts it,
then delivers** (recommended, ratification pending — item 4). The
prompt path runs the same launch step as the dispatcher — the starting
mark makes the two idempotent against each other — and the text is
delivered once the row reaches `idle`. The operator's answer reaches
the agent a launch later; it is never dropped, never refused, and
never queued behind nothing. For an always-on agent (`idle_stop_s =
never`) nothing changes: prompts type straight in.

### 6. Workdir and worktree unchanged

A persistent workdir/worktree per agent (recommended, ratification
pending — item 5): today's model. A launched agent runs where its row
says, reusing an existing worktree; a defined agent's worktree is
created at its first launch, not at define. A fresh worktree per job
is rejected below — work is per agent, not per job.

### 7. Session memory: fresh every launch

Every launch — dispatcher, prompt-triggered, or manual resume of an
on-demand agent — is a **fresh session** (settled, item 1: spawn new,
never resume). Each job the agent sees arrives with everything it
needs in the job description (the workflows hand-off and the job's
prompt); memory between jobs is carried by durable rows — results,
artifacts, the knowledge base — not by pane context. A per-agent
`launch_mode` field (`new` | `continue` | `resume`) is a named
follow-up (§11), not in scope: the default is `new`, and
`--continue`/`--resume` keep their manual meaning.

## Rejected alternatives

- **Always-resume sessions on relaunch.** On-demand relaunches are
  frequent (per job, per schedule firing); resuming carries stale
  context across days of accumulated sessions and makes every launch
  pay session-restore cost and risk. Fresh launches are predictable;
  what must survive goes in durable rows. The operator wants
  `launch_mode` as a follow-up, not as the default.
- **Workflow-steps-only scope** (on-demand for workflow jobs, not for
  schedules or manual reservations): three launch rules for three
  job origins, three code paths, and a schedule-only agent still left
  running by a manual reservation. One dispatcher rule covers all
  three and is smaller.
- **Stop-immediately-only** (no warm window, no `idle_stop_s`): the
  fleet's cadence is five firings a day, hours apart but sometimes
  clustered; a hard stop pays launch latency on every job and
  forfeits the middle ground between always-on and strict on-demand.
  The timeout *is* the model choice (`never` = always-on, `0` =
  strict), so nothing is lost by having it.
- **Start-only, never stop** (the concept's "Stop only" shape,
  inverted): starting agents for jobs but leaving them up forever
  recreates the always-on fleet with extra machinery — the idle cost
  the change exists to remove.
- **Hold-the-prompt** (queue a direct prompt as a pending message
  until the agent is next up): "next up" is defined only by more
  work arriving; a held prompt could wait indefinitely and the
  operator's answer silently never lands. Start-then-deliver has one
  behavior and an obvious failure mode (launch failure, visible).
- **Fresh worktree per job**: worktrees exist to isolate a *coder's
  long-lived working state*; recreating one per job throws away
  in-progress branches and uncommitted work between the agent's own
  jobs, and a schedule firing would resurrect a stale checkout. Jobs
  are per agent; the worktree is the agent's.
- **Agent-driven lifecycle** (agents manage their own starts, or a
  supervisor agent decides): the harness is not running — there is no
  agent to decide anything, and a supervisor agent would need to be
  always-on, the very cost being removed. The server owns the
  lifecycle; it is the only party that exists while the agent does
  not.

## 8. Surfaces

- **CLI**: `tower define <name>` — the `spawn` flags without a launch
  (`--kind`, `--workdir`, `--worktree`, `--model`, `--arg`,
  `--permissions`, `--prompt` stored as the first prompt for the
  first launch, `--name <definition>` from `~/.config/tower/agents/`),
  plus `--idle-stop <s|never>` on `define` and a later edit verb;
  `tower ps` shows stopped agents with their `desired_state`
  (already "stopped" in the TUI). `tower stop` gains the
  desired-state meaning above. Recorded as the verb-shape amendment
  in [docs/getting-started.md](../../getting-started.md).
- **REST/MCP**: `POST /v1/agents` gains define semantics
  (`desired_state` in the payload); the MCP surface gains the define
  tool for the operator only, like spawn. Dispatch, launch, and
  idle-stop are server-internal; no new verbs.
- **Events**: `agent.state` transitions as today, plus the launch
  attempts in the job trail. No new event kinds are required
  (`agent.created` fires at define; a `agent.launched` kind is a
  surface nicety the plan may add).

## 9. Consequences

- `desired_state` becomes load-bearing: written at define, spawn,
  stop, resume, dispatcher launch, and idle-stop; read by the
  dispatcher (launch rule) and the sweeper (idle-stop). Today's
  implicit `running` everywhere keeps old rows valid.
- `agents` gains `idle_stop_s` ([D§6](../concepts/design/06-data-model.md))
  — migration 0009, the next number after 0008 (`run_claims`). NULL =
  `never`.
- `sessions` gains define-without-launch and a launch step shared by
  dispatcher and prompt paths; `tasks`' dispatcher gains the launch
  step and failure accounting; the sweeper gains the idle-stop check
  with the blocked-hold; the per-agent starting mark is a column on
  `agents` ([D§9](../concepts/design/09-server-modules.md)).
- Leases, reservations, `not_before`, schedules, run claims, and the
  workflows engine are unchanged — the launch step composes in front
  of delivery rather than beside it.
- The untargeted-job orchestrator question ([D§17.8](../concepts/design/17-open-questions.md))
  stays open, but its shape is now richer: an orchestrator could
  reserve a job for a *definition* and let tower start it. Deciding
  that is part of that question, not this one.
- The concept doc's questions 1-7 are answered by items 1-6 and
  §10; question 8 (untargeted jobs) stays open as above. Panes
  appearing and disappearing (question 7) is accepted as the visible
  activity signal; the Herdr app panel shows it for free.

## 10. Operator decisions (2026-12-18)

1. **Session memory on relaunch: fresh session every launch** (spawn
   new, never resume). A per-agent `launch_mode` field
   (`new` | `continue` | `resume`) is a named follow-up, not in
   scope. **Settled 2026-12-18.**
2. **Scope: all reserved jobs launch their stopped target** —
   workflow steps, schedule firings, manual reservations. One
   dispatcher rule. Untargeted jobs unchanged (never auto-assigned).
   **Settled 2026-12-18.**
3. **Idle policy: per-agent `idle_stop_s`** — `never` = always-on
   desk agent; `0` = stop when work settles; a warm window between.
   Blocked agents are never idle-stopped; stop only with nothing
   else reserved and no open job. **Recommended, ratification
   pending.**
4. **Direct prompts (prompt/ask/send/MCP) to a stopped agent: start
   it, then deliver.** **Recommended, ratification pending.**
5. **Workdir/worktree: persistent per agent** (today's model,
   unchanged). **Recommended, ratification pending.**

## 11. Follow-ups

- **`launch_mode`** — per-agent `new` | `continue` | `resume`,
  default `new`, changing the dispatcher launch from fresh-spawn.
- **Pre-warm for schedule targets** — the scheduler knows
  `next_run_at`; start the target shortly before the firing so the
  job sees no launch delay (the concept's middle-ground shape 3).
- **Remote-machine launch** — a stopped agent on a remote machine
  launches through the node hub ([D§9.5](../concepts/design/09-server-modules.md));
  an unreachable node is one more launch failure. Phase 5.
- **The untargeted-job orchestrator** (D§17.8) may pick a definition
  rather than a running agent; decide with that question.
