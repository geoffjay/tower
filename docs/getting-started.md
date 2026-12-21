# tower — Getting Started (target-state walkthrough)

> **Status: this is the UX contract, not a working product.** The commands
> and output below describe what tower *will* look like when phase 1–2 of
> the [execution plans](knowledgebase/plans/index.md) are complete. Nothing here runs yet.
> The CLI verbs shown are the target surface — implementation plans
> ([plans overview](knowledgebase/plans/overview.md)) treat this document as the
> reference for CLI behavior and output shape.

Everything happens through one binary: `tower`.

```
tower <verb> [args]          # every verb supports --json
tower serve                  # the server (runs under systemd)
tower tui                    # the TUI: fleet, inbox, jobs, events, machines
```

One server, one database, one socket. Agents live in herdr panes; tower
never owns terminals directly — you can always drop into `herdr` or
`tmux attach` to see exactly what an agent sees.

---

## 1. Install and start an instance

```console
$ cargo install tower            # or: pacman -S tower, or download binary
$ tower --version
tower 0.1.0

$ tower serve                    # foreground, or as a user service:
$ tower service install          # launchd (macOS) / systemd (Linux), started now
```

First start creates everything it needs and prints the important paths:

```
● tower server 0.1.0
  socket    /run/user/1000/tower.sock     (clients use this by default)
  tcp       127.0.0.1:8266                  (token required)
  database  ~/.local/share/tower/tower.db
  token     ~/.local/share/tower/token    (generated, 0600)
  config    ~/.config/tower/config.toml   (all keys optional)
```

No configuration file is required to start. The CLI finds the server via the
unix socket automatically.

### Restarting and upgrading the service

The service runs `tower serve` under the label `dev.tower.serve`; its unit
points at the installed `tower` path (the Homebrew symlink, not a versioned
copy), so an upgrade takes effect on the next restart:

```console
$ brew upgrade tower                                      # or your package manager
$ launchctl kickstart -k gui/$(id -u)/dev.tower.serve    # macOS: restart
$ systemctl --user restart dev.tower.serve.service       # Linux: restart
$ tower service status                                   # unit, state, healthz, version
$ tower --version                                        # the CLI; status flags a server still on the old one
```

## 2. Check your machine

```console
$ tower doctor
herdr server         ok    herdr status
pi                   ok    found
claude               ok    found
pi integration       ok    current (v9)
claude integration   ok    current (v11)
omp integration      ok    current (v10)
tower server         ok    healthz ok

7 checks passed
```

If herdr isn't running yet, start it first (`herdr` in another terminal, or
its service unit). tower drives agents through herdr — that's where the
panes, detection, and persistence come from.

herdr learns whether an agent is working, blocked, or idle from its
integration for that harness. Without one, herdr reports a busy agent as
idle, and so does tower. `tower doctor` checks the integration for every
harness it finds (pi, claude, omp, opencode) and fails with the fix:

```console
omp integration      FAIL  not installed: run `herdr integration install omp`, or its busy agents show as idle
```

Run the doctor on every machine that runs agents, including remote ones:
each one has its own herdr and its own integrations.

## 3. First look

```console
$ tower ps
NAME   KIND    MACHINE  STATE   TASK          NOTE
─      ─       ─        ─       ─             ─
(1 agent adopted from herdr, unowned)

$ tower ps --json
{
  "agents": [
    {"id": "01J9X0...", "name": "research", "kind": "pi",
     "machine": "local", "state": "idle", "adopted": true}
  ]
}
```

On first contact tower snapshots herdr and **adopts** agents it finds
already running — you don't have to relaunch anything to bring an instance
under management. `adopted: true` rows are unowned until you take them.

```console
$ tower spawn research --adopt     # take ownership of the existing agent
$ tower prompt research 'summarize what you are working on'
```

## 4. Spawn a new agent

Agents are rows, not config files. You create them with one command; flags
are the configuration:

