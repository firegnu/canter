use super::*;
use axum::{Router, body::Body, extract::State, http::StatusCode, response::Response};
use canter_protocol::{InfoLimits, InfoResponse, Skill, SkillSource, UserInput};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::{Value, json};
use tokio::sync::oneshot;

struct RawRequest {
    path: String,
    query: Option<String>,
    body: Vec<u8>,
    reply: oneshot::Sender<Response>,
}

impl RawRequest {
    fn json(self, value: Value) {
        use axum::response::IntoResponse;
        assert!(self.reply.send(axum::Json(value).into_response()).is_ok());
    }

    fn status_json(self, status: StatusCode, value: Value) {
        use axum::response::IntoResponse;
        assert!(
            self.reply
                .send((status, axum::Json(value)).into_response())
                .is_ok()
        );
    }

    fn body_json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }
}

struct RemoteHarness {
    chat: Chat<RemoteTestConnector>,
    ui: Ui<TestBackend>,
    requests: mpsc::UnboundedReceiver<RawRequest>,
    messages: mpsc::UnboundedReceiver<Message>,
    server: tokio::task::JoinHandle<()>,
    client_dir: tempfile::TempDir,
}

struct RemoteTestConnector(String);

impl Connector for RemoteTestConnector {
    async fn connect(&self) -> Result<Connected, ConnectError> {
        Ok(Connected {
            client: Client::remote("test", &self.0, "test-token").unwrap(),
            warning: None,
            server: None,
        })
    }
}

impl RemoteHarness {
    async fn new(remote: bool, info: Option<InfoResponse>) -> Self {
        let client_dir = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let (tx, requests) = mpsc::unbounded_channel();
        let router = Router::new()
            .fallback(
                |State(tx): State<mpsc::UnboundedSender<RawRequest>>,
                 request: axum::http::Request<Body>| async move {
                    let path = request.uri().path().to_owned();
                    let query = request.uri().query().map(str::to_owned);
                    let body = axum::body::to_bytes(request.into_body(), 16 * 1024 * 1024)
                        .await
                        .unwrap()
                        .to_vec();
                    let (reply, rx) = oneshot::channel();
                    tx.send(RawRequest {
                        path,
                        query,
                        body,
                        reply,
                    })
                    .unwrap();
                    rx.await.unwrap()
                },
            )
            .with_state(tx);
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let client = Client::remote("test", &address, "test-token").unwrap();
        let (sender, messages) = mpsc::unbounded_channel();
        let mut snapshot = SessionSnapshot::empty("test");
        snapshot.settings.name = Some("test-session".into());
        snapshot.settings.cwd = if remote {
            "/server/project".into()
        } else {
            client_dir.path().to_string_lossy().into_owned()
        };
        snapshot.settings.model = "deepseek-flash".into();
        snapshot.status = SessionStatus::Idle;
        let naming = AutoName::new(&snapshot, false, sender.clone());
        let chat = Chat {
            move_reply: None,
            session_file: None,
            connector: Arc::new(RemoteTestConnector(address)),
            client,
            server: None,
            session: "test".into(),
            env: BTreeMap::new(),
            client_name: "test".into(),
            home: Some(client_dir.path().to_string_lossy().into_owned()),
            version: "test".into(),
            status_line: None,
            sender,
            pump: tokio::spawn(async {}),
            main_pump: None,
            btw: None,
            file_upload: None,
            naming,
        };
        let mut app = if remote {
            App::new_remote(
                snapshot,
                Some("/server/home".into()),
                0,
                client_dir.path().to_string_lossy().into_owned(),
                Some(client_dir.path().to_string_lossy().into_owned()),
            )
        } else {
            App::new(snapshot, None, 0)
        };
        if let Some(info) = info {
            app.set_server_info(&info);
        }
        let mut ui = Ui::new(TestBackend::new(110, 28), app).unwrap();
        ui.draw(0).unwrap();
        Self {
            chat,
            ui,
            requests,
            messages,
            server,
            client_dir,
        }
    }

