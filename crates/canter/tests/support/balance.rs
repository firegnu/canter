use super::*;

fn response(output: &Output, exit: i32) -> Value {
    assert_eq!(output.status.code(), Some(exit));
    for stream in [&output.stdout, &output.stderr] {
        assert!(!String::from_utf8_lossy(stream).contains("test-only"));
    }
    serde_json::from_slice(&output.stdout).expect("one JSON balance response")
}

#[tokio::test]
async fn balance_offline_reports_an_error_without_starting_a_server() {
    let root = fixture();
    let output = cli(root.path(), &["balance", "--json"]).await;
    let error = response(&output, 1);
    assert_eq!(error["status"], "error");
    assert_eq!(error["code"], "serverNotRunning");
    assert!(error["message"].as_str().is_some_and(|s| !s.is_empty()));
    assert!(error.get("balances").is_none());
    for file in ["startup.lock", "server.sock", "server.json", "server.log"] {
        assert!(!root.path().join("state").join(file).exists());
    }
}

#[tokio::test]
async fn balance_reports_missing_configuration_through_the_local_server() {
    let server = Server::start(None).await;
    let output = cli(server.root.path(), &["balance", "--json"]).await;
    let error = response(&output, 1);
    assert_eq!(error["code"], "notConfigured");
    assert_eq!(error["status"], "error");
    assert!(error.get("balances").is_none());
    let output = cli(server.root.path(), &["balance"]).await;
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8(output.stderr).unwrap().trim(),
        error["message"]
    );
    assert!(!server.log().contains("test-only"));
    server.stop().await;
}

async fn remote(root: &Path, app: axum::Router) -> tokio::task::JoinHandle<()> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    canter::remotes::add(
        &root.join("state"),
        "test".into(),
        url,
        &b"test-only-token"[..],
    )
    .unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() })
}

#[tokio::test]
async fn balance_distinguishes_old_and_unreachable_servers() {
    let root = fixture();
    let app = axum::Router::new().route(
        "/v1/info",
        axum::routing::get(|| async {
            axum::Json(
                json!({"serverVersion":"old","protocolVersion":canter_protocol::PROTOCOL_VERSION,
            "sessions":[]}),
            )
        }),
    );
    let task = remote(root.path(), app).await;
    let unknown = response(
        &cli(root.path(), &["balance", "--json", "--server", "nosuch"]).await,
        1,
    );
    assert_eq!(unknown["code"], "serverUnreachable");
    assert_eq!(
        unknown["message"],
        "Unknown server 'nosuch'; use canter remote add"
    );
    let args = ["balance", "--json", "--server", "test"];
    let old = response(&cli(root.path(), &args).await, 1);
    assert_eq!(old["code"], "serverTooOld");
    assert_eq!(
        old["message"],
        "Server 'test' runs canter old; upgrade it on that machine"
    );
    task.abort();
    let _ = task.await;
    let offline = response(&cli(root.path(), &args).await, 1);
    assert_eq!(offline["code"], "serverUnreachable");
    assert!(offline.get("balances").is_none());
}

#[tokio::test]
async fn balance_uses_the_named_server_and_reports_insufficient_funds_as_success() {
    let root = fixture();
    let expected = json!({
        "status":"ok", "provider":"deepseek", "available":false, "fetchedAt":1798285796911_i64,
        "balances":[
            {"currency":"CNY","total":"0.00","granted":"0.00","toppedUp":"0.00"},
            {"currency":"USD","total":"-0.0123","granted":"0","toppedUp":"-0.0123"}
        ]
    });
    let reply = expected.clone();
    let app = axum::Router::new()
        .route("/v1/info", axum::routing::get(|| async {
            axum::Json(json!({"serverVersion":"test","protocolVersion":canter_protocol::PROTOCOL_VERSION,
                "sessions":[], "features":["balance"]}))
        }))
        .route("/v1/balance", axum::routing::get(move || async move { axum::Json(reply) }));
    let task = remote(root.path(), app).await;
    let output = cli(root.path(), &["balance", "--server", "test", "--json"]).await;
    assert_eq!(response(&output, 0), expected);
    let output = cli(root.path(), &["--server", "test", "balance"]).await;
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "DeepSeek balance: CNY 0.00 (granted 0.00, topped up 0.00)\nDeepSeek balance: USD -0.0123 (granted 0, topped up -0.0123)\nNot enough balance for API calls.\n"
    );
    task.abort();
}
