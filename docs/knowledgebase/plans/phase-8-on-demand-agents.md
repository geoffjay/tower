---
type: Plan
title: Phase 8 — On-demand agents
description: Define an agent without launching it (desired_state written for the first time), a dispatcher launch step that starts a stopped target for every due reserved job with failure accounting against max_attempts, a per-agent idle_stop_s idle-stop with blocked-hold, start-then-deliver for direct prompts, and the define verb across CLI, REST, and MCP.
tags:
  - plan
  - phase-8
  - on-demand
  - lifecycle
  - job-queue
  - dispatch
status: draft
generated:
  by: omp/claude-opus-5-5
  at: "2026-12-18T12:00:00Z"
---

# Phase 8 — On-demand agents

Goal: an agent can be defined without being launched, and tower starts it
when work for it is due and stops it when the work settles — a workflow
run starts agents only for its nodes, a cron specialist starts on its
firing, a direct prompt starts its target, and failed launches charge the
job instead of waiting forever. Decision:
[on-demand agents](../decisions/on-demand-agents.md).

Exit criteria ([design §18](../concepts/design/18-phase-mapping.md)):
a workflow run starts agents only for its nodes (agents that were
defined/stopped); the started agents stop per their `idle_stop_s` policy
once their work settles; a cron specialist defined and stopped starts on
its firing and runs its job end to end; a direct prompt to a stopped
agent starts it and is delivered; failed launches requeue against
`max_attempts` and exhaust loudly (`launch_failed` + inbox item).

Depends on: phase 2b (reserved delivery, schedules), phase 7 (workflows:
runs reserve jobs for named agents through the ordinary dispatcher).
Migration 0009 (`agents.idle_stop_s`, `agents.launching`).

---

## Milestone 0 — Launch-latency spike

- **S8.A Measure spawn→idle latency.** Question: how long does a fresh
  herdr spawn take to reach `idle` per harness kind (pi, claude, omp,
  opencode), and what does an idle harness cost in RSS? The fleet data
  (2026-11-03: 40 `omp` processes, 5.4 GB RSS together; idle cost per
  agent unmeasured) motivates the change; these numbers size the warm
  window and validate the on-demand saving. Unmeasured — findings go in
  this plan file (date, question, finding, decision, design deltas per
  the spike rule), not loose notes.

## Milestone 1 — Define/launch split ([D§5.1](../concepts/design/05-core-objects.md), [D§6](../concepts/design/06-data-model.md))

- **T1.1 Migration 0009.** `agents.idle_stop_s INTEGER` (NULL =
  `never`), `agents.launching INTEGER` (the starting mark). `desired_state`
  exists since 0001 — no migration, but it is now written. Verify:
  applies on a 0008 database; the checksum test pins the new file.
- **T1.2 `tower define`.** `POST /v1/agents` with `desired_state:
  "stopped"` in the payload (define semantics; spawn keeps its own
  shape), the sessions define path: write the row with the full launch
  spec, `desired_state = 'stopped'`, `state = 'dead'`, start nothing.
  `agent.created` fires at define. A defined row holds reservations, owns
  schedules, can be named by a workflow, receives direct prompts. CLI
  `tower define <name>` with the spawn flags plus `--idle-stop <s|never>`;
  `tower ps` shows desired state. Verify: a defined agent appears in `ps`
  as defined/stopped; a workflow `apply` naming it validates; a schedule
  targeting it is accepted.
- **T1.3 Desired state everywhere.** `spawn` writes `desired_state =
  'running'` (explicitly now); `stop` without `--remove` writes
  `'stopped'` as well as `state = 'dead'`; `resume`/`continue` and any
  dispatcher launch write `'running'` back. A `dead` row with
  `desired_state = 'running'` (crash) is still not auto-restarted.
  Verify: stop → ps shows stopped; resume → running; crash path
  unchanged.

## Milestone 2 — Dispatcher launches for due reserved jobs ([D§5.2.2](../concepts/design/05-core-objects.md), [D§9.4](../concepts/design/09-server-modules.md), decision §2–§3)

- **T2.1 The launch step.** In the tasks dispatcher, before the
  availability check: a due reserved job (past `not_before`, not held)
  whose target row is `dead` with `desired_state = 'stopped'` starts the
  target via the sessions launch step — set the per-agent `launching`
  mark (CAS), spawn a fresh session, clear the mark at a live state or
  launch failure. One rule covers workflow steps, schedule firings, and
  manual reservations. Boot clears stale `launching` marks like `hook`.
  Launch time is queue wait: the lease still starts at delivery. Verify:
  a due reserved job for a stopped target launches it exactly once
  across concurrent triggers (sweep + job-close + prompt together); a
  held or `not_before`-future job launches nothing; an untargeted queued
  job starts nothing.
- **T2.2 Deliver at `idle`.** Once the row reaches `idle`/`done`, the
  ordinary assignment `UPDATE` delivers — nothing about delivery changes.
  Verify: the reserved job is delivered with its lease starting at
  delivery; the pre-run prompt path (if set) runs before the delegation
  as today.