    async fn request(&mut self) -> RawRequest {
        tokio::time::timeout(Duration::from_secs(5), self.requests.recv())
            .await
            .unwrap()
            .unwrap()
    }

    async fn message(&mut self) {
        let message = tokio::time::timeout(Duration::from_secs(5), self.messages.recv())
            .await
            .unwrap()
            .unwrap();
        self.chat.message(&mut self.ui, message);
        self.ui.draw(0).unwrap();
    }

    async fn drain_messages_until_sent(&mut self) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let message = self.messages.recv().await.unwrap();
                let done = matches!(
                    message,
                    Message::Sent { .. }
                        | Message::FileUploadFailed { .. }
                        | Message::FileSendFailed(_)
                        | Message::SendFailed { .. }
                );
                self.chat.message(&mut self.ui, message);
                self.ui.draw(0).unwrap();
                if done {
                    break;
                }
            }
        })
        .await
        .unwrap();
    }

    fn key(&mut self, code: KeyCode) {
        if let Some(action) = self
            .ui
            .app_mut()
            .handle_key(KeyEvent::new(code, KeyModifiers::NONE), 0)
        {
            self.chat.act(self.ui.app_mut(), action);
        }
        self.ui.draw(0).unwrap();
    }

    fn shown(&mut self) -> String {
        self.ui.draw(0).unwrap();
        self.ui
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }

    async fn stop(self) {
        self.chat.pump.abort();
        if let Some(task) = &self.chat.file_upload {
            task.abort();
        }
        self.server.abort();
        let _ = self.server.await;
    }
}

fn info_with_session_files(limit: u64) -> InfoResponse {
    InfoResponse {
        instance: None,
        home: Some("/server/home".into()),
        features: Some(vec!["sessionFiles".into(), "imageData".into()]),
        limits: Some(InfoLimits {
            upload_max_bytes: limit,
            download_max_bytes: None,
            move_bundle_max_bytes: None,
        }),
        server_version: "test".into(),
        protocol_version: 1,
        sessions: Vec::new(),
    }
}

fn info_without_session_files() -> InfoResponse {
    InfoResponse {
        instance: None,
        home: Some("/server/home".into()),
        features: Some(vec!["imageData".into()]),
        limits: None,
        server_version: "old".into(),
        protocol_version: 1,
        sessions: Vec::new(),
    }
}

#[tokio::test]
async fn remote_paste_pdf_shows_file_marker_deletes_atomically_and_ignores_typed_paths() {
    let mut test = RemoteHarness::new(true, Some(info_with_session_files(100 * 1024 * 1024))).await;
    let pdf = test.client_dir.path().join("report.pdf");
    std::fs::write(&pdf, b"%PDF-1.4\n").unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&pdf)
        .unwrap()
        .set_len(2_411_724)
        .unwrap();

    test.ui.app_mut().handle_paste(pdf.to_str().unwrap());
    let shown = test.shown();
    assert!(
        shown.contains("[File #1 report.pdf · 2.3 MB]"),
        "expected file marker in input box, got: {shown}"
    );

    // One Backspace removes the entire file marker.
    test.key(KeyCode::Backspace);
    let shown = test.shown();
    assert!(
        !shown.contains("[File #1") && !shown.contains("report.pdf"),
        "single backspace should remove whole marker, got: {shown}"
    );

    // Hand-typed path is not recognized as an attachment.
    for c in pdf.to_str().unwrap().chars() {
        test.key(KeyCode::Char(c));
    }
    let shown = test.shown();
    assert!(
        !shown.contains("[File #"),
        "hand-typed path must stay plain text, got: {shown}"
    );

    test.stop().await;
}

