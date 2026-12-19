---
type: Concept
title: On-demand agents (decided)
description: "Was the open question - should tower define agents without launching and start one when a job is due? Answered by the on-demand agents decision (2026-12-18): define without launch via desired_state, dispatcher launches stopped targets for all reserved jobs, per-agent idle_stop_s stops them after, direct prompts start then deliver. Kept for the fleet data and the question history."
tags:
  - agents
  - jobs
  - dispatch
  - lifecycle
status: stable
generated:
  by: omp/claude-opus-5-5
  at: "2026-12-18T12:00:00Z"
sources:
  - resource: docs/knowledgebase/decisions/on-demand-agents.md
    title: the decision this question settled into
  - resource: git:340c189:crates/tower-server/src/tasks.rs
    title: dispatch_for / dispatch_all (reserved delivery, as of the question)
  - resource: git:340c189:crates/tower-server/src/sessions.rs
    title: spawn, resume/continue, stop (as of the question)
---

# On-demand agents (decided)

**Status: settled 2026-12-18.** The open question below was answered by
the [on-demand agents decision](../decisions/on-demand-agents.md) —
define without launching (`desired_state` written for the first time),
the dispatcher launches a stopped target for **every** due reserved job,
launch failures charge the job's `max_attempts`, a per-agent
`idle_stop_s` (recommended, ratification pending) stops a settled agent,
and direct prompts start the agent first. The fleet data and the
question as asked are kept below; the sub-questions map to the decision
as noted. Nothing here is design — the amendments live in the
design docs and the decision.

## The question as asked (2026-11-03)

An agent today must be running and `idle` before a job can reach it.
Would it be better to **define** a named agent without launching it,
and have tower **start it when a job for it is due**?

Both sides looked right in different cases. Always-on is simple and
immediate. On-demand looked better for most of the fleet, which spends
most of its time waiting.

## What tower did then (v0.10.0 era)

- **Definition and launch were one step.** `tower spawn` inserted the
  agent row and started the harness in the same call (`sessions.rs`,
  `spawn`). There was no way to create a named agent that was not
  running.
- **Only running agents got jobs.** The dispatcher delivered a reserved
  job only when its target's row was `idle` or `done` and it owned no
  open job (`tasks.rs`, `dispatch_for`;
  [D§5.2.2](design/05-core-objects.md)). It ran when the target became
  `idle`/`done`, when its job closed, and on the ~10 s sweep.
- **Untargeted jobs were never auto-assigned.** They waited for
  `tower task assign`. Picking an agent for them is the
  orchestrator/router role, still open question 8 in
  [D§17](design/17-open-questions.md).
