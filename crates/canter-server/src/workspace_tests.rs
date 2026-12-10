use super::*;
use std::{fs, os::unix::fs::PermissionsExt, path::Path};

fn git(repo: &Path, args: &[&str]) {
    let result = std::process::Command::new("git")
        .current_dir(repo)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", repo.parent().unwrap().join("home"))
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(args)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

async fn session(test: &BtwTest, cwd: &Path) -> SessionCreateResponse {
    session_with_path(test, cwd, "/usr/bin:/bin").await
}

async fn session_with_path(test: &BtwTest, cwd: &Path, path: &str) -> SessionCreateResponse {
    let response = test.client.post("http://localhost/v1/sessions").json(&json!({
        "cwd":cwd, "env":{"HOME":test.root.path().join("home"),"CANTER_HOME":test.app.home,"GIT_CONFIG_NOSYSTEM":"1","PATH":path},
        "model":"deepseek-flash", "reasoningEffort":"low", "approvalPolicy":"allowAll", "clientName":"test"
    })).send().await.unwrap().error_for_status().unwrap();
    response.json().await.unwrap()
}

async fn get(test: &BtwTest, url: String) -> serde_json::Value {
    test.client
        .get(url)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap()
}

#[tokio::test]
async fn workspace_download_returns_original_bytes_with_attachment_headers() {
    let test = BtwTest::new().await;
    let id = test.create().await;
    let base = format!("{}/workspace/download", test.url(&id));
    let bytes = [0, 255, 128, b'\n'].repeat(4096);
    for (name, mime) in [
        (
            "报表 1.xlsx",
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        ),
        (
            "notes.docx",
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        ),
        ("manual.pdf", "application/pdf"),
        ("photo.PNG", "image/png"),
        ("raw.unknown-extension", "application/octet-stream"),
    ] {
        fs::write(test.root.path().join(name), &bytes).unwrap();
        let url = reqwest::Url::parse_with_params(&base, &[("path", name)]).unwrap();
        let response = test
            .client
            .get(url)
            .header("accept-encoding", "gzip")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{name}");
        assert_eq!(response.headers()["content-type"], mime);
        assert_eq!(response.content_length(), Some(bytes.len() as u64));
        let disposition = response.headers()["content-disposition"].to_str().unwrap();
        assert!(disposition.starts_with("attachment; "));
        if name.is_ascii() {
            assert!(disposition.contains(&format!("filename=\"{name}\"")));
        } else {
            assert!(disposition.contains("filename*=UTF-8''%E6%8A%A5%E8%A1%A8%201.xlsx"));
        }
        assert_eq!(response.bytes().await.unwrap().as_ref(), bytes);
    }
    test.finish().await;
}

#[tokio::test]
async fn workspace_download_rejects_files_above_the_advertised_limit() {
    let test = BtwTest::new().await;
    let id = test.create().await;
    let info = get(&test, "http://localhost/v1/info".into()).await;
    assert_eq!(info["limits"]["downloadMaxBytes"], 104857600);
    assert!(
        info["features"]
            .as_array()
            .unwrap()
            .contains(&json!("workspaceDownload"))
    );

    fs::File::create(test.root.path().join("large"))
        .unwrap()
        .set_len(104857601)
        .unwrap();
    let response = test
        .client
        .get(format!("{}/workspace/download?path=large", test.url(&id)))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        response.json::<serde_json::Value>().await.unwrap(),
        json!({"code":"invalid_request","message":"file exceeds the download limit of 104857600 bytes"})
    );
    test.finish().await;
}

