use super::*;
use canter_model::{FinishReason, ModelEvent, ModelStream, Request, ToolCall};
use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE};
use serde_json::json;
use std::{
    fs,
    path::Path,
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};
use tokio::sync::Notify;

#[derive(Default)]
struct ScriptedModel {
    requests: StdMutex<Vec<Request>>,
    replies: StdMutex<VecDeque<ScriptedReply>>,
}

enum ScriptedReply {
    Text(String),
    ToolCalls(Vec<ToolCall>),
    Hold(Arc<Notify>),
    HoldWithUsage {
        started: Arc<Notify>,
        gate: Arc<Notify>,
        text: String,
    },
}

impl ScriptedModel {
    fn push_text(&self, text: impl Into<String>) {
        self.replies
            .lock()
            .unwrap()
            .push_back(ScriptedReply::Text(text.into()));
    }

    fn push_tool_calls(&self, calls: Vec<ToolCall>) {
        self.replies
            .lock()
            .unwrap()
            .push_back(ScriptedReply::ToolCalls(calls));
    }

    fn push_hold(&self, gate: Arc<Notify>) {
        self.replies
            .lock()
            .unwrap()
            .push_back(ScriptedReply::Hold(gate));
    }

    fn push_hold_with_usage(
        &self,
        started: Arc<Notify>,
        gate: Arc<Notify>,
        text: impl Into<String>,
    ) {
        self.replies
            .lock()
            .unwrap()
            .push_back(ScriptedReply::HoldWithUsage {
                started,
                gate,
                text: text.into(),
            });
    }

    fn last_request(&self) -> Option<Request> {
        self.requests.lock().unwrap().last().cloned()
    }
}

impl Model for ScriptedModel {
    fn stream(&self, request: Request, cancel: CancellationToken) -> ModelStream<'_> {
        self.requests.lock().unwrap().push(request);
        let reply = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| ScriptedReply::Text("ok".into()));
        Box::pin(async_stream::stream! {
            match reply {
                ScriptedReply::Text(text) => {
                    yield Ok(ModelEvent::TextDelta {
                        item_id: "m1".into(),
                        delta: text,
                    });
                    yield Ok(ModelEvent::Finished(FinishReason::Stop));
                }
                ScriptedReply::ToolCalls(calls) => {
                    for call in calls {
                        yield Ok(ModelEvent::ToolCall(call));
                    }
                    yield Ok(ModelEvent::Finished(FinishReason::ToolCalls));
                }
                ScriptedReply::Hold(gate) => {
                    tokio::select! {
                        _ = gate.notified() => {
                            yield Ok(ModelEvent::TextDelta {
                                item_id: "m1".into(),
                                delta: "released".into(),
                            });
                            yield Ok(ModelEvent::Finished(FinishReason::Stop));
                        }
                        _ = cancel.cancelled() => {}
                    }
                }
                ScriptedReply::HoldWithUsage {
                    started,
                    gate,
                    text,
                } => {
                    started.notify_one();
                    tokio::select! {
                        _ = gate.notified() => {
                            yield Ok(ModelEvent::TextDelta {
                                item_id: "m1".into(),
                                delta: text,
                            });
                            yield Ok(ModelEvent::Usage(canter_model::Usage {
                                input_tokens: 10,
                                output_tokens: 5,
                                total_tokens: 15,
                                ..Default::default()
                            }));
                            yield Ok(ModelEvent::Finished(FinishReason::Stop));
                        }
                        _ = cancel.cancelled() => {}
                    }
                }
            }
        })
    }
}

struct MoveServer {
    root: tempfile::TempDir,
    app: Arc<App>,
    model: Arc<ScriptedModel>,
    client: reqwest::Client,
    stop: CancellationToken,
    server: tokio::task::JoinHandle<()>,
}

impl MoveServer {
    async fn start(models: Vec<String>, ttl: Duration, max_bundle_bytes: u64) -> Self {
        Self::start_with_sandbox(
            models,
            ttl,
            max_bundle_bytes,
            CoreOptions::default().sandbox,
        )
        .await
    }

    async fn start_with_sandbox(
        models: Vec<String>,
        ttl: Duration,
        max_bundle_bytes: u64,
        sandbox: bool,
    ) -> Self {
        Self::start_with_options(models, ttl, max_bundle_bytes, sandbox, false).await
    }

    async fn start_with_options(
        models: Vec<String>,
        ttl: Duration,
        max_bundle_bytes: u64,
        sandbox: bool,
        prompt_suggestions: bool,
    ) -> Self {
        let root = tempfile::Builder::new()
            .prefix("canter-move-")
            .tempdir_in("/tmp")
            .unwrap();
        Self::at(
            root,
            models,
            ttl,
            max_bundle_bytes,
            sandbox,
            prompt_suggestions,
        )
        .await
    }

    async fn at(
        root: tempfile::TempDir,
        models: Vec<String>,
        ttl: Duration,
        max_bundle_bytes: u64,
        sandbox: bool,
        prompt_suggestions: bool,
    ) -> Self {
        let home = root.path().join("home");
        let state = root.path().join("state");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&state).unwrap();
        let model = Arc::new(ScriptedModel::default());
        let default_model = models[0].clone();
        let mut moves = session_move::MoveManager::default();
        moves.ttl = ttl;
        moves.max_bundle_bytes = max_bundle_bytes;
        let app = Arc::new(App {
            remote: None,
            instance: crate::new_id(),
            session_environment: crate::session_environment::SessionEnvironment::for_test(&home),
            reload: None,
            mcp: Default::default(),
            lsp: canter_tools::lsp::LspService::new(Default::default()).unwrap(),
            upload_root: session_files::UploadRoot::beside(&state),
            home: state.clone(),
            store: Arc::new(Store::new(state.join("sessions")).unwrap()),
            model: model.clone(),
            default_model,
            models: models.clone(),
            options: CoreOptions {
                image_models: models,
                sandbox,
                prompt_suggestions,
                request_time: || 1_700_000_000_000,
                ..Default::default()
            },
            sessions: Default::default(),
            session_locks: Default::default(),
            registry_changed: Default::default(),
            managed: Default::default(),
            schedules: Default::default(),
            moves,
            pauses: Default::default(),
            draining: Default::default(),
            stopped: CancellationToken::new(),
        });
        let socket = root.path().join("server.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let stop = CancellationToken::new();
        let shutdown = stop.clone();
        let router = router(app.clone());
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(shutdown.cancelled_owned())
                .await
                .unwrap();
        });
        let client = reqwest::Client::builder()
            .no_proxy()
            .unix_socket(socket)
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();
        Self {
            root,
            app,
            model,
            client,
            stop,
            server,
        }
    }

    async fn create_chat(&self, approval: &str) -> SessionSnapshot {
        self.client
            .post("http://localhost/v1/sessions")
            .json(&json!({
                "kind": "chat",
                "model": "",
                "approvalPolicy": approval,
                "clientName": "test",
                "env": {
                    "HOME": self.root.path().join("home"),
                    "CANTER_HOME": self.app.home
                }
            }))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<SessionCreateResponse>()
            .await
            .unwrap()
            .session
    }

    async fn create_code(&self, cwd: &Path, approval: &str) -> SessionSnapshot {
        self.client
            .post("http://localhost/v1/sessions")
            .json(&json!({
                "kind": "code",
                "cwd": cwd,
                "model": "",
                "approvalPolicy": approval,
                "clientName": "test",
                "env": {
                    "HOME": self.root.path().join("home"),
                    "CANTER_HOME": self.app.home
                }
            }))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<SessionCreateResponse>()
            .await
            .unwrap()
            .session
    }

    async fn create_work(&self, cwd: &Path) -> SessionSnapshot {
        self.client
            .post("http://localhost/v1/sessions")
            .json(&json!({
                "kind": "work",
                "cwd": cwd,
                "model": "",
                "clientName": "test",
                "env": {
                    "HOME": self.root.path().join("home"),
                    "CANTER_HOME": self.app.home
                }
            }))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<SessionCreateResponse>()
            .await
            .unwrap()
            .session
    }

    async fn wait_status(&self, id: &str, expected: SessionStatus) -> SessionSnapshot {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let read: SessionReadResponse = self
                    .client
                    .get(format!("http://localhost/v1/sessions/{id}"))
                    .send()
                    .await
                    .unwrap()
                    .error_for_status()
                    .unwrap()
                    .json()
                    .await
                    .unwrap();
                if read.session.status == expected {
                    return read.session;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap()
    }

    async fn say(&self, id: &str, text: &str) -> SessionSnapshot {
        self.client
            .post(format!("http://localhost/v1/sessions/{id}/input"))
            .json(&json!({
                "input": [{"type": "text", "text": text}],
                "mode": "queue",
                "clientName": "test"
            }))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        self.wait_status(id, SessionStatus::Idle).await
    }

    async fn finish(self) {
        self.stop.cancel();
        self.app.stopped.cancel();
        let _ = self.server.await;
    }
}

