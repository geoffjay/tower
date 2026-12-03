//! Agent cloud end to end over a fixture source (phase 4 T1.1, T2.1,
//! T2.2, T3.1): the HTTP render, and the live WebSocket protocol the
//! browser runtime speaks (`topcoat-runtime` subprotocol, JSON frames).

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use parking_lot::Mutex;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tower_core::{
    Agent, AgentId, AgentState, DesiredState, Event, EventKind, Machine, MachineId, Message,
    MessageId, MessageKind, MessageStatus, PartyKind, Permissions, Task, TaskId, TaskState,
};
use tower_web::{Snapshot, UiSource};

const NOW: i64 = 1_790_000_000_000;

struct Fixture {
    snap: Mutex<Snapshot>,
    events: Mutex<Vec<Event>>,
    head: tokio::sync::watch::Sender<i64>,
    now: AtomicI64,
}

impl Fixture {
    fn new(snap: Snapshot) -> Arc<Self> {
        Arc::new(Self {
            snap: Mutex::new(snap),
            events: Mutex::new(vec![]),
            head: tokio::sync::watch::channel(0).0,
            now: AtomicI64::new(NOW),
        })
    }

    fn push(&self, kind: EventKind, agent: Option<&str>, payload: serde_json::Value) {
        let mut events = self.events.lock();
        let seq = events.len() as i64 + 1;
        events.push(Event {
            seq,
            ts: self.now.load(Ordering::SeqCst),
            kind,
            subject_type: agent.map(|_| "agent".into()),
            subject_id: agent.map(|a| format!("A_{a}")),
            payload,
        });
        drop(events);
        self.head.send_replace(seq);
    }

    /// What the server does on a state change: row first, then the event.
    fn set_state(&self, name: &str, state: AgentState) {
        let mut snap = self.snap.lock();
        let a = snap.agents.iter_mut().find(|a| a.name == name).unwrap();
        let from = a.state;
        a.state = state;
        drop(snap);
        self.push(
            EventKind::AgentStateChange,
            Some(name),
            serde_json::json!({"from": from.as_str(), "to": state.as_str()}),
        );
    }
}

#[async_trait::async_trait]
impl UiSource for Fixture {
    async fn snapshot(&self) -> anyhow::Result<Snapshot> {
        Ok(self.snap.lock().clone())
    }

    async fn events_since(&self, cursor: i64, limit: i64) -> anyhow::Result<Vec<Event>> {
        Ok(self
            .events
            .lock()
            .iter()
            .filter(|e| e.seq > cursor)
            .take(limit as usize)
            .cloned()
            .collect())
    }

    async fn cursor_at(&self, ts: i64) -> anyhow::Result<i64> {
        let events = self.events.lock();
        Ok(events
            .iter()
            .find(|e| e.ts >= ts)
            .map_or(events.len() as i64, |e| e.seq - 1))
    }

    fn head(&self) -> tokio::sync::watch::Receiver<i64> {
        self.head.subscribe()
    }

    fn now(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }
}

fn machine(id: &str, role: &str, status: &str) -> Machine {
    Machine {
        id: MachineId(id.into()),
        name: id.into(),
        role: role.into(),
        address: None,
        status: status.into(),
        last_seen_at: Some(NOW),
        created_at: NOW - 86_400_000,
    }
}

fn agent(name: &str, state: AgentState) -> Agent {
    Agent {
        id: AgentId(format!("A_{name}")),
        name: name.into(),
        kind: "pi".into(),
        machine_id: MachineId("local".into()),
        pane_id: None,
        workdir: None,
        worktree: None,
        state,
        desired_state: DesiredState::Running,
        permissions: Permissions::Default,
        adopted: false,
        config: serde_json::json!({}),
        model: None,
        args: vec![],
        created_at: NOW - 3_600_000,
        updated_at: NOW,
    }
}

