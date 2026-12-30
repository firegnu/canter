use super::*;
use canter_model::{ApiKey, ChatCompletions};
use chrono::{Local, TimeZone};
use serde_json::{Value, json};
use std::sync::{
    Mutex as SyncMutex,
    atomic::{AtomicI64, Ordering},
};

struct TestClock(Arc<AtomicI64>);

impl TestClock {
    fn new(ms: i64) -> Self {
        Self(Arc::new(AtomicI64::new(ms)))
    }

    fn set(&self, ms: i64) {
        self.0.store(ms, Ordering::SeqCst);
    }
}

impl schedules::Clock for TestClock {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

fn local_ms(year: i32, month: u32, day: u32, hour: u32, min: u32, sec: u32) -> i64 {
    Local
        .with_ymd_and_hms(year, month, day, hour, min, sec)
        .earliest()
        .expect("valid local datetime")
        .timestamp_millis()
}

struct ScheduleFixture {
    root: tempfile::TempDir,
    clock: Arc<TestClock>,
    app: Arc<App>,
    client: reqwest::Client,
    socket: PathBuf,
    requests: Arc<SyncMutex<Vec<Value>>>,
    replies: Arc<SyncMutex<VecDeque<Value>>>,
    ready: Arc<Notify>,
    stop: CancellationToken,
    servers: Vec<tokio::task::JoinHandle<()>>,
}

impl ScheduleFixture {
    async fn new(config_extra: Value, start_ms: i64) -> Self {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let state = root.path().join("state");
        let project = root.path().join("project");
        let home = root.path().join("home");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let mut config = json!({
            "base_url": "http://127.0.0.1:1/v1",
            "model": "fake",
            "context_window": 1048576,
            "api_key": "test-only",
            "sandbox": false,
            "prompt_suggestions": false,
            "prices": {
                "fake": {
                    "peak": { "cache_hit": 0.0, "cache_miss": 1000.0, "output": 2000.0 }
                }
            }
        });
        if let Value::Object(extra) = config_extra {
            for (k, v) in extra {
                config[k] = v;
            }
        }
        std::fs::write(state.join("config.json"), config.to_string()).unwrap();
        crate::trust::grant(&state, &project).unwrap();
        Self::boot_on(root, start_ms).await
    }

    async fn boot_on(root: tempfile::TempDir, start_ms: i64) -> Self {
        Self::boot_on_with_tz(root, start_ms, None).await
    }

    async fn new_with_tz(
        config_extra: Value,
        start_ms: i64,
        tz: schedules::ServerTimezone,
    ) -> Self {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let state = root.path().join("state");
        let project = root.path().join("project");
        let home = root.path().join("home");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let mut config = json!({
            "base_url": "http://127.0.0.1:1/v1",
            "model": "fake",
            "context_window": 1048576,
            "api_key": "test-only",
            "sandbox": false,
            "prompt_suggestions": false,
            "prices": {
                "fake": {
                    "peak": { "cache_hit": 0.0, "cache_miss": 1000.0, "output": 2000.0 }
                }
            }
        });
        if let Value::Object(extra) = config_extra {
            for (k, v) in extra {
                config[k] = v;
            }
        }
        std::fs::write(state.join("config.json"), config.to_string()).unwrap();
        crate::trust::grant(&state, &project).unwrap();
        Self::boot_on_with_tz(root, start_ms, Some(tz)).await
    }

