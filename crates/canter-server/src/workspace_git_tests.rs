use super::*;
use serde_json::Value;

fn repository(test: &BtwTest) -> PathBuf {
    let repo = test.root.path().join("home/repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "topic"]);
    fs::write(repo.join("tracked"), "base\n").unwrap();
    git(&repo, &["add", "tracked"]);
    git(&repo, &["config", "user.name", "Test"]);
    git(&repo, &["config", "user.email", "test@example.invalid"]);
    git(&repo, &["commit", "-qm", "base"]);
    repo
}

async fn post(test: &BtwTest, url: &str, data: Value, status: StatusCode) -> Value {
    let response = test.client.post(url).json(&data).send().await.unwrap();
    let actual = response.status();
    let value = response.json::<Value>().await.unwrap();
    assert_eq!(actual, status, "{url}: {value}");
    value
}

#[tokio::test]
async fn workspace_git_stages_literal_status_paths_and_unstages_the_whole_worktree() {
    let test = BtwTest::new().await;
    let repo = repository(&test);
    let tree = test.root.path().join("home/tree");
    git(
        &repo,
        &["worktree", "add", "-qb", "linked", tree.to_str().unwrap()],
    );
    let cwd = tree.join("sub");
    fs::create_dir(&cwd).unwrap();
    for path in ["tracked", "sub/one", "sub/*"] {
        fs::write(tree.join(path), "changed").unwrap();
    }
    let created = session(&test, &cwd).await;
    let url = test.url(&created.session.id);
    let base = format!("{url}/workspace");
    let status = || get(&test, format!("{base}/status"));
    let initial = status().await;
    let entries = json!([[" M", "~/tree/tracked"], ["??", "*"], ["??", "one"]]);
    assert_eq!(initial["entries"], entries);
    for (op, data, expected) in [
        (
            "stage",
            json!({"paths":["*","~/tree/tracked"]}),
            json!([["A ", "*"], ["M ", "~/tree/tracked"], ["??", "one"]]),
        ),
        (
            "unstage",
            json!({"paths":[tree.join("sub/*")]}),
            json!([["M ", "~/tree/tracked"], ["??", "*"], ["??", "one"]]),
        ),
        (
            "stage",
            json!({"all":true}),
            json!([["A ", "*"], ["A ", "one"], ["M ", "~/tree/tracked"]]),
        ),
        ("unstage", json!({"all":true}), entries),
    ] {
        assert_eq!(
            post(&test, &format!("{base}/{op}"), data, StatusCode::OK).await,
            json!({})
        );
        assert_eq!(status().await["entries"], expected);
    }
    for data in [
        json!({}),
        json!({"all":false}),
        json!({"paths":[]}),
        json!({"paths":["one"],"all":true}),
    ] {
        post(
            &test,
            &format!("{base}/stage"),
            data,
            StatusCode::BAD_REQUEST,
        )
        .await;
    }
    std::os::unix::fs::symlink(&repo, cwd.join("other")).unwrap();
    for path in ["other/tracked", "../../elsewhere"] {
        assert_eq!(
            post(
                &test,
                &format!("{base}/stage"),
                json!({"paths":[path]}),
                StatusCode::BAD_REQUEST
            )
            .await["message"],
            "outside the repository"
        );
    }
    let info = get(&test, "http://localhost/v1/info".into()).await;
    let features = info["features"].as_array().unwrap();
    assert!(features.contains(&json!("workspaceGit")));
    assert!(features.contains(&json!("workspaceDiscardExpect")));
    assert!(features.contains(&json!("workspaceRemoteUrls")));
    assert_eq!(get(&test, url.clone()).await["eventSeq"], created.event_seq);
    assert!(test.model.0.lock().unwrap().is_empty());
    test.client
        .delete(&url)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(
        post(
            &test,
            &format!("{base}/stage"),
            json!({"all":true}),
            StatusCode::CONFLICT
        )
        .await["code"],
        "session_not_resumed"
    );
    test.finish().await;
}

#[tokio::test]
async fn workspace_git_literal_tilde_status_paths_round_trip_through_stage_and_discard() {
    let test = BtwTest::new().await;
    let home = test.root.path().join("home");
    let cwd = home.join("sub");
    fs::create_dir_all(cwd.join("~")).unwrap();
    git(&home, &["init", "-q", "-b", "topic"]);
    fs::write(home.join("same"), "home copy").unwrap();
    fs::write(cwd.join("~/same"), "cwd copy").unwrap();
    fs::write(cwd.join("~foo"), "keep").unwrap();
    let created = session(&test, &cwd).await;
    let base = format!("{}/workspace", test.url(&created.session.id));
    let status = || get(&test, format!("{base}/status"));
    let initial = status().await;
    assert_eq!(
        initial["entries"],
        json!([["??", "~/same"], ["??", "./~/same"], ["??", "~foo"]])
    );
    post(
        &test,
        &format!("{base}/stage"),
        json!({"paths":[initial["entries"][1][1]]}),
        StatusCode::OK,
    )
    .await;
    let staged = status().await;
    assert_eq!(
        staged["entries"],
        json!([["A ", "./~/same"], ["??", "~/same"], ["??", "~foo"]])
    );
    let entry = &staged["entries"][0];
    let result = post(
        &test,
        &format!("{base}/discard"),
        json!({"paths":[entry[1]], "expect":[entry[0]]}),
        StatusCode::OK,
    )
    .await;
    assert_eq!(result["trashed"][0]["path"], "./~/same");
    assert_eq!(
        fs::read_to_string(result["trashed"][0]["location"].as_str().unwrap()).unwrap(),
        "cwd copy"
    );
    assert_eq!(fs::read_to_string(home.join("same")).unwrap(), "home copy");
    assert_eq!(
        status().await["entries"],
        json!([["??", "~/same"], ["??", "~foo"]])
    );
    test.finish().await;
}

#[tokio::test]
async fn workspace_git_discard_restores_head_and_recovers_new_files_and_directories() {
    let test = BtwTest::new().await;
    let repo = repository(&test);
    let created = session(&test, &repo).await;
    let base = format!("{}/workspace", test.url(&created.session.id));
    fs::write(repo.join("tracked"), "index").unwrap();
    fs::write(repo.join("new"), "index").unwrap();
    git(&repo, &["add", "tracked", "new"]);
    fs::write(repo.join("new"), "working copy").unwrap();
    fs::write(repo.join("tracked"), "worktree").unwrap();
    fs::create_dir(repo.join("dir")).unwrap();
    fs::write(repo.join("dir/inside"), "directory contents").unwrap();
    fs::write(repo.join("loose"), "loose file").unwrap();
    let result = post(
        &test,
        &format!("{base}/discard"),
        json!({"paths":["tracked","new","dir","loose"]}),
        StatusCode::OK,
    )
    .await;
    assert_eq!(fs::read_to_string(repo.join("tracked")).unwrap(), "base\n");
    let trashed = result["trashed"].as_array().unwrap();
    assert_eq!(trashed.len(), 3);
    for (name, tail, content) in [
        ("new", None, "working copy"),
        ("dir", Some("inside"), "directory contents"),
        ("loose", None, "loose file"),
    ] {
        assert!(!repo.join(name).exists());
        let location = PathBuf::from(
            trashed.iter().find(|item| item["path"] == name).unwrap()["location"]
                .as_str()
                .unwrap(),
        );
        assert!(
            location.is_absolute()
                && location
                    .canonicalize()
                    .unwrap()
                    .starts_with(test.app.home.canonicalize().unwrap())
        );
        assert_eq!(
            fs::read_to_string(tail.map_or(location.clone(), |tail| location.join(tail))).unwrap(),
            content
        );
    }
    assert_eq!(
        get(&test, format!("{base}/status")).await["entries"],
        json!([])
    );
    fs::remove_file(repo.join("tracked")).unwrap();
    post(
        &test,
        &format!("{base}/discard"),
        json!({"paths":["tracked"]}),
        StatusCode::OK,
    )
    .await;
    assert_eq!(fs::read_to_string(repo.join("tracked")).unwrap(), "base\n");
    for (selected, contents) in [("tracked", "edit after rename"), ("renamed", "base\n")] {
        git(&repo, &["mv", "tracked", "renamed"]);
        fs::write(repo.join("renamed"), contents).unwrap();
        let result = post(
            &test,
            &format!("{base}/discard"),
            json!({"paths":[selected]}),
            StatusCode::OK,
        )
        .await;
        let trashed = result["trashed"].as_array().unwrap();
        assert_eq!(trashed.len(), 1);
        assert_eq!(trashed[0]["path"], "renamed");
        assert_eq!(
            fs::read_to_string(trashed[0]["location"].as_str().unwrap()).unwrap(),
            contents
        );
        assert_eq!(fs::read_to_string(repo.join("tracked")).unwrap(), "base\n");
        assert!(!repo.join("renamed").exists());
        assert_eq!(
            get(&test, format!("{base}/status")).await["entries"],
            json!([])
        );
    }
    test.finish().await;
}

#[tokio::test]
async fn workspace_git_discard_rename_source_recovers_index_only_destination() {
    discard_rename_with_index_only_destination("tracked").await;
}

#[tokio::test]
async fn workspace_git_discard_rename_destination_recovers_index_only_destination() {
    discard_rename_with_index_only_destination("renamed").await;
}

async fn discard_rename_with_index_only_destination(selected: &str) {
    let test = BtwTest::new().await;
    let repo = repository(&test);
    let created = session(&test, &repo).await;
    let base = format!("{}/workspace", test.url(&created.session.id));
    let staged = "base\nv2\n";
    git(&repo, &["mv", "tracked", "renamed"]);
    fs::write(repo.join("renamed"), staged).unwrap();
    git(&repo, &["add", "renamed"]);
    fs::remove_file(repo.join("renamed")).unwrap();
    assert_eq!(
        get(&test, format!("{base}/status")).await["entries"],
        json!([["AD", "renamed"], ["D ", "tracked"]])
    );
    let result = post(
        &test,
        &format!("{base}/discard"),
        json!({"paths":[selected]}),
        StatusCode::OK,
    )
    .await;
    let trashed = result["trashed"].as_array().unwrap();
    assert_eq!(trashed.len(), 1);
    assert_eq!(trashed[0]["path"], "renamed");
    assert_eq!(
        fs::read_to_string(trashed[0]["location"].as_str().unwrap()).unwrap(),
        staged
    );
    assert_eq!(fs::read_to_string(repo.join("tracked")).unwrap(), "base\n");
    assert_eq!(
        get(&test, format!("{base}/status")).await["entries"],
        json!([])
    );
    test.finish().await;
}

#[tokio::test]
async fn workspace_git_discard_checks_the_whole_batch_before_changing_files() {
    let test = BtwTest::new().await;
    let repo = repository(&test);
    let created = session(&test, &repo).await;
    let base = format!("{}/workspace", test.url(&created.session.id));
    let url = format!("{base}/discard");
    fs::write(repo.join("loose"), "keep").unwrap();
    fs::write(repo.join("new"), "base").unwrap();
    let request = json!({"paths":["loose","new"], "expect":["??","??"]});
    assert_eq!(
        get(&test, format!("{base}/status")).await["entries"],
        json!([["??", "loose"], ["??", "new"]])
    );
    git(&repo, &["add", "new"]);
    git(&repo, &["commit", "-qm", "track new"]);
    for (contents, state) in [("edited", " M"), ("base", "clean")] {
        fs::write(repo.join("new"), contents).unwrap();
        let error = post(&test, &url, request.clone(), StatusCode::CONFLICT).await;
        assert_eq!(error["code"], "conflict");
        assert_eq!(error["reason"], "changed");
        let message = error["message"].as_str().unwrap();
        assert!(
            message.contains("new") && message.contains(state),
            "{message}"
        );
        assert_eq!(fs::read_to_string(repo.join("loose")).unwrap(), "keep");
        assert_eq!(fs::read_to_string(repo.join("new")).unwrap(), contents);
        assert!(!test.app.home.join("workspace-trash").exists());
    }
    fs::write(repo.join("new"), "edited again").unwrap();
    let result = post(
        &test,
        &url,
        json!({"paths":["new","loose"], "expect":[" M","??"]}),
        StatusCode::OK,
    )
    .await;
    assert_eq!(result["trashed"][0]["path"], "loose");
    assert_eq!(fs::read_to_string(repo.join("new")).unwrap(), "base");
    assert_eq!(
        get(&test, format!("{base}/status")).await["entries"],
        json!([])
    );
    test.finish().await;
}

#[tokio::test]
async fn workspace_git_discard_accepts_either_status_for_the_same_path() {
    let test = BtwTest::new().await;
    let repo = repository(&test);
    let created = session(&test, &repo).await;
    let url = format!("{}/workspace/discard", test.url(&created.session.id));
    let untrack = || {
        git(&repo, &["rm", "--cached", "tracked"]);
        fs::write(repo.join("tracked"), "replacement").unwrap();
    };
    for expected in ["D ", "??"] {
        untrack();
        let result = post(
            &test,
            &url,
            json!({"paths":["tracked"], "expect":[expected]}),
            StatusCode::OK,
        )
        .await;
        assert_eq!(result["trashed"][0]["path"], "tracked");
        assert_eq!(
            fs::read_to_string(result["trashed"][0]["location"].as_str().unwrap()).unwrap(),
            "replacement"
        );
        assert_eq!(fs::read_to_string(repo.join("tracked")).unwrap(), "base\n");
    }
    untrack();
    let error = post(
        &test,
        &url,
        json!({"paths":["tracked"], "expect":[" M"]}),
        StatusCode::CONFLICT,
    )
    .await;
    assert_eq!(error["reason"], "changed");
    let message = error["message"].as_str().unwrap();
    assert!(
        message.contains("D ") && message.contains("??"),
        "{message}"
    );
    test.finish().await;
}

#[tokio::test]
async fn workspace_git_discard_requires_one_two_character_expectation_per_path() {
    let test = BtwTest::new().await;
    let repo = repository(&test);
    let created = session(&test, &repo).await;
    let url = format!("{}/workspace/discard", test.url(&created.session.id));
    fs::write(repo.join("tracked"), "keep").unwrap();
    for expect in [
        json!([]),
        json!([" M", "??"]),
        json!(["é"]),
        json!([" M "]),
        Value::Null,
    ] {
        let error = post(
            &test,
            &url,
            json!({"paths":["tracked"], "expect":expect}),
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert_eq!(error["code"], "invalid_request");
        assert_eq!(fs::read_to_string(repo.join("tracked")).unwrap(), "keep");
    }
    test.finish().await;
}

#[tokio::test]
async fn workspace_git_discard_refuses_conflicts_and_protected_paths_before_moving_files() {
    let test = BtwTest::new().await;
    let repo = repository(&test);
    git(&repo, &["switch", "-qc", "other"]);
    fs::write(repo.join("tracked"), "other").unwrap();
    git(&repo, &["commit", "-qam", "other"]);
    git(&repo, &["switch", "-q", "topic"]);
    fs::write(repo.join("tracked"), "topic").unwrap();
    git(&repo, &["commit", "-qam", "topic"]);
    // Leave the real three-stage index that Git writes for a merge conflict.
    let result = std::process::Command::new("git")
        .env_clear()
        .env("HOME", test.root.path().join("home"))
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .current_dir(&repo)
        .args(["merge", "other"])
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(1));
    let created = session(&test, &repo).await;
    let url = format!("{}/workspace/discard", test.url(&created.session.id));
    fs::write(repo.join("keep"), "untouched").unwrap();
    std::os::unix::fs::symlink(&test.app.home, repo.join("private")).unwrap();
    for (name, message) in [("tracked", "unmerged path"), ("private", "protected path")] {
        assert_eq!(
            post(
                &test,
                &url,
                json!({"paths":["keep",name]}),
                StatusCode::BAD_REQUEST
            )
            .await["message"],
            message
        );
        assert!(repo.join("keep").exists());
    }
    test.finish().await;
}

fn executable(path: &Path, script: &str) {
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

#[tokio::test]
async fn workspace_git_commits_only_staged_content_using_session_config_and_hooks() {
    let test = BtwTest::new().await;
    let repo = repository(&test);
    let created = session(&test, &repo).await;
    let base = format!("{}/workspace", test.url(&created.session.id));
    let url = format!("{base}/commit");
    post(
        &test,
        &url,
        json!({"message":" \n"}),
        StatusCode::BAD_REQUEST,
    )
    .await;
    let empty = post(
        &test,
        &url,
        json!({"message":"change"}),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(empty["reason"], "nothingStaged");
    let home = test.root.path().join("home");
    fs::write(home.join(".gitconfig"), "[core]\n\thooksPath = ~/hooks\n").unwrap();
    fs::create_dir(home.join("hooks")).unwrap();
    let hook = home.join("hooks/commit-msg");
    executable(
        &hook,
        "#!/bin/sh\necho 'fixture hook rejects message' >&2\nexit 1\n",
    );
    fs::write(repo.join("tracked"), "staged").unwrap();
    git(&repo, &["add", "tracked"]);
    fs::write(repo.join("tracked"), "unstaged").unwrap();
    let rejected = post(
        &test,
        &url,
        json!({"message":"change"}),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert!(
        rejected["output"]
            .as_str()
            .unwrap()
            .contains("fixture hook rejects message")
    );
    assert!(rejected.get("reason").is_none());
    executable(
        &hook,
        "#!/bin/sh\nprintf 'hook summary\nsecond line\n' > \"$1\"\n",
    );
    let commit = post(&test, &url, json!({"message":"change"}), StatusCode::OK).await;
    let head = fs::read_to_string(repo.join(".git/refs/heads/topic")).unwrap();
    assert_eq!(
        commit,
        json!({"commit":head.trim_end(),"summary":"hook summary"})
    );
    assert_eq!(
        get(&test, format!("{base}/status")).await["entries"],
        json!([[" M", "tracked"]])
    );
    assert_eq!(
        get(&test, test.url(&created.session.id)).await["eventSeq"],
        created.event_seq
    );
    assert!(test.model.0.lock().unwrap().is_empty());
    test.finish().await;
}

#[tokio::test]
async fn workspace_git_busy_and_git_locks_report_conflict() {
    let test = BtwTest::new().await;
    let repo = repository(&test);
    let sub = repo.join("sub");
    fs::create_dir(&sub).unwrap();
    let first = session(&test, &repo).await;
    let second = session(&test, &sub).await;
    let stage = format!("{}/workspace/stage", test.url(&second.session.id));
    fs::write(repo.join("tracked"), "changed").unwrap();
    let lock = repo.join(".git/index.lock");
    fs::write(&lock, "held").unwrap();
    let error = post(&test, &stage, json!({"all":true}), StatusCode::CONFLICT).await;
    assert_eq!(error["reason"], "locked");
    assert!(error["output"].as_str().unwrap().contains("index.lock"));
    fs::remove_file(lock).unwrap();
    post(&test, &stage, json!({"all":true}), StatusCode::OK).await;
    executable(
        &repo.join(".git/hooks/pre-commit"),
        "#!/bin/sh\ntouch .git/hook-started\nwhile test ! -e .git/release-hook; do sleep 0.02; done\n",
    );
    let commit = format!("{}/workspace/commit", test.url(&first.session.id));
    let requester = async {
        tokio::time::timeout(Duration::from_secs(4), async {
            while !repo.join(".git/hook-started").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let value = post(&test, &stage, json!({"all":true}), StatusCode::CONFLICT).await;
        fs::write(repo.join(".git/release-hook"), "").unwrap();
        assert_eq!(value["reason"], "busy");
    };
    tokio::join!(
        post(&test, &commit, json!({"message":"commit"}), StatusCode::OK),
        requester
    );
    test.finish().await;
}

#[tokio::test]
async fn workspace_git_upstream_returns_each_fetch_url_without_credentials() {
    let test = BtwTest::new().await;
    let repo = repository(&test);
    for (name, url) in [
        ("ssh", "ssh://git@host.invalid:2222/o/r@tag.git"),
        ("scp", "git@host.invalid:o/r.git"),
        ("rewrite", "forge:o/r.git"),
        ("missing", "./removed.git"),
        ("local", "./cache://team@host/r.git"),
        ("https", "https://user:FAKE_HTTP_TOKEN@host.invalid/o/r.git"),
        (
            "helper",
            "https::https://user:FAKE_HELPER_TOKEN@host.invalid/o/r.git",
        ),
        ("file", "file://mirror@files.invalid/tmp/team@host/r.git"),
    ] {
        git(&repo, &["remote", "add", name, url]);
    }
    git(&repo, &["config", "remote.https.pushurl", "push-only"]);
    git(
        &repo,
        &[
            "config",
            "url.https://build@ci:FAKE_REWRITE_TOKEN@host.invalid/forge/.insteadOf",
            "forge:",
        ],
    );
    // Remove one remote between listing the names and looking up their URLs.
    let bin = test.root.path().join("bin");
    fs::create_dir(&bin).unwrap();
    executable(
        &bin.join("git"),
        r#"#!/bin/sh
set -e
/usr/bin/git "$@"
case " $* " in *" remote ") /usr/bin/git remote remove missing ;; esac
"#,
    );
    let created =
        session_with_path(&test, &repo, &format!("{}:/usr/bin:/bin", bin.display())).await;
    let url = format!("{}/workspace/upstream", test.url(&created.session.id));
    let response = get(&test, url).await;
    let body = response.to_string();
    assert!(!body.contains("FAKE_HTTP_TOKEN"));
    assert!(!body.contains("FAKE_HELPER_TOKEN"));
    assert!(!body.contains("FAKE_REWRITE_TOKEN"));
    assert_eq!(
        response["remotes"],
        json!([
            "file", "helper", "https", "local", "missing", "rewrite", "scp", "ssh"
        ])
    );
    assert_eq!(
        response["remoteUrls"],
        json!([
            {"name":"file","url":"file://mirror@files.invalid/tmp/team@host/r.git"},
            {"name":"helper","url":"https::https://host.invalid/o/r.git"},
            {"name":"https","url":"https://host.invalid/o/r.git"},
            {"name":"local","url":"./cache://team@host/r.git"},
            {"name":"missing","url":null},
            {"name":"rewrite","url":"https://host.invalid/forge/o/r.git"},
            {"name":"scp","url":"git@host.invalid:o/r.git"},
            {"name":"ssh","url":"ssh://host.invalid:2222/o/r@tag.git"}
        ])
    );
    test.finish().await;
}

#[tokio::test]
async fn workspace_git_push_and_upstream_use_only_the_current_branch_and_local_tracking_ref() {
    let test = BtwTest::new().await;
    let repo = repository(&test);
    let created = session(&test, &repo).await;
    let base = format!("{}/workspace", test.url(&created.session.id));
    let upstream = || get(&test, format!("{base}/upstream"));
    let push = format!("{base}/push");
    assert_eq!(
        upstream().await,
        json!({"branch":"topic","upstream":null,"ahead":null,"behind":null,"remotes":[],"remoteUrls":[]})
    );
    assert_eq!(
        post(&test, &push, json!({}), StatusCode::BAD_REQUEST).await["reason"],
        "noUpstream"
    );
    post(
        &test,
        &push,
        json!({"setUpstream":true}),
        StatusCode::BAD_REQUEST,
    )
    .await;
    let bare = test.root.path().join("remote.git");
    git(&repo, &["init", "-q", "--bare", bare.to_str().unwrap()]);
    git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
    assert!(
        post(&test, &push, json!({"setUpstream":true}), StatusCode::OK).await["output"]
            .as_str()
            .unwrap()
            .contains("topic")
    );
    assert_eq!(
        upstream().await,
        json!({"branch":"topic","upstream":"origin/topic","ahead":0,"behind":0,"remotes":["origin"],"remoteUrls":[{"name":"origin","url":bare}]})
    );
    git(&repo, &["commit", "--allow-empty", "-qm", "local"]);
    assert_eq!(upstream().await["ahead"], 1);
    post(&test, &push, json!({}), StatusCode::OK).await;
    assert_eq!(upstream().await["ahead"], 0);

    let peer = test.root.path().join("peer");
    git(
        &repo,
        &[
            "clone",
            "-qb",
            "topic",
            bare.to_str().unwrap(),
            peer.to_str().unwrap(),
        ],
    );
    git(
        &peer,
        &[
            "-c",
            "user.name=Peer",
            "-c",
            "user.email=peer@example.invalid",
            "commit",
            "--allow-empty",
            "-qm",
            "peer",
        ],
    );
    git(&peer, &["push", "-q"]);
    git(&repo, &["commit", "--allow-empty", "-qm", "diverged"]);
    let rejected = post(&test, &push, json!({}), StatusCode::CONFLICT).await;
    assert_eq!(rejected["reason"], "pushRejected");
    assert!(
        rejected["output"]
            .as_str()
            .unwrap()
            .contains("[rejected] (fetch first)")
    );
    assert_eq!(upstream().await["behind"], 0);
    git(&repo, &["fetch", "-q", "origin"]);
    assert_eq!(
        upstream().await,
        json!({"branch":"topic","upstream":"origin/topic","ahead":1,"behind":1,"remotes":["origin"],"remoteUrls":[{"name":"origin","url":bare}]})
    );
    let rejected = post(&test, &push, json!({}), StatusCode::CONFLICT).await;
    assert_eq!(rejected["reason"], "pushRejected");
    assert!(
        rejected["output"]
            .as_str()
            .unwrap()
            .contains("[rejected] (non-fast-forward)")
    );
    git(&repo, &["switch", "--detach", "-q"]);
    assert_eq!(
        upstream().await,
        json!({"branch":null,"upstream":null,"ahead":null,"behind":null,"remotes":["origin"],"remoteUrls":[{"name":"origin","url":bare}]})
    );
    post(
        &test,
        &push,
        json!({"setUpstream":true}),
        StatusCode::BAD_REQUEST,
    )
    .await;
    let plain = session(&test, test.root.path()).await;
    let response = test
        .client
        .get(format!(
            "{}/workspace/upstream",
            test.url(&plain.session.id)
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response.json::<Value>().await.unwrap()["code"],
        "invalid_request"
    );
    assert_eq!(
        get(&test, test.url(&created.session.id)).await["eventSeq"],
        created.event_seq
    );
    assert!(test.model.0.lock().unwrap().is_empty());
    test.finish().await;
}

#[tokio::test]
async fn workspace_git_push_refuses_an_upstream_with_a_different_branch_or_push_remote() {
    let test = BtwTest::new().await;
    let repo = repository(&test);
    let created = session(&test, &repo).await;
    let url = format!("{}/workspace/push", test.url(&created.session.id));
    let origin = test.root.path().join("origin.git");
    let fork = test.root.path().join("fork.git");
    for (name, bare) in [("origin", &origin), ("fork", &fork)] {
        git(&repo, &["init", "-q", "--bare", bare.to_str().unwrap()]);
        git(&repo, &["remote", "add", name, bare.to_str().unwrap()]);
        git(&repo, &["push", "-q", name, "topic"]);
    }
    git(&repo, &["push", "-qu", "origin", "topic:review"]);
    let before = fs::read(origin.join("refs/heads/review")).unwrap();
    git(&repo, &["commit", "--allow-empty", "-qm", "local only"]);
    for (tracking, policy, remote) in [
        ("origin/review", "simple", "origin"),
        ("origin/review", "upstream", "origin"),
        ("origin/topic", "simple", "fork"),
    ] {
        git(&repo, &["branch", "--set-upstream-to", tracking]);
        git(&repo, &["config", "push.default", policy]);
        git(&repo, &["config", "remote.pushDefault", remote]);
        let error = post(&test, &url, json!({}), StatusCode::BAD_REQUEST).await;
        assert_eq!(
            error,
            json!({"code":"invalid_request","message":"push destination differs from upstream; push from a terminal"})
        );
        for path in [
            origin.join("refs/heads/review"),
            origin.join("refs/heads/topic"),
            fork.join("refs/heads/topic"),
        ] {
            assert_eq!(fs::read(path).unwrap(), before);
        }
    }
    test.finish().await;
}

#[tokio::test]
async fn workspace_git_push_preserves_remote_hook_rejection_without_a_reason() {
    let test = BtwTest::new().await;
    let repo = repository(&test);
    let bare = test.root.path().join("remote.git");
    git(&repo, &["init", "-q", "--bare", bare.to_str().unwrap()]);
    git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git(&repo, &["push", "-qu", "origin", "topic"]);
    git(&repo, &["commit", "--allow-empty", "-qm", "local only"]);
    executable(
        &bare.join("hooks/pre-receive"),
        "#!/bin/sh\necho 'fixture policy declined' >&2\nexit 1\n",
    );
    let created = session(&test, &repo).await;
    let url = format!("{}/workspace/push", test.url(&created.session.id));
    let error = post(&test, &url, json!({}), StatusCode::BAD_REQUEST).await;
    assert_eq!(error["code"], "invalid_request");
    assert!(error.get("reason").is_none());
    let output = error["output"].as_str().unwrap();
    assert!(output.contains("[remote rejected] (pre-receive hook declined)"));
    assert!(output.contains("fixture policy declined"));
    test.finish().await;
}

#[tokio::test]
async fn workspace_git_push_uses_session_transport_without_a_controlling_terminal() {
    let test = BtwTest::new().await;
    let repo = repository(&test);
    let bin = test.root.path().join("bin");
    fs::create_dir(&bin).unwrap();
    executable(
        &bin.join("ssh"),
        r#"#!/bin/sh
if ( : < /dev/tty ) 2>/dev/null; then exit 9; fi
test "$GIT_TERMINAL_PROMPT" = 0 || exit 10
echo "noninteractive fixture $TEST_TRANSPORT" >&2
exit 1
"#,
    );
    let created: SessionCreateResponse = test.client.post("http://localhost/v1/sessions").json(&json!({
        "cwd":repo, "env":{"HOME":test.root.path().join("home"),"CANTER_HOME":test.app.home,"PATH":format!("{}:/usr/bin:/bin",bin.display()),"TEST_TRANSPORT":"ready"},
        "model":"deepseek-flash","reasoningEffort":"low","approvalPolicy":"allowAll","clientName":"test"
    })).send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
    git(
        &repo,
        &["remote", "add", "origin", "ssh://example.invalid/repo"],
    );
    let url = format!("{}/workspace/push", test.url(&created.session.id));
    let value = post(
        &test,
        &url,
        json!({"setUpstream":true}),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert!(
        value["output"]
            .as_str()
            .unwrap()
            .contains("noninteractive fixture ready"),
        "{value}"
    );
    test.finish().await;
}

#[tokio::test]
async fn workspace_git_discard_preserves_intent_to_add_and_honors_an_existing_index_lock() {
    let test = BtwTest::new().await;
    let repo = repository(&test);
    let created = session(&test, &repo).await;
    let url = format!("{}/workspace/discard", test.url(&created.session.id));
    fs::write(repo.join("new"), "still recoverable").unwrap();
    git(&repo, &["add", "-N", "new"]);
    fs::write(repo.join(".git/index.lock"), "other writer").unwrap();
    fs::write(repo.join("loose"), "keep").unwrap();
    let locked = post(
        &test,
        &url,
        json!({"paths":["loose"]}),
        StatusCode::CONFLICT,
    )
    .await;
    assert_eq!(locked["reason"], "locked");
    assert!(repo.join("loose").exists());
    fs::remove_file(repo.join(".git/index.lock")).unwrap();
    fs::write(repo.join("only-in-index"), "last copy").unwrap();
    git(&repo, &["add", "only-in-index"]);
    fs::remove_file(repo.join("only-in-index")).unwrap();
    let staged = post(
        &test,
        &url,
        json!({"paths":["only-in-index"]}),
        StatusCode::OK,
    )
    .await;
    assert_eq!(
        fs::read_to_string(staged["trashed"][0]["location"].as_str().unwrap()).unwrap(),
        "last copy"
    );
    let result = post(&test, &url, json!({"paths":["new"]}), StatusCode::OK).await;
    assert_eq!(
        fs::read_to_string(result["trashed"][0]["location"].as_str().unwrap()).unwrap(),
        "still recoverable"
    );
    test.finish().await;
}

#[tokio::test]
async fn workspace_git_disconnecting_cancels_the_hook_process_group() {
    interrupted_commit(false).await;
}

#[tokio::test]
async fn workspace_git_commit_deadline_reports_timed_out_and_stops_the_hook() {
    interrupted_commit(true).await;
}

async fn interrupted_commit(timeout: bool) {
    use std::{io::Read, os::unix::fs::OpenOptionsExt};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let test = BtwTest::new().await;
    let repo = repository(&test);
    let created = session(&test, &repo).await;
    fs::write(repo.join("tracked"), "next").unwrap();
    git(&repo, &["add", "tracked"]);
    // Both the hook and its child hold a writer. EOF observes process cleanup
    // directly, independent of wall-clock scheduling and OS zombie reaping.
    let fifo = repo.join(".git/hook-pipe");
    nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();
    let mut pipe = fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NONBLOCK)
        .open(fifo)
        .unwrap();
    executable(
        &repo.join(".git/hooks/pre-commit"),
        "#!/bin/sh\nexec 3>.git/hook-pipe\nsleep 30 &\ntouch .git/started\nwait\n",
    );
    let mut socket = tokio::net::UnixStream::connect(test.root.path().join("server.sock"))
        .await
        .unwrap();
    let data = r#"{"message":"should not finish"}"#;
    let request = format!(
        "POST /v1/sessions/{}/workspace/commit HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{data}",
        created.session.id,
        data.len()
    );
    socket.write_all(request.as_bytes()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(4), async {
        while !repo.join(".git/started").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    if timeout {
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(301)).await;
        tokio::time::resume();
        let mut response = String::new();
        tokio::time::timeout(Duration::from_secs(4), socket.read_to_string(&mut response))
            .await
            .unwrap()
            .unwrap();
        assert!(response.starts_with("HTTP/1.1 500"), "{response}");
        let (_, body) = response.split_once("\r\n\r\n").unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(body).unwrap()["reason"],
            "timedOut"
        );
    }
    drop(socket);
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            match pipe.read(&mut [0u8]) {
                Ok(0) => break,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    tokio::time::sleep(Duration::from_millis(10)).await
                }
                other => panic!("unexpected hook pipe read: {other:?}"),
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(
        get(
            &test,
            format!("{}/workspace/status", test.url(&created.session.id))
        )
        .await["entries"],
        json!([["M ", "tracked"]])
    );
    test.finish().await;
}

#[path = "git_worktrees_tests.rs"]
mod git_worktrees;