#[tokio::test]
async fn workspace_download_uses_workspace_file_access_rules() {
    use std::os::unix::fs::symlink;
    let test = BtwTest::new().await;
    let cwd = test.root.path().join("home");
    let extra = test.root.path().join("extra");
    fs::create_dir_all(&cwd).unwrap();
    fs::create_dir(&extra).unwrap();
    fs::write(extra.join("empty"), []).unwrap();
    symlink(test.root.path().join("file.txt"), cwd.join("outside")).unwrap();
    symlink(&test.app.home, cwd.join(".canter")).unwrap();
    fs::write(test.app.home.join("private"), "fixture").unwrap();
    let created = session(&test, &cwd).await;
    let url = test.url(&created.session.id);
    test.client
        .patch(&url)
        .json(&json!({"addDirectories":[extra]}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let base = format!("{url}/workspace/download");
    let file = extra.join("empty");
    let url = reqwest::Url::parse_with_params(&base, &[("path", file.to_str().unwrap())]).unwrap();
    let empty = test
        .client
        .get(url)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(empty.content_length(), Some(0));
    assert!(empty.bytes().await.unwrap().is_empty());
    for (path, message) in [
        ("../file.txt", "outside the workspace"),
        ("outside", "outside the workspace"),
        (".canter/private", "protected path"),
        (".", "not a file"),
        ("missing", "file not found"),
        ("", "path is required"),
    ] {
        let url = reqwest::Url::parse_with_params(&base, &[("path", path)]).unwrap();
        let response = test.client.get(url).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}");
        assert_eq!(
            response.json::<serde_json::Value>().await.unwrap(),
            json!({"code":"invalid_request","message":message}),
            "{path}"
        );
    }
    test.finish().await;
}

#[tokio::test]
async fn workspace_download_authenticates_remote_chat_file_requests() {
    let test = BtwTest::new().await;
    let chat: SessionCreateResponse = test.client.post("http://localhost/v1/sessions")
        .json(&json!({"kind":"chat","cwd":"","model":"","approvalPolicy":"allowAll","clientName":"test",
            "env":{"HOME":test.root.path().join("home"),"CANTER_HOME":test.app.home}}))
        .send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
    let bytes = b"%PDF-1.7\n%\xff\xfe\n";
    fs::write(
        Path::new(&chat.session.settings.cwd).join("report.pdf"),
        bytes,
    )
    .unwrap();

    let token = crate::remote_tokens::add(&test.app.home, "phone").unwrap();
    let (remote, mut listeners) =
        crate::remote::Remote::bind(test.app.home.clone(), &json!({"listen":["127.0.0.1:0"]}))
            .await;
    let listener = listeners.pop().unwrap();
    let address = listener.local_addr().unwrap();
    let router = remote.router(router(test.app.clone()));
    let stop = test.stop.clone();
    let server = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(stop.cancelled_owned())
            .await
            .unwrap();
    });
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let url = format!(
        "http://{address}/v1/sessions/{}/workspace/download?path=report.pdf",
        chat.session.id
    );
    assert_eq!(
        client.get(&url).send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    let response = client
        .get(&url)
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(response.content_length(), Some(bytes.len() as u64));
    assert_eq!(response.bytes().await.unwrap().as_ref(), bytes);
    test.finish().await;
    server.await.unwrap();
}

