use axum::{
    Json, Router,
    routing::{get, post},
};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    convert::Infallible,
    fs,
    path::Path,
    process::Output,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

struct FakeModel {
    url: String,
    replies: Arc<Mutex<VecDeque<Value>>>,
    stop: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl FakeModel {
    async fn start() -> Self {
        let replies = Arc::new(Mutex::new(VecDeque::<Value>::new()));
        let stop = CancellationToken::new();
        let router = Router::new().route(
            "/v1/chat/completions",
            post({
                let replies = replies.clone();
                move |Json(_req): Json<Value>| {
                    let replies = replies.clone();
                    async move {
                        let response = replies
                            .lock()
                            .unwrap()
                            .pop_front()
                            .unwrap_or_else(|| {
                                json!({
                                    "choices": [{"index": 0, "delta": {"content": "Scheduled reply."}, "finish_reason": "stop"}],
                                    "usage": {"prompt_tokens": 100, "completion_tokens": 50, "total_tokens": 150}
                                })
                            });
                        let body = format!("data: {response}\n\ndata: [DONE]\n\n");
                        let stream = futures_util::stream::once(async move {
                            Ok::<_, Infallible>(body)
                        });
                        (
                            [("content-type", "text/event-stream")],
                            axum::body::Body::from_stream(stream),
                        )
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let shutdown = stop.clone();
        let task = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(shutdown.cancelled_owned())
                .await
                .unwrap();
        });
        Self {
            url,
            replies,
            stop,
            task,
        }
    }

    async fn stop(self) {
        self.stop.cancel();
        let _ = self.task.await;
    }
}

struct TestServer {
    root: tempfile::TempDir,
    child: tokio::process::Child,
    tcp_addr: std::net::SocketAddr,
}

impl TestServer {
    async fn start(model_url: &str) -> Self {
        Self::start_with_tz(model_url, None).await
    }

    async fn start_with_tz(model_url: &str, tz: Option<&str>) -> Self {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        fs::create_dir_all(root.path().join("home")).unwrap();
        fs::create_dir_all(root.path().join("state")).unwrap();
        fs::create_dir_all(root.path().join("project")).unwrap();
        let reserved = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let tcp_addr = reserved.local_addr().unwrap();
        let config = json!({
            "__test_session_environment": true,
            "base_url": model_url,
            "model": "fake",
            "context_window": 1048576,
            "api_key": "test-only",
            "sandbox": false,
            "prompt_suggestions": false,
            "prices": {
                "fake": {
                    "peak": { "cache_hit": 0.0, "cache_miss": 1000.0, "output": 2000.0 }
                }
            },
            "remote": { "listen": [tcp_addr.to_string()] }
        });
        fs::write(root.path().join("state/config.json"), config.to_string()).unwrap();
        // Trust the project directory on the server.
        let project = root.path().join("project").canonicalize().unwrap();
        fs::write(
            root.path().join("state/trusted_folders.json"),
            serde_json::to_string(&[&project]).unwrap(),
        )
        .unwrap();
        drop(reserved);

        let log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(root.path().join("server.log"))
            .unwrap();
        let mut serve_cmd = Command::new(env!("CARGO_BIN_EXE_canter"));
        serve_cmd
            .arg("serve")
            .env_clear()
            .env("HOME", root.path().join("home"))
            .env("CANTER_HOME", root.path().join("state"))
            .current_dir(root.path())
            .stdin(std::process::Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .kill_on_drop(true);
        if let Some(tz) = tz {
            serve_cmd.env("TZ", tz);
        }
        let child = serve_cmd.spawn().unwrap();
        let mut server = Self {
            root,
            child,
            tcp_addr,
        };
        server.wait_ready().await;
        server
    }

    async fn wait_ready(&mut self) {
        let sock = self.root.path().join("state/server.sock");
        let client = reqwest::Client::builder()
            .no_proxy()
            .unix_socket(sock)
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < deadline {
            if let Ok(resp) = client.get("http://localhost/v1/info").send().await
                && resp.status().is_success()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("server did not become ready in time");
    }

    async fn run_cli(
        &self,
        args: &[&str],
        state_dir: &Path,
        cwd: &Path,
        stdin: Option<&str>,
    ) -> Output {
        self.run_cli_with_tz(args, state_dir, cwd, stdin, None)
            .await
    }

    async fn run_cli_with_tz(
        &self,
        args: &[&str],
        state_dir: &Path,
        cwd: &Path,
        stdin: Option<&str>,
        tz: Option<&str>,
    ) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_canter"));
        cmd.args(args)
            .env_clear()
            .env("HOME", self.root.path().join("home"))
            .env("CANTER_HOME", state_dir)
            .current_dir(cwd)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        if let Some(tz) = tz {
            cmd.env("TZ", tz);
        }
        if stdin.is_some() {
            cmd.stdin(std::process::Stdio::piped());
        } else {
            cmd.stdin(std::process::Stdio::null());
        }
        let mut child = cmd.spawn().unwrap();
        if let Some(input) = stdin {
            use tokio::io::AsyncWriteExt;
            let mut pipe = child.stdin.take().unwrap();
            pipe.write_all(input.as_bytes()).await.unwrap();
            drop(pipe);
        }
        child.wait_with_output().await.unwrap()
    }

    async fn stop(mut self) {
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
    }
}

fn stdout_str(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr_str(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn extract_schedule_id(output: &str) -> String {
    output
        .split_whitespace()
        .find(|w| w.starts_with("sched-"))
        .expect("schedule id in output")
        .to_string()
}

#[tokio::test]
async fn schedule_cli_local_and_remote_main_paths() {
    let model = FakeModel::start().await;
    let server = TestServer::start(&model.url).await;
    let state = server.root.path().join("state");
    let project = server.root.path().join("project");
    let project_str = project.to_string_lossy().into_owned();

    // --- Local path ---
    let add = server
        .run_cli(
            &[
                "schedule",
                "add",
                "--cwd",
                &project_str,
                "--at",
                "09:00",
                "--days",
                "mon-fri",
                "--prompt",
                "Check local status",
                "--name",
                "Local check",
            ],
            &state,
            &project,
            None,
        )
        .await;
    assert!(add.status.success(), "stderr: {}", stderr_str(&add));
    let out = stdout_str(&add);
    assert!(out.contains("Created schedule"), "{out}");
    assert!(out.contains("mon-fri 09:00"), "{out}");
    assert!(out.contains("auto-review"), "{out}");
    let id = extract_schedule_id(&out);

    let list = server
        .run_cli(&["schedule", "list"], &state, &project, None)
        .await;
    assert!(list.status.success(), "stderr: {}", stderr_str(&list));
    let list_out = stdout_str(&list);
    assert!(list_out.contains("Local check"), "{list_out}");
    assert!(list_out.contains(&id), "{list_out}");

    let edit = server
        .run_cli(
            &[
                "schedule",
                "edit",
                &id,
                "--name",
                "Local check v2",
                "--mode",
                "ask-for-execution",
            ],
            &state,
            &project,
            None,
        )
        .await;
    assert!(edit.status.success(), "stderr: {}", stderr_str(&edit));
    assert!(stdout_str(&edit).contains("Local check v2"));

    let pause = server
        .run_cli(&["schedule", "pause", &id], &state, &project, None)
        .await;
    assert!(pause.status.success(), "stderr: {}", stderr_str(&pause));
    assert!(stdout_str(&pause).contains("Paused schedule"));

    let resume = server
        .run_cli(&["schedule", "resume", &id], &state, &project, None)
        .await;
    assert!(resume.status.success(), "stderr: {}", stderr_str(&resume));
    assert!(stdout_str(&resume).contains("Resumed schedule"));

    let run = server
        .run_cli(&["schedule", "run", &id], &state, &project, None)
        .await;
    assert!(run.status.success(), "stderr: {}", stderr_str(&run));
    assert!(stdout_str(&run).contains("Started manual run"));

    // Poll until the run shows up as completed with cost.
    let mut runs_out = String::new();
    for _ in 0..50 {
        let runs = server
            .run_cli(&["schedule", "runs", &id], &state, &project, None)
            .await;
        assert!(runs.status.success(), "stderr: {}", stderr_str(&runs));
        runs_out = stdout_str(&runs);
        if runs_out.contains("completed") && runs_out.contains("$0.20") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(runs_out.contains("completed"), "{runs_out}");
    assert!(runs_out.contains("$0.20"), "{runs_out}");

    assert!(runs_out.contains("[unread]"), "{runs_out}");
    let unread = server
        .run_cli(
            &["schedule", "runs", "--unread", &id],
            &state,
            &project,
            None,
        )
        .await;
    assert!(unread.status.success(), "{}", stderr_str(&unread));
    let run_id = stdout_str(&run)
        .split_whitespace()
        .nth(3)
        .unwrap()
        .to_owned();
    assert!(stdout_str(&unread).contains(&run_id));
    let read = server
        .run_cli(&["schedule", "read", &run_id], &state, &project, None)
        .await;
    assert!(read.status.success(), "{}", stderr_str(&read));
    let unread = server
        .run_cli(&["schedule", "runs", "--unread"], &state, &project, None)
        .await;
    assert!(unread.status.success());
    assert!(!stdout_str(&unread).contains(&run_id));

    // --- Remote (`--server`) path ---
    // Issue a remote token on the server, and configure a separate client CANTER_HOME.
    let token_out = server
        .run_cli(
            &["remote", "token", "add", "laptop"],
            &state,
            &project,
            None,
        )
        .await;
    assert!(
        token_out.status.success(),
        "stderr: {}",
        stderr_str(&token_out)
    );
    let token = stdout_str(&token_out).trim().to_string();

    let client_state = server.root.path().join("client-state");
    fs::create_dir_all(&client_state).unwrap();
    let url = format!("http://{}", server.tcp_addr);
    let add_remote = server
        .run_cli(
            &["remote", "add", "box", &url],
            &client_state,
            &project,
            Some(&format!("{token}\n")),
        )
        .await;
    assert!(
        add_remote.status.success(),
        "stderr: {}",
        stderr_str(&add_remote)
    );

    let http = reqwest::Client::new();
    use eventsource_stream::Eventsource;
    use futures_util::StreamExt;
    let response = http
        .get(format!("{url}/v1/scheduleEvents"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    let mut stream = response
        .error_for_status()
        .unwrap()
        .bytes_stream()
        .eventsource();
    let first = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&first.data).unwrap()["type"],
        "snapshot"
    );
    drop(stream);
    let read = server
        .run_cli(
            &["--server", "box", "schedule", "read", "--all"],
            &client_state,
            &project,
            None,
        )
        .await;
    assert!(read.status.success(), "{}", stderr_str(&read));

    let remote_add = server
        .run_cli(
            &[
                "--server",
                "box",
                "schedule",
                "add",
                "--cwd",
                &project_str,
                "--cron",
                "0 10 * * 1-5",
                "--prompt",
                "Remote check",
                "--name",
                "Remote job",
            ],
            &client_state,
            &project,
            None,
        )
        .await;
    assert!(
        remote_add.status.success(),
        "stderr: {}",
        stderr_str(&remote_add)
    );
    let remote_id = extract_schedule_id(&stdout_str(&remote_add));

    let remote_list = server
        .run_cli(
            &["--server", "box", "schedule", "list"],
            &client_state,
            &project,
            None,
        )
        .await;
    assert!(
        remote_list.status.success(),
        "stderr: {}",
        stderr_str(&remote_list)
    );
    assert!(stdout_str(&remote_list).contains("Remote job"));

    let remote_run = server
        .run_cli(
            &["--server", "box", "schedule", "run", &remote_id],
            &client_state,
            &project,
            None,
        )
        .await;
    assert!(
        remote_run.status.success(),
        "stderr: {}",
        stderr_str(&remote_run)
    );
    assert!(stdout_str(&remote_run).contains("Started manual run"));

    let remote_rm = server
        .run_cli(
            &["--server", "box", "schedule", "rm", &remote_id],
            &client_state,
            &project,
            None,
        )
        .await;
    assert!(
        remote_rm.status.success(),
        "stderr: {}",
        stderr_str(&remote_rm)
    );
    assert!(stdout_str(&remote_rm).contains("Removed schedule"));

    // Clean up local schedule too.
    let rm = server
        .run_cli(&["schedule", "rm", &id], &state, &project, None)
        .await;
    assert!(rm.status.success(), "stderr: {}", stderr_str(&rm));

    let _ = model.replies;
    server.stop().await;
    model.stop().await;
}

#[tokio::test]
async fn schedule_cli_reports_clear_upgrade_hint_when_server_lacks_feature() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let home = root.path().join("home");
    let state = root.path().join("state");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&state).unwrap();

    // Fake legacy remote server whose `/v1/info.features` omits `"schedules"`.
    let stop = CancellationToken::new();
    let router = Router::new().route(
        "/v1/info",
        get(|| async {
            Json(json!({
                "features": ["doctor", "autoReview"],
                "serverVersion": "0.1.0 · old",
                "protocolVersion": 1,
                "sessions": []
            }))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let shutdown = stop.clone();
    let task = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(shutdown.cancelled_owned())
            .await
            .unwrap();
    });

    // Save remote entry in `state`.
    let mut add = Command::new(env!("CARGO_BIN_EXE_canter"))
        .args(["remote", "add", "legacy", &format!("http://{addr}")])
        .env_clear()
        .env("HOME", &home)
        .env("CANTER_HOME", &state)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    {
        use tokio::io::AsyncWriteExt;
        add.stdin
            .take()
            .unwrap()
            .write_all(b"dummy-token\n")
            .await
            .unwrap();
    }
    let add_out = add.wait_with_output().await.unwrap();
    assert!(add_out.status.success(), "stderr: {}", stderr_str(&add_out));

    let out = Command::new(env!("CARGO_BIN_EXE_canter"))
        .args(["--server", "legacy", "schedule", "list"])
        .env_clear()
        .env("HOME", &home)
        .env("CANTER_HOME", &state)
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .unwrap();
    assert!(!out.status.success());
    let err = stderr_str(&out);
    assert!(
        err.contains("upgrade it on that machine"),
        "expected remote upgrade hint, got: {err}"
    );

    stop.cancel();
    let _ = task.await;
}

#[tokio::test]
async fn schedule_chat_displays_in_cli_and_saves_prompt_in_tui() {
    use canter_protocol::SessionSnapshot;
    use canter_tui::{Action, App, Ui, client::Client};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::backend::TestBackend;

    let model = FakeModel::start().await;
    let server = TestServer::start(&model.url).await;
    let state = server.root.path().join("state");
    let client = Client::new(&state.join("server.sock")).unwrap();
    let params = serde_json::from_value(json!({
        "kind": "chat", "prompt": "Morning news", "paused": true,
        "schedule": {"kind": "daily", "hour": 8, "minute": 0}
    }))
    .unwrap();
    client.create_schedule(&params).await.unwrap();
    let list = server
        .run_cli(&["schedule", "list"], &state, server.root.path(), None)
        .await;
    assert!(list.status.success(), "{}", stderr_str(&list));
    assert!(
        stdout_str(&list).contains("cwd: chat"),
        "{}",
        stdout_str(&list)
    );

    let mut ui = Ui::new(
        TestBackend::new(110, 35),
        App::new(SessionSnapshot::empty("s1"), None, 0),
    )
    .unwrap();
    ui.app_mut().show_schedules(
        Ok((
            client.list_schedules().await.unwrap(),
            client.schedule_runs(None, None).await.unwrap(),
        )),
        None,
    );
    ui.draw(1000).unwrap();
    let key = |ui: &mut Ui<TestBackend>, code| {
        ui.app_mut()
            .handle_key(KeyEvent::new(code, KeyModifiers::NONE), 1000)
    };
    key(&mut ui, KeyCode::Char('e'));
    ui.draw(1000).unwrap();
    let screen: String = ui
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(screen.contains("Directory: chat"), "{screen}");
    key(&mut ui, KeyCode::Tab);
    key(&mut ui, KeyCode::Tab);
    key(&mut ui, KeyCode::Char('!'));
    let Some(Action::UpdateSchedule { id, params, .. }) = key(&mut ui, KeyCode::Enter) else {
        panic!("expected schedule update");
    };
    client.update_schedule(&id, &params).await.unwrap();
    assert_eq!(
        client.get_schedule(&id).await.unwrap().schedule.prompt,
        "Morning news!"
    );
    server.stop().await;
    model.stop().await;
}

#[tokio::test]
async fn tui_schedule_form_and_manager_end_to_end() {
    use canter_tui::{
        ANSWER_GUARD_MS, Connected, Launch, Open, SocketConnector, client::Client, run_on,
    };
    use crossterm::event::{Event as TermEvent, KeyCode, KeyEvent, KeyModifiers};
    use ratatui::backend::{Backend, ClearType, TestBackend, WindowSize};
    use ratatui::buffer::Cell;
    use ratatui::layout::{Position, Size};
    use std::collections::BTreeMap;

    #[derive(Clone)]
    struct SharedBackend(Arc<Mutex<TestBackend>>);

    impl canter_tui::FrameSync for SharedBackend {}

    impl Backend for SharedBackend {
        type Error = std::convert::Infallible;
        fn draw<'a, I>(&mut self, content: I) -> Result<(), Self::Error>
        where
            I: Iterator<Item = (u16, u16, &'a Cell)>,
        {
            self.0.lock().unwrap().draw(content)
        }
        fn hide_cursor(&mut self) -> Result<(), Self::Error> {
            self.0.lock().unwrap().hide_cursor()
        }
        fn show_cursor(&mut self) -> Result<(), Self::Error> {
            self.0.lock().unwrap().show_cursor()
        }
        fn get_cursor_position(&mut self) -> Result<Position, Self::Error> {
            self.0.lock().unwrap().get_cursor_position()
        }
        fn set_cursor_position<P: Into<Position>>(
            &mut self,
            position: P,
        ) -> Result<(), Self::Error> {
            self.0.lock().unwrap().set_cursor_position(position)
        }
        fn clear(&mut self) -> Result<(), Self::Error> {
            self.0.lock().unwrap().clear()
        }
        fn clear_region(&mut self, clear_type: ClearType) -> Result<(), Self::Error> {
            self.0.lock().unwrap().clear_region(clear_type)
        }
        fn size(&self) -> Result<Size, Self::Error> {
            self.0.lock().unwrap().size()
        }
        fn window_size(&mut self) -> Result<WindowSize, Self::Error> {
            self.0.lock().unwrap().window_size()
        }
        fn flush(&mut self) -> Result<(), Self::Error> {
            self.0.lock().unwrap().flush()
        }
    }

    let screen_text = |buf: &Arc<Mutex<TestBackend>>| {
        let guard = buf.lock().unwrap();
        let buffer = guard.buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    let wait_for = |buf: &Arc<Mutex<TestBackend>>, needle: &'static str| {
        let buf = buf.clone();
        async move {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            loop {
                let text = screen_text(&buf);
                if text.contains(needle) {
                    return text;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "timed out waiting for '{needle}' on screen:\n{text}"
                );
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }
    };

    let model = FakeModel::start().await;
    let server = TestServer::start(&model.url).await;
    let socket = server.root.path().join("state/server.sock");
    let project = server
        .root
        .path()
        .join("project")
        .to_string_lossy()
        .into_owned();
    let backend_buf = Arc::new(Mutex::new(TestBackend::new(110, 32)));
    let terminal = ratatui::Terminal::new(SharedBackend(backend_buf.clone())).unwrap();
    let (keys, input) = canter_tui::input();
    let mut env = BTreeMap::new();
    env.insert(
        "HOME".into(),
        server
            .root
            .path()
            .join("home")
            .to_string_lossy()
            .into_owned(),
    );
    env.insert(
        "CANTER_HOME".into(),
        server
            .root
            .path()
            .join("state")
            .to_string_lossy()
            .into_owned(),
    );
    let task = tokio::spawn(run_on(
        terminal,
        input,
        Launch {
            kind: canter_protocol::SessionKind::Code,
            session_file: None,
            connected: Connected {
                client: Client::new(&socket).unwrap(),
                warning: None,
                server: None,
            },
            connector: SocketConnector(socket.clone()),
            open: Open::New {
                cwd: project.clone(),
                model: String::new(),
                additional_directories: Vec::new(),
                tags: BTreeMap::new(),
                approval_policy: canter_protocol::PermissionMode::AlwaysAsk,
                first: None,
            },
            env,
            home: Some(
                server
                    .root
                    .path()
                    .join("home")
                    .to_string_lossy()
                    .into_owned(),
            ),
            client_name: "test-tui".into(),
            version: "test".into(),
        },
    ));

    let send_key = |code: KeyCode| {
        keys.send(TermEvent::Key(KeyEvent::new(code, KeyModifiers::NONE)));
    };
    let type_text = |s: &str| {
        for c in s.chars() {
            send_key(KeyCode::Char(c));
        }
    };

    // Wait for initial screen to draw.
    wait_for(&backend_buf, "Always ask").await;
    tokio::time::sleep(Duration::from_millis(ANSWER_GUARD_MS as u64 + 50)).await;

    // 1. `/schedule Summarize commits` opens form, type `09:00`, submit -> confirmation with next run.
    type_text("/schedule Summarize commits");
    send_key(KeyCode::Enter);
    wait_for(&backend_buf, "New schedule").await;
    tokio::time::sleep(Duration::from_millis(ANSWER_GUARD_MS as u64 + 50)).await;
    type_text("09:00");
    send_key(KeyCode::Enter);
    let created_screen = wait_for(&backend_buf, "Scheduled \"Summarize commits\"").await;
    assert!(created_screen.contains("next run:"), "{created_screen}");

    // 2. `/schedules` shows the task, `r` runs it now, then `Down` + `Enter` opens the run's session!
    type_text("/schedules");
    send_key(KeyCode::Enter);
    wait_for(&backend_buf, "Schedules · 1 task").await;
    tokio::time::sleep(Duration::from_millis(ANSWER_GUARD_MS as u64 + 50)).await;
    send_key(KeyCode::Char('r'));
    wait_for(&backend_buf, "Started \"Summarize commits\"").await;
    // Wrap the entire polling loop (including HTTP queries) in a single timeout until
    // the run reaches a terminal state, then reopen `/schedules` and verify all assertions.
    let api_client = Client::new(&socket).unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let runs = api_client.schedule_runs(None, None).await.unwrap();
            if runs
                .data
                .iter()
                .any(|run| run.status == canter_protocol::ScheduleRunStatus::Completed)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("timed out waiting for scheduled run to reach completed state");
    send_key(KeyCode::Esc);
    tokio::time::sleep(Duration::from_millis(50)).await;
    wait_for(&backend_buf, "1 new scheduled result").await;
    type_text("/schedules");
    send_key(KeyCode::Enter);
    let runs_screen = wait_for(&backend_buf, "$0.20").await;
    assert!(runs_screen.contains("completed"), "{runs_screen}");
    assert!(runs_screen.contains("[unread]"), "{runs_screen}");
    tokio::time::sleep(Duration::from_millis(ANSWER_GUARD_MS as u64 + 50)).await;
    // Move selection from task 0 to run 0 and press Enter -> opens scheduled session!
    send_key(KeyCode::Down);
    send_key(KeyCode::Enter);
    wait_for(&backend_buf, "Scheduled reply.").await;

    tokio::time::timeout(Duration::from_secs(5), async {
        while !api_client.schedule_runs(None, None).await.unwrap().data[0].read {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("showing the result should mark it read");

    // Open a second run while waiting for approval. Its later result is read
    // on the already visible session, without another open or resume.
    let schedule_id = api_client.list_schedules().await.unwrap().data[0]
        .id
        .clone();
    model.replies.lock().unwrap().extend([
        json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"report","type":"function",
                "function":{"name":"shell","arguments":"{\"command\":\"printf ok > report.txt\"}"}}]},
                "finish_reason":"tool_calls"}]}),
        json!({"choices":[{"index":0,"delta":{"content":"{\"decision\":\"ask\",\"reason\":\"User confirmation required\"}"},"finish_reason":"stop"}]}),
    ]);
    type_text("/schedules");
    send_key(KeyCode::Enter);
    wait_for(&backend_buf, "Schedules · 1 task").await;
    let run = api_client.run_schedule(&schedule_id).await.unwrap().run;
    wait_for(&backend_buf, "1 scheduled run waiting for approval").await;
    wait_for(&backend_buf, "waiting approval").await;
    tokio::time::sleep(Duration::from_millis(ANSWER_GUARD_MS as u64 + 50)).await;
    send_key(KeyCode::Down);
    send_key(KeyCode::Enter);
    wait_for(&backend_buf, "report.txt").await;
    let sid = run.session_id.unwrap();
    let snap = api_client.read_session(&sid).await.unwrap();
    keys.send(TermEvent::FocusLost);
    let answer =
        serde_json::from_value(json!({"decision":"decline","clientName":"observer"})).unwrap();
    api_client
        .resolve(&sid, &snap.session.pending_requests[0].id, &answer)
        .await
        .unwrap();
    wait_for(&backend_buf, "1 new scheduled result").await;
    assert!(!api_client.schedule_runs(None, None).await.unwrap().data[0].read);
    keys.send(TermEvent::FocusGained);
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let result = api_client.schedule_runs(None, None).await.unwrap();
            let item = result.data.iter().find(|r| r.id == run.id).unwrap();
            if item.status == canter_protocol::ScheduleRunStatus::Completed && item.read {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("the foreground result should become read");

    // Quit cleanly.
    keys.send(TermEvent::Key(KeyEvent::new(
        KeyCode::Char('d'),
        KeyModifiers::CONTROL,
    )));
    let _ = task.await.unwrap();
    server.stop().await;
    model.stop().await;
}

// Re-review item 3: launching the server with `TZ` pointing to a zone in the host
// system zoneinfo database (`America/Vancouver`) evaluates fire time against system
// rules and displays that exact server local time even from a client in `TZ=UTC`.
#[tokio::test]
async fn schedule_server_with_tz_env_computes_and_displays_target_timezone() {
    use canter_tui::client::Client;
    use chrono::{DateTime, FixedOffset, Timelike};

    let model = FakeModel::start().await;
    let server = TestServer::start_with_tz(&model.url, Some("America/Vancouver")).await;
    let state = server.root.path().join("state");
    let project = server.root.path().join("project");
    let project_str = project.to_string_lossy().into_owned();

    // Run CLI from a client in TZ=UTC against the TZ=America/Vancouver server.
    let add = server
        .run_cli_with_tz(
            &[
                "schedule",
                "add",
                "--cwd",
                &project_str,
                "--at",
                "09:00",
                "--prompt",
                "Check Vancouver morning status",
                "--name",
                "Vancouver check",
            ],
            &state,
            &project,
            None,
            Some("UTC"),
        )
        .await;
    assert!(add.status.success(), "stderr: {}", stderr_str(&add));
    let add_out = stdout_str(&add);
    assert!(
        add_out.contains("09:00 (America/Vancouver)"),
        "CLI client in TZ=UTC must display 09:00 (America/Vancouver), got:\n{add_out}"
    );
    let id = extract_schedule_id(&add_out);

    // Inspect raw API response: `next_run_at` + `next_run_utc_offset_seconds` must match
    // the host system `/usr/share/zoneinfo/America/Vancouver` rule for that date and land on 09:00.
    let api = Client::new(&state.join("server.sock")).unwrap();
    let listed_api = api.list_schedules().await.unwrap();
    assert_eq!(listed_api.timezone, "America/Vancouver");
    let sched = listed_api.data.iter().find(|s| s.id == id).unwrap();
    let next_ms = sched.next_run_at.expect("next_run_at");
    let offset_secs = sched
        .next_run_utc_offset_seconds
        .expect("next_run_utc_offset_seconds");
    let offset = FixedOffset::east_opt(offset_secs).unwrap();
    let local_next = DateTime::from_timestamp_millis(next_ms)
        .unwrap()
        .with_timezone(&offset);
    assert_eq!((local_next.hour(), local_next.minute()), (9, 0));

    // Cross-check the exact UTC instant against the host OS's own `TZ=America/Vancouver date`.
    let date_args = if cfg!(target_os = "macos") {
        vec![
            "-r".to_string(),
            (next_ms / 1000).to_string(),
            "+%H:%M %z".to_string(),
        ]
    } else {
        vec![
            "-d".to_string(),
            format!("@{}", next_ms / 1000),
            "+%H:%M %z".to_string(),
        ]
    };
    let date_check = Command::new("date")
        .args(&date_args)
        .env("TZ", "America/Vancouver")
        .output()
        .await
        .unwrap();
    assert!(date_check.status.success());
    let host_formatted = stdout_str(&date_check).trim().to_string();
    let expected_offset_hm = format!(
        "{:+03}{:02}",
        offset_secs / 3600,
        (offset_secs.abs() % 3600) / 60
    );
    assert_eq!(
        host_formatted,
        format!("09:00 {expected_offset_hm}"),
        "server trigger timestamp must match host system tzdb for America/Vancouver"
    );

    // CLI `list` from TZ=UTC also shows `09:00 (America/Vancouver)`.
    let list = server
        .run_cli_with_tz(&["schedule", "list"], &state, &project, None, Some("UTC"))
        .await;
    assert!(list.status.success(), "stderr: {}", stderr_str(&list));
    let list_out = stdout_str(&list);
    assert!(
        list_out.contains("Schedules (timezone: America/Vancouver):")
            && list_out.contains("09:00 (America/Vancouver)"),
        "unexpected list output:\n{list_out}"
    );

    // Trigger a manual run and verify `schedule runs` from TZ=UTC displays server local time.
    let run = server
        .run_cli_with_tz(
            &["schedule", "run", &id],
            &state,
            &project,
            None,
            Some("UTC"),
        )
        .await;
    assert!(run.status.success(), "stderr: {}", stderr_str(&run));
    let completed_run = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let runs = api.schedule_runs(Some(&id), None).await.unwrap();
            if let Some(done) = runs
                .data
                .into_iter()
                .find(|r| r.status == canter_protocol::ScheduleRunStatus::Completed)
            {
                return done;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("timed out waiting for manual run to complete");
    let run_ms = completed_run
        .started_at
        .unwrap_or(completed_run.scheduled_at);
    let run_offset = FixedOffset::east_opt(completed_run.utc_offset_seconds.unwrap()).unwrap();
    let expected_run_str = DateTime::from_timestamp_millis(run_ms)
        .unwrap()
        .with_timezone(&run_offset)
        .format("%Y-%m-%d %H:%M")
        .to_string();

    let runs_cli = server
        .run_cli_with_tz(
            &["schedule", "runs", &id],
            &state,
            &project,
            None,
            Some("UTC"),
        )
        .await;
    assert!(
        runs_cli.status.success(),
        "stderr: {}",
        stderr_str(&runs_cli)
    );
    let runs_out = stdout_str(&runs_cli);
    assert!(
        runs_out.contains("Schedule runs (timezone: America/Vancouver):")
            && runs_out.contains(&expected_run_str),
        "expected Vancouver local run time '{expected_run_str}' in:\n{runs_out}"
    );

    server.stop().await;
    model.stop().await;
}

// Re-review round 2 item 1 (end-to-end with real TZ=America/New_York process):
// scheduling July 15 09:00 across DST evaluates against system zoneinfo rules (EDT, -04:00 => 13:00 UTC)
// and displays `09:00 (America/New_York)` from a client running in TZ=UTC.
#[tokio::test]
async fn schedule_server_with_new_york_tz_handles_cross_season_dst() {
    use canter_tui::client::Client;
    use chrono::{DateTime, Timelike};

    let model = FakeModel::start().await;
    let server = TestServer::start_with_tz(&model.url, Some("America/New_York")).await;
    let state = server.root.path().join("state");
    let project = server.root.path().join("project");
    let project_str = project.to_string_lossy().into_owned();

    let add = server
        .run_cli_with_tz(
            &[
                "schedule",
                "add",
                "--cwd",
                &project_str,
                "--cron",
                "0 9 15 7 *",
                "--prompt",
                "Check July metrics",
                "--name",
                "July check",
            ],
            &state,
            &project,
            None,
            Some("UTC"),
        )
        .await;
    assert!(add.status.success(), "stderr: {}", stderr_str(&add));
    let add_out = stdout_str(&add);
    assert!(
        add_out.contains("07-15 09:00 (America/New_York)"),
        "expected 07-15 09:00 (America/New_York) in CLI output, got:\n{add_out}"
    );
    let id = extract_schedule_id(&add_out);

    let api = Client::new(&state.join("server.sock")).unwrap();
    let listed = api.list_schedules().await.unwrap();
    assert_eq!(listed.timezone, "America/New_York");
    let sched = listed.data.iter().find(|s| s.id == id).unwrap();
    let next_ms = sched.next_run_at.expect("next_run_at");
    let utc = DateTime::from_timestamp_millis(next_ms).unwrap();
    assert_eq!(
        (utc.hour(), utc.minute()),
        (13, 0),
        "July 15 09:00 America/New_York must be 13:00 UTC (EDT), got {utc}"
    );
    assert_eq!(sched.next_run_utc_offset_seconds, Some(-4 * 3600));

    server.stop().await;
    model.stop().await;
}

#[tokio::test]
async fn schedule_cli_in_and_once_use_server_timezone_and_check_feature() {
    use canter_tui::client::Client;
    use chrono::{DateTime, Datelike, Timelike};

    let model = FakeModel::start().await;
    let server = TestServer::start_with_tz(&model.url, Some("America/New_York")).await;
    let state = server.root.path().join("state");
    let project = server.root.path().join("project");
    let project_str = project.to_string_lossy().into_owned();

    // `--in 30m` creates a one-shot schedule ~30 minutes in the future.
    let before_ms = chrono::Utc::now().timestamp_millis();
    let add_in = server
        .run_cli_with_tz(
            &[
                "schedule",
                "add",
                "--cwd",
                &project_str,
                "--in",
                "30m",
                "--prompt",
                "Check build in 30m",
                "--name",
                "Half-hour check",
            ],
            &state,
            &project,
            None,
            Some("UTC"),
        )
        .await;
    assert!(add_in.status.success(), "stderr: {}", stderr_str(&add_in));
    let add_in_out = stdout_str(&add_in);
    assert!(add_in_out.contains("When: once "), "{add_in_out}");
    let in_id = extract_schedule_id(&add_in_out);

    let api = Client::new(&state.join("server.sock")).unwrap();
    let in_sched = api.get_schedule(&in_id).await.unwrap().schedule;
    let in_at = match in_sched.schedule {
        canter_protocol::ScheduleSpec::Once { at } => at,
        other => panic!("expected Once, got {other:?}"),
    };
    assert!(
        in_at >= before_ms + 29 * 60_000 && in_at <= before_ms + 32 * 60_000,
        "expected ~30m from {before_ms}, got {in_at}"
    );

    // `--once "<next_year>-07-15 09:00"` from a UTC client converts in the server's America/New_York tz (EDT -04:00 => 13:00Z).
    let next_year = chrono::Utc::now().year() + 1;
    let once_arg = format!("{next_year}-07-15 09:00");
    let expected_next = format!("{next_year}-07-15 09:00 (America/New_York)");
    let add_once = server
        .run_cli_with_tz(
            &[
                "schedule",
                "add",
                "--cwd",
                &project_str,
                "--once",
                &once_arg,
                "--prompt",
                "Summer one-shot",
                "--name",
                "July once",
            ],
            &state,
            &project,
            None,
            Some("UTC"),
        )
        .await;
    assert!(
        add_once.status.success(),
        "stderr: {}",
        stderr_str(&add_once)
    );
    let add_once_out = stdout_str(&add_once);
    assert!(
        add_once_out.contains("When: once 07-15 09:00"),
        "{add_once_out}"
    );
    assert!(
        add_once_out.contains(&expected_next),
        "expected '{expected_next}' in output:\n{add_once_out}"
    );
    let once_id = extract_schedule_id(&add_once_out);

    let once_sched = api.get_schedule(&once_id).await.unwrap().schedule;
    let once_at = match once_sched.schedule {
        canter_protocol::ScheduleSpec::Once { at } => at,
        other => panic!("expected Once, got {other:?}"),
    };
    let utc = DateTime::from_timestamp_millis(once_at).unwrap();
    assert_eq!(
        (utc.hour(), utc.minute()),
        (13, 0),
        "{once_arg} America/New_York must be 13:00 UTC, got {utc}"
    );
    assert_eq!(once_sched.next_run_utc_offset_seconds, Some(-4 * 3600));

    // `schedule list` renders `once 07-15 09:00`.
    let list = server
        .run_cli_with_tz(&["schedule", "list"], &state, &project, None, Some("UTC"))
        .await;
    assert!(list.status.success(), "stderr: {}", stderr_str(&list));
    let list_out = stdout_str(&list);
    assert!(list_out.contains("once 07-15 09:00"), "{list_out}");

    // `schedule add --once` with a past date is rejected with server's exact message.
    let past = server
        .run_cli_with_tz(
            &[
                "schedule",
                "add",
                "--cwd",
                &project_str,
                "--once",
                "2020-01-01 09:00",
                "--prompt",
                "Too late",
            ],
            &state,
            &project,
            None,
            Some("UTC"),
        )
        .await;
    assert!(!past.status.success());
    assert!(
        stderr_str(&past).contains("scheduled time is in the past"),
        "stderr: {}",
        stderr_str(&past)
    );

    server.stop().await;
    model.stop().await;
}