#[tokio::test]
async fn remote_upload_shows_progress_blocks_duplicate_enter_and_sends_attached_files() {
    let mut test = RemoteHarness::new(true, Some(info_with_session_files(100 * 1024 * 1024))).await;
    let first = test.client_dir.path().join("a+b.pdf");
    let second = test.client_dir.path().join("data.csv");
    std::fs::write(&first, vec![b'A'; 4096]).unwrap();
    std::fs::write(&second, vec![b'B'; 8192]).unwrap();

    test.ui.app_mut().handle_paste("Check these ");
    test.ui.app_mut().handle_paste(&format!(
        "{} {}",
        first.to_str().unwrap(),
        second.to_str().unwrap()
    ));
    let shown = test.shown();
    assert!(shown.contains("[File #1 a+b.pdf · 4 KB]"), "{shown}");
    assert!(shown.contains("[File #2 data.csv · 8 KB]"), "{shown}");

    test.key(KeyCode::Enter);
    let req1 = test.request().await;
    assert_eq!(req1.path, "/v1/sessions/test/files");
    assert_eq!(req1.query.as_deref(), Some("name=a%2Bb.pdf"));
    assert_eq!(req1.body, vec![b'A'; 4096]);

    // While uploading, status line shows file count and total, and Enter does not duplicate send.
    let shown = test.shown();
    assert!(
        shown.contains("Uploading 2 files ·") && shown.contains("of 12 KB"),
        "expected upload progress in status line, got: {shown}"
    );
    test.key(KeyCode::Enter);
    assert!(
        test.requests.try_recv().is_err(),
        "Enter while uploading must not start a duplicate request"
    );

    req1.json(json!({
        "path": "/srv/uploads/test/u1/a+b.pdf",
        "name": "a+b.pdf",
        "sizeBytes": 4096
    }));
    // Progress message arrives after first file completes.
    test.message().await;
    let shown = test.shown();
    assert!(
        shown.contains("Uploading 2 files · 4 KB of 12 KB"),
        "expected intermediate progress, got: {shown}"
    );

    let req2 = test.request().await;
    assert_eq!(req2.path, "/v1/sessions/test/files");
    assert_eq!(req2.query.as_deref(), Some("name=data.csv"));
    assert_eq!(req2.body, vec![b'B'; 8192]);
    req2.json(json!({
        "path": "/srv/uploads/test/u2/data.csv",
        "name": "data.csv",
        "sizeBytes": 8192
    }));

    let input_req = test.request().await;
    assert_eq!(input_req.path, "/v1/sessions/test/input");
    assert_eq!(
        input_req.body_json()["input"],
        json!([{
            "type": "text",
            "text": "Check these\n\nAttached files:\n/srv/uploads/test/u1/a+b.pdf\n/srv/uploads/test/u2/data.csv"
        }])
    );
    input_req.json(json!({"eventSeq": 1, "turnId": "t1"}));
    test.drain_messages_until_sent().await;

    // Files-only message (no words) sends only the `Attached files:` section.
    test.ui.app_mut().handle_paste(first.to_str().unwrap());
    test.key(KeyCode::Enter);
    let req3 = test.request().await;
    assert_eq!(req3.path, "/v1/sessions/test/files");
    req3.json(json!({
        "path": "/srv/uploads/test/u3/a+b.pdf",
        "name": "a+b.pdf",
        "sizeBytes": 4096
    }));
    let input_req2 = test.request().await;
    assert_eq!(input_req2.path, "/v1/sessions/test/input");
    assert_eq!(
        input_req2.body_json()["input"],
        json!([{
            "type": "text",
            "text": "Attached files:\n/srv/uploads/test/u3/a+b.pdf"
        }])
    );
    input_req2.json(json!({"eventSeq": 2, "turnId": "t2"}));
    test.drain_messages_until_sent().await;

    test.stop().await;
}