fn job(id: &str, owner: Option<&str>, state: TaskState, lease_in_ms: Option<i64>) -> Task {
    Task {
        id: TaskId(id.into()),
        agent_id: None,
        owner_id: owner.map(|o| AgentId(format!("A_{o}"))),
        origin: "cli".into(),
        external_ref: None,
        context_id: None,
        title: format!("job {id}"),
        description: None,
        state,
        priority: 0,
        tags: vec![],
        attempt_count: 0,
        max_attempts: 3,
        lease_expires_at: lease_in_ms.map(|l| NOW + l),
        lease_s: 120,
        target_agent_id: None,
        not_before: None,
        schedule_id: None,
        occurrence_at: None,
        pre_run: None,
        post_run: None,
        hook: None,
        result: None,
        model: None,
        args: vec![],
        created_at: NOW - 60_000,
        updated_at: NOW,
    }
}

fn question_from(name: &str) -> Message {
    Message {
        id: MessageId(format!("m_{name}")),
        task_id: None,
        from_kind: PartyKind::Agent,
        from_id: name.into(),
        to_kind: PartyKind::Human,
        to_id: "operator".into(),
        kind: MessageKind::Question,
        parts: vec![],
        status: MessageStatus::Pending,
        deadline_at: None,
        responded_at: None,
        created_at: NOW,
    }
}

fn roster(n: usize) -> Snapshot {
    Snapshot {
        machines: vec![machine("local", "coordinator", "online")],
        agents: (0..n)
            .map(|i| agent(&format!("ag{i:02}"), AgentState::Idle))
            .collect(),
        ..Default::default()
    }
}

async fn get(app: &axum::Router, uri: &str) -> (axum::http::StatusCode, String, String) {
    let req = axum::http::Request::get(uri)
        .body(axum::body::Body::empty())
        .unwrap();
    let resp = tower::ServiceExt::oneshot(app.clone(), req).await.unwrap();
    let status = resp.status();
    let ctype = resp
        .headers()
        .get("content-type")
        .map(|v| v.to_str().unwrap().to_string())
        .unwrap_or_default();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, ctype, String::from_utf8(body.to_vec()).unwrap())
}

/// The `<g class=…>` of one agent's point.
fn point_class(html: &str, name: &str) -> String {
    let at = html
        .find(&format!("id=\"a-A_{name}\""))
        .unwrap_or_else(|| panic!("no point for {name}"));
    let rest = &html[at..];
    let c = rest.find("class=\"").unwrap() + 7;
    rest[c..c + rest[c..].find('"').unwrap()].to_string()
}

#[tokio::test]
async fn roster_renders_one_point_per_agent_server_side() {
    let fx = Fixture::new(roster(12));
    let app = tower_web::router(fx.clone());
    let (status, _, html) = get(&app, "/ui").await;
    assert_eq!(status, 200);
    assert_eq!(html.matches("<g id=\"a-").count(), 12);
    for i in 0..12 {
        assert!(html.contains(&format!("id=\"a-A_ag{i:02}\"")));
    }

    // the runtime script comes from memory, at the URL the page references
    assert!(html.contains("/ui/assets/topcoat-runtime-0.9.0.js"));
    let (status, ctype, js) = get(&app, "/ui/assets/topcoat-runtime-0.9.0.js").await;
    assert_eq!(status, 200);
    assert!(ctype.starts_with("text/javascript"));
    assert!(js.len() > 10_000);
}
#[tokio::test]
async fn two_stacks_get_separate_roots_bound_to_one_machine_node() {
    let mut snap = Snapshot {
        machines: vec![machine("local", "coordinator", "online")],
        agents: [
            agent("s1-lead", AgentState::Idle),
            agent("s1-web", AgentState::Idle),
            agent("s2-lead", AgentState::Idle),
            agent("s2-api", AgentState::Idle),
            agent("s2-web", AgentState::Idle),
        ]
        .into_iter()
        .collect(),
        ..Default::default()
    };
    snap.machines.push(machine("node-a", "node", "offline"));
    // s2 spans both machines: each machine gets its own root for it
    snap.agents[4].machine_id = MachineId("node-a".into());
    let fx = Fixture::new(snap);
    let app = tower_web::router(fx.clone());
    let (_, _, html) = get(&app, "/ui").await;

    // one root per (machine, stack), with agent-count tooltips
    assert!(html.contains("s1 — 2 agents"), "{}", &html[..2000]);
    assert!(html.contains("s2 — 2 agents"));
    assert!(html.contains("s2 — 1 agent"));
    assert_eq!(html.matches("class=\"root\"").count(), 3);

    // one machine node per machine, hollow, status-colored
    assert_eq!(html.matches("class=\"machine online\"").count(), 1);
    assert_eq!(html.matches("class=\"machine offline\"").count(), 1);
    assert!(html.contains("local · online — 4 agents"));
    assert!(html.contains("node-a · offline — 1 agent"));

    // every point gets a spoke line to its stack root, none to a machine
    assert_eq!(html.matches("<line class=\"spoke\"").count(), 5);
    // roots link to their machine's node; a machine with a single stack
    // centers its node on that root (concentric, no link line)
    assert_eq!(html.matches("<line class=\"mlink\"").count(), 2);

    // stack labels render above each cluster (3 clusters)
    assert_eq!(html.matches("<text class=\"cluster\"").count(), 3);
}

