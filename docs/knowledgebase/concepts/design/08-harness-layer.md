---
type: Concept
title: Design §8 — Harness layer
description: Harness adapter trait, HerdrDriver and TmuxDriver, Claude Code, pi, and opencode specifics, harness discovery and adoption, per-kind model-switch commands typed at job delivery.
tags:
  - design
  - design-s8
  - harness
  - herdr
  - driver
status: draft
sources:
  - resource: git:340c189:DESIGN.md
    title: tower design document §8 (original, removed from repo root after ingest)
generated:
  by: claude-code/1.0
  at: "2026-10-23T23:30:00Z"
---

# 8. Harness layer

## 8.1 Adapter trait

```rust
#[async_trait]
pub trait Harness: Send + Sync {
    async fn start(&self, spec: &AgentSpec) -> Result<Handle>;
    async fn prompt(&self, h: &Handle, text: &str, wait: bool) -> Result<()>;
    async fn interrupt(&self, h: &Handle) -> Result<()>;
    async fn send_keys(&self, h: &Handle, keys: &[String]) -> Result<()>; // dialog answers
    async fn read(&self, h: &Handle, source: ReadSource) -> Result<ReadResult>;
    async fn snapshot(&self) -> Result<Vec<PaneAgentState>>;
    fn events(&self) -> BoxStream<HarnessEvent>;   // state changes, output
}
```

Two implementations:

1. **HerdrDriver** (primary): wraps herdr for one machine. Preferred transport:
   herdr socket (`SemanticFrame` v20). Risk: the socket protocol is not a
   published, stability-guaranteed API. Mitigation: v1 of the driver shells
   out to the `herdr` CLI (`herdr agent start/prompt/read/wait`, `herdr api
   snapshot --json`) with JSON parsing — stable flags, documented, slower.
   Socket mode behind the same trait once the protocol is validated.
   **Placement**: spawned agents get one tab each (labelled with the agent
   name, rooted at its workdir) in a dedicated `tower-agents` herdr
   workspace, created on first spawn — tower never splits panes inside the
   operator's own workspaces. `agent start` retries `agent_pane_busy`
   (≤10s) while the fresh tab's shell comes up.
   Harness arguments at spawn (D§4): the kind's own launch flags
   (opencode: `--standalone`, D§8.5), then `[harness.<kind>] args` from
   `config.toml`, then the agent's own `args` (definition or spawn
   request), then `--model <id>` — all passed after `--` to
   `herdr agent start`. omp, claude, and pi take the same `--model`
   flag; opencode takes the model as config in its env (D§8.5).
2. **TmuxDriver** (fallback, phase 2+): for machines without herdr. Minimal
   PTY + `tail`-based reads, no detection (state = `unknown` unless manual).
   Exists only for escape; not a goal.

## 8.2 Claude Code specifics

- Launch in herdr pane with `claude --permission-mode acceptEdits`
  (config-overridable); `--dangerously-skip-permissions` only when the agent row
  has `permissions = "yolo"` (explicit, per-agent, recorded in events)
- Classic renderer preferred (scrollback; openrig's finding)
- tower never writes to `~/.claude.json` or hooks by default — trust and
  permission prompts are surfaced via `blocked` state, answered through the
  inbox. Answers never use fixed digits — claude's menus are
  position-dependent (the folder-trust dialog lists "No, exit" first; in
  the tool prompt option 2 is "Yes, and don't ask again", so a fixed `2`
  "deny" would grant a *permanent* permission). **Deny = `esc`**;
  **approve = move the `❯` cursor to the first plain "Yes" option** (never
  one that widens the grant: "don't ask again", "all …", "this session")
  and press `enter`; if the visible screen has no such option, delivery
  fails and the operator answers in herdr. Claude hook integrations
  (activity relay) are opt-in later.

## 8.3 pi (ohmypi) specifics

- Launch with kind `pi`; detection manifest maintained upstream by herdr
- Adapter drives it via prompt/read first-class; if pi's RPC runner mode is
  needed (openrig's Pi adapter pattern), add a `pi` extension to the trait
  behind config — investigate pi 0.87 RPC surface during phase 1 spike

## 8.4 Harness discovery

`herdr api snapshot` on boot → reconcile with `agents` table:
match by pane id, then by name. Unknown agents appear in inventory as
`adopted: true` candidates (openrig's discover/adopt pattern);
`POST /v1/agents` with `adopt: <name>` takes ownership without relaunching.
Unnamed herdr agents (no `name` in the snapshot) are skipped — they aren't
addressable by name, so they can be neither owned nor adopted.

A harness restarted by hand in its own pane loses its herdr name (herdr only
names agents it started), so a `dead` row can silently diverge from a live
pane. Re-attachment keeps the row's identity (issue #1):

- **Re-adopt** (`spawn <name> --adopt` with an existing `dead` row): the
  harness agent is found by name, else by the row's `pane_id`; the row is
  updated in place (pane, state) — same id, workdir, worktree, jobs,
  schedules — and the herdr agent is renamed to the row's name so the pump
  keeps matching it. Non-`dead` rows still refuse.
- **Pump fallback**: a state event whose name matches no row runs one
  reconcile, which revives a row whose pane went live again.
- **Resume** (`spawn <name> --resume [<session>]` / `--continue`): for a
  `dead` row, `herdr agent start` in the row's pane (a new pane if it is
  gone) with the same launch as spawn - the kind's launch flags,
  `[harness.<kind>] args`, the row's own `args` and its model - then the
  per-kind resume args: omp/claude `--resume <session>` / `--continue`,
  pi/opencode `--session <session>` / `--continue`. The session defaults
  to the one herdr reports for the pane. The row keeps its id. A resume
  that dropped the row's args would silently lose what they set (a
  config overlay, a permission mode) and fall back to the default model.

## 8.5 opencode specifics

- Launch with kind `opencode`; herdr detects it out of the box (0.9.3).
- Always `--standalone`. Without it the opencode TUI attaches to a shared
  background service (`opencode serve --service`) that runs the tools and
  loads config. That service never sees the pane's env, so `TOWER_AGENT`,
  `TOWER_HOME`, and the model do not reach the agent. `--standalone`
  runs a private server as a child of the TUI, which inherits the env.
- Model: the TUI rejects `--model` (only `opencode run` takes it).
  tower sets `OPENCODE_CONFIG_CONTENT={"model":"<id>"}` in the pane env
  instead; opencode merges it as the last config source.
- `blocked` (a permission prompt) goes to the inbox as a `question`, like
  pi: the approve keystrokes of D§8.2 are claude-only, so the operator
  answers opencode's prompt in herdr.

## 8.6 Switching a harness's model at delivery

A workflow node may set the model its job runs on
([decision: workflows §2](../../decisions/workflows.md#2-node-kinds)).
At delivery, when the job's model differs from the agent row's, tower
types the kind's model-switch command into the pane as a prompt (the
same send-settle-wait sequence as a pre-run prompt, D§5.2.4), before
any pre-run prompt and the delegation:

| kind | switch command |
|---|---|
| `pi` | `/model <model>` |
| `claude` | `/model <model>` |
| `omp` | `/switch <model>` |
| `opencode` | none (`/models` is an interactive picker; `--model` is a spawn flag) |

The switch is best effort like a lifecycle prompt: a send error or a
timeout is recorded (`task.hook`, phase `switch`) and the delivery goes
on — the agent may run its own model. A kind with no switch command
fails `apply` naming the node, and a delivery whose agent changed kind
underneath refuses the same way, keeping the job reserved. Per-job
sessions (#72) replace the typed switch with `--model` at session start
for kinds that take it at spawn (including opencode, D§8.5).
