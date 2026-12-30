use super::*;
use axum::{response::Sse, routing::get};
use canter_protocol::SessionKind;
use canter_tui::{Connected, Launch, Open, SocketConnector};

fn session(id: &str, kind: SessionKind) -> SessionSnapshot {
    let mut snapshot = SessionSnapshot::empty(id);
    snapshot.kind = Some(kind);
    snapshot.settings.cwd = format!("/work/{id}");
    snapshot.settings.model = format!("{id}-model");
    snapshot.status = SessionStatus::Idle;
    snapshot
}

async fn start(
    root: &Path,
    kind: SessionKind,
    features: &[&str],
    routes: Router,
) -> (Terminal, JoinHandle<()>) {
    let mut features = features.to_vec();
    features.extend(["folderTrust", "chatSessions", "workSessions", "schedules"]);
    let info =
        json!({"serverVersion":"test","protocolVersion":1,"sessions":[],"features":features});
    let app = routes
        .route("/v1/info", get(move || async move { Json(info) }))
        .route(
            "/v1/models",
            get(|| async { Json(json!({"data":[],"nextCursor":null})) }),
        )
        .route(
            "/v1/sessions/{id}/skills",
            get(|| async { Json(json!({"data":[]})) }),
        )
        .route(
            "/v1/folderTrust",
            get(|| async { Json(json!({"path":"/work/start","trusted":true})) }),
        )
        .route(
            "/v1/sessions",
            post(
                move || async move { Json(json!({"session":session("start", kind),"eventSeq":0})) },
            ),
        )
        .route(
            "/v1/events",
            get(|| async {
                Sse::new(futures_util::stream::pending::<
                    Result<axum::response::sse::Event, std::convert::Infallible>,
                >())
            }),
        )
        .route(
            "/v1/schedules",
            get(|| async { Json(json!({"timezone":"UTC","data":[]})) }),
        );
    let socket = root.join("server.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let server = tokio::spawn(async { axum::serve(listener, app).await.unwrap() });
    let home = root.display().to_string();
    let terminal = Terminal::launch(Launch {
        kind,
        session_file: None,
        connected: Connected {
            client: Client::new(&socket).unwrap(),
            warning: None,
            server: None,
        },
        connector: SocketConnector(socket),
        open: Open::New {
            tags: Default::default(),
            additional_directories: vec![],
            cwd: "/work/start".into(),
            model: String::new(),
            approval_policy: PermissionMode::AlwaysAsk,
            first: None,
        },
        env: BTreeMap::from([("HOME".into(), home.clone())]),
        home: Some(home),
        client_name: "test".into(),
        version: "test".into(),
    });
    terminal.wait_for("start-model").await;
    (terminal, server)
}

#[tokio::test]
async fn schedule_submits_the_session_kind_and_checks_chat_and_once_support() {
    const CHAT: &str =
        "This server does not support scheduled chats; run canter serve --replace and retry";
    const ONCE: &str =
        "This server does not support one-shot schedules; run canter serve --replace and retry";
    use SessionKind::{Chat, Code, Work};
    for (kind, features, error) in [
        (Code, vec!["scheduleOnce"], None),
        (Work, vec!["scheduleOnce"], None),
        (Chat, vec!["scheduleChat", "scheduleOnce"], None),
        (Chat, vec!["scheduleOnce"], Some(CHAT)),
        (Chat, vec!["scheduleChat"], Some(ONCE)),
    ] {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let received = Arc::new(Mutex::new(Vec::new()));
        let requests = received.clone();
        let routes = Router::new().route(
            "/v1/schedules",
            post(move |Json(body): Json<Value>| async move {
                requests.lock().unwrap().push(body.clone());
                let mut schedule = json!({
                    "id":"task","name":"News","cwd":"","paused":false,"createdAt":0,"updatedAt":0
                });
                schedule
                    .as_object_mut()
                    .unwrap()
                    .extend(body.as_object().unwrap().clone());
                Json(json!({"timezone":"UTC","schedule":schedule}))
            }),
        );
        let (terminal, server) = start(root.path(), kind, &features, routes).await;
        terminal.type_line("/schedule News").await;
        terminal.wait_for("New schedule").await;
        let directory = if kind == Chat { "chat" } else { "/work/start" };
        assert!(
            terminal
                .screen()
                .contains(&format!("Directory: {directory}"))
        );
        read_the_box().await;
        terminal.press(KeyCode::Enter).await;
        if let Some(error) = error {
            terminal
                .wait_until("upgrade hint", |t| {
                    t.screen()
                        .split_whitespace()
                        .filter(|word| *word != "│")
                        .collect::<Vec<_>>()
                        .join(" ")
                        .contains(error)
                })
                .await;
            assert!(terminal.screen().contains("New schedule"));
            assert!(terminal.screen().contains("News"));
            assert!(received.lock().unwrap().is_empty());
            terminal.press(KeyCode::Esc).await;
        } else {
            terminal.wait_for("Scheduled \"News\"").await;
            let bodies = received.lock().unwrap();
            assert_eq!(bodies.len(), 1);
            let body = &bodies[0];
            assert_eq!(body["schedule"]["kind"], "once");
            assert!(body["schedule"]["at"].is_i64());
            let mut expected = json!({
                "prompt":"News","schedule":body["schedule"],"approvalPolicy":"autoReview",
                "model":"start-model","reasoningEffort":"high"
            });
            if kind == Chat {
                expected["kind"] = json!("chat");
            } else {
                expected["cwd"] = json!("/work/start");
            }
            assert_eq!(body, &expected);
        }
        terminal.quit().await;
        server.abort();
        let _ = server.await;
    }
}

#[tokio::test]
async fn scheduled_chat_marks_its_run_read_and_opens_a_code_result() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let read = Arc::new(AtomicBool::new(false));
    let marked = read.clone();
    let routes = Router::new()
        .route("/v1/scheduleEvents", get(|| async {
            "data: {\"type\":\"snapshot\",\"unreadCount\":2}\n\n"
        }))
        .route("/v1/scheduleRuns/news/read", post(move || async move {
            marked.store(true, Ordering::SeqCst);
            Json(json!({"unreadCount":1}))
        }))
        .route("/v1/scheduleRuns", get(|| async {
            Json(json!({"timezone":"UTC","unreadCount":2,"data":[
                {"id":"news","scheduleId":"a","scheduleName":"Morning news","trigger":"scheduled",
                 "status":"completed","scheduledAt":0,"sessionId":"chat","read":false},
                {"id":"build","scheduleId":"b","scheduleName":"Build report","trigger":"scheduled",
                 "status":"completed","scheduledAt":0,"sessionId":"code","read":false}
            ]}))
        }))
        .route("/v1/sessions/chat/resume", post(|| async {
            let mut chat = session("chat", SessionKind::Chat);
            chat.schedule = Some(canter_protocol::SessionSchedule {
                schedule_id:"a".into(), schedule_name:"Morning news".into(), run_id:"news".into(),
                trigger:canter_protocol::ScheduleTrigger::Scheduled,
            });
            Json(json!({"session":chat,"eventSeq":0}))
        }))
        .route("/v1/sessions/code/resume", post(|| async {
            Json(json!({"session":session("code", SessionKind::Code),"eventSeq":0}))
        }));
    let (terminal, server) =
        start(root.path(), SessionKind::Code, &["schedulesInbox"], routes).await;
    terminal.type_line("/schedules").await;
    terminal.wait_for("Morning news").await;
    read_the_box().await;
    terminal.press(KeyCode::Enter).await;
    terminal.wait_for("chat-model").await;
    terminal.wait_for("2 new scheduled results").await;
    terminal
        .wait_until("chat result read", |_| read.load(Ordering::SeqCst))
        .await;
    terminal.type_line("/schedules").await;
    terminal.wait_for("Build report").await;
    read_the_box().await;
    terminal.press(KeyCode::Down).await;
    terminal.press(KeyCode::Enter).await;
    terminal.wait_for("code-model").await;
    terminal.type_line("/schedule").await;
    terminal.wait_for("Directory: /work/code").await;
    terminal.press(KeyCode::Esc).await;
    assert_eq!(terminal.quit().await, "code");
    server.abort();
    let _ = server.await;
}