#[tokio::test]
async fn no_dash_agent_names_form_their_own_stacks() {
    let snap = Snapshot {
        machines: vec![machine("local", "coordinator", "online")],
        agents: [
            agent("pi", AgentState::Idle),
            agent("claude", AgentState::Idle),
        ]
        .into_iter()
        .collect(),
        ..Default::default()
    };
    let fx = Fixture::new(snap);
    let app = tower_web::router(fx.clone());
    let (_, _, html) = get(&app, "/ui").await;

    // each no-dash name is its own stack: two roots, one machine node
    assert_eq!(html.matches("class=\"root\"").count(), 2);
    assert!(html.contains("pi — 1 agent"));
    assert!(html.contains("claude — 1 agent"));
    assert_eq!(html.matches("class=\"machine online\"").count(), 1);
}

#[tokio::test]
async fn long_names_get_truncated_labels_but_full_tooltips() {
    let mut snap = roster(1);
    snap.agents[0].name = "very-long-agent-name-here".into();
    let fx = Fixture::new(snap);
    let app = tower_web::router(fx.clone());
    let (_, _, html) = get(&app, "/ui").await;
    // label truncates with an ellipsis; the tooltip keeps the full name
    assert!(html.contains("very-long-a…</text>"), "{}", html);
    assert!(
        html.contains("very-long-agent-name-here · idle"),
        "{}",
        html
    );
    // short names render whole
    let fx = Fixture::new(roster(1));
    let app = tower_web::router(fx.clone());
    let (_, _, html) = get(&app, "/ui").await;
    assert!(html.contains("ag00</text>"));
}

#[tokio::test]
async fn cloud_page_wires_the_zoom_script_and_controls() {
    let fx = Fixture::new(roster(2));
    let app = tower_web::router(fx.clone());
    let (_, _, html) = get(&app, "/ui").await;
    // the zoom script ships with the page and owns the #cloud viewport
    assert!(html.contains("MutationObserver(rebase)"), "{}", html);
    assert!(html.contains("data-zoom-in"), "{}", html);
    assert!(html.contains("data-zoom-out"), "{}", html);
    assert!(html.contains("data-zoom-reset"), "{}", html);
    assert!(
        html.matches("<div class=\"zoom\">").count() == 1,
        "{}",
        html
    );
    // the server's fit frame is untouched: zoom is client-side only
    // (D§12.3) — the script rewrites the viewBox in the browser
    assert!(html.contains("id=\"cloud\" viewBox="), "{}", html);
}