- **T2.3 Failure accounting.** A failed launch, or one that never reaches
  a live state before its timeout, charges the reserved job's
  `attempt_count` exactly as a lease expiry: requeue while attempts
  remain (the dispatcher tries again on its next trigger), `failed` with
  `launch_failed` and an inbox item at exhaustion; each attempt lands in
  the job's trail. Verify: a target whose launch fails requeues with
  `attempt_count` bumped; at `max_attempts` the job fails `launch_failed`
  and raises the inbox item; a launch that hangs past its timeout
  charges the same way.
- **T2.4 Workflows compose.** A workflow job for a defined agent is an
  ordinary reserved job; the engine needs no change. Verify: a run
  claiming a defined agent starts it when the step's job is due and
  completes the step from its report; the run's claim on a dead-but-defined
  row works as today.

## Milestone 3 — Idle-stop with blocked-hold ([D§5.2.2](../concepts/design/05-core-objects.md), decision §4)

- **T3.1 The sweeper check.** On the same ~10s tick: a live agent with
  `idle_stop_s` set, state `idle`/`done`, nothing else reserved for it,
  no open job, and idleness past `idle_stop_s` → stop the harness, keep
  the row (`state = 'dead'`, `desired_state = 'stopped'`). `never`
  (NULL, the default) never stops — today's behavior. A `blocked` agent
  is never idle-stopped (blocked-hold): its job is `input-required`,
  its lease already pauses, the question waits. Verify (clock-injected):
  `idle_stop_s = 0` stops the moment work settles; a warm window
  (e.g. 300) survives closely spaced jobs; a new reservation arriving
  inside the window cancels the stop; a blocked agent is held
  indefinitely; `never` never stops.

## Milestone 4 — Start-then-deliver for direct prompts (decision §5)

- **T4.1 Prompt paths.** `tower prompt` (and `ask`, `send`, and the MCP
  prompt tools) to a stopped agent with `desired_state = 'stopped'`:
  run the same launch step (the `launching` mark makes the dispatcher
  and prompt paths idempotent against each other), then deliver the text
  once the row reaches `idle`. Never refused, never queued behind
  nothing; a launch failure is the visible failure mode. Verify: a
  prompt to a defined agent starts it and the text is delivered at
  `idle`; a prompt racing a dispatcher launch delivers once; an
  always-on agent is unchanged.

## Milestone 5 — Surfaces and exit verification ([D§10](../concepts/design/10-client-cli.md), [getting-started](../../getting-started.md))

- **T5.1 CLI/MCP.** `tower define` (T1.2), `--idle-stop` on `define` and
  a later edit verb; MCP `tower_define` for the operator only, like
  spawn. Verify: CLI smoke against a temp server; an agent MCP caller is
  refused define.
- **T5.2 TUI/web.** `ps`-equivalent surfaces show desired state and the
  launching transition; the web agent cloud shows a defined agent as a
  stopped point that lights up on launch. Verify: define an agent from
  the TUI/web view and see it appear stopped.
- **T5.3 Docs.** `docs/getting-started.md` (define walkthrough, command
  summary — the verb-shape amendment is already recorded), knowledge-base
  index and log, CHANGELOG entry.
- **T5.4 Suite.** `cargo make lint && cargo make test` green.
- **T5.5 Live exit.** Real herdr + a real harness, temp `TOWER_HOME` on
  its own port: (1) apply a two-step workflow naming two defined agents,
  start a run — only its nodes' agents start, and after the run both
  stop per their `idle_stop_s`; (2) define a cron specialist, stopped —
  its firing starts it and it runs its job end to end; (3) `tower
  prompt` a stopped agent — it starts and the prompt is delivered;
  (4) break one agent's launch spec — its reserved job requeues per
  `max_attempts` and fails `launch_failed` with an inbox item. Record
  in the log below.
- **T5.6 On-demand in practice.** No new metrics infrastructure
  ([D§15](../concepts/design/15-observability.md) keeps `/metrics`
  optional and off): read the payoff straight from the event log the
  run above already produced. Record in the Verification log, next to
  S8.A's numbers: per agent — queue wait (job created → reserved job
  delivered), launch latency (launch → `agent.state` `idle`, cross-checked
  against S8.A), work duration (delivery → job closed), and time-to-stop
  (work settled → stop). Compare a stopped fleet's live process/RSS
  footprint against the always-on baseline. These are one-off SQL reads
  over `events` (and `ps` for RSS), not a built surface; they show the
  operator what on-demand buys and cost it. Verify: the numbers are
  recorded in the log with the queries used to produce them.

## Backlog (follow-ups from the decision §11)

- **`launch_mode`** — per-agent `new` | `continue` | `resume`, default
  `new`, changing the dispatcher launch from fresh-spawn.
- **Pre-warm for schedule targets** — the scheduler knows `next_run_at`;
  start the target shortly before the firing so the job sees no launch
  delay.
- **Remote-machine launch** — a stopped agent on a remote machine
  launches through the node hub ([D§9.5](../concepts/design/09-server-modules.md));
  an unreachable node is one more launch failure. Phase 5.
- **The untargeted-job orchestrator** ([D§17.8](../concepts/design/17-open-questions.md))
  stays open; it may one day pick a definition rather than a running
  agent.

## Verification log

| Date | Check | Result |
|---|---|---|