#[tokio::test]
async fn remote_blocks_old_server_and_oversized_files_at_paste_time() {
    // 1) Old server without `sessionFiles`: refuses PDF, still accepts images.
    let mut old = RemoteHarness::new(true, Some(info_without_session_files())).await;
    let pdf = old.client_dir.path().join("report.pdf");
    let png = old.client_dir.path().join("shot.png");
    std::fs::write(&pdf, b"%PDF-1.4\nhello").unwrap();
    std::fs::write(&png, b"\x89PNG\r\n\x1a\n").unwrap();

    old.ui.app_mut().handle_paste(pdf.to_str().unwrap());
    let shown = old.shown();
    assert!(
        shown.contains(
            "This server can't receive files. Update canter on the server to attach files."
        ),
        "expected unsupported warning, got: {shown}"
    );
    assert!(
        !shown.contains("[File #"),
        "must not enter input box: {shown}"
    );

    old.ui.app_mut().handle_paste(png.to_str().unwrap());
    let shown = old.shown();
    assert!(
        shown.contains("[Image #1 shot.png]"),
        "images must still attach on old servers: {shown}"
    );
    old.stop().await;

    // 2) File exceeding `limits.uploadMaxBytes` is refused on paste with exact message.
    let mut limited =
        RemoteHarness::new(true, Some(info_with_session_files(100 * 1024 * 1024))).await;
    let huge = limited.client_dir.path().join("report.pdf");
    std::fs::write(&huge, b"%PDF-1.4\n").unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&huge)
        .unwrap()
        .set_len(120 * 1024 * 1024)
        .unwrap();

    limited.ui.app_mut().handle_paste(huge.to_str().unwrap());
    let shown = limited.shown();
    assert!(
        shown.contains(
            "report.pdf is too large to attach (120 MB; the server accepts up to 100 MB)"
        ),
        "expected size limit warning, got: {shown}"
    );
    assert!(
        !shown.contains("[File #"),
        "oversized file must not enter input box: {shown}"
    );
    limited.stop().await;
}

#[tokio::test]
async fn remote_upload_failure_keeps_draft_and_retries_whole_batch_on_enter() {
    let mut test = RemoteHarness::new(true, Some(info_with_session_files(100 * 1024 * 1024))).await;
    let first = test.client_dir.path().join("first.pdf");
    let second = test.client_dir.path().join("report.pdf");
    std::fs::write(&first, b"%PDF-1.4\nfirst").unwrap();
    std::fs::write(&second, b"%PDF-1.4\nsecond").unwrap();

    test.ui.app_mut().handle_paste("Review ");
    test.ui.app_mut().handle_paste(&format!(
        "{} {}",
        first.to_str().unwrap(),
        second.to_str().unwrap()
    ));
    test.key(KeyCode::Enter);

    let req1 = test.request().await;
    assert_eq!(req1.path, "/v1/sessions/test/files");
    req1.json(json!({
        "path": "/srv/uploads/test/a/first.pdf",
        "name": "first.pdf",
        "sizeBytes": 14
    }));
    let req2 = test.request().await;
    assert_eq!(req2.path, "/v1/sessions/test/files");
    req2.status_json(
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({"code": "internal", "message": "disk full"}),
    );

    test.drain_messages_until_sent().await;
    assert!(
        test.requests.try_recv().is_err(),
        "failed upload must not send /input"
    );
    let shown = test.shown();
    assert!(
        shown.contains("Upload failed for report.pdf: disk full. Your message was not sent."),
        "expected upload failure warning, got: {shown}"
    );
    assert!(
        shown.contains("Review [File #1 first.pdf · 14 bytes] [File #2 report.pdf · 15 bytes]"),
        "draft and markers must remain in input box, got: {shown}"
    );

    // Pressing Enter again re-uploads the entire batch from the first file.
    test.key(KeyCode::Enter);
    let retry1 = test.request().await;
    assert_eq!(retry1.path, "/v1/sessions/test/files");
    assert_eq!(retry1.query.as_deref(), Some("name=first.pdf"));
    retry1.json(json!({
        "path": "/srv/uploads/test/b/first.pdf",
        "name": "first.pdf",
        "sizeBytes": 14
    }));
    let retry2 = test.request().await;
    assert_eq!(retry2.path, "/v1/sessions/test/files");
    assert_eq!(retry2.query.as_deref(), Some("name=report.pdf"));
    retry2.json(json!({
        "path": "/srv/uploads/test/b/report.pdf",
        "name": "report.pdf",
        "sizeBytes": 15
    }));
    let input_req = test.request().await;
    assert_eq!(input_req.path, "/v1/sessions/test/input");
    assert_eq!(
        input_req.body_json()["input"],
        json!([{
            "type": "text",
            "text": "Review\n\nAttached files:\n/srv/uploads/test/b/first.pdf\n/srv/uploads/test/b/report.pdf"
        }])
    );
    input_req.json(json!({"eventSeq": 1, "turnId": "t1"}));
    test.drain_messages_until_sent().await;

    test.stop().await;
}

