use super::*;
use std::{fs, os::unix::fs::PermissionsExt, path::Path};

async fn upload(test: &BtwTest, id: &str, name: &str, bytes: &[u8]) -> reqwest::Response {
    let mut url = reqwest::Url::parse(&format!("{}/files", test.url(id))).unwrap();
    url.query_pairs_mut().append_pair("name", name);
    test.client
        .post(url)
        .body(bytes.to_owned())
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn session_upload_preserves_bytes_names_permissions_and_events() {
    let test = BtwTest::new().await;
    let id = test.create().await;
    let before = test.app.store.events_after(&id, 0).unwrap();
    let info: serde_json::Value = test
        .client
        .get("http://localhost/v1/info")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(info["limits"]["uploadMaxBytes"], 104857600);
    assert!(
        info["features"]
            .as_array()
            .unwrap()
            .contains(&json!("sessionFiles"))
    );

    let root = test.root.path().join("state-uploads");
    let name = "数据 + #.bin";
    let mut paths = Vec::new();
    let larger_than_default_body_limit = vec![42; 2 * 1024 * 1024 + 1];
    for bytes in [
        b"\xff\x00\xfe".as_slice(),
        b"",
        &larger_than_default_body_limit,
    ] {
        let response = upload(&test, &id, name, bytes).await;
        assert_eq!(response.status(), StatusCode::OK);
        let file: serde_json::Value = response.json().await.unwrap();
        let path = Path::new(file["path"].as_str().unwrap());
        assert!(path.is_absolute());
        assert_eq!(path.file_name().unwrap(), name);
        assert_eq!(path.ancestors().nth(2).unwrap(), root.join(&id));
        assert_eq!(file["name"], name);
        assert_eq!(file["sizeBytes"], bytes.len());
        assert_eq!(fs::read(path).unwrap(), bytes);
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        for directory in path.ancestors().skip(1).take(3) {
            assert_eq!(
                fs::metadata(directory).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        paths.push(path.to_owned());
    }
    assert_ne!(paths[0], paths[1]);
    assert_eq!(fs::read(&paths[0]).unwrap(), b"\xff\x00\xfe");
    assert_eq!(test.app.store.events_after(&id, 0).unwrap(), before);
    assert!(test.model.0.lock().unwrap().is_empty());
    test.finish().await;
}

#[tokio::test]
async fn rejects_invalid_names_and_requires_an_open_session() {
    let test = BtwTest::new().await;
    let id = test.create().await;
    for name in [
        "",
        ".",
        "..",
        "a/b",
        "/file",
        "a\0b",
        "a\nb",
        &"é".repeat(128),
    ] {
        let res = upload(&test, &id, name, b"x").await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            res.json::<ErrorResponse>().await.unwrap().code,
            ErrorCode::InvalidRequest
        );
    }
    for suffix in ["", "?name=%FF"] {
        let res = test
            .client
            .post(format!("{}/files{suffix}", test.url(&id)))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    }
    let res = upload(&test, &id, &"a".repeat(255), b"").await;
    assert_eq!(res.status(), StatusCode::OK);

    test.client
        .delete(test.url(&id))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    for (id, status, code) in [
        (
            id.as_str(),
            StatusCode::CONFLICT,
            ErrorCode::SessionNotResumed,
        ),
        ("missing", StatusCode::NOT_FOUND, ErrorCode::SessionNotFound),
    ] {
        let res = upload(&test, id, "ok.txt", b"").await;
        assert_eq!(res.status(), status);
        assert_eq!(res.json::<ErrorResponse>().await.unwrap().code, code);
    }
    test.finish().await;
}

#[tokio::test]
async fn rejects_declared_oversize_before_receiving_body_and_cleans_disconnected_upload() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixStream;
    let test = BtwTest::new().await;
    let id = test.create().await;
    let root = test.root.path().join("state-uploads").join(&id);
    let socket = test.root.path().join("server.sock");
    let mut client = UnixStream::connect(&socket).await.unwrap();
    let request = format!(
        "POST /v1/sessions/{id}/files?name=test HTTP/1.1\r\nHost: localhost\r\nContent-Length: 104857601\r\nConnection: close\r\n\r\n"
    );
    client.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    tokio::time::timeout(Duration::from_secs(5), client.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    assert!(response.starts_with("HTTP/1.1 413"), "{response}");
    assert!(response.contains("invalid_request") && response.contains("104857600 bytes"));
    assert!(!root.exists());

    let mut client = UnixStream::connect(&socket).await.unwrap();
    let request = format!(
        "POST /v1/sessions/{id}/files?name=test HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n"
    );
    client.write_all(request.as_bytes()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(bucket) = fs::read_dir(&root)
                .ok()
                .and_then(|mut dirs| dirs.next())
                .transpose()
                .unwrap()
            {
                assert!(!bucket.path().join("test").exists());
                if fs::read_dir(bucket.path()).unwrap().flatten().any(|f| {
                    f.file_name().as_encoded_bytes().starts_with(b".")
                        && fs::read(f.path()).unwrap() == b"abc"
                }) {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    drop(client);
    tokio::time::timeout(Duration::from_secs(5), async {
        while fs::read_dir(&root).unwrap().next().is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    test.finish().await;
}

#[tokio::test]
async fn enforces_actual_byte_limit_and_times_out_only_when_idle() {
    use crate::http::session_files::store;
    use futures_util::stream::{self, StreamExt};
    use std::io;
    let test = BtwTest::new().await;
    let id = test.create().await;
    let root = test.root.path().join("state-uploads").join(&id);
    tokio::time::pause();
    for declared in [None, Some(1)] {
        let body = Body::from_stream(stream::iter([Ok::<_, io::Error>("ab"), Ok("cd")]));
        let err = store(
            &test.app,
            &id,
            "large".into(),
            declared,
            body,
            3,
            Duration::from_secs(1),
        )
        .await
        .unwrap_err();
        assert_eq!(err.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
    }
    let body = Body::from_stream(stream::iter([Ok::<_, io::Error>("a")]).chain(stream::pending()));
    let err = store(
        &test.app,
        &id,
        "idle".into(),
        None,
        body,
        3,
        Duration::from_millis(25),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status(), StatusCode::REQUEST_TIMEOUT);
    assert_eq!(fs::read_dir(&root).unwrap().count(), 0);

    let body = Body::from_stream(async_stream::stream! {
        for _ in 0..6 {
            tokio::time::sleep(Duration::from_millis(25)).await;
            yield Ok::<_, io::Error>("a");
        }
    });
    let file = store(
        &test.app,
        &id,
        "slow".into(),
        None,
        body,
        6,
        Duration::from_millis(100),
    )
    .await
    .unwrap();
    assert_eq!(fs::read(&file.path).unwrap(), b"aaaaaa");
    tokio::time::resume();
    test.finish().await;
}

#[tokio::test]
async fn upload_refuses_a_link_and_cleanup_only_removes_orphan_directories() {
    use std::os::unix::fs::symlink;
    let test = BtwTest::new().await;
    let id = test.create().await;
    let root = test.root.path().join("state-uploads");
    let outside = test.root.path().join("outside");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&outside).unwrap();
    symlink(&outside, root.join(&id)).unwrap();
    assert_eq!(
        upload(&test, &id, "file", b"x").await.status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);

    fs::create_dir(root.join("orphan")).unwrap();
    fs::write(outside.join("keep"), b"safe").unwrap();
    symlink(&outside, root.join("orphan/linked")).unwrap();
    symlink(&outside, root.join("orphan-link")).unwrap();
    fs::create_dir(root.join(".unrelated")).unwrap();
    fs::write(root.join("ordinary-file"), b"x").unwrap();
    crate::http::cleanup::cleanup_at(&test.app, 30, 0).await;
    assert!(!root.join("orphan").exists());
    assert!(root.join("orphan-link").is_symlink());
    assert!(root.join(".unrelated").is_dir());
    assert!(root.join("ordinary-file").is_file());
    assert_eq!(fs::read(outside.join("keep")).unwrap(), b"safe");
    test.finish().await;
}

#[tokio::test]
async fn close_trash_and_manual_restore_preserve_paths_until_permanent_cleanup() {
    let test = BtwTest::new().await;
    for trash in [false, true] {
        let id = test.create().await;
        let file: SessionFile = upload(&test, &id, "file", b"data")
            .await
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let url = test.url(&id);
        test.client
            .delete(&url)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        if trash {
            test.client
                .post(format!("{url}/trash"))
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
        }
        crate::http::cleanup::cleanup_at(&test.app, 30, 0).await;
        assert_eq!(fs::read(&file.path).unwrap(), b"data");
        if trash {
            fs::rename(
                test.app.home.join("trash").join(&id),
                test.app.store.session_dir(&id).unwrap(),
            )
            .unwrap();
            assert_eq!(fs::read(&file.path).unwrap(), b"data");
            test.client
                .post(format!("{url}/trash"))
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
        }
        crate::http::cleanup::cleanup_at(&test.app, 30, i64::MAX).await;
        assert!(!test.app.store.session_dir(&id).unwrap().exists());
        assert!(!test.app.home.join("trash").join(&id).exists());
        assert!(!test.root.path().join("state-uploads").join(&id).exists());
    }
    test.finish().await;
}

#[tokio::test]
async fn sandboxed_session_reads_the_uploaded_path_outside_its_workspace() {
    use canter_model::{Message, ToolCall};

    struct ReadPath;
    impl Model for ReadPath {
        fn stream(&self, request: Request, _: CancellationToken) -> ModelStream<'_> {
            let events = match request.messages.last() {
                Some(Message::User { text }) => vec![
                    ModelEvent::ToolCall(ToolCall {
                        id: "read-upload".into(),
                        name: "read".into(),
                        arguments: json!({"path": text}).to_string(),
                    }),
                    ModelEvent::Finished(FinishReason::ToolCalls),
                ],
                _ => vec![ModelEvent::Finished(FinishReason::Stop)],
            };
            Box::pin(futures_util::stream::iter(events.into_iter().map(Ok)))
        }
    }
    let test = Harness::with_options(
        Arc::new(ReadPath),
        CoreOptions {
            sandbox: true,
            ..Default::default()
        },
    )
    .await;
    let cwd = test.root.path().join("project");
    fs::create_dir(&cwd).unwrap();
    test.client
        .post("http://localhost/v1/folderTrust")
        .json(&json!({"cwd":cwd}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let created: SessionCreateResponse = test.client.post("http://localhost/v1/sessions")
        .json(&json!({"cwd":cwd, "env":{"HOME":test.root.path().join("home"),"CANTER_HOME":test.app.home},
            "model":"fake-model","approvalPolicy":"alwaysAsk","clientName":"test"}))
        .send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
    assert_eq!(created.session.settings.sandbox_enabled, Some(true));
    let url = format!("http://localhost/v1/sessions/{}", created.session.id);
    let file: SessionFile = test
        .client
        .post(format!("{url}/files?name=note.txt"))
        .body("session upload contents")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!Path::new(&file.path).starts_with(&cwd));
    test.client
        .post(format!("{url}/input"))
        .json(&json!({"input":[{"type":"text","text":file.path}],"clientName":"test"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let snapshot = test.read(&url).await.session;
            assert_ne!(snapshot.status, SessionStatus::WaitingApproval);
            if snapshot.status == SessionStatus::Idle && !snapshot.turns.is_empty() {
                assert!(snapshot.turns.iter().flat_map(|turn| &turn.items).any(|item|
                    matches!(item, Item::FileRead { status: ItemStatus::Completed, content, .. } if content.contains("session upload contents"))
                ), "{:?}", snapshot.turns);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.unwrap();
    test.stop().await;
}
