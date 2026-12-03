//! Round-trip serde tests for core wire shapes (plan T2.1).

use serde_json::json;
use tower_core::*;

#[test]
fn agent_roundtrip() {
    let a = Agent {
        id: AgentId::from("01J9X0"),
        name: "research".into(),
        kind: "pi".into(),
        machine_id: MachineId::from("local"),
        pane_id: Some("w3:p3".into()),
        workdir: Some("~/Projects/example".into()),
        worktree: None,
        state: AgentState::Working,
        desired_state: DesiredState::Running,
        permissions: Permissions::AcceptEdits,
        adopted: true,
        config: serde_json::json!({}),
        model: Some("anthropic/claude-sonnet-5-5".into()),
        args: vec!["--smol".into()],
        created_at: 1,
        updated_at: 2,
    };
    let v = serde_json::to_value(&a).unwrap();
    assert_eq!(v["state"], "working");
    assert_eq!(v["permissions"], "accept-edits");
    let back: Agent = serde_json::from_value(v).unwrap();
    assert_eq!(back.name, a.name);
    assert_eq!(back.state, a.state);
    assert_eq!(back.model, a.model);
    assert_eq!(back.args, a.args);
}

#[test]
fn task_queue_fields_roundtrip() {
    let t = Task {
        id: TaskId::from("t_1"),
        agent_id: None,
        owner_id: Some(AgentId::from("a_1")),
        origin: "local".into(),
        external_ref: None,
        context_id: None,
        title: "implement thing".into(),
        description: None,
        state: TaskState::InputRequired,
        priority: 2,
        tags: vec!["rust".into()],
        attempt_count: 0,
        max_attempts: 3,
        lease_expires_at: Some(123),
        lease_s: 60,
        target_agent_id: Some(AgentId::from("a_2")),
        not_before: None,
        schedule_id: Some(ScheduleId::from("s_1")),
        occurrence_at: Some(99),
        pre_run: Some("/compact".into()),
        post_run: None,
        hook: Some(HookPhase::Pre),
        result: None,
        model: Some("opus".into()),
        args: vec!["--smol".into()],
        created_at: 1,
        updated_at: 2,
    };
    let v = serde_json::to_value(&t).unwrap();
    assert_eq!(v["state"], "input-required");
    assert_eq!(v["hook"], "pre");
    assert_eq!(v["model"], "opus");
    assert_eq!(v["args"], json!(["--smol"]));
    let back: Task = serde_json::from_value(v).unwrap();
    assert_eq!(back.owner_id, t.owner_id);
    assert_eq!(back.pre_run.as_deref(), Some("/compact"));
    assert_eq!(back.hook, Some(HookPhase::Pre));
    assert_eq!(back.model.as_deref(), Some("opus"));
    assert_eq!(back.args, t.args);
}

#[test]
fn message_parts_roundtrip() {
    let m = Message {
        id: MessageId::from("m_1"),
        task_id: None,
        from_kind: PartyKind::Agent,
        from_id: "backend".into(),
        to_kind: PartyKind::Human,
        to_id: "me".into(),
        kind: MessageKind::Approval,
        parts: vec![Part::text("Allow cargo publish?")],
        status: MessageStatus::Pending,
        deadline_at: Some(60_000),
        responded_at: None,
        created_at: 1,
    };
    let v = serde_json::to_value(&m).unwrap();
    assert_eq!(v["kind"], "approval");
    assert_eq!(v["parts"][0]["text"], "Allow cargo publish?");
    let back: Message = serde_json::from_value(v).unwrap();
    assert_eq!(back.parts.len(), 1);
}

#[test]
fn message_kind_rejects_invalid() {
    // invalid kind strings must not deserialize into the closed enum
    let bad = serde_json::json!({
        "id": "m_1", "from_kind": "agent", "from_id": "backend",
        "to_kind": "human", "to_id": "me",
        "kind": "nonsense", "parts": [], "status": "delivered",
        "created_at": 1
    });
    assert!(serde_json::from_value::<Message>(bad).is_err());
    // all declared kinds round-trip
    for k in [
        "prompt",
        "question",
        "answer",
        "approval",
        "approval-response",
        "notice",
        "delegation",
        "broadcast",
    ] {
        let parsed: MessageKind = serde_json::from_value(serde_json::json!(k)).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), serde_json::json!(k));
    }
}

#[test]
fn event_envelope_shape() {
    let e = Event {
        seq: 42,
        ts: 1000,
        kind: EventKind::AgentStateChange,
        subject_type: Some("agent".into()),
        subject_id: Some("a_1".into()),
        payload: serde_json::json!({"from": "idle", "to": "working"}),
    };
    let v = serde_json::to_value(&e).unwrap();
    assert_eq!(v["kind"], "agent.state");
    assert_eq!(v["seq"], 42);
    let back: Event = serde_json::from_value(v).unwrap();
    assert_eq!(back.kind, EventKind::AgentStateChange);
}

#[test]
fn event_kind_as_str_is_the_wire_name() {
    use EventKind::*;
    for k in [
        ServerStarted,
        AgentCreated,
        AgentRemoved,
        AgentStateChange,
        AgentOutput,
        TaskCreated,
        TaskStatus,
        TaskAssigned,
        TaskLeasedOut,
        TaskCompleted,
        TaskFailed,
        TaskReserved,
        TaskUpdated,
        TaskHook,
        ScheduleCreated,
        ScheduleFired,
        ScheduleSkipped,
        SchedulePaused,
        ScheduleResumed,
        ScheduleRemoved,
        ScheduleUpdated,
        MessageCreated,
        MessageStatusChange,
        ApprovalExpired,
        MachineState,
        NodeRegistered,
        NodeDisconnected,
    ] {
        assert_eq!(serde_json::to_value(k).unwrap(), k.as_str(), "{k:?}");
    }
}

#[test]
fn error_envelope_codes() {
    assert_eq!(ErrorCode::Conflict.as_str(), "conflict");
    assert_eq!(ErrorCode::Conflict.http_status(), 409);
    let e = TowerError::not_found("agent x");
    let v = serde_json::to_value(&e).unwrap();
    assert_eq!(v["code"], "not_found");
    assert_eq!(v["message"], "agent x");
}