fn tiny_png_data_url() -> String {
    // Valid 1x1 opaque red PNG.
    "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC".into()
}

#[tokio::test]
async fn chat_move_round_trip_with_uploads_images_readonly_and_continuous_seq() {
    let a = MoveServer::start(
        vec!["fake-model".into()],
        Duration::from_secs(600),
        session_move::MAX_BUNDLE_BYTES,
    )
    .await;
    let b = MoveServer::start(
        vec!["fake-model".into()],
        Duration::from_secs(600),
        session_move::MAX_BUNDLE_BYTES,
    )
    .await;

    // Info advertises `sessionMove` and `moveBundleMaxBytes`.
    let info_a: InfoResponse = a
        .client
        .get("http://localhost/v1/info")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        info_a
            .features
            .as_ref()
            .unwrap()
            .iter()
            .any(|f| f == "sessionMove")
    );
    assert_eq!(
        info_a.limits.unwrap().move_bundle_max_bytes,
        Some(session_move::MAX_BUNDLE_BYTES)
    );

    // Create a Chat session on A, chat, upload a file, send an inline image.
    let chat = a.create_chat("allowAll").await;
    let id = chat.id.clone();

    a.model.push_text("Hello from A");
    a.say(&id, "First message on Mac").await;

    let uploaded: SessionFile = a
        .client
        .post(format!(
            "http://localhost/v1/sessions/{id}/files?name=notes.txt"
        ))
        .body("important uploaded file contents")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let upload_rel = Path::new(&uploaded.path)
        .strip_prefix(a.app.upload_root.session_path(&id))
        .unwrap()
        .to_path_buf();

    a.model.push_text("Got your image");
    a.client
        .post(format!("http://localhost/v1/sessions/{id}/input"))
        .json(&json!({
            "input": [
                {"type": "text", "text": "Here is a picture"},
                {"type": "image", "url": tiny_png_data_url(), "name": "red.png"}
            ],
            "mode": "queue",
            "clientName": "test"
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    a.wait_status(&id, SessionStatus::Idle).await;

    // Precheck on A -> eligible.
    let check: SessionMoveCheckResponse = a
        .client
        .get(format!("http://localhost/v1/sessions/{id}/move/check"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(check.eligible);

    // Step 1: Prepare on A.
    let prepared: SessionMovePrepareResponse = a
        .client
        .post(format!("http://localhost/v1/sessions/{id}/move/prepare"))
        .json(&json!({"target": "5090"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(prepared.size_bytes > 0);

    // While moving, A shows `move: { state: "moving" }` in summary and rejects input.
    let read_moving: SessionReadResponse = a
        .client
        .get(format!("http://localhost/v1/sessions/{id}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        read_moving.session.move_state.as_ref().map(|m| m.state),
        Some(SessionMoveState::Moving)
    );
    let busy_input = a
        .client
        .post(format!("http://localhost/v1/sessions/{id}/input"))
        .json(
            &json!({"input":[{"type":"text","text":"blocked"}],"mode":"queue","clientName":"test"}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(busy_input.status(), StatusCode::CONFLICT);

    // Step 2: Download from A and Import to B (inactive).
    let bundle_bytes = a
        .client
        .get(format!(
            "http://localhost/v1/sessions/{id}/move/bundle/{}",
            prepared.move_id
        ))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(bundle_bytes.len() as u64, prepared.size_bytes);

    let imported: SessionMoveImportResponse = b
        .client
        .post("http://localhost/v1/sessions/move/import")
        .header(CONTENT_TYPE, "application/octet-stream")
        .header(CONTENT_LENGTH, bundle_bytes.len())
        .body(bundle_bytes)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(imported.session_id, id);
    assert!(!imported.move_back);

    // Before activate, B's session list does NOT show the staged session!
    let list_b_before: SessionListResponse = b
        .client
        .get("http://localhost/v1/sessions")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(list_b_before.data.is_empty());

    // Step 3: Confirm on A.
    let confirmed: SessionMoveConfirmResponse = a
        .client
        .post(format!("http://localhost/v1/sessions/{id}/move/confirm"))
        .json(&json!({"moveId": prepared.move_id, "target": "5090"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(confirmed.target, "5090");

    // Step 4: Activate on B.
    let activated: SessionMoveActivateResponse = b
        .client
        .post(format!("http://localhost/v1/sessions/{id}/move/activate"))
        .json(&json!({
            "importId": imported.import_id,
            "from": "Mac",
            "to": "5090",
            "tailEvents": confirmed.tail_events
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(activated.session.id, id);
    assert_eq!(activated.session.move_state, None);
    assert_eq!(activated.session.moved_from.as_deref(), Some("Mac"));
    assert_eq!(
        Path::new(&activated.session.settings.cwd),
        b.app.upload_root.sibling("chats").session_path(&id)
    );

    // Uploaded file arrived on B under B's upload root!
    let b_uploaded_path = b.app.upload_root.session_path(&id).join(&upload_rel);
    assert_eq!(
        fs::read_to_string(&b_uploaded_path).unwrap(),
        "important uploaded file contents"
    );

    // A's copy is now `movedOut` (`target: "5090"`) and rejects mutations with Conflict + reason=sessionMoved.
    let read_a: SessionReadResponse = a
        .client
        .get(format!("http://localhost/v1/sessions/{id}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        read_a.session.move_state,
        Some(SessionMove {
            state: SessionMoveState::MovedOut,
            target: Some("5090".into()),
        })
    );
    for (method, suffix, body) in [
        (
            "POST",
            "/input",
            json!({"input":[{"type":"text","text":"nope"}],"mode":"queue","clientName":"test"}),
        ),
        ("POST", "/resume", json!({})),
        (
            "POST",
            "/rewind",
            json!({"beforeTurnId":"t1","rewindFiles":false,"rewindConversation":true,"lastEventSeq":1}),
        ),
        ("POST", "/compact", json!({})),
        ("POST", "/goal", json!({"objective":"do things"})),
        ("POST", "/shellCommand", json!({"command":"echo hi"})),
    ] {
        let resp = a
            .client
            .request(
                method.parse().unwrap(),
                format!("http://localhost/v1/sessions/{id}{suffix}"),
            )
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT, "for {suffix}");
        let err: SessionMoveError = resp.json().await.unwrap();
        assert_eq!(err.code, ErrorCode::Conflict, "for {suffix}");
        assert_eq!(err.reason, Some(MoveReason::SessionMoved), "for {suffix}");
        assert!(
            err.message.contains("This session was moved to 5090."),
            "for {suffix}: {}",
            err.message
        );
    }

    // Forking the moved-out session on A is STILL allowed!
    let forked: SessionCreateResponse = a
        .client
        .post(format!("http://localhost/v1/sessions/{id}/fork"))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_ne!(forked.session.id, id);
    assert_eq!(forked.session.move_state, None);

    // Resume on B and continue chatting!
    let resumed_b: SessionResumeResponse = b
        .client
        .post(format!("http://localhost/v1/sessions/{id}/resume"))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(resumed_b.session.id, id);
    assert_eq!(resumed_b.session.turns.len(), 2);

    b.model.push_text("Continuing on 5090");
    let snap_b = b.say(&id, "Follow-up on 5090").await;
    assert_eq!(snap_b.turns.len(), 3);

    // Verify B's model received the migration notice AND previous history!
    let req_b = b.model.last_request().unwrap();
    let req_b_json = serde_json::to_string(&req_b.messages).unwrap();
    assert!(req_b_json.contains("First message on Mac"));
    assert!(req_b_json.contains("This session was moved from Mac to 5090"));

    // Now move BACK from B -> A!
    let prep_back: SessionMovePrepareResponse = b
        .client
        .post(format!("http://localhost/v1/sessions/{id}/move/prepare"))
        .json(&json!({"target": "Mac"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let bundle_back = b
        .client
        .get(format!(
            "http://localhost/v1/sessions/{id}/move/bundle/{}",
            prep_back.move_id
        ))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let import_back: SessionMoveImportResponse = a
        .client
        .post("http://localhost/v1/sessions/move/import")
        .header(CONTENT_TYPE, "application/octet-stream")
        .header(CONTENT_LENGTH, bundle_back.len())
        .body(bundle_back)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(import_back.move_back);
    assert_eq!(import_back.session_id, id);

    let conf_back: SessionMoveConfirmResponse = b
        .client
        .post(format!("http://localhost/v1/sessions/{id}/move/confirm"))
        .json(&json!({"moveId": prep_back.move_id, "target": "Mac"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();

    let act_back: SessionMoveActivateResponse = a
        .client
        .post(format!("http://localhost/v1/sessions/{id}/move/activate"))
        .json(&json!({
            "importId": import_back.import_id,
            "from": "5090",
            "to": "Mac",
            "tailEvents": conf_back.tail_events
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(act_back.session.id, id);
    assert_eq!(act_back.session.move_state, None);
    assert_eq!(act_back.session.moved_from.as_deref(), Some("5090"));
    assert_eq!(act_back.session.turns.len(), 3);

    // Event sequence on A is strictly continuous 1..=N!
    let events_a = a.app.store.events_after(&id, 0).unwrap();
    for (idx, event) in events_a.iter().enumerate() {
        assert_eq!(event.seq, (idx + 1) as u64);
    }
    assert_eq!(events_a.last().unwrap().seq, act_back.event_seq);

    // No backup directories left behind in A's sessions dir!
    for entry in fs::read_dir(a.app.home.join("sessions")).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(
            !name.starts_with(".move-backup-"),
            "leftover backup: {name}"
        );
    }

    // Resume on A and send a 4th turn!
    a.client
        .post(format!("http://localhost/v1/sessions/{id}/resume"))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    a.model.push_text("Welcome back to Mac");
    let snap_a_back = a.say(&id, "Back on Mac now").await;
    assert_eq!(snap_a_back.turns.len(), 4);

    // B's copy is now movedOut and can be trashed via the existing trash endpoint.
    let read_b: SessionReadResponse = b
        .client
        .get(format!("http://localhost/v1/sessions/{id}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        read_b.session.move_state,
        Some(SessionMove {
            state: SessionMoveState::MovedOut,
            target: Some("Mac".into()),
        })
    );
    let trash_resp = b
        .client
        .post(format!("http://localhost/v1/sessions/{id}/trash"))
        .send()
        .await
        .unwrap();
    assert_eq!(trash_resp.status(), StatusCode::NO_CONTENT);

    a.finish().await;
    b.finish().await;
}

#[tokio::test]
async fn move_precheck_reports_all_ineligible_reasons() {
    let server = MoveServer::start(
        vec!["fake-model".into()],
        Duration::from_secs(600),
        session_move::MAX_BUNDLE_BYTES,
    )
    .await;
    let work_dir = server.root.path().join("project");
    fs::create_dir_all(&work_dir).unwrap();

    // 1. Code session outside a Git repository -> gitUnsupported
    let code = server.create_code(&work_dir, "allowAll").await;
    let check: SessionMoveCheckResponse = server
        .client
        .get(format!(
            "http://localhost/v1/sessions/{}/move/check",
            code.id
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!check.eligible);
    assert_eq!(check.reason, Some(MoveReason::GitUnsupported));

    // 2. Idle Work session in a regular folder is eligible
    let work = server.create_work(&work_dir).await;
    let check: SessionMoveCheckResponse = server
        .client
        .get(format!(
            "http://localhost/v1/sessions/{}/move/check",
            work.id
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(check.eligible);
    assert_eq!(check.reason, None);

    // 3. Busy Chat session -> busy
    let chat = server.create_chat("allowAll").await;
    let gate = Arc::new(Notify::new());
    server.model.push_hold(gate.clone());
    server
        .client
        .post(format!("http://localhost/v1/sessions/{}/input", chat.id))
        .json(&json!({"input":[{"type":"text","text":"hold"}],"mode":"queue","clientName":"test"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    server.wait_status(&chat.id, SessionStatus::Working).await;
    let check: SessionMoveCheckResponse = server
        .client
        .get(format!(
            "http://localhost/v1/sessions/{}/move/check",
            chat.id
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!check.eligible);
    assert_eq!(check.reason, Some(MoveReason::Busy));
    gate.notify_one();
    server.wait_status(&chat.id, SessionStatus::Idle).await;

    // 4. Pending request (ask_user in Chat) -> pendingRequest
    server.model.push_tool_calls(vec![ToolCall {
        id: "ask-1".into(),
        name: "ask_user".into(),
        arguments: json!({
            "question": "Proceed?",
            "options": [
                {"label": "Yes", "description": "Continue"},
                {"label": "No", "description": "Stop"}
            ]
        })
        .to_string(),
    }]);
    server.model.push_text("Done");
    server
        .client
        .post(format!("http://localhost/v1/sessions/{}/input", chat.id))
        .json(
            &json!({"input":[{"type":"text","text":"ask me"}],"mode":"queue","clientName":"test"}),
        )
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let waiting = server
        .wait_status(&chat.id, SessionStatus::WaitingApproval)
        .await;
    let check: SessionMoveCheckResponse = server
        .client
        .get(format!(
            "http://localhost/v1/sessions/{}/move/check",
            chat.id
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!check.eligible);
    assert_eq!(check.reason, Some(MoveReason::PendingRequest));
    let req_id = waiting.pending_requests[0].id.clone();
    server
        .client
        .post(format!(
            "http://localhost/v1/sessions/{}/requests/{req_id}",
            chat.id
        ))
        .json(&json!({"answer": {"type": "option", "label": "Yes"}, "clientName": "test"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    server.wait_status(&chat.id, SessionStatus::Idle).await;

    // 5. Running background command -> backgroundCommands (with list)
    server.model.push_tool_calls(vec![ToolCall {
        id: "bg-1".into(),
        name: "shell".into(),
        arguments: json!({"command": "sleep 30", "background": true}).to_string(),
    }]);
    server.model.push_text("Started background sleep");
    server.say(&code.id, "run background").await;
    let check: SessionMoveCheckResponse = server
        .client
        .get(format!(
            "http://localhost/v1/sessions/{}/move/check",
            code.id
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!check.eligible);
    assert_eq!(check.reason, Some(MoveReason::BackgroundCommands));
    assert!(!check.background_commands.is_empty());
    // Stop background commands and confirm precheck advances past backgroundCommands.
    server
        .client
        .post(format!(
            "http://localhost/v1/sessions/{}/backgroundCommands/stop",
            code.id
        ))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    // 6. Running sub-agent -> subagentsRunning
    let child_gate = Arc::new(Notify::new());
    server.model.push_hold(child_gate.clone());
    let child = server
        .app
        .spawn_agent(code.id.clone(), "investigate".into())
        .await
        .unwrap();
    server
        .wait_status(&child.session.id, SessionStatus::Working)
        .await;
    let check: SessionMoveCheckResponse = server
        .client
        .get(format!(
            "http://localhost/v1/sessions/{}/move/check",
            code.id
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!check.eligible);
    assert_eq!(check.reason, Some(MoveReason::SubagentsRunning));
    child_gate.notify_one();
    server
        .wait_status(&child.session.id, SessionStatus::Idle)
        .await;

    server.finish().await;
}

#[tokio::test]
async fn move_failures_cleanup_reclaim_model_override_and_ttl_expiry() {
    // 1. Prepare fails with tooLarge -> cleans up temp file, A stays usable.
    let small = MoveServer::start(vec!["model-a".into()], Duration::from_secs(600), 32).await;
    let chat = small.create_chat("allowAll").await;
    let resp = small
        .client
        .post(format!(
            "http://localhost/v1/sessions/{}/move/prepare",
            chat.id
        ))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let err: SessionMoveError = resp.json().await.unwrap();
    assert_eq!(err.reason, Some(MoveReason::TooLarge));
    let read: SessionReadResponse = small
        .client
        .get(format!("http://localhost/v1/sessions/{}", chat.id))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(read.session.move_state, None);
    let staging_empty = !small.app.home.join("move-staging").exists()
        || fs::read_dir(small.app.home.join("move-staging"))
            .unwrap()
            .count()
            == 0;
    assert!(staging_empty);
    small.finish().await;

    // 2. Model unavailable on B -> returns availableModels, cancel on A unfreezes A,
    //    then retry with `?model=model-b` succeeds!
    let a = MoveServer::start(
        vec!["model-a".into()],
        Duration::from_secs(600),
        session_move::MAX_BUNDLE_BYTES,
    )
    .await;
    let b = MoveServer::start(
        vec!["model-b".into()],
        Duration::from_secs(600),
        session_move::MAX_BUNDLE_BYTES,
    )
    .await;
    let chat = a.create_chat("allowAll").await;
    let id = chat.id.clone();

    let prep: SessionMovePrepareResponse = a
        .client
        .post(format!("http://localhost/v1/sessions/{id}/move/prepare"))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let bytes = a
        .client
        .get(format!(
            "http://localhost/v1/sessions/{id}/move/bundle/{}",
            prep.move_id
        ))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();

    // Import without model override fails with modelUnavailable + availableModels.
    let resp = b
        .client
        .post("http://localhost/v1/sessions/move/import")
        .header(CONTENT_TYPE, "application/octet-stream")
        .header(CONTENT_LENGTH, bytes.len())
        .body(bytes.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let err: SessionMoveError = resp.json().await.unwrap();
    assert_eq!(err.reason, Some(MoveReason::ModelUnavailable));
    assert_eq!(err.available_models, vec!["model-b".to_owned()]);
    assert_eq!(
        fs::read_dir(b.app.home.join("move-staging"))
            .unwrap()
            .count(),
        0
    );

    // Cancel on A unfreezes A cleanly.
    a.client
        .post(format!("http://localhost/v1/sessions/{id}/move/cancel"))
        .json(&json!({"moveId": prep.move_id}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let read_a: SessionReadResponse = a
        .client
        .get(format!("http://localhost/v1/sessions/{id}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(read_a.session.move_state, None);

    // Re-prepare, import with `?model=model-b`, then simulate confirm failure -> import_cancel.
    let prep2: SessionMovePrepareResponse = a
        .client
        .post(format!("http://localhost/v1/sessions/{id}/move/prepare"))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let bytes2 = a
        .client
        .get(format!(
            "http://localhost/v1/sessions/{id}/move/bundle/{}",
            prep2.move_id
        ))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let imp2: SessionMoveImportResponse = b
        .client
        .post("http://localhost/v1/sessions/move/import?model=model-b")
        .header(CONTENT_TYPE, "application/octet-stream")
        .header(CONTENT_LENGTH, bytes2.len())
        .body(bytes2.clone())
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(imp2.model, "model-b");
    b.client
        .post(format!(
            "http://localhost/v1/sessions/move/import/{}/cancel",
            imp2.import_id
        ))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(
        fs::read_dir(b.app.home.join("move-staging"))
            .unwrap()
            .count(),
        0
    );

    // Confirm on A, then reclaim on A (simulating activate failure on B).
    a.client
        .post(format!("http://localhost/v1/sessions/{id}/move/confirm"))
        .json(&json!({"moveId": prep2.move_id, "target": "5090"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    a.client
        .post(format!("http://localhost/v1/sessions/{id}/move/reclaim"))
        .json(&json!({"moveId": prep2.move_id}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    // Session on A can be resumed and chatted again after reclaim!
    a.client
        .post(format!("http://localhost/v1/sessions/{id}/resume"))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    a.model.push_text("Alive after reclaim");
    let snap = a.say(&id, "Still here").await;
    assert_eq!(snap.move_state, None);
    assert_eq!(snap.turns.len(), 1);

    a.finish().await;
    b.finish().await;

    // 3. TTL expiry automatically unfreezes A and cleans up temp bundle & staged import.
    let exp_a = MoveServer::start(
        vec!["model-x".into()],
        Duration::from_millis(40),
        session_move::MAX_BUNDLE_BYTES,
    )
    .await;
    let exp_b = MoveServer::start(
        vec!["model-x".into()],
        Duration::from_millis(40),
        session_move::MAX_BUNDLE_BYTES,
    )
    .await;
    let chat = exp_a.create_chat("allowAll").await;
    let prep: SessionMovePrepareResponse = exp_a
        .client
        .post(format!(
            "http://localhost/v1/sessions/{}/move/prepare",
            chat.id
        ))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let bytes = exp_a
        .client
        .get(format!(
            "http://localhost/v1/sessions/{}/move/bundle/{}",
            chat.id, prep.move_id
        ))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let _imp: SessionMoveImportResponse = exp_b
        .client
        .post("http://localhost/v1/sessions/move/import")
        .header(CONTENT_TYPE, "application/octet-stream")
        .header(CONTENT_LENGTH, bytes.len())
        .body(bytes)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    // Trigger expiry check via read/list.
    let read_a: SessionReadResponse = exp_a
        .client
        .get(format!("http://localhost/v1/sessions/{}", chat.id))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(read_a.session.move_state, None);
    assert_eq!(
        fs::read_dir(exp_a.app.home.join("move-staging"))
            .unwrap()
            .count(),
        0
    );
    exp_b.app.moves.expire_stale(&exp_b.app).await;
    assert_eq!(
        fs::read_dir(exp_b.app.home.join("move-staging"))
            .unwrap()
            .count(),
        0
    );

    exp_a.finish().await;
    exp_b.finish().await;
}

#[tokio::test]
async fn rework_1_import_cancel_rejects_already_activated_including_after_restart() {
    let a = MoveServer::start(
        vec!["fake-model".into()],
        Duration::from_secs(600),
        session_move::MAX_BUNDLE_BYTES,
    )
    .await;
    let b = MoveServer::start(
        vec!["fake-model".into()],
        Duration::from_secs(600),
        session_move::MAX_BUNDLE_BYTES,
    )
    .await;

    let chat = a.create_chat("allowAll").await;
    let id = chat.id.clone();

    let prep: SessionMovePrepareResponse = a
        .client
        .post(format!("http://localhost/v1/sessions/{id}/move/prepare"))
        .json(&json!({"target": "5090"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let bytes = a
        .client
        .get(format!(
            "http://localhost/v1/sessions/{id}/move/bundle/{}",
            prep.move_id
        ))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let imp: SessionMoveImportResponse = b
        .client
        .post("http://localhost/v1/sessions/move/import")
        .header(CONTENT_TYPE, "application/octet-stream")
        .header(CONTENT_LENGTH, bytes.len())
        .body(bytes)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let conf: SessionMoveConfirmResponse = a
        .client
        .post(format!("http://localhost/v1/sessions/{id}/move/confirm"))
        .json(&json!({"moveId": prep.move_id, "target": "5090"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let _act: SessionMoveActivateResponse = b
        .client
        .post(format!("http://localhost/v1/sessions/{id}/move/activate"))
        .json(&json!({
            "importId": imp.import_id,
            "from": "Mac",
            "to": "5090",
            "tailEvents": conf.tail_events
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();

    // Cancelling an already-activated import must return Conflict (not 200 OK).
    let cancel_after = b
        .client
        .post(format!(
            "http://localhost/v1/sessions/move/import/{}/cancel",
            imp.import_id
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(cancel_after.status(), StatusCode::CONFLICT);

    // Even after B restarts (in-memory move state cleared), cancelling must still fail
    // based on disk state (never return 200 OK).
    let b_home = b.root.path().join("home");
    let b_state = b.app.home.clone();
    b.finish().await;
    let b_restarted_app = Arc::new(App {
        remote: None,
        instance: crate::new_id(),
        session_environment: crate::session_environment::SessionEnvironment::for_test(&b_home),
        reload: None,
        mcp: Default::default(),
        lsp: canter_tools::lsp::LspService::new(Default::default()).unwrap(),
        upload_root: session_files::UploadRoot::beside(&b_state),
        home: b_state.clone(),
        store: Arc::new(Store::new(b_state.join("sessions")).unwrap()),
        model: Arc::new(ScriptedModel::default()),
        default_model: "fake-model".into(),
        models: vec!["fake-model".into()],
        options: CoreOptions {
            image_models: vec!["fake-model".into()],
            request_time: || 1_700_000_000_000,
            ..Default::default()
        },
        sessions: Default::default(),
        session_locks: Default::default(),
        registry_changed: Default::default(),
        managed: Default::default(),
        schedules: Default::default(),
        moves: session_move::MoveManager::default(),
        pauses: Default::default(),
        draining: Default::default(),
        stopped: CancellationToken::new(),
    });
    let restart_sock = b_state.join("restarted.sock");
    let listener = tokio::net::UnixListener::bind(&restart_sock).unwrap();
    let stop2 = CancellationToken::new();
    let shutdown2 = stop2.clone();
    let server2 = tokio::spawn(async move {
        axum::serve(listener, router(b_restarted_app))
            .with_graceful_shutdown(shutdown2.cancelled_owned())
            .await
            .unwrap();
    });
    let client2 = reqwest::Client::builder()
        .no_proxy()
        .unix_socket(restart_sock)
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let cancel_after_restart = client2
        .post(format!(
            "http://localhost/v1/sessions/move/import/{}/cancel",
            imp.import_id
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(cancel_after_restart.status(), StatusCode::CONFLICT);
    stop2.cancel();
    let _ = server2.await;
    a.finish().await;
}

#[tokio::test]
async fn rework_3_move_back_preserves_emitted_seqs_for_incremental_cursor() {
    let a = MoveServer::start(
        vec!["fake-model".into()],
        Duration::from_secs(600),
        session_move::MAX_BUNDLE_BYTES,
    )
    .await;
    let b = MoveServer::start(
        vec!["fake-model".into()],
        Duration::from_secs(600),
        session_move::MAX_BUNDLE_BYTES,
    )
    .await;

    let chat = a.create_chat("allowAll").await;
    let id = chat.id.clone();
    a.model.push_text("Reply on A");
    a.say(&id, "Hello on A").await;

    // Move A -> B.
    let prep1: SessionMovePrepareResponse = a
        .client
        .post(format!("http://localhost/v1/sessions/{id}/move/prepare"))
        .json(&json!({"target": "5090"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let bytes1 = a
        .client
        .get(format!(
            "http://localhost/v1/sessions/{id}/move/bundle/{}",
            prep1.move_id
        ))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let imp1: SessionMoveImportResponse = b
        .client
        .post("http://localhost/v1/sessions/move/import")
        .header(CONTENT_TYPE, "application/octet-stream")
        .header(CONTENT_LENGTH, bytes1.len())
        .body(bytes1)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let conf1: serde_json::Value = a
        .client
        .post(format!("http://localhost/v1/sessions/{id}/move/confirm"))
        .json(&json!({"moveId": prep1.move_id, "target": "5090"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();

    // Capture what a client connected to A already saw right after A moved out.
    let a_events_at_move_out = a.app.store.events_after(&id, 0).unwrap();
    let cursor_after_move_out = a_events_at_move_out.last().unwrap().seq;
    let mut cached_client_snapshot = SessionSnapshot::empty(&id);
    for event in &a_events_at_move_out {
        apply_event_mut(&mut cached_client_snapshot, event).unwrap();
    }
    assert_eq!(
        cached_client_snapshot.move_state,
        Some(SessionMove {
            state: SessionMoveState::MovedOut,
            target: Some("5090".into()),
        })
    );

    // Activate on B (forwarding tailEvents if present).
    let mut act1_body = json!({"importId": imp1.import_id, "from": "Mac", "to": "5090"});
    if let Some(tail) = conf1.get("tailEvents") {
        act1_body["tailEvents"] = tail.clone();
    }
    let _act1: SessionMoveActivateResponse = b
        .client
        .post(format!("http://localhost/v1/sessions/{id}/move/activate"))
        .json(&act1_body)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();

    // Resume on B and chat 1 turn.
    b.client
        .post(format!("http://localhost/v1/sessions/{id}/resume"))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    b.model.push_text("Reply on B");
    b.say(&id, "Hello on B").await;

    // Move BACK B -> A.
    let prep2: SessionMovePrepareResponse = b
        .client
        .post(format!("http://localhost/v1/sessions/{id}/move/prepare"))
        .json(&json!({"target": "Mac"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let bytes2 = b
        .client
        .get(format!(
            "http://localhost/v1/sessions/{id}/move/bundle/{}",
            prep2.move_id
        ))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let imp2: SessionMoveImportResponse = a
        .client
        .post("http://localhost/v1/sessions/move/import")
        .header(CONTENT_TYPE, "application/octet-stream")
        .header(CONTENT_LENGTH, bytes2.len())
        .body(bytes2)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(imp2.move_back);
    let conf2: serde_json::Value = b
        .client
        .post(format!("http://localhost/v1/sessions/{id}/move/confirm"))
        .json(&json!({"moveId": prep2.move_id, "target": "Mac"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let mut act2_body = json!({"importId": imp2.import_id, "from": "5090", "to": "Mac"});
    if let Some(tail) = conf2.get("tailEvents") {
        act2_body["tailEvents"] = tail.clone();
    }
    let _act2: SessionMoveActivateResponse = a
        .client
        .post(format!("http://localhost/v1/sessions/{id}/move/activate"))
        .json(&act2_body)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();

    // 1. Events 1..=cursor_after_move_out on A must be completely unchanged (never rewritten).
    let a_events_after_return = a.app.store.events_after(&id, 0).unwrap();
    assert!(a_events_after_return.len() > a_events_at_move_out.len());
    assert_eq!(
        &a_events_after_return[..a_events_at_move_out.len()],
        &a_events_at_move_out[..],
        "already-emitted events on A must never be rewritten on move-back"
    );

    // 2. Replaying only events AFTER cursor_after_move_out onto the client's cached snapshot
    // must match A's full snapshot identically.
    let incremental_events = a
        .app
        .store
        .events_after(&id, cursor_after_move_out)
        .unwrap();
    for event in &incremental_events {
        apply_event_mut(&mut cached_client_snapshot, event).unwrap();
    }
    let full_a: SessionReadResponse = a
        .client
        .get(format!("http://localhost/v1/sessions/{id}"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cached_client_snapshot.move_state, None);
    assert_eq!(cached_client_snapshot.moved_from.as_deref(), Some("5090"));
    assert_eq!(
        cached_client_snapshot.last_event_seq,
        full_a.session.last_event_seq
    );
    assert_eq!(cached_client_snapshot.turns, full_a.session.turns);
    assert_eq!(cached_client_snapshot.settings, full_a.session.settings);
    assert_eq!(cached_client_snapshot.status, full_a.session.status);

    a.finish().await;
    b.finish().await;
}

#[tokio::test]
async fn rework_7_uploads_rejected_while_moving_and_moved_out() {
    let a = MoveServer::start(
        vec!["fake-model".into()],
        Duration::from_secs(600),
        session_move::MAX_BUNDLE_BYTES,
    )
    .await;
    let chat = a.create_chat("allowAll").await;
    let id = chat.id.clone();

    let prep: SessionMovePrepareResponse = a
        .client
        .post(format!("http://localhost/v1/sessions/{id}/move/prepare"))
        .json(&json!({"target": "5090"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();

    // While session is moving (and still open in memory), new upload must be rejected.
    let moving_upload = a
        .client
        .post(format!(
            "http://localhost/v1/sessions/{id}/files?name=late.txt"
        ))
        .body("late bytes")
        .send()
        .await
        .unwrap();
    assert_eq!(
        moving_upload.status(),
        StatusCode::CONFLICT,
        "uploads must be rejected while session is moving"
    );

    // Confirm move -> session becomes movedOut. Upload must still be rejected with sessionMoved.
    let _conf: SessionMoveConfirmResponse = a
        .client
        .post(format!("http://localhost/v1/sessions/{id}/move/confirm"))
        .json(&json!({"moveId": prep.move_id, "target": "5090"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let moved_upload = a
        .client
        .post(format!(
            "http://localhost/v1/sessions/{id}/files?name=after.txt"
        ))
        .body("after bytes")
        .send()
        .await
        .unwrap();
    assert_eq!(moved_upload.status(), StatusCode::CONFLICT);
    let err: SessionMoveError = moved_upload.json().await.unwrap();
    assert_eq!(err.reason, Some(MoveReason::SessionMoved));

    a.finish().await;
}

#[tokio::test]
async fn rework_9_import_and_activate_reject_when_target_trash_has_same_id() {
    let a = MoveServer::start(
        vec!["fake-model".into()],
        Duration::from_secs(600),
        session_move::MAX_BUNDLE_BYTES,
    )
    .await;
    let b = MoveServer::start(
        vec!["fake-model".into()],
        Duration::from_secs(600),
        session_move::MAX_BUNDLE_BYTES,
    )
    .await;

    let chat = a.create_chat("allowAll").await;
    let id = chat.id.clone();
    let uploaded: SessionFile = a
        .client
        .post(format!(
            "http://localhost/v1/sessions/{id}/files?name=keep.txt"
        ))
        .body("precious trash file")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();

    // Move A -> B.
    let prep1: SessionMovePrepareResponse = a
        .client
        .post(format!("http://localhost/v1/sessions/{id}/move/prepare"))
        .json(&json!({"target": "5090"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let bytes1 = a
        .client
        .get(format!(
            "http://localhost/v1/sessions/{id}/move/bundle/{}",
            prep1.move_id
        ))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let imp1: SessionMoveImportResponse = b
        .client
        .post("http://localhost/v1/sessions/move/import")
        .header(CONTENT_TYPE, "application/octet-stream")
        .header(CONTENT_LENGTH, bytes1.len())
        .body(bytes1)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let conf1: SessionMoveConfirmResponse = a
        .client
        .post(format!("http://localhost/v1/sessions/{id}/move/confirm"))
        .json(&json!({"moveId": prep1.move_id, "target": "5090"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let _act1: SessionMoveActivateResponse = b
        .client
        .post(format!("http://localhost/v1/sessions/{id}/move/activate"))
        .json(&json!({
            "importId": imp1.import_id,
            "from": "Mac",
            "to": "5090",
            "tailEvents": conf1.tail_events
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();

    // Trash the frozen copy on A.
    let trash_resp = a
        .client
        .post(format!("http://localhost/v1/sessions/{id}/trash"))
        .send()
        .await
        .unwrap();
    assert_eq!(trash_resp.status(), StatusCode::NO_CONTENT);
    assert!(a.app.home.join("trash").join(&id).is_dir());

    // Now try to move B -> A: import on A must reject with SessionExists and keep trash untouched!
    let prep2: SessionMovePrepareResponse = b
        .client
        .post(format!("http://localhost/v1/sessions/{id}/move/prepare"))
        .json(&json!({"target": "Mac"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let bytes2 = b
        .client
        .get(format!(
            "http://localhost/v1/sessions/{id}/move/bundle/{}",
            prep2.move_id
        ))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let imp2_resp = a
        .client
        .post("http://localhost/v1/sessions/move/import")
        .header(CONTENT_TYPE, "application/octet-stream")
        .header(CONTENT_LENGTH, bytes2.len())
        .body(bytes2.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(
        imp2_resp.status(),
        StatusCode::CONFLICT,
        "import must reject when target trash has the same session ID"
    );
    let imp2_err: SessionMoveError = imp2_resp.json().await.unwrap();
    assert_eq!(imp2_err.reason, Some(MoveReason::SessionExists));
    assert!(a.app.home.join("trash").join(&id).is_dir());
    assert_eq!(
        fs::read_to_string(&uploaded.path).unwrap(),
        "precious trash file"
    );

    // Also test activate rejecting if a matching ID appears in target trash between import and activate.
    fs::remove_dir_all(a.app.home.join("trash").join(&id)).unwrap();
    let imp3: SessionMoveImportResponse = a
        .client
        .post("http://localhost/v1/sessions/move/import")
        .header(CONTENT_TYPE, "application/octet-stream")
        .header(CONTENT_LENGTH, bytes2.len())
        .body(bytes2)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let conf2: SessionMoveConfirmResponse = b
        .client
        .post(format!("http://localhost/v1/sessions/{id}/move/confirm"))
        .json(&json!({"moveId": prep2.move_id, "target": "Mac"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    fs::create_dir_all(a.app.home.join("trash").join(&id)).unwrap();
    let act3_resp = a
        .client
        .post(format!("http://localhost/v1/sessions/{id}/move/activate"))
        .json(&json!({
            "importId": imp3.import_id,
            "from": "5090",
            "to": "Mac",
            "tailEvents": conf2.tail_events
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(act3_resp.status(), StatusCode::CONFLICT);
    let act3_err: SessionMoveError = act3_resp.json().await.unwrap();
    assert_eq!(act3_err.reason, Some(MoveReason::SessionExists));
    assert!(a.app.home.join("trash").join(&id).is_dir());

    a.finish().await;
    b.finish().await;
}

#[tokio::test]
async fn rework_13_first_resume_after_move_preserves_source_sandbox_and_respects_yolo() {
    // Source A defaults to sandbox=true; target B defaults to sandbox=false.
    let a = MoveServer::start_with_sandbox(
        vec!["fake-model".into()],
        Duration::from_secs(600),
        session_move::MAX_BUNDLE_BYTES,
        true,
    )
    .await;
    let b = MoveServer::start_with_sandbox(
        vec!["fake-model".into()],
        Duration::from_secs(600),
        session_move::MAX_BUNDLE_BYTES,
        false,
    )
    .await;

    // 1. Source sandbox=true -> moved to target (default sandbox=false) -> first resume keeps sandbox=true.
    let chat1 = a.create_chat("allowAll").await;
    assert_eq!(chat1.settings.sandbox_enabled, Some(true));
    let id1 = chat1.id.clone();

    let prep1: SessionMovePrepareResponse = a
        .client
        .post(format!("http://localhost/v1/sessions/{id1}/move/prepare"))
        .json(&json!({"target": "5090"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let bytes1 = a
        .client
        .get(format!(
            "http://localhost/v1/sessions/{id1}/move/bundle/{}",
            prep1.move_id
        ))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let imp1: SessionMoveImportResponse = b
        .client
        .post("http://localhost/v1/sessions/move/import")
        .header(CONTENT_TYPE, "application/octet-stream")
        .header(CONTENT_LENGTH, bytes1.len())
        .body(bytes1)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let conf1: SessionMoveConfirmResponse = a
        .client
        .post(format!("http://localhost/v1/sessions/{id1}/move/confirm"))
        .json(&json!({"moveId": prep1.move_id, "target": "5090"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let _act1: SessionMoveActivateResponse = b
        .client
        .post(format!("http://localhost/v1/sessions/{id1}/move/activate"))
        .json(&json!({
            "importId": imp1.import_id,
            "from": "Mac",
            "to": "5090",
            "tailEvents": conf1.tail_events
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();

    let resumed1: SessionResumeResponse = b
        .client
        .post(format!("http://localhost/v1/sessions/{id1}/resume"))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        resumed1.session.settings.sandbox_enabled,
        Some(true),
        "first resume of moved-in session must preserve source sandbox=true even when target defaults to false"
    );

    // 2. Explicit sandboxDisabled=true (--yolo) on target still overrides moved sandbox=true.
    let chat2 = a.create_chat("allowAll").await;
    let id2 = chat2.id.clone();
    let prep2: SessionMovePrepareResponse = a
        .client
        .post(format!("http://localhost/v1/sessions/{id2}/move/prepare"))
        .json(&json!({"target": "5090"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let bytes2 = a
        .client
        .get(format!(
            "http://localhost/v1/sessions/{id2}/move/bundle/{}",
            prep2.move_id
        ))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let imp2: SessionMoveImportResponse = b
        .client
        .post("http://localhost/v1/sessions/move/import")
        .header(CONTENT_TYPE, "application/octet-stream")
        .header(CONTENT_LENGTH, bytes2.len())
        .body(bytes2)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let conf2: SessionMoveConfirmResponse = a
        .client
        .post(format!("http://localhost/v1/sessions/{id2}/move/confirm"))
        .json(&json!({"moveId": prep2.move_id, "target": "5090"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let _act2: SessionMoveActivateResponse = b
        .client
        .post(format!("http://localhost/v1/sessions/{id2}/move/activate"))
        .json(&json!({
            "importId": imp2.import_id,
            "from": "Mac",
            "to": "5090",
            "tailEvents": conf2.tail_events
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let resumed2: SessionResumeResponse = b
        .client
        .post(format!("http://localhost/v1/sessions/{id2}/resume"))
        .json(&json!({"sandboxDisabled": true}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(resumed2.session.settings.sandbox_enabled, Some(false));

    // 3. Reverse direction: source B (sandbox=false) -> target A (default sandbox=true) -> first resume keeps false.
    let chat3 = b.create_chat("allowAll").await;
    assert_eq!(chat3.settings.sandbox_enabled, Some(false));
    let id3 = chat3.id.clone();
    let prep3: SessionMovePrepareResponse = b
        .client
        .post(format!("http://localhost/v1/sessions/{id3}/move/prepare"))
        .json(&json!({"target": "Mac"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let bytes3 = b
        .client
        .get(format!(
            "http://localhost/v1/sessions/{id3}/move/bundle/{}",
            prep3.move_id
        ))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let imp3: SessionMoveImportResponse = a
        .client
        .post("http://localhost/v1/sessions/move/import")
        .header(CONTENT_TYPE, "application/octet-stream")
        .header(CONTENT_LENGTH, bytes3.len())
        .body(bytes3)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let conf3: SessionMoveConfirmResponse = b
        .client
        .post(format!("http://localhost/v1/sessions/{id3}/move/confirm"))
        .json(&json!({"moveId": prep3.move_id, "target": "Mac"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let _act3: SessionMoveActivateResponse = a
        .client
        .post(format!("http://localhost/v1/sessions/{id3}/move/activate"))
        .json(&json!({
            "importId": imp3.import_id,
            "from": "5090",
            "to": "Mac",
            "tailEvents": conf3.tail_events
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let resumed3: SessionResumeResponse = a
        .client
        .post(format!("http://localhost/v1/sessions/{id3}/resume"))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(resumed3.session.settings.sandbox_enabled, Some(false));

    a.finish().await;
    b.finish().await;
}

#[tokio::test]
async fn rework_5_cancelled_prepare_request_expires_and_unfreezes() {
    let a = MoveServer::start(
        vec!["fake-model".into()],
        Duration::from_millis(60),
        session_move::MAX_BUNDLE_BYTES,
    )
    .await;
    let chat = a.create_chat("allowAll").await;
    let id = chat.id.clone();

    let pause = a.app.pauses.block(&id, "move_prepare_pack");
    let client = a.client.clone();
    let url = format!("http://localhost/v1/sessions/{id}/move/prepare");
    let prepare_req = tokio::spawn(async move {
        let _ = client
            .post(url)
            .json(&json!({"target": "5090"}))
            .send()
            .await;
    });

    pause.reached().await;
    // Simulate client disconnecting while prepare is still packing (before exports is finalized).
    prepare_req.abort();
    let _ = prepare_req.await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    drop(pause);

    // Wait longer than TTL (60ms): session MUST expire out of `moving` and accept input again!
    tokio::time::sleep(Duration::from_millis(120)).await;
    let read: SessionReadResponse = a
        .client
        .get(format!("http://localhost/v1/sessions/{id}"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        read.session.move_state, None,
        "cancelled prepare must still expire and unfreeze the session"
    );

    a.model.push_text("Still usable");
    let after = a.say(&id, "Hello after cancelled prepare").await;
    assert_eq!(after.turns.len(), 1);

    a.finish().await;
}

#[tokio::test]
async fn rework2_1_import_cancel_conflicts_while_activate_is_installing() {
    let a = MoveServer::start(
        vec!["fake-model".into()],
        Duration::from_secs(600),
        session_move::MAX_BUNDLE_BYTES,
    )
    .await;
    let b = MoveServer::start(
        vec!["fake-model".into()],
        Duration::from_secs(600),
        session_move::MAX_BUNDLE_BYTES,
    )
    .await;

    let chat = a.create_chat("allowAll").await;
    let id = chat.id.clone();

    let prep: SessionMovePrepareResponse = a
        .client
        .post(format!("http://localhost/v1/sessions/{id}/move/prepare"))
        .json(&json!({"target": "5090"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let bytes = a
        .client
        .get(format!(
            "http://localhost/v1/sessions/{id}/move/bundle/{}",
            prep.move_id
        ))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let imp: SessionMoveImportResponse = b
        .client
        .post("http://localhost/v1/sessions/move/import")
        .header(CONTENT_TYPE, "application/octet-stream")
        .header(CONTENT_LENGTH, bytes.len())
        .body(bytes)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let conf: SessionMoveConfirmResponse = a
        .client
        .post(format!("http://localhost/v1/sessions/{id}/move/confirm"))
        .json(&json!({"moveId": prep.move_id, "target": "5090"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();

    // Pause activate AFTER install committed on disk and BEFORE imports.remove.
    let pause = b.app.pauses.block(&id, "move_activate_install");
    let b_client = b.client.clone();
    let id_act = id.clone();
    let imp_id = imp.import_id.clone();
    let tail = conf.tail_events.clone();
    let act_task = tokio::spawn(async move {
        b_client
            .post(format!(
                "http://localhost/v1/sessions/{id_act}/move/activate"
            ))
            .json(&json!({"importId": imp_id, "from": "Mac", "to": "5090", "tailEvents": tail}))
            .send()
            .await
            .unwrap()
    });
    pause.reached().await;

    // Calling import_cancel while activate is in-flight/installed MUST return 409 Conflict (never 200 OK).
    let cancel_during = b
        .client
        .post(format!(
            "http://localhost/v1/sessions/move/import/{}/cancel?sessionId={id}",
            imp.import_id
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(
        cancel_during.status(),
        StatusCode::CONFLICT,
        "import_cancel must reject with 409 Conflict while activation is installing"
    );

    drop(pause);
    let act_resp = act_task.await.unwrap();
    assert_eq!(act_resp.status(), StatusCode::OK);

    a.finish().await;
    b.finish().await;
}

#[tokio::test]
async fn rework2_2_activate_rejects_missing_tail_events_and_move_back_rejects_rewritten_prefix() {
    let a = MoveServer::start(
        vec!["fake-model".into()],
        Duration::from_secs(600),
        session_move::MAX_BUNDLE_BYTES,
    )
    .await;
    let b = MoveServer::start(
        vec!["fake-model".into()],
        Duration::from_secs(600),
        session_move::MAX_BUNDLE_BYTES,
    )
    .await;

    let chat = a.create_chat("allowAll").await;
    let id = chat.id.clone();
    a.model.push_text("Reply on A");
    a.say(&id, "Hello on A").await;

    let prep: SessionMovePrepareResponse = a
        .client
        .post(format!("http://localhost/v1/sessions/{id}/move/prepare"))
        .json(&json!({"target": "5090"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let bytes = a
        .client
        .get(format!(
            "http://localhost/v1/sessions/{id}/move/bundle/{}",
            prep.move_id
        ))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let imp: SessionMoveImportResponse = b
        .client
        .post("http://localhost/v1/sessions/move/import")
        .header(CONTENT_TYPE, "application/octet-stream")
        .header(CONTENT_LENGTH, bytes.len())
        .body(bytes)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let conf: SessionMoveConfirmResponse = a
        .client
        .post(format!("http://localhost/v1/sessions/{id}/move/confirm"))
        .json(&json!({"moveId": prep.move_id, "target": "5090"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();

    // 1a. Activate omitting required tailEvents MUST be rejected at deserialization with 400.
    let missing_field = b
        .client
        .post(format!("http://localhost/v1/sessions/{id}/move/activate"))
        .json(&json!({"importId": imp.import_id, "from": "Mac", "to": "5090"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        missing_field.status(),
        StatusCode::BAD_REQUEST,
        "activate must reject omitted tailEvents"
    );

    // 1b. Activate with empty tailEvents MUST be rejected with 400 invalidBundle.
    let bad_act = b
        .client
        .post(format!("http://localhost/v1/sessions/{id}/move/activate"))
        .json(&json!({"importId": imp.import_id, "from": "Mac", "to": "5090", "tailEvents": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        bad_act.status(),
        StatusCode::BAD_REQUEST,
        "activate must reject empty tailEvents"
    );
    let bad_err: SessionMoveError = bad_act.json().await.unwrap();
    assert_eq!(bad_err.reason, Some(MoveReason::InvalidBundle));

    // Retry activate WITH complete tailEvents still succeeds because staged import was preserved.
    let good_act = b
        .client
        .post(format!("http://localhost/v1/sessions/{id}/move/activate"))
        .json(&json!({
            "importId": imp.import_id,
            "from": "Mac",
            "to": "5090",
            "tailEvents": conf.tail_events
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(good_act.status(), StatusCode::OK);

    // 2. Construct a forged bundle on B where A's SessionMovedOut seq is overwritten with
    // SessionMovedIn (simulating a move-back whose prefix dropped A's movedOut/closed tail).
    let a_events_before = a.app.store.events_after(&id, 0).unwrap();
    let moved_out_idx = a_events_before
        .iter()
        .rposition(|e| matches!(e.payload, EventPayload::SessionMovedOut { .. }))
        .unwrap();
    let mut forged_events = a_events_before[..moved_out_idx].to_vec();
    let next_seq = forged_events.last().unwrap().seq + 1;
    forged_events.push(Event {
        seq: next_seq,
        session_id: id.clone(),
        timestamp: 1_700_000_000_999,
        payload: EventPayload::SessionMovedIn { from: "Mac".into() },
    });
    let b_events_path = b.app.store.session_dir(&id).unwrap().join("events.jsonl");
    let mut forged_raw = String::new();
    for ev in &forged_events {
        forged_raw.push_str(&serde_json::to_string(ev).unwrap());
        forged_raw.push('\n');
    }
    fs::write(&b_events_path, forged_raw).unwrap();

    let prep_forged: SessionMovePrepareResponse = b
        .client
        .post(format!("http://localhost/v1/sessions/{id}/move/prepare"))
        .json(&json!({"target": "Mac"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let forged_bytes = b
        .client
        .get(format!(
            "http://localhost/v1/sessions/{id}/move/bundle/{}",
            prep_forged.move_id
        ))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let imp_forged = a
        .client
        .post("http://localhost/v1/sessions/move/import")
        .header(CONTENT_TYPE, "application/octet-stream")
        .header(CONTENT_LENGTH, forged_bytes.len())
        .body(forged_bytes)
        .send()
        .await
        .unwrap();
    assert_eq!(
        imp_forged.status(),
        StatusCode::CONFLICT,
        "move-back import must reject bundle that rewrites A's movedOut/closed prefix"
    );
    let imp_err: SessionMoveError = imp_forged.json().await.unwrap();
    assert_eq!(imp_err.reason, Some(MoveReason::HistoryDiverged));
    // A's original frozen copy is preserved intact.
    assert_eq!(a.app.store.events_after(&id, 0).unwrap(), a_events_before);

    a.finish().await;
    b.finish().await;
}

#[tokio::test]
async fn rework2_3_cancelled_prepare_before_export_registration_does_not_stay_moving() {
    let a = MoveServer::start(
        vec!["fake-model".into()],
        Duration::from_millis(60),
        session_move::MAX_BUNDLE_BYTES,
    )
    .await;
    let chat = a.create_chat("allowAll").await;
    let id = chat.id.clone();

    let pause = a.app.pauses.block(&id, "move_prepare_after_freeze");
    let client = a.client.clone();
    let url = format!("http://localhost/v1/sessions/{id}/move/prepare");
    let prepare_req = tokio::spawn(async move {
        let _ = client
            .post(url)
            .json(&json!({"target": "5090"}))
            .send()
            .await;
    });

    pause.reached().await;
    // Disconnect AFTER root_session.try_begin_move froze Core, BEFORE state.exports is registered!
    prepare_req.abort();
    let _ = prepare_req.await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    drop(pause);

    // Wait briefly (longer than TTL too): Core MUST NOT stay stuck in `moving`!
    tokio::time::sleep(Duration::from_millis(120)).await;
    let read: SessionReadResponse = a
        .client
        .get(format!("http://localhost/v1/sessions/{id}"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        read.session.move_state, None,
        "disconnecting after try_begin_move before export registration must not leave session stuck in moving"
    );

    a.model.push_text("Recovered");
    let after = a.say(&id, "Input after aborted prepare").await;
    assert_eq!(after.turns.len(), 1);

    a.finish().await;
}

#[tokio::test]
async fn rework2_4_move_right_after_turn_with_delayed_prompt_suggestion_usage_succeeds() {
    let a = MoveServer::start_with_options(
        vec!["fake-model".into()],
        Duration::from_secs(600),
        session_move::MAX_BUNDLE_BYTES,
        false,
        true,
    )
    .await;
    let b = MoveServer::start_with_options(
        vec!["fake-model".into()],
        Duration::from_secs(600),
        session_move::MAX_BUNDLE_BYTES,
        false,
        false,
    )
    .await;

    let chat = a.create_chat("allowAll").await;
    let id = chat.id.clone();

    // Turn 1 completes, immediately spawning a background prompt suggestion held on `gate`.
    let suggestion_started = Arc::new(Notify::new());
    let suggestion_gate = Arc::new(Notify::new());
    a.model.push_text("Turn 1 answer");
    a.model.push_hold_with_usage(
        suggestion_started.clone(),
        suggestion_gate.clone(),
        "Ask a follow-up",
    );
    a.say(&id, "First turn").await;
    tokio::time::timeout(Duration::from_secs(5), suggestion_started.notified())
        .await
        .expect("prompt suggestion should start right after turn");

    // Start prepare immediately while the prompt suggestion is still in-flight.
    let client_a = a.client.clone();
    let id_prep = id.clone();
    let prep_task = tokio::spawn(async move {
        client_a
            .post(format!(
                "http://localhost/v1/sessions/{id_prep}/move/prepare"
            ))
            .json(&json!({"target": "5090"}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<SessionMovePrepareResponse>()
            .await
            .unwrap()
    });

    // Give prepare time to freeze (and, before fix, prematurely pack before suggestion finishes).
    tokio::time::sleep(Duration::from_millis(80)).await;
    suggestion_gate.notify_waiters();

    let prep = prep_task.await.unwrap();
    // Let any post-prepare suggestion accounting settle before confirm.
    tokio::time::sleep(Duration::from_millis(50)).await;

    let bytes = a
        .client
        .get(format!(
            "http://localhost/v1/sessions/{id}/move/bundle/{}",
            prep.move_id
        ))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let imp: SessionMoveImportResponse = b
        .client
        .post("http://localhost/v1/sessions/move/import")
        .header(CONTENT_TYPE, "application/octet-stream")
        .header(CONTENT_LENGTH, bytes.len())
        .body(bytes)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let conf: SessionMoveConfirmResponse = a
        .client
        .post(format!("http://localhost/v1/sessions/{id}/move/confirm"))
        .json(&json!({"moveId": prep.move_id, "target": "5090"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let act_resp = b
        .client
        .post(format!("http://localhost/v1/sessions/{id}/move/activate"))
        .json(&json!({
            "importId": imp.import_id,
            "from": "Mac",
            "to": "5090",
            "tailEvents": conf.tail_events
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        act_resp.status(),
        StatusCode::OK,
        "activate must succeed when a prompt suggestion finishes right as move starts"
    );

    // Suggestion usage event must be recorded inside B's log exactly once.
    let b_events = b.app.store.events_after(&id, 0).unwrap();
    let btw_usage_count = b_events
        .iter()
        .filter(|e| matches!(e.payload, EventPayload::SessionBtwUsage { .. }))
        .count();
    assert_eq!(
        btw_usage_count, 1,
        "suggestion usage should be counted once"
    );

    a.finish().await;
    b.finish().await;
}

#[tokio::test]
async fn rework2_5_unmoved_session_cold_resume_skips_extra_move_event_replay() {
    let a = MoveServer::start(
        vec!["fake-model".into()],
        Duration::from_secs(600),
        session_move::MAX_BUNDLE_BYTES,
    )
    .await;
    let work_dir = a.root.path().join("project");
    fs::create_dir_all(&work_dir).unwrap();
    let code = a.create_code(&work_dir, "allowAll").await;
    let id = code.id.clone();

    // Close the never-moved Code session so resume does a cold open from disk.
    let close_resp = a
        .client
        .delete(format!("http://localhost/v1/sessions/{id}"))
        .send()
        .await
        .unwrap();
    assert_eq!(close_resp.status(), StatusCode::OK);

    a.app
        .moves
        .move_in_resume_checks
        .store(0, std::sync::atomic::Ordering::SeqCst);

    let resume_resp = a
        .client
        .post(format!("http://localhost/v1/sessions/{id}/resume"))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(resume_resp.status(), StatusCode::OK);

    assert_eq!(
        a.app
            .moves
            .move_in_resume_checks
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "cold resume of a never-moved session must not re-read events.jsonl for move-in detection"
    );

    a.finish().await;
}

#[tokio::test]
async fn rework3_1_dropped_activate_request_keeps_cancel_conflicting_and_blocks_reclaim() {
    let a = MoveServer::start(
        vec!["fake-model".into()],
        Duration::from_secs(600),
        session_move::MAX_BUNDLE_BYTES,
    )
    .await;
    let b = MoveServer::start(
        vec!["fake-model".into()],
        Duration::from_secs(600),
        session_move::MAX_BUNDLE_BYTES,
    )
    .await;

    let chat = a.create_chat("allowAll").await;
    let id = chat.id.clone();

    let prep: SessionMovePrepareResponse = a
        .client
        .post(format!("http://localhost/v1/sessions/{id}/move/prepare"))
        .json(&json!({"target": "5090"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let bytes = a
        .client
        .get(format!(
            "http://localhost/v1/sessions/{id}/move/bundle/{}",
            prep.move_id
        ))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let imp: SessionMoveImportResponse = b
        .client
        .post("http://localhost/v1/sessions/move/import")
        .header(CONTENT_TYPE, "application/octet-stream")
        .header(CONTENT_LENGTH, bytes.len())
        .body(bytes)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let conf: SessionMoveConfirmResponse = a
        .client
        .post(format!("http://localhost/v1/sessions/{id}/move/confirm"))
        .json(&json!({"moveId": prep.move_id, "target": "5090"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();

    // Pause activate while installation is in progress/committed on disk, BEFORE imports.remove.
    let pause = b.app.pauses.block(&id, "move_activate_install");
    let b_client = b.client.clone();
    let id_act = id.clone();
    let imp_id = imp.import_id.clone();
    let tail = conf.tail_events.clone();
    let act_req = tokio::spawn(async move {
        let _ = b_client
            .post(format!(
                "http://localhost/v1/sessions/{id_act}/move/activate"
            ))
            .json(&json!({
                "importId": imp_id,
                "from": "Mac",
                "to": "5090",
                "tailEvents": tail
            }))
            .send()
            .await;
    });
    pause.reached().await;

    // HTTP activate request disconnects while installation is still in flight!
    act_req.abort();
    let _ = act_req.await;
    tokio::time::sleep(Duration::from_millis(40)).await;

    // Cancel MUST STILL return 409 Conflict (never 200 OK!) even though the HTTP request ended.
    let cancel_after_drop = b
        .client
        .post(format!(
            "http://localhost/v1/sessions/move/import/{}/cancel?sessionId={id}",
            imp.import_id
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(
        cancel_after_drop.status(),
        StatusCode::CONFLICT,
        "import_cancel must return 409 Conflict even if the HTTP activate request disconnected mid-install"
    );

    // Let the background install task finish cleanly.
    drop(pause);
    tokio::time::sleep(Duration::from_millis(50)).await;

    // After install finishes, B's session is live and cancel STILL returns 409 Conflict
    // (so a client following cancel-before-reclaim cannot reclaim A).
    let read_b: SessionReadResponse = b
        .client
        .get(format!("http://localhost/v1/sessions/{id}"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(read_b.session.moved_from.as_deref(), Some("Mac"));
    let cancel_after_finish = b
        .client
        .post(format!(
            "http://localhost/v1/sessions/move/import/{}/cancel?sessionId={id}",
            imp.import_id
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(cancel_after_finish.status(), StatusCode::CONFLICT);

    // A remains read-only `movedOut`.
    let read_a: SessionReadResponse = a
        .client
        .get(format!("http://localhost/v1/sessions/{id}"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        read_a.session.move_state,
        Some(SessionMove {
            state: SessionMoveState::MovedOut,
            target: Some("5090".into()),
        })
    );

    a.finish().await;
    b.finish().await;
}

#[path = "session_move_code_tests.rs"]
mod code;

#[path = "session_move_work_tests.rs"]
mod work;
