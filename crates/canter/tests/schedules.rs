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
        let child = Command::new(env!("CARGO_BIN_EXE_canter"))
            .arg("serve")
            .env_clear()
            .env("HOME", root.path().join("home"))
            .env("CANTER_HOME", root.path().join("state"))
            .current_dir(root.path())
            .stdin(std::process::Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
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
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_canter"));
        cmd.args(args)
            .env_clear()
            .env("HOME", self.root.path().join("home"))
            .env("CANTER_HOME", state_dir)
            .current_dir(cwd)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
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
    // Wait until the run completes on the server, then reopen `/schedules` to see completed + cost.
    tokio::time::sleep(Duration::from_millis(400)).await;
    send_key(KeyCode::Esc);
    tokio::time::sleep(Duration::from_millis(50)).await;
    type_text("/schedules");
    send_key(KeyCode::Enter);
    let runs_screen = wait_for(&backend_buf, "$0.20").await;
    assert!(runs_screen.contains("completed"), "{runs_screen}");
    tokio::time::sleep(Duration::from_millis(ANSWER_GUARD_MS as u64 + 50)).await;
    // Move selection from task 0 to run 0 and press Enter -> opens scheduled session!
    send_key(KeyCode::Down);
    send_key(KeyCode::Enter);
    wait_for(&backend_buf, "Scheduled reply.").await;

    // Quit cleanly.
    keys.send(TermEvent::Key(KeyEvent::new(
        KeyCode::Char('d'),
        KeyModifiers::CONTROL,
    )));
    let _ = task.await.unwrap();
    server.stop().await;
    model.stop().await;
}
