use canter_protocol::{Event, EventPayload, Item, SessionSnapshot, SessionStatus, apply_event};
use serde_json::json;

#[test]
fn workspace_untracked_lines_preserves_absent_null_and_count() {
    for value in [
        json!({"branch":null, "changedLines":null}),
        json!({"branch":null, "changedLines":null, "untrackedLines":null}),
        json!({"branch":null, "changedLines":null, "untrackedLines":0}),
    ] {
        let summary: canter_protocol::WorkspaceSummary =
            serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(summary).unwrap(), value);
    }
}

#[test]
fn hook_context_round_trips_and_legacy_clients_skip_it() {
    #[derive(serde::Deserialize)]
    #[serde(tag = "type", rename_all = "camelCase")]
    enum LegacyItem {
        AgentMessage {
            text: String,
        },
        #[serde(other)]
        Unknown,
    }
    let value = json!({"type":"hookContext","id":"h1","event":"SessionStart","charCount":1200});
    let item: Item = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(serde_json::to_value(&item).unwrap(), value);
    assert_eq!(item.id(), Some("h1"));
    assert_eq!(
        item.hook_context_message().as_deref(),
        Some("SessionStart hook added context (1.2k chars)")
    );
    assert!(matches!(
        serde_json::from_value::<LegacyItem>(value).unwrap(),
        LegacyItem::Unknown
    ));
    let next = json!({"type":"agentMessage","id":"a1","text":"continued"});
    assert!(
        matches!(serde_json::from_value::<LegacyItem>(next).unwrap(), LegacyItem::AgentMessage { text } if text == "continued")
    );
}

#[test]
fn model_provider_metadata_is_optional_and_round_trips() {
    let old = json!({"id":"legacy","model":"legacy","displayName":"legacy","isDefault":true});
    let parsed: canter_protocol::Model = serde_json::from_value(old.clone()).unwrap();
    assert_eq!(parsed.provider, None);
    assert_eq!(parsed.context_window, None);
    assert_eq!(serde_json::to_value(parsed).unwrap(), old);
    let current = json!({"id":"one/vendor/model","model":"one/vendor/model","displayName":"one/vendor/model",
        "isDefault":false,"provider":"one","contextWindow":200000,"inputModalities":["text","image"]});
    let parsed: canter_protocol::Model = serde_json::from_value(current.clone()).unwrap();
    assert_eq!(serde_json::to_value(parsed).unwrap(), current);
}

#[test]
fn web_search_results_round_trip_and_legacy_clients_skip_the_item() {
    #[derive(serde::Deserialize)]
    #[serde(tag = "type")]
    enum LegacyItem {
        #[serde(rename = "agentMessage")]
        Message { text: String },
        #[serde(other)]
        Unknown,
    }
    let item = json!({"type":"webSearch","id":"search-1","query":"Rust docs",
        "results":[{"title":"Rust","url":"https://www.rust-lang.org/","summary":"Language docs","date":"2026-10-01T00:00:00Z"},
            {"title":"Book","url":"https://doc.rust-lang.org/book/","summary":"Learn Rust"}],
        "status":"completed"});
    let parsed: Item = serde_json::from_value(item.clone()).unwrap();
    assert_eq!(serde_json::to_value(&parsed).unwrap(), item);
    assert_eq!(parsed.id(), Some("search-1"));
    assert!(matches!(
        serde_json::from_value::<LegacyItem>(item).unwrap(),
        LegacyItem::Unknown
    ));
    let message: LegacyItem =
        serde_json::from_value(json!({"type":"agentMessage","id":"next","text":"continued"}))
            .unwrap();
    assert!(matches!(message, LegacyItem::Message { text } if text == "continued"));
    let failed = json!({"type":"webSearch","id":"search-2","query":"Rust docs","results":[],"status":"failed","error":"web_search timed out"});
    assert_eq!(
        serde_json::to_value(serde_json::from_value::<Item>(failed.clone()).unwrap()).unwrap(),
        failed
    );
}