#[tokio::test]
async fn remote_skill_with_file_preserves_attached_files_section() {
    let mut test = RemoteHarness::new(true, Some(info_with_session_files(100 * 1024 * 1024))).await;
    test.ui.app_mut().set_skills(vec![Skill {
        name: "xlsx".into(),
        description: "Spreadsheet helper".into(),
        path: "/server/skills/xlsx/SKILL.md".into(),
        source: SkillSource::Global,
        model_invocation: true,
    }]);
    let sheet = test.client_dir.path().join("budget.xlsx");
    std::fs::write(&sheet, b"PK\x03\x04sheet").unwrap();

    // Skill + args + file.
    test.ui.app_mut().handle_paste("/xlsx 汇总 ");
    test.ui.app_mut().handle_paste(sheet.to_str().unwrap());
    test.key(KeyCode::Enter);
    let upload = test.request().await;
    assert_eq!(upload.path, "/v1/sessions/test/files");
    upload.json(json!({
        "path": "/srv/uploads/test/u1/budget.xlsx",
        "name": "budget.xlsx",
        "sizeBytes": 9
    }));
    let input_req = test.request().await;
    assert_eq!(input_req.path, "/v1/sessions/test/input");
    assert_eq!(
        input_req.body_json()["input"],
        json!([
            {"type": "skill", "name": "xlsx"},
            {"type": "text", "text": "汇总\n\nAttached files:\n/srv/uploads/test/u1/budget.xlsx"}
        ])
    );
    input_req.json(json!({"eventSeq": 1, "turnId": "t1"}));
    test.drain_messages_until_sent().await;

    // Skill + file only (no extra words).
    test.ui.app_mut().handle_paste("/xlsx ");
    test.ui.app_mut().handle_paste(sheet.to_str().unwrap());
    test.key(KeyCode::Enter);
    let upload2 = test.request().await;
    assert_eq!(upload2.path, "/v1/sessions/test/files");
    upload2.json(json!({
        "path": "/srv/uploads/test/u2/budget.xlsx",
        "name": "budget.xlsx",
        "sizeBytes": 9
    }));
    let input_req2 = test.request().await;
    assert_eq!(input_req2.path, "/v1/sessions/test/input");
    assert_eq!(
        input_req2.body_json()["input"],
        json!([
            {"type": "skill", "name": "xlsx"},
            {"type": "text", "text": "Attached files:\n/srv/uploads/test/u2/budget.xlsx"}
        ])
    );
    input_req2.json(json!({"eventSeq": 2, "turnId": "t2"}));
    test.drain_messages_until_sent().await;

    test.stop().await;
}

