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
            .unix_socket(socket)
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();
        Self {
            root,
            clock,
            app,
            client,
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
    fixture.app.schedules.push_test_runs(skipped_runs).await;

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