```console
$ tower spawn writer --kind pi --workdir ~/Projects/example --worktree
spawned writer
  id       01J9X4Z...
  kind     pi              (detection: herdr manifest "pi")
  machine  local
  workdir  ~/Projects/example
  worktree ~/Projects/example/.worktrees/writer   (detached HEAD; the agent runs here)
  state    launching → idle (2.1s)

$ tower spawn backend --kind claude --workdir ~/Projects/example --worktree
spawned backend
  id       01J9X52...
  kind     claude
  ...
  state    launching → idle (4.4s)

$ tower ps
NAME     KIND     MACHINE  STATE  TASK  NOTE
research pi       local    idle   —     adopted
writer   pi       local    idle   —     worktree
backend  claude   local    idle   —     worktree
```

Useful spawn flags:

| Flag | Meaning |
|---|---|
| `--kind pi` / `--kind claude` / `--kind omp` / `--kind opencode` | harness (any herdr-detected kind works). opencode always runs `--standalone`, so the pane env (`TOWER_AGENT`) reaches its tools |
| `--workdir DIR` | where the agent runs |
| `--worktree` | isolated git worktree per agent at `<workdir>/.worktrees/<name>` (recommended for coders): the agent runs in it, starting on a detached HEAD at the workdir's current commit; re-spawning the same name reuses it; `tower stop <name> --remove` removes it if clean. A worktree that can't be created fails the spawn |
| `--permissions yolo` | explicit opt-in to full-bypass mode (recorded in events) |
| `--machine NAME` | spawn on a remote machine (phase 5) |
| `--name foo` | spawn from the definition `~/.config/tower/agents/foo/` |
| `--model <id>` | model the harness runs on (`--model anthropic/claude-sonnet-5-5`); overrides the definition's `model`. opencode gets it as `OPENCODE_CONFIG_CONTENT` (its TUI has no `--model`) |
| `--arg <flag>` | extra harness flag, repeatable (`--arg --smol --arg --plan` for omp) |
| `--adopt` | take ownership of a harness agent already running; for a `dead` row, re-attach it in place (same id, jobs, and schedules keep their target) |
| `--resume [<session>]` | relaunch a `dead` agent's harness with a given session (or the one herdr last reported for its pane); the agent keeps its id |
| `--continue` | relaunch a `dead` agent's harness continuing its last session (`--resume`'s sibling) |

What you configured at spawn can be inspected any time:

```console
$ tower ps --json | jq '.agents[] | {name, kind, model, worktree, permissions}'
```

There is no agent YAML in v1 — except named definitions. Put a folder under
`~/.config/tower/agents/<name>/` with a `PROMPT.md` (first prompt) and a
`config.toml` (`kind = "pi"`, `workdir = "..."`, `worktree = true`,
`model = "anthropic/claude-sonnet-5-5"`, `args = ["--smol"]` — unknown keys
are rejected); then:

```console
$ tower spawn --name foo   # definition expands: prompt sent, kind applied
```

Explicit flags override the definition, so a definition plus `--workdir`
still works. For anything beyond that, repeatable fleets are a shell
script, spawn from code over `/v1` / MCP, or let an agent build one with
`/tower-deploy` (§10). (Declarative fleet files are a backlog item; see plans.)

### Define without launching (amendment, 2026-12-18)

`tower define` writes the agent row without starting anything — the spawn
flags, plus `--idle-stop <s|never>`:

```console
$ tower define indexer --kind pi --workdir ~/Projects/example --worktree --idle-stop 300
defined indexer
  id       01J9Y2A...
  kind     pi
  state    defined (desired: stopped)
```

The row is a real agent: jobs reserved for it (workflow steps, schedule
firings, manual reservations), schedules it owns, and prompts you send it
all start it — the dispatcher launches it (a fresh session) and delivers
at `idle`. After its work settles, with nothing else reserved and no open
job, it stops itself after `idle_stop_s` of idleness (`--idle-stop never`
keeps it always on, the default; `0` stops the moment work settles; a
blocked agent is never stopped — its question waits for you). `tower stop`
on a running agent now also means "stay down" until work arrives.
([on-demand decision](knowledgebase/decisions/on-demand-agents.md))