#[tokio::test]
async fn local_paste_pdf_stays_plain_text_without_uploading() {
    let mut test =
        RemoteHarness::new(false, Some(info_with_session_files(100 * 1024 * 1024))).await;
    let pdf = test.client_dir.path().join("report.pdf");
    std::fs::write(&pdf, b"%PDF-1.4\nlocal").unwrap();

    let pasted = pdf.to_str().unwrap();
    test.ui.app_mut().handle_paste(pasted);
    let shown = test.shown();
    assert!(
        !shown.contains("[File #"),
        "local mode must not attach files: {shown}"
    );
    assert!(
        shown.contains("report.pdf"),
        "path should stay as text: {shown}"
    );

    test.key(KeyCode::Enter);
    let input_req = test.request().await;
    assert_eq!(input_req.path, "/v1/sessions/test/input");
    assert_eq!(
        input_req.body_json()["input"],
        json!([{"type": "text", "text": pasted}])
    );
    input_req.json(json!({"eventSeq": 1, "turnId": "t1"}));
    test.drain_messages_until_sent().await;

    test.stop().await;
}

#[tokio::test]
async fn remote_mixed_image_and_file_paste_routes_each_correctly() {
    let mut test = RemoteHarness::new(true, Some(info_with_session_files(100 * 1024 * 1024))).await;
    let png = test.client_dir.path().join("shot.png");
    let pdf = test.client_dir.path().join("report.pdf");
    std::fs::write(&png, b"\x89PNG\r\n\x1a\n").unwrap();
    std::fs::write(&pdf, b"%PDF-1.4\nhello").unwrap();

    test.ui.app_mut().handle_paste(&format!(
        "{} {}",
        png.to_str().unwrap(),
        pdf.to_str().unwrap()
    ));
    let shown = test.shown();
    assert!(shown.contains("[Image #1 shot.png]"), "{shown}");
    assert!(shown.contains("[File #1 report.pdf · 14 bytes]"), "{shown}");

    test.key(KeyCode::Enter);
    let upload = test.request().await;
    assert_eq!(upload.path, "/v1/sessions/test/files");
    upload.json(json!({
        "path": "/srv/uploads/test/u1/report.pdf",
        "name": "report.pdf",
        "sizeBytes": 14
    }));
    // `send_input` checks `/v1/info` for `imageData` when images are present.
    let info_req = test.request().await;
    assert_eq!(info_req.path, "/v1/info");
    info_req.json(json!({
        "serverVersion": "test",
        "protocolVersion": 1,
        "sessions": [],
        "features": ["imageData", "sessionFiles"]
    }));
    let input_req = test.request().await;
    assert_eq!(input_req.path, "/v1/sessions/test/input");
    assert_eq!(
        input_req.body_json()["input"],
        json!([
            {"type": "image", "url": "data:image/png;base64,iVBORw0KGgo=", "name": "shot.png"},
            {"type": "text", "text": "Attached files:\n/srv/uploads/test/u1/report.pdf"}
        ])
    );
    input_req.json(json!({"eventSeq": 1, "turnId": "t1"}));
    test.drain_messages_until_sent().await;

    test.stop().await;
}

#[test]
fn input_box_file_markers_survive_editor_restore_and_retract() {
    let mut input = crate::input::InputBox::messages();
    input.insert("before ");
    input.attach_file(
        std::path::PathBuf::from("/local/report.pdf"),
        "report.pdf".into(),
        2_411_724,
    );
    assert_eq!(input.text(), "before [File #1 report.pdf · 2.3 MB]");
    assert_eq!(input.text_only(), "before ");
    assert!(input.has_files());

    // External editor keeps marker while editing surrounding text.
    input.replace_all("edited [File #1 report.pdf · 2.3 MB] after");
    assert_eq!(input.attached_files().len(), 1);

    // Retracted input prepended before current draft preserves attached file.
    input.prepend_inputs(vec![vec![UserInput::Text {
        text: "earlier".into(),
    }]]);
    assert!(input.text().starts_with("earlier\nedited "));
    assert_eq!(input.attached_files().len(), 1);
    assert_eq!(input.attached_files()[0].name, "report.pdf");
}