#[test]
fn ast_grep_matches_round_trip_and_legacy_clients_skip_the_item() {
    #[derive(serde::Deserialize)]
    #[serde(tag = "type")]
    enum LegacyItem {
        #[serde(rename = "agentMessage")]
        Message { text: String },
        #[serde(other)]
        Unknown,
    }
    let item = json!({"type":"astGrep","id":"ast-1","pattern":"$X.unwrap()",
        "matches":[{"path":"src/main.rs","line":12,"column":5,"text":"value.unwrap()"},
            {"path":"src/lib.rs","line":3,"column":9,"text":"x.unwrap()"}],
        "totalMatches":42,"status":"completed"});
    let parsed: Item = serde_json::from_value(item.clone()).unwrap();
    assert_eq!(serde_json::to_value(&parsed).unwrap(), item);
    assert_eq!(parsed.id(), Some("ast-1"));
    assert!(matches!(
        serde_json::from_value::<LegacyItem>(item).unwrap(),
        LegacyItem::Unknown
    ));
    let message: LegacyItem =
        serde_json::from_value(json!({"type":"agentMessage","id":"next","text":"continued"}))
            .unwrap();
    assert!(matches!(message, LegacyItem::Message { text } if text == "continued"));
    let failed = json!({"type":"astGrep","id":"ast-2","pattern":"$X.unwrap(","matches":[],"totalMatches":0,"status":"failed","error":"Invalid ast-grep pattern"});
    assert_eq!(
        serde_json::to_value(serde_json::from_value::<Item>(failed.clone()).unwrap()).unwrap(),
        failed
    );
}

#[test]
fn goals_are_optional_in_old_sessions_and_unknown_to_legacy_clients() {
    #[derive(serde::Deserialize)]
    #[serde(tag = "type")]
    enum LegacyEvent {
        #[serde(rename = "session.status")]
        Status { status: String },
        #[serde(other)]
        Unknown,
    }
    #[derive(serde::Deserialize)]
    struct LegacySnapshot {
        id: String,
        turns: Vec<serde_json::Value>,
    }
    let mut value = serde_json::to_value(SessionSnapshot::empty("s1")).unwrap();
    assert!(value.get("goal").is_none());
    assert!(
        serde_json::from_value::<SessionSnapshot>(value.clone())
            .unwrap()
            .goal
            .is_none()
    );
    let goal = json!({"id":"g1","objective":"Task","status":"active","budgetUsd":5.0,"cost":{"usd":1.2,"unknown":false},"createdAt":1,"updatedAt":2});
    value["goal"] = goal.clone();
    let legacy: LegacySnapshot = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(legacy.id, "s1");
    assert!(legacy.turns.is_empty());
    let new: SessionSnapshot = serde_json::from_value(value).unwrap();
    assert_eq!(new.goal.unwrap().cost.usd, 1.2);
    let update =
        json!({"seq":1,"sessionId":"s1","timestamp":2,"type":"session.goal.updated","goal":goal});
    assert!(matches!(
        serde_json::from_value::<LegacyEvent>(update.clone()).unwrap(),
        LegacyEvent::Unknown
    ));
    let current = apply_event(
        &SessionSnapshot::empty("s1"),
        &serde_json::from_value(update).unwrap(),
    )
    .unwrap();
    assert_eq!(current.goal.unwrap().objective, "Task");
    assert!(
        matches!(serde_json::from_value::<LegacyEvent>(json!({"type":"session.status","status":"idle"})).unwrap(), LegacyEvent::Status { status } if status == "idle")
    );
}