#[tokio::test]
async fn zoom_out_culls_point_labels_below_the_threshold() {
    let fx = Fixture::new(roster(2));
    let app = tower_web::router(fx.clone());
    let (_, _, html) = get(&app, "/ui").await;
    // the cull ships in the zoom script: hysteresis thresholds and the
    // class it toggles, matched by the CSS rule that hides the labels
    assert!(html.contains("labels-hidden"), "{}", html);
    assert!(html.contains("HIDE = 0.9, SHOW = 1.1"), "{}", html);
    // cluster labels and tooltips are not culled: only .pt .label hides
    assert!(html.contains("#cloud.labels-hidden .pt .label"), "{}", html);
}

#[tokio::test]
async fn mixed_states_render_color_halo_and_brightness() {
    let states = [
        ("w", AgentState::Working),
        ("b", AgentState::Blocked),
        ("i", AgentState::Idle),
        ("d", AgentState::Done),
        ("x", AgentState::Dead),
        ("l", AgentState::Launching),
        ("u", AgentState::Unknown),
        ("asker", AgentState::Idle),
        ("faulty", AgentState::Idle),
        ("owner", AgentState::Working),
    ];
    let mut snap = Snapshot {
        machines: vec![machine("local", "coordinator", "online")],
        agents: states.iter().map(|(n, s)| agent(n, *s)).collect(),
        ..Default::default()
    };
    snap.pending_from_agents.push(question_from("asker"));
    snap.open_tasks = vec![
        job("t1", None, TaskState::Queued, None),
        job("t2", Some("owner"), TaskState::Working, Some(100_000)),
        job("t3", Some("b"), TaskState::Working, Some(100_000)),
    ];
    let fx = Fixture::new(snap);
    fx.push(
        EventKind::TaskFailed,
        None,
        serde_json::json!({"task_id": "t9", "owner_id": "A_faulty"}),
    );
    fx.push(
        EventKind::AgentOutput,
        Some("owner"),
        serde_json::json!({"text": "compiling"}),
    );
    let app = tower_web::router(fx.clone());
    tokio::time::sleep(Duration::from_millis(100)).await; // follower catches up
    let (_, _, html) = get(&app, "/ui").await;

    assert_eq!(point_class(&html, "w"), "pt working");
    assert_eq!(point_class(&html, "b"), "pt blocked needs");
    assert_eq!(point_class(&html, "i"), "pt idle");
    assert_eq!(point_class(&html, "d"), "pt done");
    assert_eq!(point_class(&html, "x"), "pt dead");
    assert_eq!(point_class(&html, "l"), "pt launching");
    assert_eq!(point_class(&html, "u"), "pt unknown");
    assert_eq!(
        point_class(&html, "asker"),
        "pt idle needs",
        "pending question"
    );
    assert_eq!(point_class(&html, "faulty"), "pt idle fault");
    assert!(html.contains("2 need you: asker, b · 1 in inbox"));
    // blocked owner's job counts as blocked, like the TUI banner
    assert!(html.contains("<b>1</b> queued · <b>1</b> working · <b class=\"warn\">1</b> blocked"));
    // brightness: dead is dimmest; a working agent with fresh output is full
    assert!(html.contains("fill-opacity: 0.35"));
    // bigger point for the active agent
    let owner = &html[html.find("id=\"a-A_owner\"").unwrap()..];
    assert!(
        owner.contains("r: 8.6px; fill-opacity: 1.00"),
        "{}",
        &owner[..600]
    );
}

// ---- live protocol -------------------------------------------------------