    async fn boot_on_with_tz(
        root: tempfile::TempDir,
        start_ms: i64,
        tz: Option<schedules::ServerTimezone>,
    ) -> Self {
        let state = root.path().join("state");
        let config = crate::config::Config::load(&state).unwrap();
        let default_model = config.model.clone();
        let models = config.models.clone();
        let options = config.options();
        let requests = Arc::new(SyncMutex::new(Vec::new()));
        let replies = Arc::new(SyncMutex::new(VecDeque::<Value>::new()));
        let ready = Arc::new(Notify::new());
        let stop = CancellationToken::new();
        let model_router = {
            let (requests, replies, ready, stop) = (
                requests.clone(),
                replies.clone(),
                ready.clone(),
                stop.clone(),
            );
            Router::new().route(
                "/v1/chat/completions",
                post(move |Json(request): Json<Value>| {
                    let (requests, replies, ready, stop) = (
                        requests.clone(),
                        replies.clone(),
                        ready.clone(),
                        stop.clone(),
                    );
                    async move {
                        requests.lock().unwrap().push(request);
                        let body = Body::from_stream(futures_util::stream::once(async move {
                            let response = loop {
                                let notified = ready.notified();
                                if let Some(response) = replies.lock().unwrap().pop_front() {
                                    break response;
                                }
                                tokio::select! {
                                    _ = notified => {},
                                    _ = stop.cancelled() => break reply("stopped", 10, 5),
                                }
                            };
                            Ok::<_, Infallible>(format!("data: {response}\n\ndata: [DONE]\n\n"))
                        }));
                        ([("content-type", "text/event-stream")], body)
                    }
                }),
            )
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let model = ChatCompletions::new(
            &format!("http://{}/v1", listener.local_addr().unwrap()),
            ApiKey::new("test-key"),
        )
        .unwrap();
        let shutdown = stop.clone();
        let model_server = tokio::spawn(async move {
            axum::serve(listener, model_router)
                .with_graceful_shutdown(shutdown.cancelled_owned())
                .await
                .unwrap();
        });
        let clock = Arc::new(TestClock::new(start_ms));
        let app = Arc::new(App {
            remote: None,
            instance: crate::new_id(),
            session_environment: crate::session_environment::SessionEnvironment::for_test(
                &root.path().join("home"),
            ),
            reload: None,
            upload_root: crate::http::session_files::UploadRoot::beside(&state),
            home: state.clone(),
            store: Arc::new(Store::new(state.join("sessions")).unwrap()),
            model: Arc::new(model),
            default_model,
            models,
            options,
            mcp: Default::default(),
            lsp: canter_tools::lsp::LspService::new(Default::default()).unwrap(),
            sessions: Default::default(),
            session_locks: Default::default(),
            registry_changed: Default::default(),
            managed: Default::default(),
            schedules: match tz {
                Some(tz) => schedules::Scheduler::with_clock_and_timezone(clock.clone(), tz),
                None => schedules::Scheduler::with_clock(clock.clone()),
            },
            moves: Default::default(),
            pauses: Default::default(),
            draining: Default::default(),
            stopped: CancellationToken::new(),
        });
        app.schedules.reconcile_startup(&app).await.unwrap();
        let socket = root.path().join(format!("server-{}.sock", crate::new_id()));
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let (server_app, shutdown) = (app.clone(), stop.clone());
        let server = tokio::spawn(async move {
            axum::serve(listener, router(server_app))
                .with_graceful_shutdown(shutdown.cancelled_owned())
                .await
                .unwrap();
        });
        let client = reqwest::Client::builder()
            .no_proxy()
            .unix_socket(socket.clone())
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();
        Self {
            root,
            clock,
            app,
            client,
            socket,
            requests,
            replies,
            ready,
            stop,
            servers: vec![server, model_server],
        }
    }

    fn project(&self) -> String {
        self.root
            .path()
            .join("project")
            .to_string_lossy()
            .into_owned()
    }

    fn respond(&self, responses: Vec<Value>) {
        self.replies.lock().unwrap().extend(responses);
        self.ready.notify_waiters();
    }

    async fn restart(self, new_ms: i64) -> Self {
        let sessions = self.app.begin_drain().await;
        for session in sessions {
            let _ = session.close_for_shutdown().await;
        }
        self.app.schedules.shutdown(&self.app).await;
        self.stop.cancel();
        for server in self.servers {
            let _ = server.await;
        }
        Self::boot_on(self.root, new_ms).await
    }

    async fn close(self) {
        let sessions = self.app.begin_drain().await;
        for session in sessions {
            let _ = session.close_for_shutdown().await;
        }
        self.app.schedules.shutdown(&self.app).await;
        self.stop.cancel();
        for server in self.servers {
            let _ = server.await;
        }
    }

    async fn wait_for_run(
        &self,
        schedule_id: &str,
        predicate: impl Fn(&ScheduleRun) -> bool,
    ) -> ScheduleRun {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let resp: ScheduleRunListResponse = self
                .client
                .get(format!("http://localhost/v1/schedules/{schedule_id}/runs"))
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            if let Some(run) = resp.data.into_iter().find(&predicate) {
                return run;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for schedule run condition"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

fn reply(text: &str, prompt_tokens: u64, completion_tokens: u64) -> Value {
    json!({
        "choices": [{"index": 0, "delta": {"content": text}, "finish_reason": "stop"}],
        "usage": {
            "prompt_tokens": prompt_tokens,
            "completion_tokens": completion_tokens,
            "total_tokens": prompt_tokens + completion_tokens
        }
    })
}

fn shell_call(command: &str, prompt_tokens: u64, completion_tokens: u64) -> Value {
    json!({
        "choices": [{
            "index": 0,
            "delta": {
                "tool_calls": [{
                    "index": 0,
                    "id": "call_1",
                    "type": "function",
                    "function": {
                        "name": "shell",
                        "arguments": json!({"command": command}).to_string()
                    }
                }]
            },
            "finish_reason": "tool_calls"
        }],
        "usage": {
            "prompt_tokens": prompt_tokens,
            "completion_tokens": completion_tokens,
            "total_tokens": prompt_tokens + completion_tokens
        }
    })
}

#[tokio::test]
async fn crud_pause_resume_and_persistence_across_restart() {
    let start = local_ms(2026, 12, 10, 8, 0, 0);
    let fixture = ScheduleFixture::new(json!({}), start).await;

    // `/v1/info.features` advertises `schedules`.
    let info: InfoResponse = fixture
        .client
        .get("http://localhost/v1/info")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        info.features
            .as_ref()
            .unwrap()
            .iter()
            .any(|f| f == "schedules")
    );

    // Create schedule (default approvalPolicy = autoReview).
    let created: ScheduleResponse = fixture
        .client
        .post("http://localhost/v1/schedules")
        .json(&json!({
            "cwd": fixture.project(),
            "prompt": "Check git status and summarize",
            "schedule": { "kind": "daily", "hour": 9, "minute": 0 }
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!created.timezone.is_empty());
    assert_eq!(created.schedule.approval_policy, PermissionMode::AutoReview);
    assert_eq!(created.schedule.name, "Check git status and summarize");
    assert_eq!(
        created.schedule.next_run_at,
        Some(local_ms(2026, 12, 10, 9, 0, 0))
    );
    let id = created.schedule.id.clone();

    // Edit schedule.
    let edited: ScheduleResponse = fixture
        .client
        .patch(format!("http://localhost/v1/schedules/{id}"))
        .json(&json!({
            "name": "Weekday review",
            "schedule": { "kind": "weekly", "days": ["mon", "tue", "wed", "thu", "fri"], "hour": 10, "minute": 30 },
            "approvalPolicy": "askForExecution"
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(edited.schedule.name, "Weekday review");
    assert_eq!(
        edited.schedule.approval_policy,
        PermissionMode::AskForExecution
    );

    // Pause -> next_run_at becomes None.
    let paused: ScheduleResponse = fixture
        .client
        .post(format!("http://localhost/v1/schedules/{id}/pause"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(paused.schedule.paused);
    assert_eq!(paused.schedule.next_run_at, None);

    // Restart server -> schedule persists with paused state intact.
    let fixture = fixture.restart(local_ms(2026, 12, 10, 8, 5, 0)).await;
    let listed: ScheduleListResponse = fixture
        .client
        .get("http://localhost/v1/schedules")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(listed.data.len(), 1);
    assert_eq!(listed.data[0].id, id);
    assert_eq!(listed.data[0].name, "Weekday review");
    assert!(listed.data[0].paused);

    // Resume -> next_run_at restored.
    let resumed: ScheduleResponse = fixture
        .client
        .post(format!("http://localhost/v1/schedules/{id}/resume"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!resumed.schedule.paused);
    assert!(resumed.schedule.next_run_at.is_some());

    // Delete -> no longer listed.
    let deleted: ScheduleDeleteResponse = fixture
        .client
        .delete(format!("http://localhost/v1/schedules/{id}"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(deleted.id, id);
    let listed: ScheduleListResponse = fixture
        .client
        .get("http://localhost/v1/schedules")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(listed.data.is_empty());

    fixture.close().await;
}

async fn response_json(request: reqwest::RequestBuilder) -> Value {
    request
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap()
}

fn assert_chat_tools(request: &Value) {
    let tools: Vec<_> = request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap())
        .collect();
    assert!(tools.contains(&"web_fetch"));
    for tool in tools {
        assert!(
            matches!(
                tool,
                "read" | "write" | "edit" | "web_fetch" | "web_search" | "ask_user"
            ),
            "unexpected chat tool: {tool}"
        );
    }
}

#[tokio::test]
async fn schedule_chat_runs_in_fresh_chats_and_keeps_tool_limits_after_restart() {
    let start = local_ms(2026, 12, 10, 7, 59, 30);
    let fixture = ScheduleFixture::new(json!({}), start).await;
    let created = response_json(fixture.client.post("http://localhost/v1/schedules").json(
        &json!({
            "kind": "chat", "prompt": "Morning news",
            "schedule": {"kind": "daily", "hour": 8, "minute": 0}
        }),
    ))
    .await;
    let task = &created["schedule"];
    assert_eq!(task["kind"], "chat");
    assert_eq!(task["cwd"], "");
    let id = task["id"].as_str().unwrap();
    let info = response_json(fixture.client.get("http://localhost/v1/info")).await;
    assert!(
        info["features"]
            .as_array()
            .unwrap()
            .contains(&json!("scheduleChat"))
    );

    fixture.respond(vec![
        reply("Today's news", 10, 5),
        reply("More news", 10, 5),
    ]);
    let now = start + 30_000;
    fixture.clock.set(now);
    fixture.app.schedules.tick(&fixture.app).await;
    let mut sessions = Vec::new();
    for trigger in [ScheduleTrigger::Scheduled, ScheduleTrigger::Manual] {
        if trigger == ScheduleTrigger::Manual {
            response_json(
                fixture
                    .client
                    .post(format!("http://localhost/v1/schedules/{id}/run")),
            )
            .await;
        }
        let run = fixture
            .wait_for_run(id, |r| {
                r.trigger == trigger && r.status == ScheduleRunStatus::Completed
            })
            .await;
        let sid = run.session_id.unwrap();
        let url = format!("http://localhost/v1/sessions/{sid}");
        let read = response_json(fixture.client.get(&url)).await;
        let session = &read["session"];
        assert_eq!(session["kind"], "chat");
        assert_eq!(session["schedule"]["scheduleId"], id);
        assert_eq!(session["schedule"]["runId"], run.id);
        assert_eq!(
            session["settings"]["cwd"],
            json!(fixture.root.path().join("state-chats").join(&sid))
        );
        assert_chat_tools(&fixture.requests.lock().unwrap()[sessions.len()]);
        // Unattended sessions are closed when the run completes.
        assert!(fixture.app.opened_session(&sid).await.is_none());
        sessions.push((url, session.clone()));
    }
    assert_ne!(sessions[0].0, sessions[1].0);
    assert_ne!(
        sessions[0].1["settings"]["cwd"],
        sessions[1].1["settings"]["cwd"]
    );

    let fixture = fixture.restart(now).await;
    for (index, (url, original)) in sessions.into_iter().enumerate() {
        let resumed = response_json(
            fixture
                .client
                .post(format!("{url}/resume"))
                .json(&json!({})),
        )
        .await;
        let session = &resumed["session"];
        assert_eq!(session["kind"], "chat");
        assert_eq!(session["schedule"], original["schedule"]);
        assert_eq!(session["settings"]["cwd"], original["settings"]["cwd"]);
        fixture.respond(vec![reply("Update", 10, 5)]);
        response_json(fixture.client.post(format!("{url}/input")).json(&json!({
            "input": [{"type": "text", "text": "Any updates?"}],
            "mode": "queue", "clientName": "test"
        })))
        .await;
        tokio::time::timeout(Duration::from_secs(10), async {
            while fixture.requests.lock().unwrap().len() <= index {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert_chat_tools(&fixture.requests.lock().unwrap()[index]);
    }
    fixture.close().await;
}

#[tokio::test]
async fn schedule_chat_rejects_invalid_creation_and_immutable_fields() {
    let fixture = ScheduleFixture::new(json!({}), local_ms(2026, 12, 10, 7, 0, 0)).await;
    let url = "http://localhost/v1/schedules";
    let invalid = async |request: reqwest::RequestBuilder| {
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            response.json::<ErrorResponse>().await.unwrap().code,
            ErrorCode::InvalidRequest
        );
    };
    let mut params = json!({
        "prompt": "Morning news", "schedule": {"kind": "daily", "hour": 8, "minute": 0}
    });
    invalid(fixture.client.post(url).json(&params)).await;
    params["kind"] = json!("code");
    invalid(fixture.client.post(url).json(&params)).await;
    params["cwd"] = json!(fixture.project());
    for kind in ["work", "future"] {
        params["kind"] = json!(kind);
        invalid(fixture.client.post(url).json(&params)).await;
    }
    params["kind"] = json!("chat");
    let created = response_json(fixture.client.post(url).json(&params)).await;
    let task = &created["schedule"];
    assert_eq!(task["cwd"], "");
    let path = format!("{url}/{}", task["id"].as_str().unwrap());
    for patch in [
        json!({"kind": "code", "prompt": "Changed"}),
        json!({"kind": "chat"}),
        json!({"kind": null}),
        json!({"cwd": fixture.project(), "prompt": "Changed"}),
    ] {
        invalid(fixture.client.patch(&path).json(&patch)).await;
    }
    assert_eq!(
        response_json(fixture.client.get(url)).await["data"],
        json!([task])
    );
    fixture.close().await;
}

#[tokio::test]
async fn schedule_chat_persists_beside_legacy_code_without_changing_its_fields() {
    let start = local_ms(2026, 12, 10, 7, 0, 0);
    let fixture = ScheduleFixture::new(json!({}), start).await;
    let url = "http://localhost/v1/schedules";
    let mut params = json!({
        "cwd": fixture.project(), "prompt": "Check",
        "schedule": {"kind": "daily", "hour": 8, "minute": 0}
    });
    let created = response_json(fixture.client.post(url).json(&params)).await;
    let code = &created["schedule"];
    assert!(code.get("kind").is_none());
    let file = fixture.app.home.join("schedules.json");
    let stored = || serde_json::from_slice::<Value>(&std::fs::read(&file).unwrap()).unwrap();
    let legacy = stored()["schedules"][0].clone();
    assert!(legacy.get("kind").is_none());
    let fixture = fixture.restart(start).await;
    assert_eq!(
        response_json(fixture.client.get(url)).await["data"],
        json!([code])
    );
    params["kind"] = json!("chat");
    response_json(fixture.client.post(url).json(&params)).await;
    let saved = stored();
    assert_eq!(saved["schedules"][0], legacy);
    assert_eq!(saved["schedules"][1]["kind"], "chat");
    assert_eq!(saved["schedules"][1]["cwd"], "");
    let fixture = fixture.restart(start).await;
    let listed = response_json(fixture.client.get(url)).await;
    assert!(listed["data"].as_array().unwrap().contains(code));
    assert!(
        listed["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["kind"] == "chat" && s["cwd"] == "")
    );
    fixture.close().await;
}

#[tokio::test]
async fn rejects_untrusted_missing_or_file_directories() {
    let fixture = ScheduleFixture::new(json!({}), local_ms(2026, 12, 10, 8, 0, 0)).await;
    let untrusted = fixture.root.path().join("untrusted");
    std::fs::create_dir_all(&untrusted).unwrap();
    let regular_file = fixture.root.path().join("not-a-dir.txt");
    std::fs::write(&regular_file, "hi").unwrap();
    let missing = fixture.root.path().join("does-not-exist");

    for (path, expected_substr) in [
        (untrusted.to_string_lossy().into_owned(), "not trusted"),
        (
            regular_file.to_string_lossy().into_owned(),
            "not a directory",
        ),
        (missing.to_string_lossy().into_owned(), "does not exist"),
        ("relative/path".to_string(), "absolute"),
    ] {
        let resp = fixture
            .client
            .post("http://localhost/v1/schedules")
            .json(&json!({
                "cwd": path,
                "prompt": "Check",
                "schedule": { "kind": "daily", "hour": 9, "minute": 0 }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body: ErrorResponse = resp.json().await.unwrap();
        assert_eq!(body.code, ErrorCode::InvalidRequest);
        assert!(
            body.message.to_ascii_lowercase().contains(expected_substr),
            "expected '{expected_substr}' in '{}'",
            body.message
        );
    }
    fixture.close().await;
}

#[tokio::test]
async fn fires_on_schedule_with_session_origin_and_cost_and_manual_run_while_paused() {
    let start = local_ms(2026, 12, 10, 8, 59, 30);
    let fixture = ScheduleFixture::new(json!({}), start).await;
    let created: ScheduleResponse = fixture
        .client
        .post("http://localhost/v1/schedules")
        .json(&json!({
            "name": "Morning Brief",
            "cwd": fixture.project(),
            "prompt": "Summarize today's repository state",
            "schedule": { "kind": "daily", "hour": 9, "minute": 0 }
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = created.schedule.id.clone();

    fixture.respond(vec![reply("Everything looks clean.", 1000, 500)]);
    // Advance wall clock to 09:00:05 and tick.
    fixture.clock.set(local_ms(2026, 12, 10, 9, 0, 5));
    fixture.app.schedules.tick(&fixture.app).await;

    let run = fixture
        .wait_for_run(&id, |r| r.status == ScheduleRunStatus::Completed)
        .await;
    assert_eq!(run.trigger, ScheduleTrigger::Scheduled);
    assert_eq!(run.scheduled_at, local_ms(2026, 12, 10, 9, 0, 0));
    assert!(run.started_at.is_some());
    assert!(run.completed_at.is_some());
    let cost = run.cost.expect("completed run must record cost");
    // 1000 input * $1000/M + 500 output * $2000/M = $1.00 + $1.00 = $2.00
    assert!((cost.usd - 2.0).abs() < 1e-6, "unexpected cost: {cost:?}");
    assert!(!cost.unknown);

    let session_id = run.session_id.expect("run must create a session");
    let read: SessionReadResponse = fixture
        .client
        .get(format!("http://localhost/v1/sessions/{session_id}"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(read.session.settings.name.as_deref(), Some("Morning Brief"));
    assert_eq!(
        read.session.schedule,
        Some(SessionSchedule {
            schedule_id: id.clone(),
            schedule_name: "Morning Brief".into(),
            run_id: run.id.clone(),
            trigger: ScheduleTrigger::Scheduled,
        })
    );
    // Prompt was sent as the first user message.
    let first_user = read.session.turns[0].input.first().unwrap();
    assert_eq!(
        first_user,
        &UserInput::Text {
            text: "Summarize today's repository state".into()
        }
    );
    // Session summary in `/v1/sessions` also carries schedule origin.
    let sessions: SessionListResponse = fixture
        .client
        .get("http://localhost/v1/sessions")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(sessions.data.iter().any(|s| {
        s.id == session_id
            && s.schedule
                .as_ref()
                .is_some_and(|origin| origin.schedule_id == id)
    }));

    // Pause the schedule, then manually trigger it — paused tasks can still run manually!
    fixture
        .client
        .post(format!("http://localhost/v1/schedules/{id}/pause"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    fixture.respond(vec![reply("Manual summary done.", 500, 250)]);
    let manual: ScheduleRunResponse = fixture
        .client
        .post(format!("http://localhost/v1/schedules/{id}/run"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(manual.run.trigger, ScheduleTrigger::Manual);
    assert!(manual.run.session_id.is_some());
    let done = fixture
        .wait_for_run(&id, |r| {
            r.id == manual.run.id && r.status == ScheduleRunStatus::Completed
        })
        .await;
    assert_eq!(done.trigger, ScheduleTrigger::Manual);
    assert!(done.cost.as_ref().is_some_and(|c| c.usd > 0.0));

    fixture.close().await;
}

#[tokio::test]
async fn auto_review_escalates_to_waiting_approval_and_never_auto_approves_unattended() {
    let start = local_ms(2026, 12, 10, 8, 59, 0);
    let fixture = ScheduleFixture::new(json!({}), start).await;
    let created: ScheduleResponse = fixture
        .client
        .post("http://localhost/v1/schedules")
        .json(&json!({
            "name": "Cleanup Check",
            "cwd": fixture.project(),
            "prompt": "Inspect project files",
            "schedule": { "kind": "daily", "hour": 9, "minute": 0 }
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = created.schedule.id.clone();

    // 1. Main model asks to run a mutating shell command.
    // 2. Auto-review model escalates to human ("ask").
    // 3. After human approves, main model finishes.
    fixture.respond(vec![
        shell_call("printf ran > marker.txt", 1000, 500),
        reply(
            r#"{"decision":"ask","reason":"Writes a file not explicitly requested."}"#,
            200,
            100,
        ),
        reply("Finished after approval.", 500, 250),
    ]);

    fixture.clock.set(local_ms(2026, 12, 10, 9, 0, 2));
    fixture.app.schedules.tick(&fixture.app).await;

    // Run MUST stop in `waitingApproval`, never auto-allowing while unattended.
    let waiting = fixture
        .wait_for_run(&id, |r| r.status == ScheduleRunStatus::WaitingApproval)
        .await;
    let session_id = waiting.session_id.clone().unwrap();
    assert!(!fixture.root.path().join("project/marker.txt").exists());

    // `runningTurns` reports the waiting scheduled turn for `canter upgrade`.
    let running: RunningTurnsResponse = fixture
        .client
        .get("http://localhost/v1/runningTurns")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        running
            .data
            .iter()
            .any(|t| t.id == session_id && t.activity.contains("Waiting for approval")),
        "expected waiting scheduled turn in runningTurns: {running:?}"
    );

    // Verify reviewer received the schedule prompt as the user's message.
    {
        let requests = fixture.requests.lock().unwrap();
        assert!(requests.len() >= 2);
        let review_text = requests[1]["messages"].to_string();
        assert!(
            review_text.contains("Inspect project files"),
            "reviewer must see schedule prompt as user message: {review_text}"
        );
    }

    // Human approves from a client -> command executes and run completes.
    let snap: SessionReadResponse = fixture
        .client
        .get(format!("http://localhost/v1/sessions/{session_id}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let req_id = snap.session.pending_requests[0].id.clone();
    fixture
        .client
        .post(format!(
            "http://localhost/v1/sessions/{session_id}/requests/{req_id}"
        ))
        .json(&json!({"decision": "accept", "clientName": "human-tui"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    let completed = fixture
        .wait_for_run(&id, |r| {
            r.id == waiting.id && r.status == ScheduleRunStatus::Completed
        })
        .await;
    assert_eq!(
        std::fs::read_to_string(fixture.root.path().join("project/marker.txt")).unwrap(),
        "ran"
    );
    // Cost includes main turn (1000+500 in, 500+250 out = $3.00) + autoReview (200 in, 100 out = $0.40) = $3.40.
    let cost = completed.cost.expect("cost recorded");
    assert!(
        (cost.usd - 3.4).abs() < 1e-6,
        "expected combined turn + autoReview cost ($3.40), got {cost:?}"
    );

    fixture.close().await;
}

#[tokio::test]
async fn overlap_skips_shutdown_interrupts_and_downtime_records_single_missed() {
    let start = local_ms(2026, 12, 10, 8, 59, 30);
    let fixture = ScheduleFixture::new(json!({}), start).await;

    // Schedule runs every minute (`* * * * *`) so overlap & missed are easy to trigger.
    let created: ScheduleResponse = fixture
        .client
        .post("http://localhost/v1/schedules")
        .json(&json!({
            "name": "Frequent Task",
            "cwd": fixture.project(),
            "prompt": "Wait for model",
            "schedule": { "kind": "cron", "expression": "* * * * *" }
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = created.schedule.id.clone();

    // Do NOT supply a model reply yet so the 09:00 run stays in `Running`.
    fixture.clock.set(local_ms(2026, 12, 10, 9, 0, 2));
    fixture.app.schedules.tick(&fixture.app).await;
    let first_run = fixture
        .wait_for_run(&id, |r| r.status == ScheduleRunStatus::Running)
        .await;

    // Next minute arrives while first run is still running -> recorded as `Skipped`.
    fixture.clock.set(local_ms(2026, 12, 10, 9, 1, 2));
    fixture.app.schedules.tick(&fixture.app).await;
    let skipped = fixture
        .wait_for_run(&id, |r| r.status == ScheduleRunStatus::Skipped)
        .await;
    assert!(first_run.read && skipped.read);
    assert_eq!(skipped.scheduled_at, local_ms(2026, 12, 10, 9, 1, 0));
    assert!(skipped.session_id.is_none());
    assert!(
        skipped
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("still in progress"))
    );

    // Server shuts down while first_run is still running, and restarts 5 minutes later (09:06:30).
    // - first_run must become `Interrupted` (and NOT auto-resume).
    // - Missed minutes 09:02, 09:03, 09:04, 09:05, 09:06 (5 occurrences) collapse into ONE `Missed` run.
    let fixture = fixture.restart(local_ms(2026, 12, 10, 9, 6, 30)).await;
    let runs: ScheduleRunListResponse = fixture
        .client
        .get(format!("http://localhost/v1/schedules/{id}/runs"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();

    let interrupted = runs
        .data
        .iter()
        .find(|r| r.id == first_run.id)
        .expect("first run retained");
    assert_eq!(interrupted.status, ScheduleRunStatus::Interrupted);
    assert!(interrupted.completed_at.is_some());
    assert!(!interrupted.read);

    let missed: Vec<_> = runs
        .data
        .iter()
        .filter(|r| r.status == ScheduleRunStatus::Missed)
        .collect();
    assert_eq!(
        missed.len(),
        1,
        "multiple missed runs must collapse into one: {missed:?}"
    );
    assert_eq!(missed[0].scheduled_at, local_ms(2026, 12, 10, 9, 2, 0));
    assert_eq!(
        missed[0].missed_until,
        Some(local_ms(2026, 12, 10, 9, 6, 0))
    );
    assert_eq!(missed[0].missed_count, Some(5));
    assert!(missed[0].session_id.is_none());
    assert!(missed[0].read);

    // After restart, next_run_at is strictly after current time (09:07:00), no catch-up ran.
    let listed: ScheduleListResponse = fixture
        .client
        .get("http://localhost/v1/schedules")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        listed.data[0].next_run_at,
        Some(local_ms(2026, 12, 10, 9, 7, 0))
    );
    assert!(fixture.requests.lock().unwrap().is_empty());

    // Simulate machine sleeping while server is running: clock jumps from 09:06:30 to 09:10:30.
    // Minutes 09:07, 09:08, 09:09 are older than 60s -> collapsed into ONE missed record;
    // 09:10 is within 60s -> fires on time!
    fixture.respond(vec![reply("Woke up on 09:10.", 100, 50)]);
    fixture.clock.set(local_ms(2026, 12, 10, 9, 10, 30));
    fixture.app.schedules.tick(&fixture.app).await;
    let on_time = fixture
        .wait_for_run(&id, |r| {
            r.status == ScheduleRunStatus::Completed
                && r.scheduled_at == local_ms(2026, 12, 10, 9, 10, 0)
        })
        .await;
    assert!(on_time.session_id.is_some());
    let runs_after: ScheduleRunListResponse = fixture
        .client
        .get(format!("http://localhost/v1/schedules/{id}/runs"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sleep_missed = runs_after
        .data
        .iter()
        .find(|r| {
            r.status == ScheduleRunStatus::Missed
                && r.scheduled_at == local_ms(2026, 12, 10, 9, 7, 0)
        })
        .expect("sleep window missed record");
    assert_eq!(
        sleep_missed.missed_until,
        Some(local_ms(2026, 12, 10, 9, 9, 0))
    );
    assert_eq!(sleep_missed.missed_count, Some(3));

    fixture.close().await;
}

#[tokio::test]
async fn unknown_model_price_marks_run_cost_unknown() {
    let start = local_ms(2026, 12, 10, 8, 59, 0);
    // Clear prices so model "fake" has unknown pricing.
    let fixture = ScheduleFixture::new(json!({"prices": {}}), start).await;
    let created: ScheduleResponse = fixture
        .client
        .post("http://localhost/v1/schedules")
        .json(&json!({
            "name": "Unpriced check",
            "cwd": fixture.project(),
            "prompt": "Check",
            "schedule": { "kind": "daily", "hour": 9, "minute": 0 }
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = created.schedule.id.clone();

    fixture.respond(vec![reply("Done.", 200, 100)]);
    let manual: ScheduleRunResponse = fixture
        .client
        .post(format!("http://localhost/v1/schedules/{id}/run"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let done = fixture
        .wait_for_run(&id, |r| {
            r.id == manual.run.id && r.status == ScheduleRunStatus::Completed
        })
        .await;
    let cost = done.cost.expect("run must record unknown cost");
    assert!(cost.unknown, "expected unknown cost: {cost:?}");
    fixture.close().await;
}

// Rework item 4: 500-run history cap evicts only finished runs, keeping active
// (`running` / `waitingApproval`) runs intact so overlap checks never launch a duplicate.
#[tokio::test]
async fn history_cap_preserves_active_waiting_run_and_prevents_overlap() {
    let start = local_ms(2026, 12, 10, 8, 59, 0);
    let fixture = ScheduleFixture::new(json!({}), start).await;
    let created: ScheduleResponse = fixture
        .client
        .post("http://localhost/v1/schedules")
        .json(&json!({
            "name": "Minute Guard",
            "cwd": fixture.project(),
            "prompt": "Inspect project",
            "schedule": { "kind": "cron", "expression": "* * * * *" }
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = created.schedule.id.clone();

    // Start a run that stops in `waitingApproval`.
    fixture.respond(vec![
        shell_call("printf ok > cap-marker.txt", 1000, 500),
        reply(r#"{"decision":"ask","reason":"Writes a file."}"#, 200, 100),
        reply("Done after approval.", 500, 250),
    ]);
    fixture.clock.set(local_ms(2026, 12, 10, 9, 0, 2));
    fixture.app.schedules.tick(&fixture.app).await;
    let waiting = fixture
        .wait_for_run(&id, |r| r.status == ScheduleRunStatus::WaitingApproval)
        .await;
    let session_id = waiting.session_id.clone().unwrap();

    // Pre-populate 500 newer `skipped` runs (simulating waiting overnight).
    let base_ms = local_ms(2026, 12, 10, 9, 1, 0);
    let skipped_runs: Vec<ScheduleRun> = (0..500)
        .map(|i| {
            let ts = base_ms + i64::from(i) * 60_000;
            ScheduleRun {
                id: format!("pre-skip-{i}"),
                schedule_id: id.clone(),
                schedule_name: "Minute Guard".into(),
                trigger: ScheduleTrigger::Scheduled,
                status: ScheduleRunStatus::Skipped,
                read: true,
                scheduled_at: ts,
                started_at: None,
                utc_offset_seconds: None,
                completed_at: Some(ts + 1_000),
                missed_until: None,
                missed_count: None,
                session_id: None,
                reason: Some("Skipped: previous run is still waiting for approval".into()),
                cost: None,
            }
        })
        .collect();

    let mut oldest = skipped_runs[0].clone();
    oldest.status = ScheduleRunStatus::Completed;
    oldest.read = false;
    oldest.id = "oldest-result".into();
    // Seed the unread result as the oldest of the 500 retained terminal records.
    let mut seeded = skipped_runs;
    seeded[0] = oldest;
    fixture.app.schedules.push_test_runs(seeded).await;
    let counts = async || {
        fixture
            .client
            .get("http://localhost/v1/scheduleRuns?limit=0")
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<ScheduleRunListResponse>()
            .await
            .unwrap()
            .counts
    };
    assert_eq!(counts().await.unread_count, 1);

    // One more due tick must STILL see the active WaitingApproval run and record Skipped
    // instead of launching a second session.
    fixture.clock.set(local_ms(2026, 12, 10, 9, 1, 5));
    fixture.app.schedules.tick(&fixture.app).await;

    let stored = fixture.app.schedules.stored_runs().await;
    let active: Vec<_> = stored
        .iter()
        .filter(|r| {
            matches!(
                r.status,
                ScheduleRunStatus::Running | ScheduleRunStatus::WaitingApproval
            )
        })
        .collect();
    assert_eq!(
        active.len(),
        1,
        "active run must not be evicted or duplicated"
    );
    assert_eq!(active[0].id, waiting.id);
    assert_eq!(active[0].status, ScheduleRunStatus::WaitingApproval);
    assert_eq!(counts().await.unread_count, 0);
    let terminal_count = stored
        .iter()
        .filter(|r| {
            !matches!(
                r.status,
                ScheduleRunStatus::Running | ScheduleRunStatus::WaitingApproval
            )
        })
        .count();
    assert_eq!(terminal_count, 500, "finished runs stay capped at 500");
    assert_eq!(
        stored[0].status,
        ScheduleRunStatus::Skipped,
        "new tick must record Skipped"
    );

    // Approving the original run still updates it to Completed and trims finished runs to 500.
    let snap: SessionReadResponse = fixture
        .client
        .get(format!("http://localhost/v1/sessions/{session_id}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let req_id = snap.session.pending_requests[0].id.clone();
    fixture
        .client
        .post(format!(
            "http://localhost/v1/sessions/{session_id}/requests/{req_id}"
        ))
        .json(&json!({"decision": "accept", "clientName": "human-tui"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let runs = fixture.app.schedules.stored_runs().await;
        if runs.iter().all(|r| {
            !matches!(
                r.status,
                ScheduleRunStatus::Running | ScheduleRunStatus::WaitingApproval
            )
        }) {
            assert!(
                runs.len() <= 500,
                "once finished, total runs trim to <= 500"
            );
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for approved run to finish"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    fixture.close().await;
}

// Rework item 6:
// (a) Cancelling an HTTP manual-run request after `running` is reserved still runs
//     session creation, first message, and watcher to completion in a server-owned task.
// (b) Cancelling a caller awaiting `persist` does not release `write_lock` while the
//     blocking write is in flight, so an older snapshot cannot overwrite a newer one.
#[tokio::test]
async fn cancelled_manual_run_finishes_and_persist_lock_prevents_stale_overwrite() {
    let start = local_ms(2026, 12, 10, 8, 59, 0);
    let fixture = ScheduleFixture::new(json!({}), start).await;
    let created: ScheduleResponse = fixture
        .client
        .post("http://localhost/v1/schedules")
        .json(&json!({
            "name": "Manual resilience",
            "cwd": fixture.project(),
            "prompt": "Run resiliently",
            "schedule": { "kind": "daily", "hour": 9, "minute": 0 }
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = created.schedule.id.clone();

    // Part A: pause manual run right after reserving `running`, cancel the HTTP request,
    // then release the pause and verify the run completes cleanly.
    fixture.respond(vec![reply("Completed despite HTTP cancel.", 1000, 500)]);
    let launch_block = fixture.app.pauses.block(&id, "schedule_run_launch");
    let cancel_client = fixture.client.clone();
    let run_url = format!("http://localhost/v1/schedules/{id}/run");
    let http_task = tokio::spawn(async move { cancel_client.post(run_url).send().await });
    launch_block.reached().await;
    http_task.abort();
    let _ = http_task.await;
    drop(launch_block);

    let completed = fixture
        .wait_for_run(&id, |r| r.status == ScheduleRunStatus::Completed)
        .await;
    assert_eq!(completed.trigger, ScheduleTrigger::Manual);
    assert!(completed.session_id.is_some());
    assert!(completed.cost.as_ref().is_some_and(|c| c.usd > 0.0));

    // A follow-up manual run is not stuck in Conflict.
    fixture.respond(vec![reply("Second run ok.", 200, 100)]);
    let second: ScheduleRunResponse = fixture
        .client
        .post(format!("http://localhost/v1/schedules/{id}/run"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    fixture
        .wait_for_run(&id, |r| {
            r.id == second.run.id && r.status == ScheduleRunStatus::Completed
        })
        .await;

    // Part B: pause blocking save of `"Old name"`, cancel that HTTP caller, start `"New name"`,
    // verify `"New name"` waits for `write_lock`, then release and verify `"New name"` is on disk.
    let save_block = fixture.app.pauses.block("schedules", "schedule_save");
    let patch_url = format!("http://localhost/v1/schedules/{id}");
    let old_client = fixture.client.clone();
    let old_url = patch_url.clone();
    let old_req = tokio::spawn(async move {
        old_client
            .patch(old_url)
            .json(&json!({ "name": "Old name" }))
            .send()
            .await
    });
    save_block.reached().await;
    old_req.abort();
    let _ = old_req.await;

    let new_client = fixture.client.clone();
    let new_req = tokio::spawn(async move {
        new_client
            .patch(patch_url)
            .json(&json!({ "name": "New name" }))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<ScheduleResponse>()
            .await
            .unwrap()
    });
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(
        !new_req.is_finished(),
        "second persist must wait for write_lock held by the in-flight blocking write"
    );
    drop(save_block);
    let updated = new_req.await.unwrap();
    assert_eq!(updated.schedule.name, "New name");

    let on_disk: Value = serde_json::from_str(
        &std::fs::read_to_string(fixture.root.path().join("state/schedules.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        on_disk["schedules"][0]["name"].as_str(),
        Some("New name"),
        "older cancelled write must never overwrite newer snapshot: {on_disk}"
    );

    fixture.close().await;
}

// Rework item 10: side requests triggered by this scheduled turn (such as prompt suggestions
// recorded via `session.btwUsage`) are included in the run's cost so run cost == session cost,
// while later human turns in the same session do not change the run's recorded cost.
#[tokio::test]
async fn run_cost_includes_prompt_suggestion_and_excludes_later_human_turn() {
    let start = local_ms(2026, 12, 10, 8, 59, 30);
    let fixture = ScheduleFixture::new(json!({ "prompt_suggestions": true }), start).await;
    let created: ScheduleResponse = fixture
        .client
        .post("http://localhost/v1/schedules")
        .json(&json!({
            "name": "Suggested Brief",
            "cwd": fixture.project(),
            "prompt": "Summarize repository health",
            "schedule": { "kind": "daily", "hour": 9, "minute": 0 }
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = created.schedule.id.clone();

    // 1. Main turn: 1000 in ($1.00) + 500 out ($1.00) = $2.00
    // 2. Prompt suggestion (`session.btwUsage`): 400 in ($0.40) + 200 out ($0.40) = $0.80
    // Total for scheduled run = $2.80.
    fixture.respond(vec![
        reply("Repository looks healthy.", 1000, 500),
        reply("Run the full integration suite next", 400, 200),
    ]);
    fixture.clock.set(local_ms(2026, 12, 10, 9, 0, 5));
    fixture.app.schedules.tick(&fixture.app).await;

    let run = fixture
        .wait_for_run(&id, |r| r.status == ScheduleRunStatus::Completed)
        .await;
    let session_id = run.session_id.clone().expect("session id");
    assert_eq!(
        fixture.requests.lock().unwrap().len(),
        2,
        "expected both main turn and prompt suggestion requests"
    );

    let session_usage: UsageResponse = fixture
        .client
        .get(format!("http://localhost/v1/sessions/{session_id}/usage"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let run_cost = run.cost.expect("run cost");
    assert!(
        (run_cost.usd - 2.8).abs() < 1e-6,
        "expected $2.80 (turn $2.00 + suggestion $0.80), got {run_cost:?}"
    );
    assert!(
        (run_cost.usd - session_usage.total.cost.usd).abs() < 1e-6,
        "run cost ({:?}) must match session cost ({:?})",
        run_cost,
        session_usage.total.cost
    );

    // Human later resumes the session and sends a follow-up turn costing $5.00 (+ $0.40 suggestion);
    // session usage increases, while the completed scheduled run cost remains $2.80.
    fixture
        .client
        .post(format!("http://localhost/v1/sessions/{session_id}/resume"))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    fixture.respond(vec![
        reply("Human follow-up done.", 1000, 2000),
        reply("Archive old logs", 200, 100),
    ]);
    fixture
        .client
        .post(format!("http://localhost/v1/sessions/{session_id}/input"))
        .json(&json!({
            "input": [{"type": "text", "text": "Now inspect CI logs"}],
            "mode": "queue",
            "clientName": "human-tui"
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if fixture.requests.lock().unwrap().len() >= 4 {
            let snap: SessionReadResponse = fixture
                .client
                .get(format!("http://localhost/v1/sessions/{session_id}"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            if snap.session.turns.len() == 2
                && snap.session.turns[1].status == TurnStatus::Completed
            {
                break;
            }
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let runs_after: ScheduleRunListResponse = fixture
        .client
        .get(format!("http://localhost/v1/schedules/{id}/runs"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let same_run = runs_after
        .data
        .iter()
        .find(|r| r.id == run.id)
        .expect("original run");
    assert!(
        (same_run.cost.as_ref().unwrap().usd - 2.8).abs() < 1e-6,
        "later human turn must not alter scheduled run cost: {:?}",
        same_run.cost
    );

    fixture.close().await;
}

// Rework item 11: unattended scheduled sessions release their runtime and writer handles
// once the run and post-turn work finish (remaining reopenable from disk), while sessions
// with an attached client stay open.
#[tokio::test]
async fn unattended_session_releases_after_run_and_reopens_while_attached_client_stays_open() {
    let start = local_ms(2026, 12, 10, 8, 59, 30);
    let fixture = ScheduleFixture::new(json!({ "prompt_suggestions": true }), start).await;
    let created: ScheduleResponse = fixture
        .client
        .post("http://localhost/v1/schedules")
        .json(&json!({
            "name": "Release Check",
            "cwd": fixture.project(),
            "prompt": "Check release behavior",
            "schedule": { "kind": "daily", "hour": 9, "minute": 0 }
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = created.schedule.id.clone();

    // Case 1: Unattended run finishes -> session is closed and unregistered from App.sessions,
    // yet remains listed and reopenable via /resume.
    fixture.respond(vec![
        reply("Unattended complete.", 300, 100),
        reply("Check next step", 100, 50),
    ]);
    fixture.clock.set(local_ms(2026, 12, 10, 9, 0, 5));
    fixture.app.schedules.tick(&fixture.app).await;
    let run1 = fixture
        .wait_for_run(&id, |r| r.status == ScheduleRunStatus::Completed)
        .await;
    let sid1 = run1.session_id.expect("session id");
    assert!(
        fixture.app.opened_session(&sid1).await.is_none(),
        "unattended scheduled session must release runtime & writer handles after completion"
    );

    // Listed in /v1/sessions and cleanly reopenable via /resume.
    let sessions: SessionListResponse = fixture
        .client
        .get("http://localhost/v1/sessions")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(sessions.data.iter().any(|s| s.id == sid1));
    let resumed: SessionResumeResponse = fixture
        .client
        .post(format!("http://localhost/v1/sessions/{sid1}/resume"))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(resumed.session.id, sid1);
    assert_eq!(resumed.session.turns.len(), 1);
    assert!(fixture.app.opened_session(&sid1).await.is_some());

    // Case 2: Client attaches via SSE while run is active -> session stays open after completion.
    let manual: ScheduleRunResponse = fixture
        .client
        .post(format!("http://localhost/v1/schedules/{id}/run"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let sid2 = manual.run.session_id.expect("manual session id");
    let sse_response = fixture
        .client
        .get(format!("http://localhost/v1/events?session={sid2}&after=0"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    fixture.respond(vec![
        reply("Watched complete.", 300, 100),
        reply("Keep going", 100, 50),
    ]);
    fixture
        .wait_for_run(&id, |r| {
            r.id == manual.run.id && r.status == ScheduleRunStatus::Completed
        })
        .await;
    assert!(
        fixture.app.opened_session(&sid2).await.is_some(),
        "scheduled session with an attached client must not be closed"
    );
    drop(sse_response);

    fixture.close().await;
}

// Rework item 12 / Re-review item 3 (server side): server timezone reads the host
// system timezone database via `jiff` (no bundled rules), respects `TZ`, matches
// target-date DST rules (including 2026f `America/Vancouver`), and evaluates
// fixed-offset fallbacks at the target date rather than `now`.
#[tokio::test]
async fn server_timezone_matches_calculation_and_reported_name() {
    assert_eq!(
        schedules::resolve_server_timezone(Some("UTC")).name_at(0),
        "UTC"
    );
    assert_eq!(
        schedules::resolve_server_timezone(Some(":America/New_York")).name_at(0),
        "America/New_York"
    );
    assert_eq!(
        schedules::resolve_server_timezone(Some("America/Vancouver")).name_at(0),
        "America/Vancouver"
    );

    // Fixed-offset fallback for POSIX rules (no IANA name) must use the target date's offset:
    // EST5EDT is UTC-04:00 in July and UTC-05:00 in December.
    let posix = schedules::resolve_server_timezone(Some("EST5EDT,M3.2.0,M11.1.0"));
    let july_ms = chrono::DateTime::parse_from_rfc3339("2026-07-15T12:00:00Z")
        .unwrap()
        .timestamp_millis();
    let dec_ms = chrono::DateTime::parse_from_rfc3339("2026-12-10T12:00:00Z")
        .unwrap()
        .timestamp_millis();
    assert_eq!(posix.name_at(july_ms), "-04:00");
    assert_eq!(posix.offset_seconds_at(july_ms), -4 * 3600);
    assert_eq!(posix.name_at(dec_ms), "-05:00");
    assert_eq!(posix.offset_seconds_at(dec_ms), -5 * 3600);

    // Same UTC instant: 2026-12-10T00:00:00Z.
    let utc_midnight = chrono::DateTime::parse_from_rfc3339("2026-12-10T00:00:00Z")
        .unwrap()
        .timestamp_millis();

    let shanghai = ScheduleFixture::new_with_tz(
        json!({}),
        utc_midnight,
        schedules::ServerTimezone::from_iana("Asia/Shanghai"),
    )
    .await;
    let ny = ScheduleFixture::new_with_tz(
        json!({}),
        utc_midnight,
        schedules::ServerTimezone::from_iana("America/New_York"),
    )
    .await;
    let vancouver = ScheduleFixture::new_with_tz(
        json!({}),
        utc_midnight,
        schedules::ServerTimezone::from_iana("America/Vancouver"),
    )
    .await;

    let sh_created: ScheduleResponse = shanghai
        .client
        .post("http://localhost/v1/schedules")
        .json(&json!({
            "name": "Morning",
            "cwd": shanghai.project(),
            "prompt": "Check",
            "schedule": { "kind": "daily", "hour": 9, "minute": 0 }
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sh_created.timezone, "Asia/Shanghai");
    // 09:00 Asia/Shanghai (UTC+8) = 01:00Z on 2026-12-10.
    assert_eq!(
        sh_created.schedule.next_run_at,
        Some(
            chrono::DateTime::parse_from_rfc3339("2026-12-10T01:00:00Z")
                .unwrap()
                .timestamp_millis()
        )
    );
    assert_eq!(
        sh_created.schedule.next_run_utc_offset_seconds,
        Some(8 * 3600)
    );

    let ny_created: ScheduleResponse = ny
        .client
        .post("http://localhost/v1/schedules")
        .json(&json!({
            "name": "Morning",
            "cwd": ny.project(),
            "prompt": "Check",
            "schedule": { "kind": "daily", "hour": 9, "minute": 0 }
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ny_created.timezone, "America/New_York");
    // 09:00 America/New_York (EST, UTC-5) = 14:00Z on 2026-12-10.
    assert_eq!(
        ny_created.schedule.next_run_at,
        Some(
            chrono::DateTime::parse_from_rfc3339("2026-12-10T14:00:00Z")
                .unwrap()
                .timestamp_millis()
        )
    );
    assert_eq!(
        ny_created.schedule.next_run_utc_offset_seconds,
        Some(-5 * 3600)
    );

    let van_created: ScheduleResponse = vancouver
        .client
        .post("http://localhost/v1/schedules")
        .json(&json!({
            "name": "Morning",
            "cwd": vancouver.project(),
            "prompt": "Check",
            "schedule": { "kind": "daily", "hour": 9, "minute": 0 }
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(van_created.timezone, "America/Vancouver");
    // Verify against the host system tzdb for 2026-12-10 09:00 America/Vancouver
    // (on tzdata 2026f+ permanent DST: -07:00 => 16:00Z, never stale bundled 2025b rules).
    let van_tz = jiff::tz::TimeZone::get("America/Vancouver").unwrap();
    let expected_van_ts = van_tz
        .to_ambiguous_timestamp(jiff::civil::date(2026, 12, 10).at(9, 0, 0, 0))
        .compatible()
        .unwrap();
    assert_eq!(
        van_created.schedule.next_run_at,
        Some(expected_van_ts.as_millisecond())
    );
    assert_eq!(
        van_created.schedule.next_run_utc_offset_seconds,
        Some(van_tz.to_offset(expected_van_ts).seconds())
    );

    shanghai.close().await;
    ny.close().await;
    vancouver.close().await;
}

// Re-review round 2 item 1:
// (a) Scheduling across a DST boundary (December in America/New_York for July 15 09:00)
//     uses the target date's full timezone rule (EDT = UTC-4 => 13:00 UTC), not the
//     starting instant's offset (EST = UTC-5 => 14:00 UTC).
// (b) On a DST fall-back day (America/New_York 2027-11-07), a fixed daily 01:30 task
//     fires once (05:30 UTC, EDT) and does not fire again at 06:30 UTC (EST), and
//     `missed_window` agrees with `next_occurrence_ms`.
#[tokio::test]
async fn dst_cross_season_and_fall_back_fixed_time_fires_once() {
    let ny_tz = schedules::resolve_server_timezone(Some("America/New_York"));
    assert_eq!(ny_tz.name_at(0), "America/New_York");

    // Part A: December 2026 in America/New_York -> annual July 15 09:00 must be 2027-07-15T13:00:00Z.
    let dec_2026 = chrono::DateTime::parse_from_rfc3339("2026-12-10T12:00:00Z")
        .unwrap()
        .timestamp_millis();
    let expected_july_15_utc = chrono::DateTime::parse_from_rfc3339("2027-07-15T13:00:00Z")
        .unwrap()
        .timestamp_millis();
    let cross = ScheduleFixture::new_with_tz(json!({}), dec_2026, ny_tz.clone()).await;
    let annual: ScheduleResponse = cross
        .client
        .post("http://localhost/v1/schedules")
        .json(&json!({
            "name": "Midsummer check",
            "cwd": cross.project(),
            "prompt": "Check summer metrics",
            "schedule": { "kind": "cron", "expression": "0 9 15 7 *" }
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(annual.timezone, "America/New_York");
    assert_eq!(
        annual.schedule.next_run_at,
        Some(expected_july_15_utc),
        "July 15 09:00 America/New_York must be 13:00 UTC (EDT), not 14:00 UTC (EST)"
    );
    assert_eq!(annual.schedule.next_run_utc_offset_seconds, Some(-4 * 3600));
    // `missed_window` uses the exact same ZonedDateTime path and finds the same 13:00 UTC instant.
    let july_window_end = chrono::DateTime::parse_from_rfc3339("2027-07-15T15:00:00Z")
        .unwrap()
        .timestamp_millis();
    assert_eq!(
        ny_tz.missed_window(
            &ScheduleSpec::Cron {
                expression: "0 9 15 7 *".into()
            },
            dec_2026,
            july_window_end
        ),
        Some((expected_july_15_utc, expected_july_15_utc, 1))
    );
    cross.close().await;

    // Part B: Fall-back day 2027-11-07 in America/New_York (02:00 EDT -> 01:00 EST).
    // Daily 01:30 must fire once at 05:30 UTC (first 01:30, EDT) and NOT at 06:30 UTC (EST).
    let fall_back_start = chrono::DateTime::parse_from_rfc3339("2027-11-07T05:00:00Z")
        .unwrap()
        .timestamp_millis();
    let first_0130_utc = chrono::DateTime::parse_from_rfc3339("2027-11-07T05:30:00Z")
        .unwrap()
        .timestamp_millis();
    let next_day_0130_utc = chrono::DateTime::parse_from_rfc3339("2027-11-08T06:30:00Z")
        .unwrap()
        .timestamp_millis();

    let fallback = ScheduleFixture::new_with_tz(json!({}), fall_back_start, ny_tz.clone()).await;
    let daily: ScheduleResponse = fallback
        .client
        .post("http://localhost/v1/schedules")
        .json(&json!({
            "name": "Early morning job",
            "cwd": fallback.project(),
            "prompt": "Run early job",
            "schedule": { "kind": "daily", "hour": 1, "minute": 30 }
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = daily.schedule.id.clone();
    assert_eq!(daily.schedule.next_run_at, Some(first_0130_utc));
    assert_eq!(daily.schedule.next_run_utc_offset_seconds, Some(-4 * 3600));

    // Provide two replies so a buggy duplicate fire would actually succeed and show up in runs.
    fallback.respond(vec![
        reply("First 01:30 run.", 100, 50),
        reply("Unexpected duplicate run.", 100, 50),
    ]);

    // First 01:30 (EDT, 05:30:05Z) fires.
    fallback.clock.set(first_0130_utc + 5_000);
    fallback.app.schedules.tick(&fallback.app).await;
    let first_run = fallback
        .wait_for_run(&id, |r| r.status == ScheduleRunStatus::Completed)
        .await;
    assert_eq!(first_run.scheduled_at, first_0130_utc);
    assert_eq!(first_run.utc_offset_seconds, Some(-4 * 3600));

    // Walk across the fall-back repeat hour (06:00Z, 06:30Z = second 01:30 EST, 07:00Z = 02:00 EST).
    for ts in [
        "2027-11-07T06:00:05Z",
        "2027-11-07T06:30:05Z",
        "2027-11-07T07:00:05Z",
    ] {
        let ms = chrono::DateTime::parse_from_rfc3339(ts)
            .unwrap()
            .timestamp_millis();
        fallback.clock.set(ms);
        fallback.app.schedules.tick(&fallback.app).await;
    }

    let runs: ScheduleRunListResponse = fallback
        .client
        .get(format!("http://localhost/v1/schedules/{id}/runs"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        runs.data.len(),
        1,
        "daily 01:30 must fire only once on fall-back day, got: {:?}",
        runs.data
    );
    assert_eq!(runs.data[0].id, first_run.id);

    // Next occurrence after 07:00Z is the next day at 01:30 EST (06:30 UTC, -5h).
    let listed: ScheduleListResponse = fallback
        .client
        .get("http://localhost/v1/schedules")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(listed.data[0].next_run_at, Some(next_day_0130_utc));
    assert_eq!(listed.data[0].next_run_utc_offset_seconds, Some(-5 * 3600));

    // `missed_window` over the entire fall-back day (05:00Z..08:00Z) also counts exactly 1 run.
    let fall_back_end = chrono::DateTime::parse_from_rfc3339("2027-11-07T08:00:00Z")
        .unwrap()
        .timestamp_millis();
    assert_eq!(
        ny_tz.missed_window(
            &ScheduleSpec::Daily {
                hour: 1,
                minute: 30
            },
            fall_back_start,
            fall_back_end
        ),
        Some((first_0130_utc, first_0130_utc, 1))
    );

    fallback.close().await;
}

// ---------------------------------------------------------------------------
// P2-327: One-shot schedules (`once`, `scheduleOnce`, and `unknown` fallback)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn once_create_and_edit_reject_past_time_and_advertise_feature() {
    let start = local_ms(2026, 12, 10, 10, 0, 0);
    let fixture = ScheduleFixture::new(json!({}), start).await;

    // `/v1/info.features` advertises `"scheduleOnce"`.
    let info: InfoResponse = fixture
        .client
        .get("http://localhost/v1/info")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        info.features
            .as_ref()
            .unwrap()
            .iter()
            .any(|f| f == "scheduleOnce")
    );

    // Creating a `once` schedule with at == now or at < now is rejected with exact message.
    for bad_at in [start, start - 60_000] {
        let resp = fixture
            .client
            .post("http://localhost/v1/schedules")
            .json(&json!({
                "cwd": fixture.project(),
                "prompt": "Past once",
                "schedule": { "kind": "once", "at": bad_at }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let err: ErrorResponse = resp.json().await.unwrap();
        assert_eq!(err.code, ErrorCode::InvalidRequest);
        assert_eq!(err.message, "scheduled time is in the past");
    }

    // Creating a `once` schedule in the future succeeds and reports nextRunAt + offset.
    let target = start + 30 * 60_000;
    let created: ScheduleResponse = fixture
        .client
        .post("http://localhost/v1/schedules")
        .json(&json!({
            "cwd": fixture.project(),
            "prompt": "Run in 30m",
            "name": "Half-hour ping",
            "schedule": { "kind": "once", "at": target }
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(created.schedule.schedule, ScheduleSpec::Once { at: target });
    assert!(!created.schedule.paused);
    assert_eq!(created.schedule.next_run_at, Some(target));
    assert!(created.schedule.next_run_utc_offset_seconds.is_some());

    // Editing to a past or equal time is rejected with the exact message.
    let edit_resp = fixture
        .client
        .patch(format!(
            "http://localhost/v1/schedules/{}",
            created.schedule.id
        ))
        .json(&json!({
            "schedule": { "kind": "once", "at": start }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(edit_resp.status(), StatusCode::BAD_REQUEST);
    let err: ErrorResponse = edit_resp.json().await.unwrap();
    assert_eq!(err.code, ErrorCode::InvalidRequest);
    assert_eq!(err.message, "scheduled time is in the past");

    fixture.close().await;
}

#[tokio::test]
async fn once_fires_once_auto_pauses_and_manual_run_does_not_cancel_scheduled() {
    let start = local_ms(2026, 12, 10, 10, 0, 0);
    let target = start + 30 * 60_000;
    let fixture = ScheduleFixture::new(json!({}), start).await;

    let created: ScheduleResponse = fixture
        .client
        .post("http://localhost/v1/schedules")
        .json(&json!({
            "cwd": fixture.project(),
            "prompt": "Check release notes",
            "name": "One-shot check",
            "schedule": { "kind": "once", "at": target }
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = created.schedule.id.clone();

    // Manual Run Now at T+5m runs and completes without pausing or cancelling the scheduled run.
    fixture.clock.set(start + 5 * 60_000);
    fixture.respond(vec![reply("Manual reply", 100, 50)]);
    let manual: ScheduleRunResponse = fixture
        .client
        .post(format!("http://localhost/v1/schedules/{id}/run"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(manual.run.trigger, ScheduleTrigger::Manual);
    fixture
        .wait_for_run(&id, |r| {
            r.id == manual.run.id && r.status == ScheduleRunStatus::Completed
        })
        .await;

    let still_active: ScheduleResponse = fixture
        .client
        .get(format!("http://localhost/v1/schedules/{id}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!still_active.schedule.paused);
    assert_eq!(still_active.schedule.next_run_at, Some(target));

    // At T+30m the scheduled run fires once and immediately auto-pauses the task.
    fixture.clock.set(target);
    fixture.respond(vec![reply("Scheduled once reply", 120, 60)]);
    fixture.app.schedules.tick_at(&fixture.app, target).await;

    let scheduled_run = fixture
        .wait_for_run(&id, |r| {
            r.trigger == ScheduleTrigger::Scheduled && r.status == ScheduleRunStatus::Completed
        })
        .await;
    assert_eq!(scheduled_run.scheduled_at, target);
    assert_eq!(scheduled_run.started_at, Some(target));
    assert_eq!(scheduled_run.reason, None);
    assert!(scheduled_run.session_id.is_some());
    assert!(scheduled_run.cost.is_some());

    let after: ScheduleResponse = fixture
        .client
        .get(format!("http://localhost/v1/schedules/{id}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(after.schedule.paused);
    assert_eq!(after.schedule.next_run_at, None);
    assert!(after.schedule.updated_at >= target);

    // Later ticks do NOT trigger another run.
    fixture.clock.set(target + 60_000);
    fixture
        .app
        .schedules
        .tick_at(&fixture.app, target + 60_000)
        .await;
    fixture.clock.set(target + 3_600_000);
    fixture
        .app
        .schedules
        .tick_at(&fixture.app, target + 3_600_000)
        .await;

    let runs: ScheduleRunListResponse = fixture
        .client
        .get(format!("http://localhost/v1/schedules/{id}/runs"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let scheduled_count = runs
        .data
        .iter()
        .filter(|r| r.trigger == ScheduleTrigger::Scheduled)
        .count();
    assert_eq!(
        scheduled_count, 1,
        "expected only 1 scheduled run: {runs:?}"
    );

    fixture.close().await;
}

#[tokio::test]
async fn once_catches_up_after_downtime_and_sleep_with_scheduled_time_and_reason() {
    let start = local_ms(2026, 12, 10, 10, 0, 0);
    let once_at = start + 30 * 60_000; // 10:30
    let fixture = ScheduleFixture::new(json!({}), start).await;

    // Create a once schedule at 10:30 AND a daily schedule at 11:00 to confirm recurring still misses.
    let once_sched: ScheduleResponse = fixture
        .client
        .post("http://localhost/v1/schedules")
        .json(&json!({
            "cwd": fixture.project(),
            "prompt": "Catch up once",
            "name": "Downtime once",
            "schedule": { "kind": "once", "at": once_at }
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let once_id = once_sched.schedule.id.clone();

    let daily_sched: ScheduleResponse = fixture
        .client
        .post("http://localhost/v1/schedules")
        .json(&json!({
            "cwd": fixture.project(),
            "prompt": "Daily check",
            "name": "Daily job",
            "schedule": { "kind": "daily", "hour": 11, "minute": 0 }
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let daily_id = daily_sched.schedule.id.clone();

    // Part A: Server was stopped across 10:30 and 11:00, restarts 5 hours later at 15:00.
    let restarted_at = start + 5 * 3_600_000;
    let fixture = fixture.restart(restarted_at).await;
    fixture.respond(vec![reply("Late catchup reply", 80, 40)]);

    let late_run = fixture
        .wait_for_run(&once_id, |r| r.status == ScheduleRunStatus::Completed)
        .await;
    assert_eq!(late_run.trigger, ScheduleTrigger::Scheduled);
    assert_eq!(late_run.scheduled_at, once_at);
    assert_eq!(late_run.started_at, Some(restarted_at));
    assert!(
        late_run
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("Ran late")),
        "expected late reason, got {:?}",
        late_run.reason
    );

    // No `missed` run was recorded for the once schedule, and it is now auto-paused.
    let once_runs: ScheduleRunListResponse = fixture
        .client
        .get(format!("http://localhost/v1/schedules/{once_id}/runs"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(once_runs.data.len(), 1);
    assert!(
        once_runs
            .data
            .iter()
            .all(|r| r.status != ScheduleRunStatus::Missed)
    );
    let after_once: ScheduleResponse = fixture
        .client
        .get(format!("http://localhost/v1/schedules/{once_id}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(after_once.schedule.paused);
    assert_eq!(after_once.schedule.next_run_at, None);

    // Recurring daily schedule still recorded `missed` and did NOT catch up.
    let daily_runs: ScheduleRunListResponse = fixture
        .client
        .get(format!("http://localhost/v1/schedules/{daily_id}/runs"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(daily_runs.data.len(), 1);
    assert_eq!(daily_runs.data[0].status, ScheduleRunStatus::Missed);

    // Part B: Machine slept while server stayed running (large tick jump).
    let sleep_target = restarted_at + 10 * 60_000;
    let sleep_sched: ScheduleResponse = fixture
        .client
        .post("http://localhost/v1/schedules")
        .json(&json!({
            "cwd": fixture.project(),
            "prompt": "Catch up after sleep",
            "name": "Sleep once",
            "schedule": { "kind": "once", "at": sleep_target }
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let sleep_id = sleep_sched.schedule.id.clone();

    let wake_at = sleep_target + 3 * 3_600_000;
    fixture.clock.set(wake_at);
    fixture.respond(vec![reply("Wake catchup reply", 80, 40)]);
    fixture.app.schedules.tick_at(&fixture.app, wake_at).await;

    let wake_run = fixture
        .wait_for_run(&sleep_id, |r| r.status == ScheduleRunStatus::Completed)
        .await;
    assert_eq!(wake_run.scheduled_at, sleep_target);
    assert_eq!(wake_run.started_at, Some(wake_at));
    assert!(
        wake_run
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("Ran late")),
        "expected late reason after sleep, got {:?}",
        wake_run.reason
    );

    let sleep_runs: ScheduleRunListResponse = fixture
        .client
        .get(format!("http://localhost/v1/schedules/{sleep_id}/runs"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sleep_runs.data.len(), 1);

    fixture.close().await;
}

#[tokio::test]
async fn once_waits_for_active_run_instead_of_skipping() {
    let start = local_ms(2026, 12, 10, 10, 0, 0);
    let target = start + 10 * 60_000;
    let fixture = ScheduleFixture::new(json!({}), start).await;

    let created: ScheduleResponse = fixture
        .client
        .post("http://localhost/v1/schedules")
        .json(&json!({
            "cwd": fixture.project(),
            "prompt": "Wait for previous run",
            "name": "Queued once",
            "schedule": { "kind": "once", "at": target }
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = created.schedule.id.clone();

    // Start a manual run at T+9m and hold its model response so it stays Running past T+10m.
    fixture.clock.set(start + 9 * 60_000);
    let manual: ScheduleRunResponse = fixture
        .client
        .post(format!("http://localhost/v1/schedules/{id}/run"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(manual.run.status, ScheduleRunStatus::Running);

    // Tick at T+10m while the manual run is still active: must NOT skip and must NOT pause.
    fixture.clock.set(target);
    fixture.app.schedules.tick_at(&fixture.app, target).await;

    let runs_during: ScheduleRunListResponse = fixture
        .client
        .get(format!("http://localhost/v1/schedules/{id}/runs"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(runs_during.data.len(), 1);
    assert_eq!(runs_during.data[0].id, manual.run.id);
    assert!(
        runs_during
            .data
            .iter()
            .all(|r| r.status != ScheduleRunStatus::Skipped)
    );
    let sched_during: ScheduleResponse = fixture
        .client
        .get(format!("http://localhost/v1/schedules/{id}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!sched_during.schedule.paused);

    // Advance slightly (still active) and finish the manual run, plus queue the scheduled reply.
    let finish_ms = target + 20_000;
    fixture.clock.set(finish_ms);
    fixture.respond(vec![
        reply("Manual finished", 50, 20),
        reply("Scheduled ran after manual", 60, 30),
    ]);

    fixture
        .wait_for_run(&id, |r| {
            r.id == manual.run.id && r.status == ScheduleRunStatus::Completed
        })
        .await;

    // The due one-shot run automatically launches once the manual run finishes.
    let scheduled = fixture
        .wait_for_run(&id, |r| {
            r.trigger == ScheduleTrigger::Scheduled && r.status == ScheduleRunStatus::Completed
        })
        .await;
    assert_eq!(scheduled.scheduled_at, target);
    assert_eq!(scheduled.started_at, Some(finish_ms));

    let all_runs: ScheduleRunListResponse = fixture
        .client
        .get(format!("http://localhost/v1/schedules/{id}/runs"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(all_runs.data.len(), 2);
    assert!(
        all_runs
            .data
            .iter()
            .all(|r| r.status != ScheduleRunStatus::Skipped)
    );
    let sched_after: ScheduleResponse = fixture
        .client
        .get(format!("http://localhost/v1/schedules/{id}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(sched_after.schedule.paused);
    assert_eq!(sched_after.schedule.next_run_at, None);

    fixture.close().await;
}

#[tokio::test]
async fn once_pause_resume_and_edit_to_future_auto_resumes() {
    let start = local_ms(2026, 12, 10, 10, 0, 0);
    let target = start + 30 * 60_000;
    let fixture = ScheduleFixture::new(json!({}), start).await;

    let created: ScheduleResponse = fixture
        .client
        .post("http://localhost/v1/schedules")
        .json(&json!({
            "cwd": fixture.project(),
            "prompt": "Pause and resume test",
            "name": "Pausable once",
            "schedule": { "kind": "once", "at": target }
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = created.schedule.id.clone();

    // Pause at T+5m, resume at T+10m (target still in future) -> succeeds.
    fixture.clock.set(start + 5 * 60_000);
    let paused: ScheduleResponse = fixture
        .client
        .post(format!("http://localhost/v1/schedules/{id}/pause"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(paused.schedule.paused);
    assert_eq!(paused.schedule.next_run_at, None);

    fixture.clock.set(start + 10 * 60_000);
    let resumed: ScheduleResponse = fixture
        .client
        .post(format!("http://localhost/v1/schedules/{id}/resume"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!resumed.schedule.paused);
    assert_eq!(resumed.schedule.next_run_at, Some(target));

    // Pause again before target, then pass target: paused once does NOT fire.
    fixture.clock.set(start + 15 * 60_000);
    fixture
        .client
        .post(format!("http://localhost/v1/schedules/{id}/pause"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    let after_target = target + 5 * 60_000;
    fixture.clock.set(after_target);
    fixture
        .app
        .schedules
        .tick_at(&fixture.app, after_target)
        .await;
    let runs_empty: ScheduleRunListResponse = fixture
        .client
        .get(format!("http://localhost/v1/schedules/{id}/runs"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(runs_empty.data.is_empty());

    // Resuming after the scheduled time has passed is rejected with the exact message.
    let resume_resp = fixture
        .client
        .post(format!("http://localhost/v1/schedules/{id}/resume"))
        .send()
        .await
        .unwrap();
    assert_eq!(resume_resp.status(), StatusCode::BAD_REQUEST);
    let err: ErrorResponse = resume_resp.json().await.unwrap();
    assert_eq!(err.code, ErrorCode::InvalidRequest);
    assert_eq!(
        err.message,
        "scheduled time has passed; edit the time first"
    );

    // PATCH with paused=false and no new future time is also rejected.
    let patch_resume_resp = fixture
        .client
        .patch(format!("http://localhost/v1/schedules/{id}"))
        .json(&json!({ "paused": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(patch_resume_resp.status(), StatusCode::BAD_REQUEST);
    let patch_err: ErrorResponse = patch_resume_resp.json().await.unwrap();
    assert_eq!(patch_err.code, ErrorCode::InvalidRequest);
    assert_eq!(
        patch_err.message,
        "scheduled time has passed; edit the time first"
    );

    // Editing time to a future timestamp automatically resumes (`paused: false`).
    let new_target = after_target + 20 * 60_000;
    let edited: ScheduleResponse = fixture
        .client
        .patch(format!("http://localhost/v1/schedules/{id}"))
        .json(&json!({
            "schedule": { "kind": "once", "at": new_target }
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!edited.schedule.paused);
    assert_eq!(edited.schedule.next_run_at, Some(new_target));

    // At new_target, it fires once and auto-pauses.
    fixture.clock.set(new_target);
    fixture.respond(vec![reply("Rescheduled once reply", 40, 20)]);
    fixture
        .app
        .schedules
        .tick_at(&fixture.app, new_target)
        .await;
    let run = fixture
        .wait_for_run(&id, |r| r.status == ScheduleRunStatus::Completed)
        .await;
    assert_eq!(run.scheduled_at, new_target);

    let done: ScheduleResponse = fixture
        .client
        .get(format!("http://localhost/v1/schedules/{id}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(done.schedule.paused);
    assert_eq!(done.schedule.next_run_at, None);

    fixture.close().await;
}

#[tokio::test]
async fn unknown_schedule_kind_reads_safely_and_rejects_create_or_edit() {
    let start = local_ms(2026, 12, 10, 10, 0, 0);
    let fixture = ScheduleFixture::new(json!({}), start).await;

    // Server rejects create with an unknown / future schedule kind.
    for payload in [
        json!({ "kind": "unknown" }),
        json!({ "kind": "futureInterval", "everySeconds": 300 }),
    ] {
        let resp = fixture
            .client
            .post("http://localhost/v1/schedules")
            .json(&json!({
                "cwd": fixture.project(),
                "prompt": "Bad kind",
                "schedule": payload
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let err: ErrorResponse = resp.json().await.unwrap();
        assert_eq!(err.code, ErrorCode::InvalidRequest);
    }

    // Create a normal daily schedule, then verify PATCH rejects unknown schedule kind.
    let created: ScheduleResponse = fixture
        .client
        .post("http://localhost/v1/schedules")
        .json(&json!({
            "cwd": fixture.project(),
            "prompt": "Normal daily",
            "name": "Daily",
            "schedule": { "kind": "daily", "hour": 9, "minute": 0 }
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let patch_resp = fixture
        .client
        .patch(format!(
            "http://localhost/v1/schedules/{}",
            created.schedule.id
        ))
        .json(&json!({
            "schedule": { "kind": "futureInterval", "everySeconds": 300 }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(patch_resp.status(), StatusCode::BAD_REQUEST);
    let patch_err: ErrorResponse = patch_resp.json().await.unwrap();
    assert_eq!(patch_err.code, ErrorCode::InvalidRequest);

    // Stop the server first, inject a future schedule kind into schedules.json on disk, then boot.
    let sessions = fixture.app.begin_drain().await;
    for session in sessions {
        let _ = session.close_for_shutdown().await;
    }
    fixture.app.schedules.shutdown(&fixture.app).await;
    fixture.stop.cancel();
    for server in fixture.servers {
        let _ = server.await;
    }

    let state_file = fixture.root.path().join("state/schedules.json");
    let project = fixture
        .root
        .path()
        .join("project")
        .to_string_lossy()
        .into_owned();
    let mut on_disk: Value = serde_json::from_slice(&std::fs::read(&state_file).unwrap()).unwrap();
    on_disk["schedules"].as_array_mut().unwrap().push(json!({
        "id": "sched-future-1",
        "name": "Future task",
        "cwd": project,
        "prompt": "From newer version",
        "schedule": { "kind": "interval", "seconds": 600 },
        "approvalPolicy": "autoReview",
        "paused": false,
        "createdAt": start,
        "updatedAt": start,
        "lastCheckedAt": start
    }));
    std::fs::write(&state_file, serde_json::to_vec_pretty(&on_disk).unwrap()).unwrap();

    let fixture = ScheduleFixture::boot_on(fixture.root, start + 60_000).await;
    fixture
        .app
        .schedules
        .tick_at(&fixture.app, start + 120_000)
        .await;

    let listed: ScheduleListResponse = fixture
        .client
        .get("http://localhost/v1/schedules")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(listed.data.len(), 2);
    let unknown_task = listed
        .data
        .iter()
        .find(|s| s.id == "sched-future-1")
        .expect("unknown task preserved in list");
    assert_eq!(unknown_task.schedule, ScheduleSpec::Unknown);
    assert_eq!(unknown_task.next_run_at, None);

    fixture.close().await;
}

#[tokio::test]
async fn patch_with_unchanged_future_once_keeps_manual_pause() {
    let start = local_ms(2026, 12, 10, 10, 0, 0);
    let target = start + 30 * 60_000;
    let fixture = ScheduleFixture::new(json!({}), start).await;

    let created: ScheduleResponse = fixture
        .client
        .post("http://localhost/v1/schedules")
        .json(&json!({
            "cwd": fixture.project(),
            "prompt": "Check release",
            "name": "Before rename",
            "schedule": { "kind": "once", "at": target }
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = created.schedule.id.clone();

    // Manually pause before the scheduled time.
    let paused: ScheduleResponse = fixture
        .client
        .post(format!("http://localhost/v1/schedules/{id}/pause"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(paused.schedule.paused);

    // PATCH renaming the task while resending the exact same `once` schedule must stay paused.
    let renamed: ScheduleResponse = fixture
        .client
        .patch(format!("http://localhost/v1/schedules/{id}"))
        .json(&json!({
            "name": "After rename",
            "schedule": { "kind": "once", "at": target }
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(renamed.schedule.name, "After rename");
    assert!(
        renamed.schedule.paused,
        "resending unchanged once schedule must not unpause"
    );
    assert_eq!(renamed.schedule.next_run_at, None);

    // Passing the scheduled time while still paused must NOT fire it.
    fixture.clock.set(target);
    fixture.app.schedules.tick_at(&fixture.app, target).await;
    let runs: ScheduleRunListResponse = fixture
        .client
        .get(format!("http://localhost/v1/schedules/{id}/runs"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(runs.data.is_empty());

    // Changing to a *different* future once time still auto-resumes.
    let new_target = target + 15 * 60_000;
    let rescheduled: ScheduleResponse = fixture
        .client
        .patch(format!("http://localhost/v1/schedules/{id}"))
        .json(&json!({
            "schedule": { "kind": "once", "at": new_target }
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!rescheduled.schedule.paused);
    assert_eq!(rescheduled.schedule.next_run_at, Some(new_target));

    // Explicit `paused: true` alongside a new future once time is respected.
    let newer_target = new_target + 15 * 60_000;
    let kept_paused: ScheduleResponse = fixture
        .client
        .patch(format!("http://localhost/v1/schedules/{id}"))
        .json(&json!({
            "schedule": { "kind": "once", "at": newer_target },
            "paused": true
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(kept_paused.schedule.paused);
    assert_eq!(kept_paused.schedule.next_run_at, None);

    fixture.close().await;
}

#[tokio::test]
async fn inbox_lists_retained_results_across_tasks_and_marks_them_read() {
    let start = local_ms(2026, 12, 10, 8, 0, 0);
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let state = root.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(state.join("config.json"), json!({"base_url":"http://127.0.0.1:1/v1","model":"fake","api_key":"test-only","context_window":1048576}).to_string()).unwrap();
    let mut runs = Vec::new();
    for (id, schedule, status, read) in [
        ("legacy", "a", "completed", None),
        ("legacy-active", "a", "running", None),
        ("one", "a", "failed", Some(false)),
        ("two", "b", "interrupted", Some(false)),
        ("three", "b", "completed", Some(false)),
    ] {
        let mut run = json!({"id": id, "scheduleId": schedule, "scheduleName": schedule,
            "trigger": "manual", "status": status, "scheduledAt": start});
        if let Some(read) = read {
            run["read"] = json!(read);
        }
        runs.push(run);
    }
    std::fs::write(
        state.join("schedules.json"),
        json!({"version":1,"runs":runs}).to_string(),
    )
    .unwrap();
    let fixture = ScheduleFixture::boot_on(root, start).await;
    let list = async |path: &str| {
        fixture
            .client
            .get(format!("http://localhost/v1/{path}"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()
    };
    let page = list("scheduleRuns?limit=1").await;
    assert_eq!(page["unreadCount"], 3);
    assert_eq!(page["waitingApprovalCount"], 0);
    assert_eq!(page["data"][0]["read"], true);
    let page = list("schedules/b/runs?unread=true&limit=1").await;
    assert_eq!(page["unreadCount"], 2);
    assert_eq!(page["data"].as_array().unwrap().len(), 1);
    assert_eq!(page["data"][0]["id"], "two");
    for (path, remaining) in [("scheduleRuns/two/read", 2), ("scheduleRuns/read", 0)] {
        fixture
            .client
            .post(format!("http://localhost/v1/{path}"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        let page = list("scheduleRuns?unread=true").await;
        assert_eq!(page["unreadCount"], remaining);
        assert_eq!(page["data"].as_array().unwrap().len(), remaining);
    }
    fixture.close().await;
}

#[tokio::test]
async fn inbox_stream_tracks_approvals_results_and_reads_without_attaching() {
    use eventsource_stream::Eventsource;
    use futures_util::StreamExt;

    let start = local_ms(2026, 12, 10, 8, 0, 0);
    let fixture = ScheduleFixture::new(json!({}), start).await;
    let send = async |request: reqwest::RequestBuilder| {
        request.send().await.unwrap().error_for_status().unwrap()
    };
    let stream_client = reqwest::Client::builder()
        .no_proxy()
        .unix_socket(fixture.socket.clone())
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let subscribe = async || {
        send(
            stream_client
                .get("http://localhost/v1/scheduleEvents")
                .header("Last-Event-ID", "999"),
        )
        .await
        .bytes_stream()
        .eventsource()
        .map(|frame| serde_json::from_str::<Value>(&frame.unwrap().data).unwrap())
    };
    let mut events = subscribe().await;
    let created: ScheduleResponse = send(fixture.client.post("http://localhost/v1/schedules").json(&json!({
        "cwd": fixture.project(), "prompt": "Inspect the project", "approvalPolicy":"alwaysAsk",
        "schedule": {"kind":"daily", "hour":9, "minute":0}
    }))).await.json().await.unwrap();
    let task = created.schedule.id;
    for decision in ["accept", "decline"] {
        fixture.respond(vec![
            shell_call("printf report > report.txt", 10, 5),
            reply("Finished.", 10, 5),
        ]);
        let run: ScheduleRunResponse = send(
            fixture
                .client
                .post(format!("http://localhost/v1/schedules/{task}/run")),
        )
        .await
        .json()
        .await
        .unwrap();
        // The run can be created before the client even consumes the snapshot.
        if decision == "accept" {
            assert_eq!(
                events.next().await.unwrap(),
                json!({"type":"snapshot","unreadCount":0,"waitingApprovalCount":0})
            );
        }
        let rid = run.run.id;
        let sid = run.run.session_id.unwrap();
        let change = |status: &str, read: bool, unread: usize, waiting: usize| {
            json!({
                "type":"runChanged","runId":rid,"scheduleId":task,"status":status,"read":read,
                "unreadCount":unread,"waitingApprovalCount":waiting
            })
        };
        assert_eq!(events.next().await.unwrap(), change("running", true, 0, 0));
        assert_eq!(
            events.next().await.unwrap(),
            change("waitingApproval", true, 0, 1)
        );
        let counts: Value = send(fixture.client.get(format!(
            "http://localhost/v1/schedules/{task}/runs?unread=true&limit=0"
        )))
        .await
        .json()
        .await
        .unwrap();
        assert_eq!(counts["waitingApprovalCount"], 1);
        assert_eq!(counts["data"], json!([]));
        let other: Value = send(
            fixture
                .client
                .get("http://localhost/v1/schedules/other/runs"),
        )
        .await
        .json()
        .await
        .unwrap();
        assert_eq!(other["waitingApprovalCount"], 0);
        let session_url = format!("http://localhost/v1/sessions/{sid}");
        let snapshot: SessionReadResponse = send(fixture.client.get(&session_url))
            .await
            .json()
            .await
            .unwrap();
        let request_id = &snapshot.session.pending_requests[0].id;
        send(
            fixture
                .client
                .post(format!("{session_url}/requests/{request_id}"))
                .json(&json!({"decision":decision,"clientName":"test"})),
        )
        .await;
        assert_eq!(events.next().await.unwrap(), change("running", true, 0, 0));
        assert_eq!(
            events.next().await.unwrap(),
            change("completed", false, 1, 0)
        );
        assert!(
            fixture.app.opened_session(&sid).await.is_none(),
            "global subscriber must not keep the session open"
        );
        send(
            fixture
                .client
                .post(format!("{session_url}/resume"))
                .json(&json!({})),
        )
        .await;
        send(fixture.client.get(&session_url)).await;
        for path in [
            "sessions",
            "info",
            &format!("events?session={sid}"),
            &format!("events?session={sid}&observe=true"),
        ] {
            drop(send(fixture.client.get(format!("http://localhost/v1/{path}"))).await);
        }
        let mut reconnected = subscribe().await;
        assert_eq!(
            reconnected.next().await.unwrap(),
            json!({"type":"snapshot","unreadCount":1,"waitingApprovalCount":0})
        );
        drop(reconnected);
        if decision == "accept" {
            send(
                fixture
                    .client
                    .post(format!("http://localhost/v1/scheduleRuns/{rid}/read")),
            )
            .await;
            assert_eq!(
                events.next().await.unwrap(),
                change("completed", true, 0, 0)
            );
        } else {
            send(fixture.client.post("http://localhost/v1/scheduleRuns/read")).await;
            assert_eq!(
                events.next().await.unwrap(),
                json!({"type":"allRead","unreadCount":0,"waitingApprovalCount":0})
            );
        }
    }
    // A scheduled launch can also fail before a session opens.
    std::fs::remove_dir_all(fixture.project()).unwrap();
    fixture.clock.set(local_ms(2026, 12, 10, 9, 0, 1));
    fixture.app.schedules.tick(&fixture.app).await;
    assert_eq!(events.next().await.unwrap()["status"], "running");
    let failed = events.next().await.unwrap();
    assert_eq!(failed["status"], "failed");
    assert_eq!(failed["read"], false);
    assert_eq!(failed["unreadCount"], 1);
    drop(events);
    fixture.close().await;
}