#[test]
fn retry_items_are_skipped_by_legacy_readers_and_missing_status_stays_normal() {
    #[derive(serde::Deserialize)]
    #[serde(tag = "type", rename_all = "camelCase")]
    enum LegacyItem {
        AgentMessage {
            text: String,
        },
        #[serde(other)]
        Unknown,
    }
    let retry = json!({"type":"modelRetry","id":"r1","error":{"message":"server error 503","additionalDetails":null},"willRetry":true,"attempt":3,"maxRetries":10,"delaySeconds":4.0});
    assert!(matches!(
        serde_json::from_value::<LegacyItem>(retry.clone()).unwrap(),
        LegacyItem::Unknown
    ));
    let parsed: Item = serde_json::from_value(retry.clone()).unwrap();
    assert_eq!(serde_json::to_value(parsed).unwrap(), retry);
    let old = json!({"type":"agentMessage","id":"m1","text":"old answer"});
    let parsed: Item = serde_json::from_value(old.clone()).unwrap();
    assert!(matches!(parsed, Item::AgentMessage { status: None, .. }));
    assert_eq!(serde_json::to_value(parsed).unwrap(), old);
    let old_thinking = json!({"type":"reasoning","id":"r1","summary":[],"content":["old thought"]});
    assert!(matches!(
        serde_json::from_value::<Item>(old_thinking).unwrap(),
        Item::Reasoning { status: None, .. }
    ));
    let mut interrupted = old;
    interrupted["status"] = json!("interrupted");
    assert!(
        matches!(serde_json::from_value::<LegacyItem>(interrupted).unwrap(), LegacyItem::AgentMessage { text } if text == "old answer")
    );
}

#[test]
fn plan_fields_are_optional_and_legacy_clients_skip_plan_items() {
    // A minimal legacy view, using the protocol's existing unknown-item rule.
    #[derive(serde::Deserialize)]
    #[serde(tag = "type", rename_all = "camelCase")]
    enum LegacyItem {
        AgentMessage {
            text: String,
        },
        #[serde(other)]
        Unknown,
    }
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct LegacySettings {
        model: String,
    }
    let settings = json!({"cwd":"/work","name":null,"model":"fake","approvalPolicy":"alwaysAsk"});
    let old: canter_protocol::SessionSettings = serde_json::from_value(settings.clone()).unwrap();
    assert_eq!(old.plan_enabled, None);
    assert_eq!(serde_json::to_value(old).unwrap().get("planEnabled"), None);
    let mut new = settings;
    new["planEnabled"] = json!(false);
    assert_eq!(
        serde_json::from_value::<LegacySettings>(new).unwrap().model,
        "fake"
    );
    let value = json!({"type":"plan","id":"p1","plan":[{"step":"Read","status":"inProgress"}],"status":"completed"});
    assert!(matches!(
        serde_json::from_value::<LegacyItem>(value.clone()).unwrap(),
        LegacyItem::Unknown
    ));
    let parsed: Item = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(serde_json::to_value(parsed).unwrap(), value);
    let following: LegacyItem =
        serde_json::from_value(json!({"type":"agentMessage","id":"m1","text":"still readable"}))
            .unwrap();
    assert!(matches!(following, LegacyItem::AgentMessage { text } if text == "still readable"));
    assert_eq!(
        serde_json::from_value::<canter_protocol::PlanStepStatus>(json!("futureStatus")).unwrap(),
        canter_protocol::PlanStepStatus::Unknown
    );
}

#[test]
fn command_source_defaults_to_agent_and_user_shell_round_trips() {
    use canter_protocol::ExecCommandSource;
    let old = json!({"type":"commandExecution","id":"command","command":"git status",
        "cwd":"/work","status":"completed","aggregatedOutput":"clean","exitCode":0,"durationMs":1});
    let item: Item = serde_json::from_value(old.clone()).unwrap();
    assert!(matches!(
        item,
        Item::CommandExecution {
            source: ExecCommandSource::Agent,
            ..
        }
    ));
    assert_eq!(serde_json::to_value(item).unwrap(), old);
    for (source, expected) in [
        ("agent", ExecCommandSource::Agent),
        ("userShell", ExecCommandSource::UserShell),
        ("futureSource", ExecCommandSource::Unknown),
    ] {
        let mut value = old.clone();
        value["source"] = json!(source);
        let item: Item = serde_json::from_value(value.clone()).unwrap();
        assert!(matches!(item, Item::CommandExecution { source, .. } if source == expected));
        if expected == ExecCommandSource::UserShell {
            assert_eq!(serde_json::to_value(item).unwrap(), value);
        }
    }
}

