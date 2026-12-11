use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use axum::{Router, routing::post};
use base64::{Engine, engine::general_purpose::STANDARD};
use canter_protocol::{
    ErrorCode, MoveReason, SessionCreateResponse, SessionFile, SessionMove, SessionMoveError,
    SessionMoveState, SessionReadResponse, SessionResumeResponse, SessionStatus,
};
use canter_tui::{
    CLIENT_NAME, ConnectError, Connected, Connector, FrameSync, Launch, Open, client::Client,
    run_on,
};
use crossterm::event::{Event as TermEvent, KeyCode, KeyEvent};
use ratatui::{
    Terminal,
    backend::{Backend, ClearType, TestBackend, WindowSize},
    buffer::Cell,
    layout::{Position, Size},
};
use serde_json::{Value, json};
use tokio::process::Command;

struct FakeModelServer {
    base_url: String,
    requests: Arc<Mutex<Vec<Value>>>,
    handle: tokio::task::JoinHandle<()>,
}

impl FakeModelServer {
    async fn start() -> Self {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = requests.clone();
        let app = Router::new().route(
            "/chat/completions",
            post(move |axum::Json(body): axum::Json<Value>| {
                let recorded = recorded.clone();
                async move {
                    let count = {
                        let mut list = recorded.lock().unwrap();
                        list.push(body);
                        list.len()
                    };
                    let reply = format!("Reply #{count}");
                    let delta = serde_json::to_string(&reply).unwrap();
                    let sse = format!(
                        "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":{delta}}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n"
                    );
                    ([("content-type", "text/event-stream")], sse)
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            base_url: format!("http://{addr}"),
            requests,
            handle,
        }
    }
}

impl Drop for FakeModelServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

struct Daemon {
    root: tempfile::TempDir,
    child: tokio::process::Child,
    address: std::net::SocketAddr,
    token: String,
}

impl Daemon {
    async fn start(model_url: &str, models: &[&str]) -> Self {
        let root = tempfile::Builder::new()
            .prefix("canter-move-cli-")
            .tempdir_in("/tmp")
            .unwrap();
        for dir in ["home", "state"] {
            let path = root.path().join(dir);
            fs::create_dir_all(&path).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let config = json!({
            "__test_session_environment": true,
            "base_url": model_url,
            "model": models[0],
            "models": models,
            "context_window": 1048576,
            "api_key": "test-only",
            "sandbox": false,
            "image_models": models,
            "prompt_suggestions": false,
            "remote": { "listen": [address.to_string()] }
        });
        fs::write(root.path().join("state/config.json"), config.to_string()).unwrap();

        let token =
            canter_server::remote_tokens::add(&root.path().join("state"), "test-client").unwrap();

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

        let mut daemon = Self {
            root,
            child,
            address,
            token,
        };
        daemon.wait_ready().await;
        daemon
    }

    fn socket_path(&self) -> std::path::PathBuf {
        self.root.path().join("state/server.sock")
    }

    fn state_dir(&self) -> std::path::PathBuf {
        self.root.path().join("state")
    }

    fn home_dir(&self) -> std::path::PathBuf {
        self.root.path().join("home")
    }

    fn remote_url(&self) -> String {
        format!("http://{}", self.address)
    }

    fn local_client(&self) -> Client {
        Client::new(&self.socket_path()).unwrap()
    }

    fn remote_client(&self, name: &str) -> Client {
        Client::remote(name, &self.remote_url(), &self.token).unwrap()
    }

    async fn wait_ready(&mut self) {
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                assert!(
                    self.child.try_wait().unwrap().is_none(),
                    "daemon exited early: {}",
                    fs::read_to_string(self.root.path().join("server.log")).unwrap_or_default()
                );
                if self.socket_path().exists()
                    && let Ok(resp) = client
                        .get(format!("{}/v1/info", self.remote_url()))
                        .header("authorization", format!("Bearer {}", self.token))
                        .send()
                        .await
                    && resp.status().is_success()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap();
    }

    async fn stop(mut self) {
        if let Some(pid) = self.child.id() {
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid as i32),
                nix::sys::signal::Signal::SIGTERM,
            );
        }
        let _ = tokio::time::timeout(Duration::from_secs(5), self.child.wait()).await;
    }
}

fn tiny_png_data_url() -> String {
    let mut bytes = Vec::new();
    let img = image::RgbaImage::from_pixel(2, 2, image::Rgba([0, 128, 255, 255]));
    let mut cursor = std::io::Cursor::new(&mut bytes);
    img.write_to(&mut cursor, image::ImageFormat::Png).unwrap();
    format!("data:image/png;base64,{}", STANDARD.encode(bytes))
}

async fn wait_idle(http: &reqwest::Client, url: &str, token: Option<&str>) -> SessionReadResponse {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let mut req = http.get(url);
            if let Some(tok) = token {
                req = req.header("authorization", format!("Bearer {tok}"));
            }
            let read: SessionReadResponse = req
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            if read.session.status == SessionStatus::Idle {
                return read;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap()
}

#[test]
fn cli_move_argument_parsing() {
    let parse = |words: &[&str]| canter::parse(words.iter().map(Into::into));
    assert_eq!(
        parse(&["move", "s-1", "--to", "5090"]).unwrap(),
        canter::Command::Move(canter::move_session::Args {
            session_id: "s-1".into(),
            to: "5090".into(),
            model: None,
            existing_clone: None,
            stop_background: false,
        })
    );
    assert_eq!(
        parse(&[
            "--server",
            "5090",
            "move",
            "s-1",
            "--to",
            "local",
            "--model",
            "m2",
            "--stop-background",
        ])
        .unwrap(),
        canter::Command::WithServer {
            name: "5090".into(),
            command: Box::new(canter::Command::Move(canter::move_session::Args {
                session_id: "s-1".into(),
                to: "local".into(),
                model: Some("m2".into()),
                existing_clone: None,
                stop_background: true,
            })),
        }
    );
    assert!(parse(&["move"]).is_err());
    assert!(parse(&["move", "s-1"]).is_err());
    assert!(parse(&["move", "--to", "5090"]).is_err());
}

#[tokio::test]
async fn cli_move_round_trip_between_two_real_servers() {
    let model = FakeModelServer::start().await;
    let local_srv = Daemon::start(&model.base_url, &["fake"]).await;
    let remote_srv = Daemon::start(&model.base_url, &["fake"]).await;

    // Register remote_srv as "5090" in local_srv's state_dir/remotes.json.
    canter::remotes::add(
        &local_srv.state_dir(),
        "5090".into(),
        remote_srv.remote_url(),
        remote_srv.token.as_bytes(),
    )
    .unwrap();

    // Create a Chat session on local_srv, chat, upload a file, send an image.
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let created: SessionCreateResponse = http
        .post(format!("{}/v1/sessions", local_srv.remote_url()))
        .header("authorization", format!("Bearer {}", local_srv.token))
        .json(&json!({
            "kind": "chat",
            "model": "fake",
            "approvalPolicy": "allowAll",
            "clientName": "test"
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = created.session.id.clone();

    let uploaded: SessionFile = http
        .post(format!(
            "{}/v1/sessions/{id}/files?name=doc.txt",
            local_srv.remote_url()
        ))
        .header("authorization", format!("Bearer {}", local_srv.token))
        .body("hello uploaded doc")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(uploaded.name, "doc.txt");

    http.post(format!("{}/v1/sessions/{id}/input", local_srv.remote_url()))
        .header("authorization", format!("Bearer {}", local_srv.token))
        .json(&json!({
            "input": [
                {"type": "text", "text": "Hello from Mac"},
                {"type": "image", "url": tiny_png_data_url(), "name": "blue.png"}
            ],
            "mode": "queue",
            "clientName": "test"
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    wait_idle(
        &http,
        &format!("{}/v1/sessions/{id}", local_srv.remote_url()),
        Some(&local_srv.token),
    )
    .await;

    // 1. Run `canter move <id> --to 5090`.
    let out = Command::new(env!("CARGO_BIN_EXE_canter"))
        .args(["move", &id, "--to", "5090"])
        .env_clear()
        .env("HOME", local_srv.home_dir())
        .env("CANTER_HOME", local_srv.state_dir())
        .output()
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "move to 5090 failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(&format!("canter --server 5090 --resume {id}")),
        "stdout: {stdout}"
    );

    // Local copy is now movedOut and rejects input with sessionMoved.
    let reject = http
        .post(format!("{}/v1/sessions/{id}/input", local_srv.remote_url()))
        .header("authorization", format!("Bearer {}", local_srv.token))
        .json(
            &json!({"input":[{"type":"text","text":"blocked"}],"mode":"queue","clientName":"test"}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(reject.status(), reqwest::StatusCode::CONFLICT);
    let err: SessionMoveError = reject.json().await.unwrap();
    assert_eq!(err.code, ErrorCode::Conflict);
    assert_eq!(err.reason, Some(MoveReason::SessionMoved));

    // Resume on 5090 and send a follow-up turn.
    let resumed: SessionResumeResponse = http
        .post(format!(
            "{}/v1/sessions/{id}/resume",
            remote_srv.remote_url()
        ))
        .header("authorization", format!("Bearer {}", remote_srv.token))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(resumed.session.moved_from.as_deref(), Some("local"));
    assert_eq!(resumed.session.turns.len(), 1);

    http.post(format!(
        "{}/v1/sessions/{id}/input",
        remote_srv.remote_url()
    ))
    .header("authorization", format!("Bearer {}", remote_srv.token))
    .json(&json!({"input":[{"type":"text","text":"Continuing on 5090"}],"mode":"queue","clientName":"test"}))
    .send()
    .await
    .unwrap()
    .error_for_status()
    .unwrap();
    let on_5090 = wait_idle(
        &http,
        &format!("{}/v1/sessions/{id}", remote_srv.remote_url()),
        Some(&remote_srv.token),
    )
    .await;
    assert_eq!(on_5090.session.turns.len(), 2);

    // Check model received the migration notice on 5090.
    let last_req = model.requests.lock().unwrap().last().unwrap().clone();
    let last_req_str = last_req.to_string();
    assert!(last_req_str.contains("This session was moved from local to 5090"));
    assert!(last_req_str.contains("Hello from Mac"));

    // 2. Run `canter --server 5090 move <id> --to local` to bring it back!
    let back = Command::new(env!("CARGO_BIN_EXE_canter"))
        .args(["--server", "5090", "move", &id, "--to", "local"])
        .env_clear()
        .env("HOME", local_srv.home_dir())
        .env("CANTER_HOME", local_srv.state_dir())
        .output()
        .await
        .unwrap();
    assert!(
        back.status.success(),
        "move back failed: stderr={}",
        String::from_utf8_lossy(&back.stderr)
    );
    let back_stdout = String::from_utf8_lossy(&back.stdout);
    assert!(
        back_stdout.contains(&format!("canter --resume {id}")),
        "stdout: {back_stdout}"
    );

    // Resume back on local_srv and verify both turns are present & chatting works!
    let resumed_local: SessionResumeResponse = http
        .post(format!(
            "{}/v1/sessions/{id}/resume",
            local_srv.remote_url()
        ))
        .header("authorization", format!("Bearer {}", local_srv.token))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(resumed_local.session.move_state, None);
    assert_eq!(resumed_local.session.moved_from.as_deref(), Some("5090"));
    assert_eq!(resumed_local.session.turns.len(), 2);

    http.post(format!(
        "{}/v1/sessions/{id}/input",
        local_srv.remote_url()
    ))
    .header("authorization", format!("Bearer {}", local_srv.token))
    .json(&json!({"input":[{"type":"text","text":"Back on Mac"}],"mode":"queue","clientName":"test"}))
    .send()
    .await
    .unwrap()
    .error_for_status()
    .unwrap();
    let final_local = wait_idle(
        &http,
        &format!("{}/v1/sessions/{id}", local_srv.remote_url()),
        Some(&local_srv.token),
    )
    .await;
    assert_eq!(final_local.session.turns.len(), 3);

    // Uploaded file is present on local_srv under its upload directory.
    let upload_root = local_srv.root.path().join("state-uploads").join(&id);
    assert!(upload_root.is_dir());
    let has_doc = fs::read_dir(&upload_root)
        .unwrap()
        .filter_map(|e| e.ok())
        .any(|bucket| bucket.path().join("doc.txt").is_file());
    assert!(has_doc, "uploaded file must be preserved across round-trip");

    local_srv.stop().await;
    remote_srv.stop().await;
}

struct PairConnector {
    source_socket: std::path::PathBuf,
    source_name: String,
    target_name: String,
    target_client: Client,
}

impl Connector for PairConnector {
    async fn connect(&self) -> Result<Connected, ConnectError> {
        Ok(Connected {
            client: Client::new(&self.source_socket)?,
            warning: None,
            server: None,
        })
    }

    async fn connect_target(&self, target: &str) -> Result<(Client, String, String), ConnectError> {
        if target != self.target_name {
            return Err(ConnectError {
                message: format!("Unknown server '{target}'"),
                retryable: false,
            });
        }
        Ok((
            self.target_client.clone(),
            self.source_name.clone(),
            self.target_name.clone(),
        ))
    }
}

struct SharedBackend {
    backend: Arc<Mutex<TestBackend>>,
    frames: Arc<AtomicU64>,
}

impl FrameSync for SharedBackend {
    fn end_frame(&mut self) -> Result<(), Self::Error> {
        self.frames.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

impl Backend for SharedBackend {
    type Error = std::convert::Infallible;

    fn draw<'a, I>(&mut self, content: I) -> Result<(), Self::Error>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        self.backend.lock().unwrap().draw(content)
    }

    fn hide_cursor(&mut self) -> Result<(), Self::Error> {
        self.backend.lock().unwrap().hide_cursor()
    }

    fn show_cursor(&mut self) -> Result<(), Self::Error> {
        self.backend.lock().unwrap().show_cursor()
    }

    fn get_cursor_position(&mut self) -> Result<Position, Self::Error> {
        self.backend.lock().unwrap().get_cursor_position()
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> Result<(), Self::Error> {
        self.backend.lock().unwrap().set_cursor_position(position)
    }

    fn clear(&mut self) -> Result<(), Self::Error> {
        self.backend.lock().unwrap().clear()
    }

    fn clear_region(&mut self, clear_type: ClearType) -> Result<(), Self::Error> {
        self.backend.lock().unwrap().clear_region(clear_type)
    }

    fn size(&self) -> Result<Size, Self::Error> {
        self.backend.lock().unwrap().size()
    }

    fn window_size(&mut self) -> Result<WindowSize, Self::Error> {
        self.backend.lock().unwrap().window_size()
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        self.backend.lock().unwrap().flush()
    }
}

fn backend_text(backend: &TestBackend) -> String {
    let buf = backend.buffer();
    let area = buf.area;
    let mut text = String::new();
    for y in 0..area.height {
        for x in 0..area.width {
            text.push_str(buf[(x, y)].symbol());
        }
        text.push('\n');
    }
    text
}

#[tokio::test]
async fn tui_slash_move_moves_chat_to_remote_and_shows_readonly_status() {
    tui_slash_move(canter_protocol::SessionKind::Chat).await;
}

#[tokio::test]
async fn tui_code_move_confirms_managed_directory() {
    tui_slash_move(canter_protocol::SessionKind::Code).await;
}

#[tokio::test]
async fn tui_work_move_and_cli_return_with_individual_choices() {
    tui_slash_move(canter_protocol::SessionKind::Work).await;
}

async fn tui_slash_move(kind: canter_protocol::SessionKind) {
    let model = FakeModelServer::start().await;
    let local_srv = Daemon::start(&model.base_url, &["fake"]).await;
    let remote_srv = Daemon::start(&model.base_url, &["fake"]).await;

    let mut cwd = String::new();
    if kind == canter_protocol::SessionKind::Work {
        let dir = local_srv.root.path().join("work");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("draft"), "base").unwrap();
        fs::write(dir.join("only-here"), "base").unwrap();
        cwd = dir.display().to_string();
        local_srv.local_client().trust_folder(&cwd).await.unwrap();
    }
    if kind == canter_protocol::SessionKind::Code {
        let dir = local_srv.root.path().join("project");
        fs::create_dir(&dir).unwrap();
        assert!(
            Command::new("git")
                .arg("init")
                .arg(&dir)
                .env_clear()
                .env("HOME", local_srv.home_dir())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .await
                .unwrap()
                .status
                .success()
        );
        fs::write(dir.join("draft"), "in progress").unwrap();
        cwd = dir.display().to_string();
        local_srv.local_client().trust_folder(&cwd).await.unwrap();
    }
    let (tx, input) = canter_tui::input();
    let launch = Launch {
        kind,
        session_file: None,
        connector: PairConnector {
            source_socket: local_srv.socket_path(),
            source_name: "local".into(),
            target_name: "5090".into(),
            target_client: remote_srv.remote_client("5090"),
        },
        connected: Connected {
            client: local_srv.local_client(),
            warning: None,
            server: None,
        },
        open: Open::New {
            tags: BTreeMap::new(),
            additional_directories: Vec::new(),
            cwd,
            model: "fake".into(),
            approval_policy: canter_protocol::PermissionMode::AllowAll,
            first: None,
        },
        env: BTreeMap::new(),
        client_name: CLIENT_NAME.into(),
        home: Some(local_srv.home_dir().display().to_string()),
        version: "test".into(),
    };

    let shared_backend = Arc::new(Mutex::new(TestBackend::new(120, 30)));
    let frames = Arc::new(AtomicU64::new(0));
    let terminal = Terminal::new(SharedBackend {
        backend: shared_backend.clone(),
        frames: frames.clone(),
    })
    .unwrap();
    let drive = async {
        while frames.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        for ch in "/move 5090".chars() {
            tx.send(TermEvent::Key(KeyEvent::from(KeyCode::Char(ch))));
        }
        tx.send(TermEvent::Key(KeyEvent::from(KeyCode::Enter)));

        if kind != canter_protocol::SessionKind::Chat {
            tokio::time::timeout(Duration::from_secs(10), async {
                while !backend_text(&shared_backend.lock().unwrap())
                    .contains("Confirm target directory")
                {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "Missing TUI directory prompt:\n{}",
                    backend_text(&shared_backend.lock().unwrap())
                )
            });
            tx.send(TermEvent::Key(KeyEvent::from(KeyCode::Down)));
            tx.send(TermEvent::Key(KeyEvent::from(KeyCode::Enter)));
        }
        // Wait until remote_srv shows the moved session in its list.
        let remote_client = remote_srv.remote_client("5090");
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(sessions) = remote_client.list_sessions().await
                    && !sessions.is_empty()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .unwrap();
        // Give the TUI loop a moment to receive MoveFinished and SSE movedOut event.
        tokio::time::sleep(Duration::from_millis(200)).await;
        tx.send(TermEvent::Key(KeyEvent::new(
            KeyCode::Char('d'),
            crossterm::event::KeyModifiers::CONTROL,
        )));
    };

    let (run_res, ()) = tokio::join!(run_on(terminal, input, launch), drive);
    let session_id = run_res.unwrap().expect("session id");

    // Verify TUI screen rendered the moved-out state and continue hint.
    let screen = backend_text(&shared_backend.lock().unwrap());
    assert!(
        screen.contains("Moved to 5090") || screen.contains("canter --server 5090 --resume"),
        "expected move confirmation or status on screen:\n{screen}"
    );

    // Verify local copy is movedOut and remote copy is active with movedFrom="local".
    let local_snap = local_srv
        .local_client()
        .read_session(&session_id)
        .await
        .unwrap()
        .session;
    assert_eq!(
        local_snap.move_state,
        Some(SessionMove {
            state: SessionMoveState::MovedOut,
            target: Some("5090".into()),
        })
    );
    let remote_snap = remote_srv
        .remote_client("5090")
        .read_session(&session_id)
        .await
        .unwrap()
        .session;
    assert_eq!(remote_snap.move_state, None);
    assert_eq!(remote_snap.moved_from.as_deref(), Some("local"));

    // Verify Chat dir exists on remote.
    let remote_chat_dir = Path::new(&remote_snap.settings.cwd);
    assert!(remote_chat_dir.is_dir());
    if kind == canter_protocol::SessionKind::Code {
        assert_eq!(
            fs::read_to_string(remote_chat_dir.join("draft")).unwrap(),
            "in progress"
        );
    }

    if kind == canter_protocol::SessionKind::Work {
        use std::process::Stdio;
        use tokio::io::AsyncWriteExt;
        let dir = local_srv.root.path().join("work");
        assert_eq!(fs::read(remote_chat_dir.join("draft")).unwrap(), b"base");
        for name in ["draft", "notes"] {
            fs::write(dir.join(name), "local copy").unwrap();
            fs::write(remote_chat_dir.join(name), "remote copy").unwrap();
        }
        for name in ["a-local-new", "only-here", "z-last"] {
            fs::write(dir.join(name), "keep this local copy").unwrap();
        }
        canter::remotes::add(
            &local_srv.state_dir(),
            "5090".into(),
            remote_srv.remote_url(),
            remote_srv.token.as_bytes(),
        )
        .unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_canter"))
            .args(["--server", "5090", "move", &session_id, "--to", "local"])
            .env_clear()
            .env("HOME", local_srv.home_dir())
            .env("CANTER_HOME", local_srv.state_dir())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"k\nk\ni\na\n")
            .await
            .unwrap();
        let result = child.wait_with_output().await.unwrap();
        let prompts = String::from_utf8_lossy(&result.stderr);
        assert!(result.status.success(), "{prompts}");
        assert!(
            prompts.contains("target path changed: draft")
                && prompts.contains("target path changed: notes"),
            "{prompts}"
        );
        assert_eq!(fs::read(dir.join("draft")).unwrap(), b"local copy");
        assert_eq!(fs::read(dir.join("notes")).unwrap(), b"remote copy");
        assert!(prompts.contains("Added on the target only"), "{prompts}");
        assert!(prompts.contains("Delete the target-only path"), "{prompts}");
        assert!(prompts.contains("Changed on the target only"), "{prompts}");
        assert!(
            prompts.contains("Discard target edits and restore the pre-move version"),
            "{prompts}"
        );
        assert!(prompts.contains("all remaining paths [a]"), "{prompts}");
        assert!(
            !prompts.contains("target path changed: z-last"),
            "{prompts}"
        );
        for name in ["a-local-new", "only-here", "z-last"] {
            assert_eq!(fs::read(dir.join(name)).unwrap(), b"keep this local copy");
        }
    }

    local_srv.stop().await;
    remote_srv.stop().await;
}

#[tokio::test]
async fn cli_code_move_confirms_first_clone_and_offers_to_keep_changed_workspace() {
    cli_code_move(false).await;
}

#[tokio::test]
async fn cli_code_move_uses_existing_stale_clone_without_fetching_into_it() {
    cli_code_move(true).await;
}

async fn cli_code_move(stale: bool) {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;
    let model = FakeModelServer::start().await;
    let a = Daemon::start(&model.base_url, &["fake"]).await;
    let b = Daemon::start(&model.base_url, &["fake"]).await;
    canter::remotes::add(
        &a.state_dir(),
        "5090".into(),
        b.remote_url(),
        b.token.as_bytes(),
    )
    .unwrap();
    let dir = a.root.path().join("project");
    let remote = a.root.path().join("origin.git");
    fs::create_dir(&dir).unwrap();
    let existing = b.root.path().join("older-clone");
    let mut commands = vec![
        vec!["init", "-b", "main"],
        vec!["commit", "--allow-empty", "-m", "start"],
    ];
    if stale {
        commands.extend([
            vec!["clone", ".", existing.to_str().unwrap()],
            vec!["commit", "--allow-empty", "-m", "upstream advancement"],
        ]);
    }
    commands.extend([
        vec!["clone", "--bare", ".", remote.to_str().unwrap()],
        vec!["remote", "add", "origin", remote.to_str().unwrap()],
        vec!["fetch", "origin"],
    ]);
    if stale {
        commands.push(vec![
            "-C",
            existing.to_str().unwrap(),
            "remote",
            "set-url",
            "origin",
            remote.to_str().unwrap(),
        ]);
    }
    for args in commands {
        let status = Command::new("git")
            .env_clear()
            .env("HOME", a.home_dir())
            .env("PATH", "/usr/bin:/bin")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .current_dir(&dir)
            .args([
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@localhost",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .output()
            .await
            .unwrap();
        assert!(
            status.status.success(),
            "{}",
            String::from_utf8_lossy(&status.stderr)
        );
    }
    fs::write(dir.join("draft"), "before").unwrap();
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let created = http
        .post(format!("{}/v1/sessions", a.remote_url()))
        .bearer_auth(&a.token)
        .json(&json!({
            "kind":"code","cwd":dir,"model":"fake","approvalPolicy":"allowAll","clientName":"test"
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<SessionCreateResponse>()
        .await
        .unwrap();
    let id = &created.session.id;
    let invoke = |back: bool, answer: &'static [u8]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_canter"));
        if back {
            cmd.args(["--server", "5090"]);
        }
        cmd.args(["move", id, "--to", if back { "local" } else { "5090" }]);
        if !back && stale {
            cmd.arg("--clone").arg(&existing);
        }
        cmd.env_clear()
            .env("HOME", a.home_dir())
            .env("CANTER_HOME", a.state_dir())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        async move {
            let mut child = cmd.spawn().unwrap();
            child.stdin.take().unwrap().write_all(answer).await.unwrap();
            child.wait_with_output().await.unwrap()
        }
    };
    let there = invoke(false, b"y\ny\n").await;
    let prompt = String::from_utf8_lossy(&there.stderr);
    assert!(there.status.success(), "{prompt}");
    assert!(prompt.contains("Move the session into"));
    let moved = b
        .local_client()
        .read_session(id)
        .await
        .unwrap()
        .session
        .settings
        .cwd;
    if stale {
        assert!(Path::new(&moved).join(".git").is_file());
        assert_eq!(prompt.matches("Preparing session bundle").count(), 2);
        assert!(!existing.join("draft").exists());
        a.stop().await;
        b.stop().await;
        return;
    }
    assert!(Path::new(&moved).join(".git").is_dir());
    assert_eq!(
        fs::read_to_string(Path::new(&moved).join("draft")).unwrap(),
        "before"
    );
    fs::write(dir.join("draft"), "changed on source").unwrap();
    let stay = invoke(true, b"\n").await;
    let prompt = String::from_utf8_lossy(&stay.stderr);
    assert!(
        prompt.contains("Stay on the source") && prompt.contains("new worktree"),
        "{prompt}"
    );
    assert!(
        b.local_client()
            .read_session(id)
            .await
            .unwrap()
            .session
            .move_state
            .is_none()
    );
    let side = invoke(true, b"yes\n").await;
    assert!(
        side.status.success(),
        "{}",
        String::from_utf8_lossy(&side.stderr)
    );
    let side = a
        .local_client()
        .read_session(id)
        .await
        .unwrap()
        .session
        .settings
        .cwd;
    assert_ne!(Path::new(&side), dir);
    assert_eq!(
        fs::read_to_string(dir.join("draft")).unwrap(),
        "changed on source"
    );
    a.stop().await;
    b.stop().await;
}