async fn serve(app: axum::Router, addr: SocketAddr) -> tokio::task::JoinHandle<()> {
    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    })
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect(addr: SocketAddr, signals: serde_json::Value) -> Ws {
    let mut req = format!("ws://{addr}/ui").into_client_request().unwrap();
    req.headers_mut()
        .insert("sec-websocket-protocol", "topcoat-runtime".parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    ws.send(WsMessage::text(
        serde_json::json!({"run": 1, "signals": signals}).to_string(),
    ))
    .await
    .unwrap();
    ws
}

/// Next frame whose html satisfies `pred`, within `within`.
async fn frame_where(ws: &mut Ws, within: Duration, pred: impl Fn(&str) -> bool) -> String {
    let deadline = tokio::time::Instant::now() + within;
    loop {
        let msg = tokio::time::timeout_at(deadline, ws.next())
            .await
            .expect("no matching frame in time")
            .unwrap()
            .unwrap();
        let WsMessage::Text(t) = msg else { continue };
        let v: serde_json::Value = serde_json::from_str(t.as_str()).unwrap();
        if let Some(html) = v["html"].as_str()
            && pred(html)
        {
            return html.to_string();
        }
    }
}

fn free_addr() -> SocketAddr {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap()
}

#[tokio::test]
async fn events_drive_every_widget_within_two_seconds() {
    let fx = Fixture::new(roster(10));
    let addr = free_addr();
    let _server = serve(tower_web::router(fx.clone()), addr).await;
    let mut ws = connect(addr, serde_json::json!({})).await;
    let first = frame_where(&mut ws, Duration::from_secs(5), |h| h.contains("a-A_ag03")).await;
    assert_eq!(point_class(&first, "ag03"), "pt idle");

    // working → blocked → idle flips, each within 2 s
    for (state, class) in [
        (AgentState::Working, "pt working"),
        (AgentState::Blocked, "pt blocked needs"),
        (AgentState::Idle, "pt idle"),
    ] {
        fx.set_state("ag03", state);
        let html = frame_where(&mut ws, Duration::from_secs(2), |h| {
            h.contains("a-A_ag03") && point_class(h, "ag03") == class
        })
        .await;
        assert!(html.contains("agent.state"), "ribbon shows the event");
    }

    // a burst: queue bar, machine strip, ribbon all catch up
    {
        let mut snap = fx.snap.lock();
        snap.open_tasks = (0..5)
            .map(|i| job(&format!("q{i}"), None, TaskState::Queued, None))
            .collect();
        snap.machines[0].status = "offline".into();
    }
    for i in 0..40 {
        fx.push(
            EventKind::AgentOutput,
            Some(&format!("ag{:02}", i % 10)),
            serde_json::json!({"text": format!("line {i}")}),
        );
    }
    fx.push(
        EventKind::TaskCreated,
        None,
        serde_json::json!({"task_id": "q4", "title": "last one"}),
    );
    frame_where(&mut ws, Duration::from_secs(2), |h| {
        h.contains("<b>5</b> queued") && h.contains("chip off") && h.contains("last one")
    })
    .await;
}

#[tokio::test]
async fn reconnect_after_server_restart_has_each_point_once() {
    let fx = Fixture::new(roster(8));
    let addr = free_addr();
    let server = serve(tower_web::router(fx.clone()), addr).await;
    let mut ws = connect(addr, serde_json::json!({})).await;
    frame_where(&mut ws, Duration::from_secs(5), |h| h.contains("a-A_ag07")).await;

    server.abort();
    let _ = server.await;
    drop(ws);
    fx.set_state("ag02", AgentState::Working); // changed while down

    let _server = serve(tower_web::router(fx.clone()), addr).await;
    let mut ws = connect(addr, serde_json::json!({})).await;
    let html = frame_where(&mut ws, Duration::from_secs(5), |h| h.contains("a-A_ag07")).await;
    assert_eq!(html.matches("<g id=\"a-").count(), 8);
    assert_eq!(point_class(&html, "ag02"), "pt working");
}

/// The page's `selected` signal id, from the HTTP render.
fn selected_signal_id(html: &str) -> String {
    let marker = "::topcoat::signal({&quot;t&quot;:&quot;signal&quot;,&quot;id&quot;:&quot;";
    let at = html.find(marker).expect("signal marker") + marker.len();
    html[at..at + html[at..].find("&quot;").unwrap()].to_string()
}

#[tokio::test]
async fn panel_follows_the_selection_and_counts_the_lease_down() {
    let mut snap = roster(3);
    snap.open_tasks = vec![job("t1", Some("ag01"), TaskState::Working, Some(90_000))];
    let fx = Fixture::new(snap);
    fx.push(
        EventKind::AgentOutput,
        Some("ag01"),
        serde_json::json!({"text": "step 1\nstep 2\n"}),
    );
    let app = tower_web::router(fx.clone());
    let (_, _, html) = get(&app, "/ui").await;
    assert!(html.contains("panel closed"), "nothing selected");
    let sig = selected_signal_id(&html);

    let addr = free_addr();
    let _server = serve(app, addr).await;
    let mut ws = connect(addr, serde_json::json!({ sig.clone(): "agent:A_ag01" })).await;
    let panel = frame_where(&mut ws, Duration::from_secs(5), |h| {
        h.contains("id=\"panel\"") && h.contains("ag01")
    })
    .await;
    assert!(panel.contains("job t1 · working"));
    assert!(panel.contains("lease 1:30"));
    assert!(panel.contains("step 1\nstep 2"), "output snippet");

    // the countdown ticks from lease_expires_at
    fx.now.fetch_add(5_000, Ordering::SeqCst);
    frame_where(&mut ws, Duration::from_secs(3), |h| {
        h.contains("lease 1:25")
    })
    .await;

    // live state while open
    fx.set_state("ag01", AgentState::Blocked);
    frame_where(&mut ws, Duration::from_secs(2), |h| {
        h.contains("id=\"panel\"") && h.contains("needs you")
    })
    .await;

    // an id that is not an agent renders no panel; neither does a bare
    // agent id — selections are typed (`agent:` / `stack:`, D§12.1)
    for junk in ["<script>", "agent:<script>", "A_ag01"] {
        let mut ws = connect(addr, serde_json::json!({ sig.clone(): junk })).await;
        frame_where(&mut ws, Duration::from_secs(5), |h| {
            h.contains("panel closed")
        })
        .await;
    }
}

#[tokio::test]
async fn stack_root_selection_opens_the_stack_panel() {
    let mut snap = Snapshot {
        machines: vec![machine("local", "coordinator", "online")],
        agents: [
            agent("s1-lead", AgentState::Working),
            agent("s1-web", AgentState::Blocked),
            agent("s1-api", AgentState::Working),
            agent("s2-lead", AgentState::Idle),
        ]
        .into_iter()
        .collect(),
        ..Default::default()
    };
    snap.machines.push(machine("node-a", "node", "offline"));
    let fx = Fixture::new(snap);
    // activity for one s1 agent: the panel sums it into the stack's rate
    fx.push(
        EventKind::AgentOutput,
        Some("s1-lead"),
        serde_json::json!({}),
    );
    let app = tower_web::router(fx.clone());
    let (_, _, html) = get(&app, "/ui").await;

    // each root's click selects `stack:<machine>/<stack>`; points select
    // `agent:<id>` — the typed selection the panel parses
    assert!(html.contains("stack:local/s1"), "root click value");
    assert!(html.contains("stack:local/s2"));
    assert!(html.contains("agent:A_s1-lead"), "point click value");
    let sig = selected_signal_id(&html);

    let addr = free_addr();
    let _server = serve(app, addr).await;
    let mut ws = connect(addr, serde_json::json!({ sig.clone(): "stack:local/s1" })).await;
    let frame = frame_where(&mut ws, Duration::from_secs(5), |h| {
        h.contains("panel stack")
    })
    .await;
    // the frame is the whole page: assert on the panel's <aside> only
    let at = frame.find("<aside id=\"panel\"").unwrap();
    let panel = &frame[at..at + frame[at..].find("</aside>").unwrap()];
    // heading = stack name; machine, agent count, per-state breakdown
    assert!(
        panel.contains("<h2><i class=\"dot stack\"></i>s1</h2>"),
        "{panel}"
    );
    assert!(panel.contains("<dd>local</dd>"), "{panel}");
    assert!(panel.contains("<dd>3</dd>"), "agent count: {panel}");
    assert!(panel.contains("2 working"), "{panel}");
    assert!(panel.contains("1 blocked"), "{panel}");
    assert!(
        !panel.contains("idle"),
        "s2's idle agent is not in s1: {panel}"
    );
    // the stack's agent names, and none of another stack's
    assert!(panel.contains("s1-lead, s1-web, s1-api"), "{panel}");
    assert!(!panel.contains("s2-lead"), "{panel}");

    // an unknown (machine, stack) pair renders no panel
    let mut ws = connect(addr, serde_json::json!({ sig: "stack:node-a/s1" })).await;
    frame_where(&mut ws, Duration::from_secs(5), |h| {
        h.contains("panel closed")
    })
    .await;
}

#[tokio::test]
async fn machine_node_selection_opens_the_machine_panel() {
    let mut snap = Snapshot {
        machines: vec![
            machine("local", "coordinator", "online"),
            machine("node-a", "node", "offline"),
        ],
        agents: [
            agent("s1-lead", AgentState::Working),
            agent("s2-lead", AgentState::Idle),
            agent("s1-web", AgentState::Working),
            agent("s3-ops", AgentState::Dead),
        ]
        .into_iter()
        .collect(),
        ..Default::default()
    };
    // s3 runs on the offline node
    snap.agents[3].machine_id = MachineId("node-a".into());
    let fx = Fixture::new(snap);
    let app = tower_web::router(fx.clone());
    let (_, _, html) = get(&app, "/ui").await;

    // each machine node's click selects `machine:<id>`
    assert!(html.contains("machine:local"), "machine click value");
    assert!(html.contains("machine:node-a"));
    let sig = selected_signal_id(&html);

    let addr = free_addr();
    let _server = serve(app, addr).await;
    let panel_of = |frame: &str| {
        // the frame is the whole page: the panel's <aside> only
        let at = frame.find("<aside id=\"panel\"").unwrap();
        frame[at..at + frame[at..].find("</aside>").unwrap()].to_owned()
    };

    let mut ws = connect(addr, serde_json::json!({ sig.clone(): "machine:local" })).await;
    let panel = panel_of(
        &frame_where(&mut ws, Duration::from_secs(5), |h| {
            h.contains("panel machine")
        })
        .await,
    );
    // heading dot = the node's connection color; role, status, rollup
    assert!(
        panel.contains("<h2><i class=\"dot done\"></i>local</h2>"),
        "{panel}"
    );
    assert!(panel.contains("<dd>coordinator</dd>"), "{panel}");
    assert!(panel.contains(">online</dd>"), "{panel}");
    assert!(panel.contains("<dd>3</dd>"), "agent count: {panel}");
    assert!(panel.contains("2 working"), "{panel}");
    assert!(panel.contains("1 idle"), "{panel}");
    assert!(!panel.contains("dead"), "node-a's agent: {panel}");
    // every stack on it, first-seen order; not node-a's
    assert!(panel.contains("s1, s2"), "{panel}");
    assert!(!panel.contains("s3"), "{panel}");

    // an offline machine still opens: dead dot, offline status, its agent
    let mut ws = connect(addr, serde_json::json!({ sig.clone(): "machine:node-a" })).await;
    let panel = panel_of(
        &frame_where(&mut ws, Duration::from_secs(5), |h| {
            h.contains("panel machine")
        })
        .await,
    );
    assert!(
        panel.contains("<h2><i class=\"dot dead\"></i>node-a</h2>"),
        "{panel}"
    );
    assert!(panel.contains(">offline</dd>"), "{panel}");
    assert!(panel.contains("1 dead"), "{panel}");
    assert!(panel.contains("s3"), "{panel}");

    // an unknown machine renders no panel
    let mut ws = connect(addr, serde_json::json!({ sig: "machine:nope" })).await;
    frame_where(&mut ws, Duration::from_secs(5), |h| {
        h.contains("panel closed")
    })
    .await;
}