#[test]
fn unknown_events_and_items_can_be_skipped() {
    let event: Event = serde_json::from_value(json!({
        "seq": 1, "sessionId": "s1", "timestamp": 100,
        "type": "future.event", "extra": { "anything": true }
    }))
    .expect("a future event must not break the event stream");
    assert_eq!(event.payload, EventPayload::Unknown);
    let snapshot = apply_event(&SessionSnapshot::empty("s1"), &event).unwrap();
    assert_eq!(snapshot.last_event_seq, 1);
    assert!(snapshot.turns.is_empty());

    let event: Event = serde_json::from_value(json!({
        "seq": 2, "sessionId": "s1", "timestamp": 101,
        "type": "item.started", "turnId": "t1",
        "item": { "type": "futureTool", "id": "i1", "extra": [1, 2] }
    }))
    .expect("a future item must not break its enclosing event");
    assert!(matches!(
        event.payload,
        EventPayload::ItemStarted {
            item: Item::Unknown,
            ..
        }
    ));
    let snapshot = apply_event(&snapshot, &event).unwrap();
    assert!(snapshot.turns.is_empty());
    let snapshot = apply_event(
        &snapshot,
        &Event {
            seq: 3,
            session_id: "s1".into(),
            timestamp: 102,
            payload: EventPayload::SessionStatus {
                status: SessionStatus::Idle,
                close_reason: None,
            },
        },
    )
    .unwrap();
    assert_eq!(snapshot.last_event_seq, 3);
    assert_eq!(snapshot.status, SessionStatus::Idle);

    let item: Item = serde_json::from_value(json!({
        "type": "agentMessage", "id": "i2", "text": "hello", "futureField": 42
    }))
    .unwrap();
    assert_eq!(
        item,
        Item::AgentMessage {
            status: None,
            id: "i2".into(),
            text: "hello".into()
        }
    );
}

#[test]
fn unknown_enum_values_inside_known_messages_are_tolerated() {
    use canter_protocol::*;
    fn unknown<T: serde::de::DeserializeOwned + serde::Serialize>(
        value: serde_json::Value,
        expected: serde_json::Value,
    ) {
        let decoded: T = serde_json::from_value(value)
            .expect("a new enum value must not break its containing message");
        assert_eq!(serde_json::to_value(decoded).unwrap(), expected);
    }
    unknown::<SessionStatus>(json!("waiting_answer"), json!("unknown"));
    unknown::<SessionCloseReason>(json!("futureReason"), json!("unknown"));
    unknown::<TurnStatus>(json!("futureStatus"), json!("unknown"));
    unknown::<ItemStatus>(json!("futureStatus"), json!("unknown"));
    unknown::<PermissionMode>(json!("futurePolicy"), json!("unknown"));
    unknown::<ApprovalDecision>(json!("futureDecision"), json!("unknown"));
    unknown::<InputMode>(json!("futureMode"), json!("unknown"));
    unknown::<ApprovalResolution>(
        json!({"type":"futureResolution","extra":1}),
        json!({"type":"unknown"}),
    );
    unknown::<PatchChangeKind>(
        json!({"type":"futureChange","extra":1}),
        json!({"type":"unknown"}),
    );
    unknown::<UserInput>(
        json!({"type":"futureInput","url":"fixture://image"}),
        json!({"type":"unknown"}),
    );
    let event: Event = serde_json::from_value(json!({"seq":1,"sessionId":"s1","timestamp":1,"type":"session.status","status":"waiting_answer"})).unwrap();
    assert_eq!(
        serde_json::to_value(apply_event(&SessionSnapshot::empty("s1"), &event).unwrap()).unwrap()
            ["status"],
        "unknown"
    );
}

#[test]
fn an_unknown_pending_request_can_be_read_and_resolved_by_id() {
    use canter_protocol::*;
    let mut value = serde_json::to_value(SessionSnapshot::empty("s1")).unwrap();
    value["pendingRequests"] = json!([{"id":"future-request","turnId":"t1","createdAt":1,
        "kind":{"type":"question","questions":["future question"]}}]);
    let snapshot: SessionSnapshot =
        serde_json::from_value(value).expect("unknown request content must not break a snapshot");
    assert_eq!(snapshot.pending_requests[0].id, "future-request");
    let resolved = apply_event(
        &snapshot,
        &Event {
            seq: 1,
            session_id: "s1".into(),
            timestamp: 2,
            payload: EventPayload::RequestResolved {
                request_id: "future-request".into(),
                resolution: ApprovalResolution::Cancelled,
                client_name: None,
            },
        },
    )
    .unwrap();
    assert!(resolved.pending_requests.is_empty());
}