## 5. Talk to agents

```console
$ tower prompt writer 'draft a short README for this project' --wait
prompt delivered; settled in working

$ tower stream writer          # live output, Ctrl-C to detach
● Reading the existing files first…
+ Read src/main.rs
  Thought 412ms
⠋ Drafting… (working · 1m 12s · esc to interrupt)
```

The stream is the same SSE feed every other client (TUI, web UI) consumes.

```console
$ tower read backend --source visible --format ansi | less -R
$ tower prompt backend 'stop what you are doing'   # also: interrupt
$ tower stop writer           # stop the session; the agent row survives
$ tower spawn writer --adopt  # a "seat": same name, same identity, new session
$ tower stop writer --remove  # delete the agent; its worktree goes too if clean
stopped writer
  worktree removed ~/Projects/example/.worktrees/writer
```

## 6. Questions and approvals find you

Agents block; tower routes the blocking to an inbox instead of making you
watch terminals:

```console
$ tower ps
NAME     KIND     MACHINE  STATE    TASK          NOTE
backend  claude   local    blocked  t_01J9X7Q     awaiting approval
research pi       local    working  t_01J9X6B

$ tower inbox
ID            FROM      KIND       AGE   SUMMARY
m_01J9X7R     backend   approval   40s   Allow `cargo publish` for this crate?
  └─ context: "Bash command: cargo publish --dry-run"

$ tower approve m_01J9X7R            # or: tower approve m_01J9X7R --deny
approved → delivered to backend

$ tower ps
NAME     KIND     MACHINE  STATE    TASK          NOTE
backend  claude   local    working  t_01J9X7Q
```

Questions work the same way: `tower ask <name> 'which approach?'`, reply
from the inbox. Unanswered items expire on their deadline (default 5 min) and
the agent is told to proceed with its fallback. An item made stale by another
process can be dropped without answering: `tower dismiss <id>` in the CLI,
`d` in the TUI inbox — the agent is told nothing, and the item stays in
history marked `dismissed` so an agent reading back knows not to act on it.

## 7. The job queue

Agents don't pick their own work — you assign it. Jobs wait in a queue
until dispatched to an agent, which then owns them exclusively:

```console
$ tower task create 'implement CSV error column names' \
    --tag backend --tag rust --priority 2
t_01J9X8A  queued

$ tower task create 'write launch blog post' --tag writing
t_01J9X8B  queued

$ tower task assign t_01J9X8A backend
t_01J9X8A  assigned to backend (lease 60s)

$ tower task list
ID         STATE     OWNER     PRIORITY  TAGS          ATTEMPTS  TITLE
t_01J9X8A  working   backend         2    backend,rust  0/3       implement CSV error…
t_01J9X8B  queued    —               0    writing       0/3       write launch blog…

$ tower task show t_01J9X8A
task t_01J9X8A  implement CSV error column names
  state    working (owner: backend, lease expires in 42s)
  attempts 0/3
  created  2026-09-26 10:12:03
  trail
    10:12:03  created
    10:12:04  assigned to backend by me
    10:12:09  working (backend)
    10:13:41  status: input-required
```

How does the agent know it has work? Assignment sends it a **delegation**
message (a prompt naming the job), the job appears in its MCP view
(`tower_task_list --mine`), and the agent runs the **work loop** — a
documented contract (`tower contract` prints it anywhere — it's
`docs/agent-loop.md`, embedded in the binary): declare start → heartbeat →
report status → complete. Agents never pull or claim: if two dispatchers
race to assign one job, exactly one wins and the loser gets a clean
conflict naming the owner. If an owner dies, its lease expires and the job
requeues itself — attempts are counted (`0/3`) so stuck work fails loudly
instead of looping forever. An owner blocked on your answer
(`input-required`) never loses its job to lease expiry.

