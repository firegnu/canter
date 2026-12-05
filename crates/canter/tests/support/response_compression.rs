use super::*;
use reqwest::header::{
    ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, HeaderValue,
};
use reqwest::{Method, RequestBuilder};
use std::io::Read;

fn request(server: &Server, token: Option<&str>, method: Method, path: &str) -> RequestBuilder {
    match token {
        Some(token) => server
            .tcp
            .request(method, server.url(path))
            .bearer_auth(token),
        None => server
            .local
            .request(method, format!("http://localhost{path}")),
    }
}

#[tokio::test]
async fn gzip_preserves_response_bodies_and_status_on_unix_and_tcp() {
    let server = Server::start(Some(json!(true))).await;
    let token = server.token("compression-test").await;
    let repo = server.root.path().join("repo");
    fs::create_dir(&repo).unwrap();
    let git = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&repo)
        .env_clear()
        .env("HOME", server.root.path().join("home"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .status()
        .unwrap();
    assert!(git.success());
    fs::write(repo.join("notes.txt"), "example text\n".repeat(1024)).unwrap();
    let id = server
        .create_in(
            &repo,
            json!({"HOME":server.root.path().join("home"), "PATH":"/usr/bin:/bin"}),
        )
        .await;
    let session = format!("/v1/sessions/{id}");
    for auth in [None, Some(token.as_str())] {
        for (path, status) in [
            ("/v1/sessions".to_owned(), 200),
            (session.clone(), 200),
            (
                format!("{session}/workspace/diff?untrackedContent=true"),
                200,
            ),
            (format!("{session}/workspace/file?path=notes.txt"), 200),
            (
                format!("{session}/workspace/file?path=notes.txt&startLine=0"),
                400,
            ),
        ] {
            let get = || request(&server, auth, Method::GET, &path);
            let plain = get().send().await.unwrap();
            assert_eq!(plain.status(), status, "{path}");
            assert!(!plain.headers().contains_key(CONTENT_ENCODING), "{path}");
            let encoded = get().header(ACCEPT_ENCODING, "gzip").send().await.unwrap();
            assert_eq!(encoded.status(), plain.status(), "{path}");
            assert_eq!(
                encoded.headers().get(CONTENT_ENCODING),
                Some(&HeaderValue::from_static("gzip")),
                "{path}"
            );
            assert!(!encoded.headers().contains_key(CONTENT_LENGTH), "{path}");
            let bytes = encoded.bytes().await.unwrap();
            let mut decoded = Vec::new();
            flate2::read::GzDecoder::new(bytes.as_ref())
                .read_to_end(&mut decoded)
                .unwrap();
            assert_eq!(
                decoded.as_slice(),
                plain.bytes().await.unwrap().as_ref(),
                "{path}"
            );
        }
    }
    let unauthorized = server
        .tcp
        .get(server.url("/v1/sessions"))
        .header(ACCEPT_ENCODING, "gzip")
        .send()
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), 401);
    assert!(!unauthorized.headers().contains_key(CONTENT_ENCODING));
    server.stop().await;
}

#[tokio::test]
async fn gzip_clients_receive_first_sse_frame_on_unix_and_tcp() {
    let (server, model) = server_with_model().await;
    let token = server.token("stream-test").await;
    let id = server.create().await;
    let session = format!("/v1/sessions/{id}");
    request(&server, None, Method::POST, &format!("{session}/input"))
        .json(&json!({"input":[{"type":"text","text":"hello"}],"clientName":"test"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let snapshot: Value = request(&server, None, Method::GET, &session)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            if snapshot["session"]["status"] == "idle" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("handoff requires a completed conversation");

    for auth in [None, Some(token.as_str())] {
        for (path, body) in [
            (format!("/v1/events?session={id}&observe=true"), None),
            (format!("{session}/workspace/entries"), None),
            ("/v1/managedClients/compression-test".into(), None),
            (format!("{session}/btw"), Some(json!({"question":"hello?"}))),
            (format!("{session}/handoff"), Some(json!({}))),
        ] {
            let req = match &body {
                Some(body) => request(&server, auth, Method::POST, &path).json(body),
                None => request(&server, auth, Method::GET, &path),
            };
            let (response, mut frame) = tokio::time::timeout(Duration::from_secs(5), async {
                let mut response = req.header(ACCEPT_ENCODING, "gzip").send().await.unwrap();
                assert_eq!(response.status(), 200, "{path}");
                assert!(
                    response.headers()[CONTENT_TYPE]
                        .to_str()
                        .unwrap()
                        .starts_with("text/event-stream"),
                    "{path}"
                );
                assert!(!response.headers().contains_key(CONTENT_ENCODING), "{path}");
                let mut frame = Vec::new();
                while !frame.windows(2).any(|w| w == b"\n\n") {
                    frame.extend(response.chunk().await.unwrap().expect("missing SSE frame"));
                }
                (response, frame)
            })
            .await
            .unwrap_or_else(|_| panic!("first SSE frame was late: {path}"));
            let text = String::from_utf8_lossy(&frame);
            let (first, _) = text.split_once("\n\n").unwrap();
            assert!(
                first.starts_with(':') || first.lines().any(|line| line.starts_with("data:")),
                "{path}: {first}"
            );
            if body.is_some() {
                // Finish the private answer before opening the next one on this session.
                frame.extend(response.bytes().await.unwrap());
                assert!(
                    String::from_utf8(frame)
                        .unwrap()
                        .contains("Hello from the test server."),
                    "{path}"
                );
            }
        }
    }
    server.stop().await;
    model.abort();
    let _ = model.await;
}