#[test]
fn close_reasons_replay_and_legacy_events_and_snapshots_remain_readable() {
    let mut snapshot = SessionSnapshot::empty("s1");
    for (seq, status, reason, expected) in [
        (1, "closed", Some("clientRequest"), Some("clientRequest")),
        (2, "idle", None, None),
        (3, "closed", Some("serverShutdown"), Some("serverShutdown")),
        (4, "closed", Some("futureReason"), Some("unknown")),
        (5, "closed", None, None),
    ] {
        let mut value = json!({
            "seq": seq, "sessionId": "s1", "timestamp": seq,
            "type": "session.status", "status": status
        });
        if let Some(reason) = reason {
            value["closeReason"] = json!(reason);
        }
        let event: Event = serde_json::from_value(value).unwrap();
        snapshot = apply_event(&snapshot, &event).unwrap();
        let encoded = serde_json::to_value(&snapshot).unwrap();
        assert_eq!(
            encoded.get("closeReason"),
            expected.map(|reason| json!(reason)).as_ref()
        );
        assert_eq!(encoded["status"], status);
        assert_eq!(
            serde_json::from_value::<SessionSnapshot>(encoded).unwrap(),
            snapshot
        );
        if reason.is_none() {
            assert!(
                serde_json::to_value(event)
                    .unwrap()
                    .get("closeReason")
                    .is_none()
            );
        }
    }
}

#[test]
fn lsp_items_and_states_round_trip_without_changing_legacy_sessions() {
    let item = json!({"type":"diagnostics","id":"d1","sourceItemId":"write1","status":"pending","files":[],"totalCount":0,"shownCount":0,"omittedCount":0});
    let parsed: Item = serde_json::from_value(item.clone()).unwrap();
    assert_eq!(serde_json::to_value(parsed).unwrap(), item);
    // P2-135: optional counts and delivery round trip; old items stay without them.
    let counted = json!({"type":"diagnostics","id":"d2","sourceItemId":"write1","status":"available","files":[],"totalCount":3,"shownCount":1,"omittedCount":0,"errorCount":2,"warningCount":1,"delivery":"late"});
    let parsed: Item = serde_json::from_value(counted.clone()).unwrap();
    assert_eq!(serde_json::to_value(parsed).unwrap(), counted);
    let future = json!({"type":"diagnostics","id":"d3","status":"available","files":[],"totalCount":0,"shownCount":0,"omittedCount":0,"delivery":"someday"});
    let parsed: Item = serde_json::from_value(future).unwrap();
    assert_eq!(serde_json::to_value(parsed).unwrap()["delivery"], "unknown");
    let update = json!({"type":"languageServer.updated","seq":1,"sessionId":"s","timestamp":10,"server":{"id":"lsp-1","name":"fake","root":"/project","state":"running","sharedReferences":1,"updatedAt":10}});
    let event: Event = serde_json::from_value(update.clone()).unwrap();
    assert_eq!(serde_json::to_value(&event).unwrap(), update);
    let snapshot = apply_event(&SessionSnapshot::empty("s"), &event).unwrap();
    assert_eq!(
        serde_json::to_value(snapshot).unwrap()["languageServers"][0]["id"],
        "lsp-1"
    );
    let old = serde_json::to_value(SessionSnapshot::empty("old")).unwrap();
    assert!(old.get("languageServers").is_none());
    assert!(serde_json::from_value::<SessionSnapshot>(old).is_ok());
}