```console
$ tower task cancel t_01J9X8B        # also interrupts the owner
$ tower task release t_01J9X8A       # give it back to the queue (acts as the owner)
```

Every command above takes `--json` to print the raw API response.

You don't have to remember the flags. Run `tower task create` with no
title in a terminal and it asks for each value: the title, the job prompt
(in `$VISUAL`/`$EDITOR`), the agent from a list with each one's state,
when to deliver it (when the agent is free, or not before a day from a
calendar and a time), tags from the ones already in use plus new ones, priority,
and, if you want them, a lease and pre-/post-run prompts. Flags you did
pass are not asked again. Before it creates the job it prints the
equivalent command and asks to go ahead:

```console
$ tower task create --tag stack:kb
? Title: review dev-kb PR #45
? Job prompt: <received>
? Assign to: kb-reviewer  (omp, working, has a job)
? Deliver: when it is free
? Priority: 0
? Set a lease or pre-run / post-run prompts? No

  tower task create 'review dev-kb PR #45' --description 'Review only …' --tag stack:kb --assign kb-reviewer

? Create this job? Yes
01M6VVSGHBDMBP5KR7N86HTN7V  reserved for kb-reviewer: kb-reviewer is busy with job 01M6VTQ4R1XJ0B6WJ2YHZ8N3PE
```

