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
            schedules: schedules::Scheduler::with_clock(clock.clone()),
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