#[test]
fn mcp_search_round_trips_and_legacy_clients_skip_the_item() {
    #[derive(serde::Deserialize)]
    #[serde(tag = "type", rename_all = "camelCase")]
    enum LegacyItem {
        AgentMessage {
            text: String,
        },
        #[serde(other)]
        Unknown,
    }
    let item = json!({"type":"mcpToolSearch","id":"search-1","query":"issue",
        "tools":["mcp__gitlab__issues"],"status":"completed"});
    let parsed: Item = serde_json::from_value(item.clone()).unwrap();
    assert_eq!(serde_json::to_value(&parsed).unwrap(), item);
    assert_eq!(parsed.id(), Some("search-1"));
    assert!(matches!(
        serde_json::from_value::<LegacyItem>(item).unwrap(),
        LegacyItem::Unknown
    ));
    assert!(
        matches!(serde_json::from_value::<LegacyItem>(json!({"type":"agentMessage","text":"continued"})).unwrap(), LegacyItem::AgentMessage { text } if text == "continued")
    );
}

#[test]
fn model_catalog_fields_are_optional_and_ignored_by_legacy_clients() {
    #[derive(serde::Deserialize)]
    struct LegacyList {
        data: Vec<LegacyModel>,
    }
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct LegacyModel {
        model: String,
        display_name: String,
    }
    let value = json!({
        "data":[{"id":"chatgpt/new","model":"chatgpt/new","displayName":"New","isDefault":false,
            "verified":false,"missingCapabilities":["contextWindow"],"fromCatalog":true}],
        "nextCursor":null,
        "catalogs":[{"provider":"chatgpt","stale":true,"refreshFailed":true,"fetchedAt":123}]
    });
    let parsed: canter_protocol::ModelListResponse = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(parsed.data[0].verified, Some(false));
    assert_eq!(parsed.catalogs.unwrap()[0].fetched_at, Some(123));
    let legacy: LegacyList = serde_json::from_value(value).unwrap();
    assert_eq!(legacy.data[0].model, "chatgpt/new");
    assert_eq!(legacy.data[0].display_name, "New");
    let old: canter_protocol::ModelListResponse =
        serde_json::from_value(json!({"data":[],"nextCursor":null})).unwrap();
    assert_eq!(old.catalogs, None);
}

#[test]
fn plan_billing_fields_are_optional_and_legacy_readers_keep_dollar_semantics() {
    #[derive(serde::Deserialize)]
    struct LegacyCost {
        usd: f64,
        unknown: bool,
    }
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct LegacyCharge {
        cost_usd: Option<f64>,
    }

    let charge = canter_protocol::RequestCharge {
        request_id: None,
        model: "subscription/gpt".into(),
        started_at: 1,
        cost_usd: None,
        billing_kind: Some(canter_protocol::BillingKind::ChatgptPlan),
    };
    let value = serde_json::to_value(&charge).unwrap();
    assert_eq!(value["billingKind"], "chatgptPlan");
    let legacy: LegacyCharge = serde_json::from_value(value).unwrap();
    assert_eq!(legacy.cost_usd, None);

    let old = json!({"model":"chatgpt/gpt","startedAt":1,"costUsd":null});
    let charge: canter_protocol::RequestCharge = serde_json::from_value(old.clone()).unwrap();
    assert_eq!(charge.billing_kind, None);
    assert_eq!(serde_json::to_value(charge).unwrap(), old);

    let cost = canter_protocol::UsageCost {
        usd: 0.0,
        unknown: false,
        chatgpt_plan: true,
    };
    let legacy: LegacyCost = serde_json::from_value(serde_json::to_value(cost).unwrap()).unwrap();
    assert_eq!(legacy.usd, 0.0);
    assert!(!legacy.unknown);
    let old = json!({"usd":0.12,"unknown":true});
    let cost: canter_protocol::UsageCost = serde_json::from_value(old.clone()).unwrap();
    assert!(!cost.chatgpt_plan);
    assert_eq!(serde_json::to_value(cost).unwrap(), old);
}