Esc or ctrl+c stops without creating anything. Without a terminal (a
script, an agent's shell) a missing title is an error, never a question.

### Scheduled and recurring jobs

An agent owns **one job at a time**. Every assignment waits for a free
agent: an agent is free when it is `idle` or `done`, owns no open job,
runs no post-run prompt, and no workflow run claims it. When the agent is
busy, tower **reserves** the job for it and delivers it the moment the
agent is free (the lease starts then, not now). The answer says why the
job waits:

```console
$ tower task assign t_01J9X8C backend
t_01J9X8C  reserved for backend: backend is working

$ tower task assign t_01J9X8F docs
t_01J9X8F  assigned to docs (lease 60s)

$ tower task create 'nightly cleanup' --assign backend --at 22:00
t_01J9X8D  reserved for backend: held until 2026-09-28 22:00
```

A dead agent also gets a reservation: the job waits until you resume the
agent (`tower spawn <name> --continue`). `tower prompt` is different: it
types into the agent at once, busy or not, so you can steer it.

Recurring work is a **schedule**: a job template that fires on a cron
cadence and creates an ordinary job each time.

```console
$ tower schedule create 'dependency audit' --daily 09:00 --assign backend
s_01J9X9A  daily 09:00 America/Los_Angeles → backend  next: 2026-09-28 09:00:00

$ tower schedule list
ID         CADENCE      ZONE                 TARGET   NEXT                 LAST  TITLE
s_01J9X9A  daily 09:00  America/Los_Angeles  backend  2026-09-28 09:00:00  —     dependency audit

$ tower schedule show s_01J9X9A        # cadence, next/last run, recent jobs

$ tower schedule run s_01J9X9A        # one extra run now
$ tower schedule pause s_01J9X9A      # resume picks up from now; rm deletes
```

What happens when things don't go to plan is fixed policy
([decision](knowledgebase/decisions/scheduled-jobs.md)): if yesterday's run
is still being worked, today's is **skipped**; if it was never picked up,
it's **replaced** (at most one pending run per schedule); if tower was down
across several firings, it fires **once**; removing the target agent
**pauses** the schedule. A job for an agent that a workflow run claims
waits until the run ends (see Workflows). Schedules only fire while
`tower serve` runs — `tower service install` keeps it running as a user
service.

### Lifecycle prompts and editing

A job can carry two extra prompts that tower types into the agent's
harness around the run. They go in verbatim, so harness commands work:

```console
$ tower task create 'refactor the CSV parser' --assign backend \
    --pre-run '/clear' --post-run '/reflect'
t_01J9X8E  assigned to backend (lease 60s, pre-run first)

$ tower schedule create 'dependency audit' --daily 09:00 --assign backend \
    --pre-run '/compact' --post-run '/learn'
s_01J9X9B  daily 09:00 America/Los_Angeles → backend  next: 2026-09-28 09:00:00
```

The **pre-run** prompt goes first, on every delivery; the job prompt
follows once the agent is idle again, and the lease waits for it. The
**post-run** prompt follows the agent's own `completed`/`failed` report;
the agent counts as busy until it settles, so the next reserved job waits
behind it. Cancel, release, and lease expiry skip it. `tower task show`
lists both prompts, and the trail records each run of them.

Open jobs and schedules are edited in place; `''` clears a field:

```console
$ tower task edit t_01J9X8D --description 'also prune old logs' --at 23:00
t_01J9X8D  updated (description, at)

$ tower task edit t_01J9X8E --post-run ''
t_01J9X8E  updated (post-run)

$ tower schedule edit s_01J9X9B --daily 10:00 --pre-run '/clear'
s_01J9X9B  updated (daily, pre-run)  next: 2026-09-28 10:00:00
```

A queued job takes every change; a delivered job only its post-run
prompt; a closed job none. A schedule edit applies from its next firing —
a job it already fired keeps what it was fired with.

### Workflows

A **workflow** chains jobs: each step is a job for a named agent, the
agent's reported outcome picks the next step, and each step's job carries
the earlier steps' summaries. Write the graph in TOML and apply it:

```toml
# parity.toml
name = "parity"
description = "Classify a number, then announce it on the matching branch."
result = "announce"

[inputs]
number = { required = true }

[[nodes]]
id = "classify"
agent = "classifier"
outcomes = ["even", "odd"]
prompt = "Decide whether {{ input.number }} is even or odd."

[[nodes]]
id = "announce"
agent = "writer"
prompt = "The classifier said {{ input.number }} is {{ nodes.classify.outcome }}. Confirm it."

[[edges]]
from = "classify"
to = "announce"
on = "odd"
```

```console
$ tower workflow apply parity.toml
parity  v1 (created)

$ tower workflow run parity --input number=7 --wait
run 01M6MZPXNNBJ5C9FAYVEEHZC5D  started (parity v1)
  classify #1  running  classifier
  classify #1  completed  classifier  → odd
  announce #1  running  writer
  announce #1  completed  writer
run 01M6MZPXNNBJ5C9FAYVEEHZC5D  completed → announce: The number 7 is odd…

$ tower run show 01M6MZPXNNBJ5C9FAYVEEHZC5D   # steps, agents, outcomes, summaries
$ tower workflow show parity                  # nodes, edges, triggers, recent runs
$ tower workflow run                          # no name in a terminal: pick one, answer its inputs
```

`tower workflow run` with no name asks the same way: the workflow from a
list of enabled ones, then each of its `[inputs]` with its description,
default, and required mark - yes/no for a true/false default, a number
for a numeric one, text otherwise - and whether to follow the run. It
prints the equivalent `tower workflow run … --input k=v` line before it
starts.

Each step's agent finishes with a result object — `summary` (at most
2,000 characters), `outcome` when the node lists outcomes, optional
`data` — and tower refuses a report without them. Long output goes into
an artifact on the job (`tower artifact put`); the next step's job lists
it. Edges fire on an outcome, on `completed` (the default), or on
`failed`; `join = "all"` waits for every incoming edge; a loop back to
an earlier node needs `max_visits` on one of its nodes. A failed step
with no `failed` edge fails the run and cancels its other open jobs.

A job node can set the model its step runs on and extra harness args:

```toml
[[nodes]]
id = "review"
agent = "curator"
model = "opus"          # optional: switch the harness to it at delivery
args = ["--thinking", "high"]  # recorded on the job; applied when
                              # per-job sessions arrive
prompt = "Curate yesterday's decisions."
```

