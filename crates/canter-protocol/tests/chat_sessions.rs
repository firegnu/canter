use canter_protocol::SessionCreateParams;
use serde_json::{Value, json};

#[test]
fn chat_creation_accepts_no_cwd_and_rejects_an_unknown_kind() {
    let base = json!({"model":"", "approvalPolicy":"alwaysAsk", "clientName":"test"});
    let mut chat = base.clone();
    chat["kind"] = json!("chat");
    let parsed: SessionCreateParams = serde_json::from_value(chat).expect("chat needs no cwd");
    assert_eq!(serde_json::to_value(parsed).unwrap()["kind"], "chat");
    assert!(serde_json::from_value::<SessionCreateParams>(base.clone()).is_err());
    let mut code = base;
    code["cwd"] = json!("/project");
    let parsed: SessionCreateParams = serde_json::from_value(code.clone()).unwrap();
    assert_eq!(serde_json::to_value(parsed).unwrap()["cwd"], "/project");
    code["kind"] = Value::from("future");
    assert!(serde_json::from_value::<SessionCreateParams>(code).is_err());
}

#[test]
fn old_records_and_future_kinds_display_as_code() {
    use canter_protocol::{SessionKind, SessionSnapshot, SessionSummary};
    let old = SessionSnapshot::empty("legacy");
    for kind in [None, Some("future"), Some("chat")] {
        let expected = if kind == Some("chat") {
            SessionKind::Chat
        } else {
            SessionKind::Code
        };
        let set_kind = |mut value: Value| {
            value.as_object_mut().unwrap().remove("kind");
            if let Some(kind) = kind {
                value["kind"] = json!(kind);
            }
            value
        };
        let snapshot: SessionSnapshot = serde_json::from_value(set_kind(json!(old))).unwrap();
        let summary: SessionSummary =
            serde_json::from_value(set_kind(json!(old.summary()))).unwrap();
        assert_eq!(snapshot.kind(), expected);
        assert_eq!(summary.kind, expected);
    }
}