#[test]
fn auto_review_fields_are_optional_and_legacy_payloads_remain_readable() {
    use canter_protocol::*;

    let mode: PermissionMode = serde_json::from_value(json!("autoReview")).unwrap();
    assert_eq!(mode, PermissionMode::AutoReview);
    assert_eq!(serde_json::to_value(mode).unwrap(), json!("autoReview"));

    let purpose: RequestPurpose = serde_json::from_value(json!("autoReview")).unwrap();
    assert_eq!(purpose, RequestPurpose::AutoReview);
    assert_eq!(serde_json::to_value(purpose).unwrap(), json!("autoReview"));

    let old_approval = json!({
        "itemId": "c1",
        "tool": "shell",
        "arguments": {"command": "echo hi"},
        "availableDecisions": ["accept", "decline", "cancel"]
    });
    let decoded: ApprovalRequest = serde_json::from_value(old_approval.clone()).unwrap();
    assert_eq!(decoded.review_reason, None);
    assert_eq!(serde_json::to_value(&decoded).unwrap(), old_approval);

    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct LegacyApprovalRequest {
        item_id: String,
        tool: String,
    }
    let with_reason = ApprovalRequest {
        review_reason: Some("Touches remote repository.".into()),
        ..decoded
    };
    let encoded = serde_json::to_value(&with_reason).unwrap();
    assert_eq!(encoded["reviewReason"], "Touches remote repository.");
    let legacy: LegacyApprovalRequest = serde_json::from_value(encoded).unwrap();
    assert_eq!(legacy.item_id, "c1");
    assert_eq!(legacy.tool, "shell");

    for old_item in [
        json!({
            "type": "commandExecution", "id": "c1", "command": "cargo test", "cwd": "/work",
            "status": "completed", "aggregatedOutput": "ok", "exitCode": 0, "durationMs": 5
        }),
        json!({
            "type": "mcpToolCall", "id": "m1", "server": "docs", "tool": "search",
            "arguments": {"q": "a"}, "result": "ok", "status": "completed"
        }),
        json!({
            "type": "webFetch", "id": "f1", "url": "https://example.com",
            "result": "ok", "status": "completed"
        }),
        json!({
            "type": "webSearch", "id": "s1", "query": "rust",
            "results": [], "status": "completed"
        }),
    ] {
        let mut item: Item = serde_json::from_value(old_item.clone()).unwrap();
        assert_eq!(item.auto_review(), None);
        assert_eq!(serde_json::to_value(&item).unwrap(), old_item);
        item.set_auto_review(Some(AutoReview {
            reason: "Safe local check.".into(),
        }));
        let value = serde_json::to_value(&item).unwrap();
        assert_eq!(value["autoReview"]["reason"], "Safe local check.");
        let roundtrip: Item = serde_json::from_value(value).unwrap();
        assert_eq!(
            roundtrip.auto_review().map(|review| review.reason.as_str()),
            Some("Safe local check.")
        );
    }
}

#[test]
fn scheduled_session_origin_reduces_and_old_clients_ignore_it() {
    use canter_protocol::*;
    let origin = SessionSchedule {
        schedule_id: "sched-1".into(),
        schedule_name: "Morning check".into(),
        run_id: "run-1".into(),
        trigger: ScheduleTrigger::Scheduled,
    };
    let event = Event {
        seq: 1,
        session_id: "s1".into(),
        timestamp: 1000,
        payload: EventPayload::SessionScheduled {
            schedule: origin.clone(),
        },
    };
    let snapshot = apply_event(&SessionSnapshot::empty("s1"), &event).unwrap();
    assert_eq!(snapshot.schedule, Some(origin.clone()));
    let summary = snapshot.summary();
    assert_eq!(summary.schedule, Some(origin));

    // Legacy client ignores the optional `schedule` field on summary & snapshot.
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct LegacySummary {
        id: String,
        cwd: String,
    }
    let summary_json = serde_json::to_value(&summary).unwrap();
    assert_eq!(summary_json["schedule"]["scheduleId"], "sched-1");
    let legacy: LegacySummary = serde_json::from_value(summary_json).unwrap();
    assert_eq!(legacy.id, "s1");
    assert_eq!(legacy.cwd, "");

    // Unknown trigger and run status fall back to Unknown cleanly.
    let future_trigger: ScheduleTrigger = serde_json::from_value(json!("webhook")).unwrap();
    assert_eq!(future_trigger, ScheduleTrigger::Unknown);
    let future_status: ScheduleRunStatus = serde_json::from_value(json!("deferred")).unwrap();
    assert_eq!(future_status, ScheduleRunStatus::Unknown);
}