The model belongs to the agent until a node overrides it for one job:
at delivery tower types the harness's model-switch command (`/model`
for pi and claude, `/switch` for omp) before the pre-run prompt and the
delegation, and records the model on the job. A kind with no switch
command (opencode) fails `apply` naming the node. No `model` — or one
equal to the agent's — switches nothing. `args` reach a harness only at
session start, so tower stores them on the job for the per-job-session
follow-up.

A step that needs no model is an **exec** node: tower runs the command
(an argv list, never a shell string) on its own host with a timeout, and
the exit code picks the outcome:

```toml
[[nodes]]
id = "window"
kind = "exec"
command = ["scripts/window.sh", "--since", "{{ input.since }}"]
cwd = "/srv/digest"                    # optional, absolute
env = { DIGEST_RUN = "{{ run.id }}" }  # added to the server's environment
timeout_s = 60                         # default 300, at most 86400
exit_outcomes = { 0 = "ok", 3 = "none" }

[[edges]]
from = "window"
to = "aggregate"
on = "ok"
```

A template value stays inside its argv element; it is never shell code.
To use `sh -c`, pass values through `env` and read them as `"$NAME"` in the
script, for example `command = ["sh", "-c", "scripts/window.sh --since
\"$SINCE\""]` with `env = { SINCE = "{{ input.since }}" }`; never put a
template inside the script text.

An unmapped non-zero exit, a signal, or the timeout fails the step
(`exit 2: <stderr tail>`), and it follows a `failed` edge like a job. The
command runs in its own process group: the timeout and a run cancel kill
the whole group, child processes included.
stdout that is a JSON object with a string `summary` gives the step's
`summary` and `data`; other stdout becomes the summary (cut to 2,000
characters). The full stdout is an artifact named `stdout` on the step's
job. Exec nodes name no agent, so a workflow of only exec nodes claims
none. `tower workflow show` and `tower run show` print them as
`exec <command>`.

Runs start by hand, or from triggers in the definition:

```toml
[[triggers]]
kind = "schedule"            # a managed schedule: `tower schedule list` shows it
cron = "0 8 * * MON-FRI"
timezone = "America/Vancouver"

[[triggers]]
kind = "event"               # any event on the bus
type = "agent.state"
match = { to = "blocked" }
input = { agent = "{{ event.subject_id }}" }

[[triggers]]
kind = "event"               # a job finishing: any job tagged `deploy`
type = "task.completed"
match = { tags = "deploy" }
input = { change = "{{ event.title }}" }
```

With the last trigger, `tower task create "ship v1.4" --tag deploy`
queues ordinary work; when its owner reports it completed, the workflow
starts with `change = "ship v1.4"`. A schedule whose jobs carry the tag
does the same on a cadence.

A run **claims** every agent its definition names when it starts, and
keeps them until it ends. While a run claims an agent, that agent gets
only the run's jobs: a manual job, a schedule's job, or another run's step
for it waits until the run ends. A run that needs an agent another run
claims starts **waiting**. It has no steps yet, and it starts when every
agent it names is free of other runs. Waiting runs start oldest first, so
two workflows that share an agent run one after another:

```console
$ tower workflow run kb-review --wait
run 01M6N2C4Q8T1VZ7XH3E5K9D0BW  waiting (kb-review v3)
  waiting for kb-curator (run 01M6N1R2B6K0SX4WG9P7J3F8CA)
  started
  review #1  running  kb-reviewer
…

$ tower run list --state waiting
$ tower run show 01M6N2C4Q8T1VZ7XH3E5K9D0BW   # a waiting run: the agents it waits for
```

A trigger skips while the run it started last is still waiting or
running. Applying a changed file adds a version; open runs keep theirs.
`tower workflow disable` pauses its schedules and triggers,
`tower run cancel` stops a waiting or running run and its jobs,
`tower workflow rm` removes it (not while a run is waiting or running).
The full rules are the
[workflows decision](knowledgebase/decisions/workflows.md) and the
[agent availability decision](knowledgebase/decisions/agent-availability.md).

## 8. Watch the system

