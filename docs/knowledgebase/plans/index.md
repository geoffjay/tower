# Plans

Plans for the tower project.

* [Execution plans overview](overview.md) - plan structure, dependency graph, cross-cutting rules, status table.
* [Phase 1 — MVP core](phase-1-mvp-core.md) - complete; herdr driver, server, CLI, restart rebind.
* [Phase 2 — Messaging + job queue](phase-2-messaging-task-pool.md) - complete; messages, blocked inbox, assignment-only job queue, MCP.
* [Phase 2b — Scheduled jobs](phase-2b-scheduled-jobs.md) - complete; reserved delivery, one job per agent, recurring cron schedules, `tower service`.
* [Phase 2c — Run outcomes, standing brief, job hold](phase-2c-outcomes-and-brief.md) - not started; mandatory results, questions that hold the job, brief restated per delivery, `task hold/resume`.
* [Phase 2d — Job lifecycle prompts and editing](phase-2d-job-lifecycle.md) - complete; pre-run / post-run prompts around every run (agent busy until they settle), PATCH editing of jobs and schedules, TUI edit panel.
* [Phase 3 — TUI](phase-3-tui.md) - daily monitoring from the TUI.
* [Phase 4 — Web UI](phase-4-web-ui.md) - read-only agent cloud via Topcoat.
* [Phase 5 — Multi-machine](phase-5-multi-machine.md) - remote nodes, single coordinator, cross-machine assignment.
* [Phase 6 — A2A edge](phase-6-a2a-edge.md) - Agent Card + A2A delegation.
* [Phase 7 — Workflows](phase-7-workflows.md) - complete; versioned graphs of job nodes, outcome routing, joins and bounded loops, summary + artifact hand-off, manual / schedule / event triggers, event-log engine.
* [Phase 8 — On-demand agents](phase-8-on-demand-agents.md) - not started; define an agent without launching it, dispatcher launch step for due reserved jobs with failure accounting, per-agent `idle_stop_s` idle-stop with blocked-hold, start-then-deliver for direct prompts.
* [Agent output copy dialog](agent-output-copy-dialog.md) - stable; plan B chosen: tower-agents opens a read-only, copyable snapshot dialog of an agent's screen in the Herdr app.
* [Release management](release-management.md) - tag-push releases: CI gate, cross-platform tarballs, Homebrew tap, AUR.