- **A stopped agent kept its identity.** `tower stop <name>` (without
  `--remove`) marked the row `dead` and cleared its pane, but the row
  kept its id, jobs and schedules. Reserved jobs for it waited
  ([scheduled jobs decision](../decisions/scheduled-jobs.md): "dead /
  blocked / busy -> waits"). Nothing restarted it:
  `tower spawn <name> --continue` / `--resume` did, by hand
  ([D§9.2](design/09-server-modules.md)), and the waiting job was
  delivered once it reached `idle`.
- **`desired_state` was unused.** The agents table had
  `desired_state TEXT ... -- running | stopped`
  ([D§6](design/06-data-model.md)) and the TUI showed "stopped", but no
  server code wrote `stopped` and the dispatcher ignored the field.

Most of the parts for on-demand already existed: a `dead` row that
  kept its jobs, `resume`/`continue` that relaunched it in place, and
  reserved jobs that waited. The missing part was the dispatcher
  starting the agent itself — which is what the decision added.

## The fleet this would apply to (2026-11-03)

- 8 agents, all `omp`, all `idle` at the time of writing.
- 5 schedules, each targeted at one agent, each firing at
  `0 9,11,13,15,17 * * MON-FRI`: 5 runs per agent per weekday. None sets
  `pre_run` or `post_run`, so an agent's context carries from one run to
  the next.
- 284 completed jobs: median 2.2 min, p90 24 min from creation to last
  update. This includes queue wait, so actual run time is shorter.
- 40 processes matching `omp` used 5.4 GB RSS together. That includes
  sessions outside the fleet, so the cost per idle agent was not measured.

On these numbers, a typical agent works for minutes, five times a day, and
sits idle for the rest of the day.

## The two models, as compared then

| | Always-on (then) | On-demand |
|---|---|---|
| Job start | Immediate | Harness launch plus time to reach `idle` (seconds; not measured) |
| Idle cost | A harness process and herdr pane per agent; no model tokens while idle | None |
| Context between jobs | Carries over unless `pre_run` is `/clear` | A choice: fresh start, or `--continue` the last session |
| Failure modes | Agent dies: jobs wait, operator restarts it | Launch can also fail: needs retry, backoff and a limit, or a job waits on an agent that never comes up |
| Watching | The pane is always there to look at | The pane appears for the job and goes away after |
| Direct prompts | `tower prompt` reaches it any time | A stopped agent must start first, be refused, or queue the prompt |
| Simplicity | No new states or loops | New lifecycle loop in the server |

## Middle-ground shapes considered

These were not exclusive.

1. **Per-agent policy.** Each agent is `always` or `on-demand`. Busy,
   interactive agents stay up; scheduled specialists start when needed.
2. **Idle timeout as the one setting.** Every agent starts on demand and
   stops after `idle_stop_s` with nothing reserved. A timeout of "never" is
   always-on; 0 is strict on-demand. One setting covers both models, and
   a long timeout keeps an agent warm between closely spaced jobs.
3. **Pre-warm for schedules.** Start a schedule's target shortly before
   the firing (the scheduler knows `next_run_at`), so the job sees no
   launch delay and the agent still stops afterwards.
4. **Stop only.** Keep launch manual, but let tower stop idle agents after
   a timeout. Smallest change, least benefit: someone still has to start
   them.

The decision took shape 2 (as per-agent `idle_stop_s`), with shape 1
covered by the `never` value, shape 3 kept as a follow-up, and shape 4
rejected (see the decision's rejected alternatives). Shape 4's inverse
— start but never stop — was rejected too.

## What on-demand would need, as sketched then

- **Define without launching.** A verb or flag that writes the row with
  the launch spec (kind, model, args, workdir, worktree) and
  `desired_state = 'stopped'`, `state = 'dead'`.
- **The dispatcher launches.** For a due reserved job whose target is
  stopped: launch once (a per-agent "starting" mark stops the sweep from
  launching twice), wait for `idle`, then the normal assignment `UPDATE`
  runs. Leases start at delivery, so launch time does not use up the lease.
- **Launch failure counting.** Charge failed launches to the job's
  `max_attempts` or a separate limit; on exhaustion fail the job and raise
  an inbox item.
- **Stop after.** After the job and its `post_run` finish, with nothing
  else reserved and the agent not `blocked`, stop it and keep the row.
- **Remote machines.** Launch goes through the agent's machine (node hub,
  [D§9.5](design/09-server-modules.md)), so an unreachable node is one
  more launch failure.

The decision followed this sketch closely; the divergence is that the
launch-failure limit is the job's own `max_attempts` (no separate
counter), and remote machines stay a follow-up.

## Questions to settle first, and where they settled

1. **Memory between runs.** Should a scheduled agent remember its
   previous run, or start clean? Settled: **fresh session every launch**
   (decision §7, operator item 1), with a per-agent `launch_mode` as a
   follow-up.
2. **Which agents are which.** Settled by shape: no on-demand flag —
   `idle_stop_s = never` is always-on (decision §4).
3. **Launch latency tolerance.** Answered by the warm window: closely
   spaced jobs keep a warm harness; spaced-out ones pay the launch. The
   M0 spike in the plan measures it.
4. **Blocked agents.** Settled: `blocked` holds the agent indefinitely —
   never idle-stopped (decision §4, blocked-hold).
5. **Direct prompts to a stopped agent.** Settled: **start it, then
   deliver** (decision §5; recommended, ratification pending).
6. **Worktrees.** Settled: **persistent per agent**, unchanged
   (decision §6; recommended, ratification pending).
7. **Visibility.** Accepted: panes appearing and disappearing are the
   activity signal (decision §9).
8. **Untargeted jobs.** Stays open with the orchestrator question
   ([D§17.8](design/17-open-questions.md)); the decision notes the
   orchestrator may one day pick a definition (decision §9).

## Related

- [On-demand agents decision](../decisions/on-demand-agents.md): the
  outcome, with rejected alternatives and pending ratifications.
- [Phase 8 plan](../plans/phase-8-on-demand-agents.md): milestones and
  the M0 launch-latency spike.
- [D§5.2.1-5.2.3](design/05-core-objects.md): job queue, reservations,
  lifecycle prompts.
- [D§9.1-9.2](design/09-server-modules.md): inventory reconcile, sessions
  (spawn, resume, continue).
- [Scheduled jobs decision](../decisions/scheduled-jobs.md): what a
  reserved job does when its target is dead, busy or removed.
- [Job queue decision](../decisions/job-queue.md): the reserved
  orchestrator role.