```console
$ tower events --follow --filter task
10:12:03 task.created    t_01J9X8A  by me
10:12:04 task.assigned   t_01J9X8A  backend (lease 60s, by me)
10:12:09 task.status     t_01J9X8A  working
10:12:11 agent.state     backend    idle → working
...

$ tower schema            # every route and event type, introspectable
```

Or stay in one place — the TUI follows the same event stream and wraps the
verbs above:

```console
$ tower tui
 tower  1 Fleet  2 Inbox (1)  3 Tasks  4 Events  5 Machines          ● live
1 queued · 1 working · 1 blocked

   NAME      MACHINE  KIND    STATE    TASK                       NOTE
●  api       local    claude  working  implement CSV error colu…
◉  backend   local    claude  blocked  migrate schema             awaiting approval
○  docs      local    pi      idle     —                          adopted · docs
enter open · i prompt · x interrupt · o herdr · f state · m machine · s sort
```

| View | What you do there |
|---|---|
| `1` Fleet | agents with state, job and why they wait; the line under the table shows the selected agent's full name and task; `f`/`m`/`s` filter by state or machine, sort; `enter` opens an agent |
| Agent | its live screen (colors kept), message history; `i` prompt, `x` interrupt, `o` jump to the pane in herdr (focus when the TUI runs inside herdr, else attach; herdr's detach key brings you back) |
| `2` Inbox | questions and approvals with deadlines and the agent's screen; `y`/`n` approve/deny (or yes/no), `r` answer in words |
| `3` Tasks | owned jobs with live lease countdowns, the queue (with reservations), recently closed, schedules; `n` new job, `a` assign (a busy agent gets it reserved; the toast says why it waits), `x x` cancel, `enter` trail, `e` edit (title, prompt, schedule, pre-run, post-run — `enter` edits a field, `E` opens `$EDITOR`, each field is saved on submit); on a schedule `p` pause/resume, `R` run now |
| `4` Events | the feed; `f` type filter, `s` subject (an agent name works), `O` include output chunks; scrolling pauses, `G` follows |
| `5` Machines | inventory and node status |

`:` opens the command palette (`spawn`, `stop`, `prompt`, `ask`, `task`,
`assign`, `cancel`, `agent`, `filter`, `sort`), `tab` cycles
views, `j`/`k`/`g`/`G` move, `?` lists every key, `q` quits. If the server
restarts, the TUI shows `reconnecting` and resumes from where the stream
left off.

The web UI is the **agent cloud** — a single highly graphical page:
every agent a colored point in a slowly drifting cloud (state = color,
activity = size, attention = pulsing halo, health = brightness). Points
bind with spoke lines to their **stack's root node** — the stack comes
from the agent name (`<stack>-<role>`), so independent stacks read as
disconnected systems. Each **machine** is a hollow circle its stacks'
roots link to, colored by connection status (green online, red offline);
agent names sit under their points, truncated if long (the full name is
in the hover tooltip and the floating panel for the agent you click).
Read-only by design: it answers "who needs me right now?" at a glance;
configuration and control stay in the CLI and TUI.

```console
$ tower ui
http://127.0.0.1:8266/ui/login?token=3f9c…
```

Open the link once; the browser keeps a read-only cookie for `/ui` (it
cannot call the API), so later visits go straight to
`http://127.0.0.1:8266/ui`. The page reconnects by itself when the server
restarts.

`Cmd+K` (`Ctrl+K` on Linux) or the `⌘K` button opens a command palette:
type to search, arrows to move, `Enter` to go. Search `settings` for the
settings page, where the theme dropdown switches between Tower Dark (the
default), Tokyo Night Storm and Tokyo Night Light. The choice is kept by
that browser and applies on every page.

## 9. Later: more machines

```console
$ tower machines add workbox
node token (shown once):
  tower node --coordinator wss://main:8266/nodes --token eyJ…

# on the other machine:
$ tower node --coordinator wss://main:8266/nodes --token eyJ…
registered workbox

$ tower spawn indexer --kind pi --machine workbox --workdir ~/data
$ tower ps
NAME      KIND     MACHINE   STATE  TASK  NOTE
research  pi       local     idle   —     adopted
backend   claude   local     idle   —     worktree
indexer   pi       workbox   idle   —
```

One database, one coordinator; jobs are assignable across machines. If
`workbox` goes dark, its agents keep running (herdr owns them), their job
leases expire, and the queue reabsorbs the work.

---

## 10. Let an agent run tower

Tower ships agent skills for its own operation, in `.agents/skills/`
(linked from `.claude/skills/`). Run your agent in the tower repo and call
them by name. Each one drives the CLI, shows you its plan, and waits for
your approval before it changes anything.

| Skill | What it does |
|---|---|
| `/tower-agent-add [name] [kind] [role]` | Spawns an agent with a standing brief and checks that it can reach its model; asks whether to save a named definition for easy re-creation |
| `/tower-agent-remove <name>` | Shows the jobs and schedules the removal affects, removes, and offers to reassign |
| `/tower-status [stack]` | Read-only: what needs you first (inbox, blocked, stalled, failed), then the fleet |
| `/tower-deploy [purpose \| update S \| teardown S]` | Interviews you, proposes a stack of agents, schedules, and starting jobs, deploys it, and verifies it |

```console
$ claude
> /tower-deploy a docs stack: one writer, a nightly link check at 02:00
```

A stack is a naming convention, not a tower object: agents are
`<stack>-<role>`, schedules are titled `<stack>: <title>`, and both jobs
and schedules carry the tag `stack:<stack>`. So `tower ps`, `tower schedule
list`, and `tower task list --tag stack:docs` show a stack's state, and
`/tower-deploy update docs` or `teardown docs` can find it again. Keep the
names when you change a stack by hand.

Claude Code's sandbox blocks connections to `127.0.0.1`. The first tower
command in a session fails with `Operation not permitted` until you allow
it to run outside the sandbox.

## Command summary

| Command | Purpose |
|---|---|
| `tower serve` / `tower node` | run the server / a remote-machine agent |
| `tower doctor` | preflight: herdr, harnesses and their herdr integrations, server |
| `tower ps [--json]` | list agents with live states |
| `tower spawn NAME --kind K [--workdir D] [--worktree] [--adopt]` | create/adopt an agent |
| `tower define NAME --kind K [--workdir D] [--worktree] [--idle-stop S\|never]` | write the agent row without launching; the first reserved job or prompt starts it |
| `tower prompt NAME 'text' [--wait]` | send work |
| `tower stream NAME` / `tower read NAME` | live output / snapshot read |
| `tower interrupt NAME` / `tower stop NAME` | ctrl+c / end session (seat survives) |
| `tower inbox` / `tower ask` / `tower approve ID` / `tower dismiss ID` | human ↔ agent loop; dismiss = drop stale, no answer sent |
| `tower task create/list/assign/show/edit/cancel/release` | job queue (you assign, agents own; a busy agent gets the job reserved) |
| `tower schedule create/list/show/edit/pause/resume/run/rm` | recurring jobs |
| `tower workflow apply/list/show/run/enable/disable/rm` | workflows: graphs of jobs, routed by outcomes |
| `tower run list/show/cancel` | workflow runs (`waiting` or `running`, then ended) and their steps |
| `tower artifact put/get` | text attached to a job, read by later workflow steps |
| `tower service install/uninstall/status` | keep `tower serve` running |
| `tower events --follow [--filter ...]` | system event stream |
| `tower machines add/remove/list` | node registry |
| `tower schema` | route + event-type registry |
| `tower contract` | print the agent work-loop contract (`docs/agent-loop.md`, embedded in the binary — no repo needed) |
| `tower ui` | print a login link for the agent cloud (read-only, `/ui`) |

Everything above also exists as `--json` for scripting, as REST under
`/v1` for tools, and as MCP tools for the agents themselves —
[wiring an MCP client](./mcp.md) covers Claude Code, omp, and pi.