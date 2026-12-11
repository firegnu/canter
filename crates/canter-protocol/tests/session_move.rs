use canter_protocol::*;
use serde_json::json;

#[test]
fn move_events_update_snapshot_and_summary_and_moving_is_ephemeral() {
    let mut snapshot = SessionSnapshot::empty("s1");
    let created: Event = serde_json::from_value(json!({
        "seq": 1,
        "sessionId": "s1",
        "timestamp": 1000,
        "type": "session.updated",
        "settings": {
            "cwd": "/chats/s1",
            "name": "Chat",
            "model": "m1",
            "approvalPolicy": "alwaysAsk"
        }
    }))
    .unwrap();
    apply_event_mut(&mut snapshot, &created).unwrap();
    assert_eq!(snapshot.move_state, None);
    assert_eq!(snapshot.moved_from, None);

    // Ephemeral session.moving does not advance last_event_seq.
    let moving: Event = serde_json::from_value(json!({
        "seq": 0,
        "sessionId": "s1",
        "timestamp": 1001,
        "type": "session.moving",
        "moving": true,
        "target": "5090"
    }))
    .unwrap();
    assert!(moving.payload.is_ephemeral());
    apply_event_mut(&mut snapshot, &moving).unwrap();
    assert_eq!(snapshot.last_event_seq, 1);
    assert_eq!(
        snapshot.move_state,
        Some(SessionMove {
            state: SessionMoveState::Moving,
            target: Some("5090".into()),
        })
    );
    let summary = snapshot.summary();
    assert_eq!(summary.move_state, snapshot.move_state);
    assert_eq!(
        serde_json::to_value(&summary).unwrap()["move"],
        json!({"state": "moving", "target": "5090"})
    );

    // Clearing moving restores None without advancing cursor.
    let unmoving: Event = serde_json::from_value(json!({
        "seq": 0,
        "sessionId": "s1",
        "timestamp": 1002,
        "type": "session.moving",
        "moving": false
    }))
    .unwrap();
    apply_event_mut(&mut snapshot, &unmoving).unwrap();
    assert_eq!(snapshot.last_event_seq, 1);
    assert_eq!(snapshot.move_state, None);

    // Durable session.movedOut marks movedOut with target.
    let moved_out: Event = serde_json::from_value(json!({
        "seq": 2,
        "sessionId": "s1",
        "timestamp": 1003,
        "type": "session.movedOut",
        "target": "5090"
    }))
    .unwrap();
    assert!(!moved_out.payload.is_ephemeral());
    apply_event_mut(&mut snapshot, &moved_out).unwrap();
    assert_eq!(snapshot.last_event_seq, 2);
    assert_eq!(
        snapshot.move_state,
        Some(SessionMove {
            state: SessionMoveState::MovedOut,
            target: Some("5090".into()),
        })
    );

    // Reclaim clears movedOut.
    let reclaimed: Event = serde_json::from_value(json!({
        "seq": 3,
        "sessionId": "s1",
        "timestamp": 1004,
        "type": "session.moveReclaimed"
    }))
    .unwrap();
    apply_event_mut(&mut snapshot, &reclaimed).unwrap();
    assert_eq!(snapshot.last_event_seq, 3);
    assert_eq!(snapshot.move_state, None);

    // Durable session.movedIn sets movedFrom and clears move.
    let moved_in: Event = serde_json::from_value(json!({
        "seq": 4,
        "sessionId": "s1",
        "timestamp": 1005,
        "type": "session.movedIn",
        "from": "Mac"
    }))
    .unwrap();
    apply_event_mut(&mut snapshot, &moved_in).unwrap();
    assert_eq!(snapshot.move_state, None);
    assert_eq!(snapshot.moved_from.as_deref(), Some("Mac"));
    let summary_json = serde_json::to_value(snapshot.summary()).unwrap();
    assert!(summary_json.get("move").is_none());
    assert_eq!(summary_json["movedFrom"], json!("Mac"));
}

#[test]
fn old_snapshots_summaries_and_limits_omit_move_fields() {
    let old_summary = json!({
        "kind": "code",
        "id": "s-old",
        "cwd": "/work",
        "name": null,
        "status": "idle",
        "updatedAt": 10,
        "lastEventSeq": 2
    });
    let parsed: SessionSummary = serde_json::from_value(old_summary.clone()).unwrap();
    assert_eq!(parsed.move_state, None);
    assert_eq!(parsed.moved_from, None);
    assert_eq!(serde_json::to_value(parsed).unwrap(), old_summary);

    let old_limits = json!({"uploadMaxBytes": 104857600});
    let limits: InfoLimits = serde_json::from_value(old_limits.clone()).unwrap();
    assert_eq!(limits.move_bundle_max_bytes, None);
    assert_eq!(serde_json::to_value(limits).unwrap(), old_limits);

    let new_limits = json!({
        "uploadMaxBytes": 104857600,
        "downloadMaxBytes": 104857600,
        "moveBundleMaxBytes": 268435456
    });
    let limits: InfoLimits = serde_json::from_value(new_limits.clone()).unwrap();
    assert_eq!(limits.move_bundle_max_bytes, Some(268_435_456));
    assert_eq!(serde_json::to_value(limits).unwrap(), new_limits);
}

#[test]
fn activate_params_requires_tail_events() {
    let missing_tail = json!({
        "importId": "imp-1",
        "from": "Mac",
        "to": "5090"
    });
    assert!(
        serde_json::from_value::<SessionMoveActivateParams>(missing_tail).is_err(),
        "SessionMoveActivateParams must require tailEvents"
    );

    let with_tail = json!({
        "importId": "imp-1",
        "from": "Mac",
        "to": "5090",
        "tailEvents": [{
            "seq": 2,
            "sessionId": "s1",
            "timestamp": 1003,
            "type": "session.movedOut",
            "target": "5090"
        }]
    });
    let parsed: SessionMoveActivateParams = serde_json::from_value(with_tail).unwrap();
    assert_eq!(parsed.tail_events.len(), 1);
}
