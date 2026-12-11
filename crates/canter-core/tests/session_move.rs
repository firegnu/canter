#[path = "../../canter-model/tests/support/mod.rs"]
#[allow(dead_code)]
mod support;

use canter_core::{CoreOptions, RuntimeContext, Session, session_move};
use canter_model::{ApiKey, ChatCompletions};
use canter_protocol::*;
use canter_store::Store;
use serde_json::json;
use std::{fs, sync::Arc, time::Duration};
use support::{KEY, Reply, Server};

fn text_reply(text: &str) -> Reply {
    let delta = serde_json::to_string(text).unwrap();
    Reply::sse(format!(
        "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":{delta}}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n"
    ))
}

fn write_tool_reply(call_id: &str, path: &str, content: &str) -> Reply {
    let args =
        serde_json::to_string(&json!({"path": path, "content": content}).to_string()).unwrap();
    Reply::sse(format!(
        "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"{call_id}\",\"type\":\"function\",\"function\":{{\"name\":\"write\",\"arguments\":{args}}}}}]}},\"finish_reason\":\"tool_calls\"}}]}}\n\ndata: [DONE]\n\n"
    ))
}

async fn idle(session: &Session) -> SessionSnapshot {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let snapshot = session.snapshot().await.session;
            if matches!(snapshot.status, SessionStatus::Idle | SessionStatus::Error) {
                return snapshot;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap()
}

async fn say(session: &Session, text: &str) -> SessionSnapshot {
    session
        .input(
            serde_json::from_value(json!({
                "input": [{"type": "text", "text": text}],
                "clientName": "test",
                "mode": "queue",
                "nonInteractive": false
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    let snap = idle(session).await;
    assert_eq!(snap.status, SessionStatus::Idle);
    snap
}

fn runtime_for(root: &std::path::Path) -> RuntimeContext {
    for name in ["home", "work", "state"] {
        fs::create_dir_all(root.join(name)).unwrap();
    }
    RuntimeContext {
        memory_home: Some(root.join("state")),
        environment: [
            ("HOME".into(), root.join("home").display().to_string()),
            (
                "CANTER_HOME".into(),
                root.join("state").display().to_string(),
            ),
            ("PATH".into(), "/usr/bin:/bin".into()),
        ]
        .into(),
        ..Default::default()
    }
}

#[tokio::test]
async fn rewind_across_move_boundary_only_rewinds_conversation_and_restates_move_notice() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let work = root.path().join("work");
    fs::create_dir_all(&work).unwrap();
    let pre_file = work.join("before.txt");
    let post_file = work.join("after.txt");
    fs::write(&pre_file, "initial-before").unwrap();
    fs::write(&post_file, "initial-after").unwrap();

    let fake = Server::start(vec![
        // Turn 1 (pre-move): edits before.txt
        write_tool_reply("c1", pre_file.to_str().unwrap(), "edited-before"),
        text_reply("Edited before.txt"),
        // Turn 2 (post-move): edits after.txt
        write_tool_reply("c2", post_file.to_str().unwrap(), "edited-after"),
        text_reply("Edited after.txt"),
        // Turn 3 (after rewinding pre-move turn 1): verifies migration notice was restated
        text_reply("Back on track"),
    ])
    .await;

    let store = Arc::new(Store::new(root.path().join("state/sessions")).unwrap());
    let model = Arc::new(ChatCompletions::new(&fake.base_url, ApiKey::new(KEY)).unwrap());
    let runtime = runtime_for(root.path());

    let (session, _) = Session::create(
        store.clone(),
        "s-move-rewind".into(),
        serde_json::from_value(json!({
            "cwd": work,
            "model": "fake-model",
            "name": null,
            "approvalPolicy": "allowAll"
        }))
        .unwrap(),
        runtime.clone(),
        model.clone(),
        CoreOptions::default(),
    )
    .await
    .unwrap();

    // Turn 1 edits before.txt.
    let snap1 = say(&session, "edit before").await;
    let turn1_id = snap1.turns[0].id.clone();
    assert_eq!(fs::read_to_string(&pre_file).unwrap(), "edited-before");
    let list_before_move = session.rewind_list().await.unwrap();
    assert_eq!(list_before_move.data[0].file_count, 1);

    // Close and simulate move activation (records MoveBoundary + MoveNotice).
    session.close().await.unwrap();
    {
        let mut writer = store.open("s-move-rewind").unwrap();
        writer
            .append(EventPayload::SessionMovedIn { from: "Mac".into() }, 1000)
            .unwrap();
        session_move::record_activation_history(
            &mut writer,
            SessionKind::Code,
            "Mac",
            Some("5090"),
            work.to_str().unwrap(),
            None,
            false,
        )
        .unwrap();
    }

    // Reopen after move and run Turn 2 editing after.txt.
    let (session, _) = Session::open(
        store.clone(),
        "s-move-rewind".into(),
        runtime.clone(),
        model.clone(),
        CoreOptions::default(),
    )
    .await
    .unwrap();
    let snap2 = say(&session, "edit after").await;
    let turn2_id = snap2.turns[1].id.clone();
    assert_eq!(fs::read_to_string(&post_file).unwrap(), "edited-after");

    // Rewind list: turn 2 (post-move) has 1 file; turn 1 (pre-move) has 0 files.
    let list_after_move = session.rewind_list().await.unwrap();
    let t2_entry = list_after_move
        .data
        .iter()
        .find(|t| t.turn_id == turn2_id)
        .unwrap();
    let t1_entry = list_after_move
        .data
        .iter()
        .find(|t| t.turn_id == turn1_id)
        .unwrap();
    assert_eq!(t2_entry.file_count, 1);
    assert_eq!(t1_entry.file_count, 0);

    // Verify model request for Turn 2 included the English migration notice.
    let body_t2 = serde_json::to_string(&fake.requests.lock().unwrap()[2]).unwrap();
    assert!(
        body_t2.contains("This session was moved from Mac to 5090"),
        "expected move notice in request: {body_t2}"
    );

    // Rewinding files-only on pre-move turn 1 is rejected.
    let err = session
        .rewind_preview(SessionRewindParams {
            before_turn_id: turn1_id.clone(),
            rewind_files: true,
            rewind_conversation: false,
            confirmed_external_changes: Vec::new(),
            last_event_seq: None,
        })
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidRequest);

    // Rewinding post-move turn 2 DOES restore after.txt (files-only).
    let preview2 = session
        .rewind_preview(SessionRewindParams {
            before_turn_id: turn2_id.clone(),
            rewind_files: true,
            rewind_conversation: false,
            confirmed_external_changes: Vec::new(),
            last_event_seq: None,
        })
        .await
        .unwrap();
    assert_eq!(preview2.files.len(), 1);
    session
        .rewind(SessionRewindParams {
            before_turn_id: turn2_id,
            rewind_files: true,
            rewind_conversation: false,
            confirmed_external_changes: Vec::new(),
            last_event_seq: Some(preview2.last_event_seq),
        })
        .await
        .unwrap();
    assert_eq!(fs::read_to_string(&post_file).unwrap(), "initial-after");

    // Rewinding pre-move turn 1 with rewind_files=true + rewind_conversation=true
    // rewinds ONLY conversation and leaves before.txt untouched!
    let preview1 = session
        .rewind_preview(SessionRewindParams {
            before_turn_id: turn1_id.clone(),
            rewind_files: true,
            rewind_conversation: true,
            confirmed_external_changes: Vec::new(),
            last_event_seq: None,
        })
        .await
        .unwrap();
    assert!(preview1.files.is_empty());
    let rewound = session
        .rewind(SessionRewindParams {
            before_turn_id: turn1_id,
            rewind_files: true,
            rewind_conversation: true,
            confirmed_external_changes: Vec::new(),
            last_event_seq: Some(preview1.last_event_seq),
        })
        .await
        .unwrap();
    assert_eq!(
        rewound.input,
        vec![UserInput::Text {
            text: "edit before".into()
        }]
    );
    assert_eq!(
        fs::read_to_string(&pre_file).unwrap(),
        "edited-before",
        "pre-move file must not be modified on rewind"
    );

    // Next turn still receives the restated migration notice!
    say(&session, "hello after rewind").await;
    let body_last = serde_json::to_string(fake.requests.lock().unwrap().last().unwrap()).unwrap();
    assert!(
        body_last.contains("This session was moved from Mac to 5090"),
        "expected restated move notice after conversation rewind: {body_last}"
    );
    session.close().await.unwrap();
}

#[tokio::test]
async fn unmoved_session_open_replay_fork_handoff_and_rewind_remain_unchanged() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let work = root.path().join("work");
    fs::create_dir_all(&work).unwrap();
    let file = work.join("note.txt");
    fs::write(&file, "v1").unwrap();

    let fake = Server::start(vec![
        write_tool_reply("c1", file.to_str().unwrap(), "v2"),
        text_reply("Updated note"),
        text_reply("Handoff summary"),
    ])
    .await;

    let store = Arc::new(Store::new(root.path().join("state/sessions")).unwrap());
    let model = Arc::new(ChatCompletions::new(&fake.base_url, ApiKey::new(KEY)).unwrap());
    let runtime = runtime_for(root.path());

    let (session, created) = Session::create(
        store.clone(),
        "s-plain".into(),
        serde_json::from_value(json!({
            "cwd": work,
            "model": "fake-model",
            "name": "Plain",
            "approvalPolicy": "allowAll"
        }))
        .unwrap(),
        runtime.clone(),
        model.clone(),
        CoreOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(created.session.move_state, None);
    assert_eq!(created.session.moved_from, None);

    let snap = say(&session, "update note").await;
    assert_eq!(fs::read_to_string(&file).unwrap(), "v2");
    let turn_id = snap.turns[0].id.clone();

    // Handoff still works identically.
    let mut handoff = session.handoff(None).await.unwrap();
    let mut saw_completed = false;
    while let Some(ev) = handoff.recv().await {
        if matches!(ev, BtwEvent::Completed) {
            saw_completed = true;
            break;
        }
    }
    assert!(saw_completed);

    // Fork still works identically.
    let fork_snap = session.fork_snapshot().await.unwrap();
    let (forked, fork_resp) = fork_snap
        .create(
            store.clone(),
            "s-plain-fork".into(),
            runtime.clone(),
            model.clone(),
            CoreOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(fork_resp.session.move_state, None);
    assert_eq!(fork_resp.session.moved_from, None);
    forked.close().await.unwrap();

    // Close, reopen (replay), and rewind files + conversation still works identically.
    session.close().await.unwrap();
    let (reopened, read_resp) = Session::open(
        store.clone(),
        "s-plain".into(),
        runtime,
        model,
        CoreOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(read_resp.session.move_state, None);
    let preview = reopened
        .rewind_preview(SessionRewindParams {
            before_turn_id: turn_id.clone(),
            rewind_files: true,
            rewind_conversation: true,
            confirmed_external_changes: Vec::new(),
            last_event_seq: None,
        })
        .await
        .unwrap();
    assert_eq!(preview.files.len(), 1);
    reopened
        .rewind(SessionRewindParams {
            before_turn_id: turn_id,
            rewind_files: true,
            rewind_conversation: true,
            confirmed_external_changes: Vec::new(),
            last_event_seq: Some(preview.last_event_seq),
        })
        .await
        .unwrap();
    assert_eq!(fs::read_to_string(&file).unwrap(), "v1");
    reopened.close().await.unwrap();
}

#[tokio::test]
async fn rework_6_try_begin_move_atomically_prevents_racing_input() {
    let dir = tempfile::Builder::new()
        .prefix("canter-core-move-race-")
        .tempdir_in("/tmp")
        .unwrap();
    let chat_dir = dir.path().join("chat");
    let uploads_dir = dir.path().join("uploads");
    fs::create_dir_all(&chat_dir).unwrap();
    fs::create_dir_all(&uploads_dir).unwrap();
    let store = Arc::new(Store::new(dir.path().join("sessions")).unwrap());

    for round in 0..10 {
        let fake = Server::start(vec![text_reply("ok")]).await;
        let model = Arc::new(ChatCompletions::new(&fake.base_url, ApiKey::new(KEY)).unwrap());
        let mut runtime = runtime_for(dir.path());
        runtime.chat_uploads = Some(uploads_dir.clone());
        let sid = format!("s-race-{round}");
        let (session, _) = Session::create(
            store.clone(),
            sid,
            serde_json::from_value(json!({
                "cwd": chat_dir,
                "model": "test-model",
                "name": null,
                "approvalPolicy": "allowAll"
            }))
            .unwrap(),
            runtime,
            model,
            CoreOptions::default(),
        )
        .await
        .unwrap();

        let s_input = session.clone();
        let s_move = session.clone();
        let (input_res, move_res) = tokio::join!(
            s_input.input(
                serde_json::from_value(json!({
                    "input": [{"type": "text", "text": "race"}],
                    "mode": "queue",
                    "clientName": "test",
                    "nonInteractive": false
                }))
                .unwrap()
            ),
            s_move.try_begin_move(Some("5090".into()), false),
        );

        // Mutual exclusion: NEVER both input accepted AND move frozen!
        assert!(
            !(input_res.is_ok() && move_res.is_ok()),
            "input and try_begin_move must never both succeed"
        );
        if move_res.is_ok() {
            assert!(input_res.is_err());
            assert!(session.move_readiness().await.moving);
            session.set_moving(false, None).await;
        } else {
            assert!(input_res.is_ok());
            assert!(!session.move_readiness().await.moving);
            idle(&session).await;
        }
        session.close().await.unwrap();
    }
}