#[tokio::test]
async fn workspace_file_reads_a_range_from_the_session_cwd() {
    let test = BtwTest::new().await;
    let cwd = test.root.path();
    let created = session(&test, cwd).await;
    let path = cwd.join("notes.txt");
    fs::write(&path, "one\ntwo\nthree").unwrap();
    let response = test
        .client
        .get(format!(
            "{}/workspace/file?path=./notes.txt&startLine=2&endLine=2",
            test.url(&created.session.id)
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.json::<serde_json::Value>().await.unwrap(),
        json!({
            "path":path, "text":"two\n", "startLine":2, "endLine":2,
            "totalLines":3, "totalBytes":13, "truncated":false, "binary":false
        })
    );
    let base = format!(
        "{}/workspace/file?path=notes.txt",
        test.url(&created.session.id)
    );
    for (query, text, end) in [
        ("&startLine=2", "two\nthree", Some(3)),
        ("&endLine=1", "one\n", Some(1)),
        ("&startLine=4", "", None),
    ] {
        let value = get(&test, format!("{base}{query}")).await;
        assert_eq!(value["text"], text);
        assert_eq!(value["endLine"], json!(end));
        assert_eq!(value["truncated"], false);
    }
    for query in ["&startLine=0", "&startLine=3&endLine=2"] {
        let response = test
            .client
            .get(format!("{base}{query}"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            response.json::<serde_json::Value>().await.unwrap(),
            json!({"code":"invalid_request","message":"invalid line range"})
        );
    }
    let info = get(&test, "http://localhost/v1/info".into()).await;
    assert!(
        info["features"]
            .as_array()
            .unwrap()
            .contains(&json!("workspaceFile"))
    );
    let after = get(&test, test.url(&created.session.id)).await;
    assert_eq!(after["eventSeq"], created.event_seq);
    assert!(test.model.0.lock().unwrap().is_empty());
    test.finish().await;
}

#[tokio::test]
async fn workspace_file_limits_reads_to_allowed_regular_files() {
    use std::os::unix::fs::symlink;
    let test = BtwTest::new().await;
    let cwd = test.root.path().join("home");
    let additional = test.root.path().join("additional");
    fs::create_dir_all(&cwd).unwrap();
    fs::create_dir(&additional).unwrap();
    fs::write(cwd.join("inside"), "in").unwrap();
    fs::write(additional.join("other"), "extra").unwrap();
    symlink(&additional, cwd.join("linked")).unwrap();
    symlink(test.root.path().join("file.txt"), cwd.join("outside")).unwrap();
    symlink(&test.app.home, cwd.join(".canter")).unwrap();
    fs::write(test.app.home.join("private"), "fixture").unwrap();
    let created = session(&test, &cwd).await;
    let url = test.url(&created.session.id);
    test.client
        .patch(&url)
        .json(&json!({"addDirectories":[additional]}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let base = format!("{url}/workspace/file");
    for (path, display, expected) in [
        (cwd.join("inside"), cwd.join("inside"), "in"),
        (additional.join("other"), additional.join("other"), "extra"),
        (
            PathBuf::from("linked/other"),
            cwd.join("linked/other"),
            "extra",
        ),
    ] {
        let url =
            reqwest::Url::parse_with_params(&base, &[("path", path.to_str().unwrap())]).unwrap();
        let value = get(&test, url.into()).await;
        assert_eq!(value["path"], json!(display));
        assert_eq!(value["text"], expected);
    }
    nix::unistd::mkfifo(&cwd.join("pipe"), nix::sys::stat::Mode::S_IRUSR).unwrap();
    for (path, message) in [
        (Some("../file.txt"), "outside the workspace"),
        (Some("../missing"), "outside the workspace"),
        (Some("outside"), "outside the workspace"),
        (Some(".canter/private"), "protected path"),
        (Some("."), "not a file"),
        (Some("pipe"), "not a file"),
        (Some("missing"), "file not found"),
        (Some(""), "path is required"),
        (None, "path is required"),
    ] {
        let url = reqwest::Url::parse_with_params(&base, path.map(|p| ("path", p))).unwrap();
        let response = test.client.get(url).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path:?}");
        assert_eq!(
            response.json::<serde_json::Value>().await.unwrap(),
            json!({
                "code":"invalid_request", "message":message
            }),
            "{path:?}"
        );
    }
    test.client
        .delete(&url)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    for (url, status, code) in [
        (
            format!("{base}?path=inside"),
            StatusCode::CONFLICT,
            "session_not_resumed",
        ),
        (
            format!("{}/workspace/file?path=inside", test.url("absent")),
            StatusCode::NOT_FOUND,
            "session_not_found",
        ),
    ] {
        let response = test.client.get(url).send().await.unwrap();
        assert_eq!(response.status(), status);
        assert_eq!(
            response.json::<serde_json::Value>().await.unwrap()["code"],
            code
        );
    }
    test.finish().await;
}

#[tokio::test]
async fn workspace_file_probes_binary_and_decodes_text() {
    let test = BtwTest::new().await;
    let id = test.create().await;
    let path = test.root.path().join("bytes");
    let base = format!("{}/workspace/file?path=bytes", test.url(&id));
    let mut bytes = vec![b'x'; 8000];
    bytes[7999] = 0;
    fs::write(&path, bytes).unwrap();
    let binary = get(&test, format!("{base}&startLine=9&endLine=2")).await;
    assert_eq!(
        binary,
        json!({"path":path,"text":null,"binary":true,"totalLines":null,
        "totalBytes":8000,"startLine":1,"endLine":null,"truncated":false})
    );
    fs::write(&path, b"a\xff\r\n").unwrap();
    let text = get(&test, base.clone()).await;
    assert_eq!(text["text"], "a�\r\n");
    assert_eq!(text["totalLines"], 1);
    assert_eq!(text["totalBytes"], 4);
    fs::write(&path, []).unwrap();
    let empty = get(&test, base).await;
    assert_eq!(empty["text"], "");
    assert_eq!(empty["totalLines"], 0);
    assert_eq!(empty["endLine"], json!(null));
    test.finish().await;
}

#[tokio::test]
async fn workspace_file_truncates_at_line_and_utf8_boundaries() {
    let test = BtwTest::new().await;
    let id = test.create().await;
    let path = test.root.path().join("large");
    let base = format!("{}/workspace/file?path=large", test.url(&id));
    let prefix = "x".repeat(1024 * 1024 - 1);
    fs::write(&path, format!("first\n{prefix}界\nlast")).unwrap();
    let first = get(&test, base.clone()).await;
    assert_eq!(first["text"], "first\n");
    assert_eq!(first["endLine"], 1);
    assert_eq!(first["totalLines"], 3);
    assert_eq!(first["truncated"], true);
    let second = get(&test, format!("{base}&startLine=2")).await;
    assert_eq!(second["text"].as_str().unwrap(), prefix);
    assert_eq!(second["endLine"], 2);
    assert_eq!(second["truncated"], true);
    let bytes = 64 * 1024 * 1024 + 1;
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_len(bytes)
        .unwrap();
    let large = get(&test, format!("{base}&endLine=1")).await;
    assert_eq!(large["text"], "first\n");
    assert_eq!(large["totalBytes"], bytes);
    assert_eq!(large["totalLines"], json!(null));
    assert_eq!(large["truncated"], false);
    test.finish().await;
}

#[tokio::test]
async fn workspace_summary_uses_the_session_repository_and_environment() {
    let test = BtwTest::new().await;
    let repo = test.root.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "workspace-test"]);
    std::fs::write(repo.join("file.txt"), "one\ntwo\n").unwrap();
    git(&repo, &["add", "."]);
    let created = session(&test, &repo).await;
    let response = test
        .client
        .get(format!(
            "{}/workspace/summary",
            test.url(&created.session.id)
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let summary: serde_json::Value = response.json().await.unwrap();
    assert_eq!(
        summary,
        json!({"branch":"workspace-test", "changedLines":[2,0]})
    );
    std::fs::write(repo.join("file.txt"), "three\n").unwrap();
    std::fs::write(repo.join("new.txt"), "untracked content").unwrap();
    let response = test
        .client
        .get(format!("{}/workspace/diff", test.url(&created.session.id)))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let diff: serde_json::Value = response.json().await.unwrap();
    assert!(
        diff["staged"]["text"]
            .as_str()
            .unwrap()
            .contains("+one\n+two")
    );
    assert!(
        diff["unstaged"]["text"]
            .as_str()
            .unwrap()
            .contains("+three")
    );
    assert_eq!(diff["untracked"]["text"], "new.txt\n");
    let response = test
        .client
        .get(format!(
            "{}/workspace/status",
            test.url(&created.session.id)
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let status: serde_json::Value = response.json().await.unwrap();
    assert_eq!(
        status,
        json!({"type":"repository","branch":"workspace-test","entries":[["AM","file.txt"],["??","new.txt"]]})
    );
    let response = test
        .client
        .get(format!(
            "{}/workspace/review?clientName=test",
            test.url(&created.session.id)
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let review: SessionInputParams = response.json().await.unwrap();
    assert_eq!(
        review.review.as_deref(),
        Some("Review: uncommitted changes")
    );
    assert_eq!(review.mode, InputMode::Queue);
    let UserInput::Text { text } = &review.input[0] else {
        panic!("review text")
    };
    assert!(text.contains("STAGED_DIFF") && text.contains("+one\n+two") && text.contains("+three"));
    assert!(text.contains("new.txt") && !text.contains("untracked content"));
    test.finish().await;
}

#[tokio::test]
async fn workspace_untracked_content_and_counts_are_opt_in() {
    let test = BtwTest::new().await;
    let repo = test.root.path().join("repo");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(
        &repo,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "base",
            "--allow-empty",
        ],
    );
    let tree = test.root.path().join("tree");
    git(
        &repo,
        &["worktree", "add", "-qb", "topic", tree.to_str().unwrap()],
    );
    let cwd = tree.join("sub");
    fs::create_dir(&cwd).unwrap();
    fs::write(tree.join("bin"), b"start\0end").unwrap();
    fs::write(tree.join("empty\tfile"), []).unwrap();
    fs::write(test.root.path().join("outside"), "other content").unwrap();
    std::os::unix::fs::symlink("../outside", tree.join("link")).unwrap();
    fs::write(cwd.join("run"), b"one\r\ntw\xff").unwrap();
    fs::set_permissions(cwd.join("run"), fs::Permissions::from_mode(0o755)).unwrap();
    let created = session(&test, &cwd).await;
    let base = format!("{}/workspace", test.url(&created.session.id));
    let legacy = get(&test, format!("{base}/diff")).await;
    assert_eq!(legacy.as_object().unwrap().len(), 4);
    assert_eq!(
        legacy["untracked"],
        json!({"text":"bin\n\"empty\\tfile\"\nlink\nsub/run\n","truncated":false})
    );
    assert_eq!(
        get(&test, format!("{base}/diff?untrackedContent=false")).await,
        legacy
    );
    let mut diff = get(&test, format!("{base}/diff?untrackedContent=true")).await;
    let fields = diff.as_object_mut().unwrap();
    assert_eq!(
        fields.remove("untrackedFiles"),
        Some(json!([
            {"path":"bin","lines":0,"binary":true},
            {"path":"empty\tfile","lines":0,"binary":false},
            {"path":"link","lines":1,"binary":false},
            {"path":"sub/run","lines":2,"binary":false}
        ]))
    );
    let expected = concat!(
        "diff --git a/bin b/bin\nnew file mode 100644\nBinary files /dev/null and b/bin differ\n",
        "diff --git \"a/empty\\tfile\" \"b/empty\\tfile\"\nnew file mode 100644\n",
        "diff --git a/link b/link\nnew file mode 120000\n--- /dev/null\n+++ b/link\n",
        "@@ -0,0 +1 @@\n+../outside\n\\ No newline at end of file\n",
        "diff --git a/sub/run b/sub/run\nnew file mode 100755\n--- /dev/null\n+++ b/sub/run\n",
        "@@ -0,0 +1,2 @@\n+one\r\n+tw�\n\\ No newline at end of file\n"
    );
    assert_eq!(
        fields.remove("untrackedDiff"),
        Some(json!({"text":expected,"truncated":false}))
    );
    assert_eq!(diff, legacy);
    assert_eq!(
        get(&test, format!("{base}/summary?untrackedLines=true")).await,
        json!({"branch":"topic","changedLines":[0,0],"untrackedLines":3})
    );
    assert_eq!(
        get(&test, format!("{base}/summary?untrackedLines=false")).await,
        get(&test, format!("{base}/summary")).await
    );
    let info = get(&test, "http://localhost/v1/info".into()).await;
    assert!(
        info["features"]
            .as_array()
            .unwrap()
            .contains(&json!("untrackedDiff"))
    );
    test.finish().await;
}

#[tokio::test]
async fn workspace_untracked_diff_skips_unreadable_entries() {
    let test = BtwTest::new().await;
    let repo = test.root.path().join("repo");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    fs::write(repo.join("a.txt"), "first\n").unwrap();
    git(&repo, &["init", "-q", "-b", "main", "nested"]);
    fs::write(repo.join("z.txt"), "last\n").unwrap();

    let created = session(&test, &repo).await;
    let base = format!("{}/workspace", test.url(&created.session.id));
    let diff = get(&test, format!("{base}/diff?untrackedContent=true")).await;
    assert_eq!(
        diff["untrackedFiles"],
        json!([
            {"path":"a.txt","lines":1,"binary":false},
            {"path":"nested/","lines":null,"binary":false},
            {"path":"z.txt","lines":1,"binary":false}
        ])
    );
    let text = diff["untrackedDiff"]["text"].as_str().unwrap();
    assert!(text.contains("+first\n"));
    assert!(!text.contains("nested/"));
    assert!(text.contains("+last\n"));
    assert_eq!(diff["untrackedDiff"]["truncated"], false);
    let summary = get(&test, format!("{base}/summary?untrackedLines=true")).await;
    assert_eq!(
        summary.get("untrackedLines"),
        Some(&serde_json::Value::Null)
    );
    test.finish().await;
}

#[tokio::test]
async fn workspace_untracked_diff_and_counts_have_independent_budgets() {
    let test = BtwTest::new().await;
    let repo = test.root.path().join("repo");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    let created = session(&test, &repo).await;
    let base = format!("{}/workspace", test.url(&created.session.id));
    let diff_url = format!("{base}/diff?untrackedContent=true");
    let summary_url = format!("{base}/summary?changedLines=false&untrackedLines=true");
    fs::write(repo.join("tracked"), vec![b't'; 256 * 1024]).unwrap();
    git(&repo, &["add", "tracked"]);
    fs::write(repo.join("a"), "one\n").unwrap();
    fs::write(repo.join("b"), vec![b'x'; 8 * 1024 * 1024 - 4]).unwrap();
    let diff = get(&test, diff_url.clone()).await;
    assert_eq!(diff["staged"]["truncated"], true);
    let text = diff["untrackedDiff"]["text"].as_str().unwrap();
    assert_eq!(text.len(), 256 * 1024);
    assert!(text.ends_with("xxxx"));
    assert_eq!(diff["untrackedDiff"]["truncated"], true);
    assert_eq!(diff["untrackedFiles"][1]["lines"], 1);
    assert_eq!(get(&test, summary_url.clone()).await["untrackedLines"], 2);
    fs::write(repo.join("c"), "extra").unwrap();
    let diff = get(&test, diff_url.clone()).await;
    assert_eq!(
        diff["untrackedFiles"][2],
        json!({"path":"c","lines":null,"binary":false})
    );
    assert_eq!(
        get(&test, summary_url.clone()).await.get("untrackedLines"),
        Some(&serde_json::Value::Null)
    );
    fs::write(repo.join("b"), vec![b'x'; 8 * 1024 * 1024]).unwrap();
    let diff = get(&test, diff_url).await;
    assert_eq!(
        diff["untrackedDiff"],
        json!({"text":concat!(
        "diff --git a/a b/a\nnew file mode 100644\n--- /dev/null\n+++ b/a\n@@ -0,0 +1 @@\n+one\n",
        "diff --git a/b b/b\nnew file mode 100644\n"), "truncated":true})
    );
    assert_eq!(diff["untrackedFiles"].as_array().unwrap().len(), 3);
    assert_eq!(
        diff["untrackedFiles"][1],
        json!({"path":"b","lines":null,"binary":false})
    );
    test.finish().await;
}

#[tokio::test]
async fn workspace_untracked_files_follow_only_complete_list_entries() {
    let test = BtwTest::new().await;
    let repo = test.root.path().join("repo");
    fs::create_dir(&repo).unwrap();
    let created = session(&test, &repo).await;
    let base = format!("{}/workspace", test.url(&created.session.id));
    let summary = format!("{base}/summary?changedLines=false&untrackedLines=true");
    assert_eq!(
        get(&test, summary.clone()).await.get("untrackedLines"),
        Some(&serde_json::Value::Null)
    );
    git(&repo, &["init", "-q", "-b", "main"]);
    assert_eq!(get(&test, summary.clone()).await["untrackedLines"], 0);
    let suffix = "x".repeat(240);
    for i in 0..1100 {
        fs::write(repo.join(format!("{i:04}-{suffix}")), []).unwrap();
    }
    let diff = get(&test, format!("{base}/diff?untrackedContent=true")).await;
    assert_eq!(diff["untracked"]["truncated"], true);
    let list = diff["untracked"]["text"].as_str().unwrap();
    assert_eq!(list.len(), 256 * 1024);
    let (complete, partial) = list.rsplit_once('\n').unwrap();
    assert!(!partial.is_empty());
    let paths: Vec<_> = diff["untrackedFiles"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| file["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, complete.lines().collect::<Vec<_>>());
    assert_eq!(
        get(&test, summary).await.get("untrackedLines"),
        Some(&serde_json::Value::Null)
    );
    test.finish().await;
}

#[path = "workspace_git_tests.rs"]
mod workspace_git;
