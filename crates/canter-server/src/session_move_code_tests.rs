use super::*;
use serde_json::Value;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .current_dir(dir)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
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
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .unwrap()
        .trim_end_matches('\n')
        .into()
}
pub(super) async fn server() -> MoveServer {
    MoveServer::start(
        vec!["fake".into()],
        Duration::from_secs(600),
        session_move::MAX_BUNDLE_BYTES,
    )
    .await
}
pub(super) async fn post(s: &MoveServer, endpoint: &str, body: Value) -> Value {
    let r = s
        .client
        .post(format!("http://localhost/v1/sessions/{endpoint}"))
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = r.status();
    let v: Value = r.json().await.unwrap();
    assert!(status.is_success(), "{endpoint}: {v}");
    v
}
pub(super) async fn stage(a: &MoveServer, b: &MoveServer, id: &str) -> (Value, Value) {
    // Finishing a child can wake its parent just after preflight. Wait until the
    // atomic idle check in prepare actually freezes the whole family.
    let prep = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let response = a
                .client
                .post(format!("http://localhost/v1/sessions/{id}/move/prepare"))
                .json(&json!({"target":"target"}))
                .send()
                .await
                .unwrap();
            let status = response.status();
            let body = response.json::<Value>().await.unwrap();
            if status.is_success() {
                break body;
            }
            assert!(
                matches!(body["reason"].as_str(), Some("busy" | "subagentsRunning")),
                "{body}"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("session family should settle before moving");
    let bytes = a
        .client
        .get(format!(
            "http://localhost/v1/sessions/{id}/move/bundle/{}",
            prep["moveId"].as_str().unwrap()
        ))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let r = b
        .client
        .post("http://localhost/v1/sessions/move/import")
        .body(bytes)
        .send()
        .await
        .unwrap();
    let status = r.status();
    let import = r.json::<Value>().await.unwrap();
    assert!(status.is_success(), "{import}");
    (prep, import)
}
pub(super) async fn activate(
    a: &MoveServer,
    b: &MoveServer,
    id: &str,
    prep: &Value,
    import: &Value,
) -> Value {
    let confirm = post(
        a,
        &format!("{id}/move/confirm"),
        json!({"moveId":prep["moveId"],"target":"target"}),
    )
    .await;
    let params = json!({
        "importId":import["importId"],"from":"source","tailEvents":confirm["tailEvents"],
        "acceptedDirectory":import["workspacePath"],
        "newWorktree":import["workspaceAction"]=="workspaceChanged"
    });
    post(b, &format!("{id}/move/activate"), params).await
}

#[tokio::test]
async fn git_round_trip_with_child_restart_and_changed_worktree() {
    let a = server().await;
    let b = server().await;
    let dir = a.root.path().join("source");
    let remote = a.root.path().join("upstream.git");
    let other = b.root.path().join("existing");
    fs::create_dir(&dir).unwrap();
    git(&dir, &["init", "-b", "main"]);
    fs::write(dir.join(".gitignore"), "ignored\n").unwrap();
    fs::write(dir.join("tracked"), "base").unwrap();
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-m", "base"]);
    git(&dir, &["clone", "--bare", ".", remote.to_str().unwrap()]);
    git(&dir, &["remote", "add", "origin", remote.to_str().unwrap()]);
    git(&dir, &["fetch", "origin"]);
    git(
        b.root.path(),
        &["clone", remote.to_str().unwrap(), other.to_str().unwrap()],
    );
    b.create_code(&other, "allowAll").await;
    fs::write(other.join("personal"), "keep").unwrap();
    let other_head = git(&other, &["rev-parse", "HEAD"]);
    git(&dir, &["commit", "--allow-empty", "-m", "local only"]);
    fs::write(dir.join("tracked"), "staged").unwrap();
    git(&dir, &["add", "tracked"]);
    fs::write(dir.join("tracked"), "working").unwrap();
    fs::write(dir.join("untracked"), "untracked").unwrap();
    fs::write(dir.join("ignored"), "local only").unwrap();
    let id = a.create_code(&dir, "allowAll").await.id;
    a.say(&id, "start").await;
    let child = a
        .app
        .spawn_agent(id.clone(), "read".into())
        .await
        .unwrap()
        .session
        .id;
    a.wait_status(&child, SessionStatus::Idle).await;
    let head = git(&dir, &["rev-parse", "HEAD"]);
    let index = fs::read(dir.join(".git/index")).unwrap();
    let (prep, imp) = stage(&a, &b, &id).await;
    assert_eq!(imp["workspaceAction"], "directoryConfirmationRequired");
    let active = activate(&a, &b, &id, &prep, &imp).await;
    let moved = Path::new(active["session"]["settings"]["cwd"].as_str().unwrap());
    assert!(
        moved.starts_with(
            b.root
                .path()
                .canonicalize()
                .unwrap()
                .join("home/canter-moved")
        )
    );
    assert!(moved.join(".git").is_file());
    assert_eq!(git(moved, &["rev-parse", "HEAD"]), head);
    assert_eq!(git(moved, &["show", ":tracked"]), "staged");
    assert_eq!(
        fs::read_to_string(moved.join("tracked")).unwrap(),
        "working"
    );
    assert_eq!(
        fs::read_to_string(moved.join("untracked")).unwrap(),
        "untracked"
    );
    assert!(!moved.join("ignored").exists());
    assert_eq!(git(&dir, &["rev-parse", "HEAD"]), head);
    assert_eq!(git(&dir, &["symbolic-ref", "HEAD"]), "refs/heads/main");
    assert_eq!(index, fs::read(dir.join(".git/index")).unwrap());
    assert_eq!(fs::read_to_string(dir.join("tracked")).unwrap(), "working");
    assert_eq!(git(&other, &["rev-parse", "HEAD"]), other_head);
    assert_eq!(git(&other, &["status", "--porcelain"]), "?? personal");
    assert_eq!(
        b.wait_status(&child, SessionStatus::Closed)
            .await
            .settings
            .cwd,
        moved.to_str().unwrap()
    );

    a.stop.cancel();
    a.app.stopped.cancel();
    a.server.await.unwrap();
    fs::remove_file(a.root.path().join("server.sock")).unwrap();
    let a = MoveServer::at(
        a.root,
        vec!["fake".into()],
        Duration::from_secs(600),
        session_move::MAX_BUNDLE_BYTES,
        true,
        false,
    )
    .await;
    post(&b, &format!("{id}/resume"), json!({})).await;
    b.say(&id, "continue").await;
    git(moved, &["add", "."]);
    git(moved, &["commit", "-m", "remote work"]);
    let next = git(moved, &["rev-parse", "HEAD"]);
    fs::write(moved.join("tracked"), "final").unwrap();
    let (prep, imp) = stage(&b, &a, &id).await;
    assert_eq!(imp["moveBack"], true);
    assert!(imp["workspaceAction"].is_null());
    activate(&b, &a, &id, &prep, &imp).await;
    assert_eq!(git(&dir, &["rev-parse", "HEAD"]), next);
    assert_eq!(git(&dir, &["symbolic-ref", "HEAD"]), "refs/heads/main");
    assert_eq!(fs::read_to_string(dir.join("tracked")).unwrap(), "final");
    assert_eq!(git(&dir, &["show", ":tracked"]), "working");
    assert_eq!(
        fs::read_to_string(dir.join("ignored")).unwrap(),
        "local only"
    );
    let backup = git(
        &dir,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/canter/move-backup",
        ],
    );
    assert_eq!(
        git(&dir, &["show", &format!("{backup}:tracked")]),
        "working"
    );
    assert_eq!(
        git(&dir, &["show", &format!("{backup}^:tracked")]),
        "staged"
    );
    let child_state = a.wait_status(&child, SessionStatus::Closed).await;
    assert_eq!(
        Path::new(&child_state.settings.cwd),
        dir.canonicalize().unwrap()
    );
    post(&a, &format!("{id}/resume"), json!({})).await;
    a.say(&id, "back").await;
    let host = agent_sessions::Host(Arc::downgrade(&a.app));
    canter_core::AgentHost::execute(
        &host,
        id.clone(),
        canter_core::AgentCommand::SendInput {
            id: child.clone(),
            message: "continue after returning".into(),
        },
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let resumed = a.wait_status(&child, SessionStatus::Idle).await;
    assert!(resumed.turns.len() > child_state.turns.len());

    let (prep, imp) = stage(&a, &b, &id).await;
    activate(&a, &b, &id, &prep, &imp).await;
    let (prep, imp) = stage(&b, &a, &id).await;
    assert!(imp["workspaceAction"].is_null());
    fs::write(dir.join("tracked"), "local edit").unwrap();
    let tail = post(
        &b,
        &format!("{id}/move/confirm"),
        json!({"moveId":prep["moveId"],"target":"target"}),
    )
    .await;
    let refused = a
        .client
        .post(format!("http://localhost/v1/sessions/{id}/move/activate"))
        .json(&json!({"importId":imp["importId"],"from":"source","tailEvents":tail["tailEvents"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    assert_eq!(
        refused.json::<Value>().await.unwrap()["reason"],
        "workspaceChanged"
    );
    assert_eq!(
        fs::read_to_string(dir.join("tracked")).unwrap(),
        "local edit"
    );
    post(
        &a,
        &format!("move/import/{}/cancel", imp["importId"].as_str().unwrap()),
        json!({"sessionId":id}),
    )
    .await;
    post(
        &b,
        &format!("{id}/move/reclaim"),
        json!({"moveId":prep["moveId"]}),
    )
    .await;
    let (prep, imp) = stage(&b, &a, &id).await;
    assert_eq!(imp["workspaceAction"], "workspaceChanged");
    post(
        &a,
        &format!("move/import/{}/cancel", imp["importId"].as_str().unwrap()),
        json!({"sessionId":id}),
    )
    .await;
    post(
        &b,
        &format!("{id}/move/cancel"),
        json!({"moveId":prep["moveId"]}),
    )
    .await;
    let (prep, imp) = stage(&b, &a, &id).await;
    let side = activate(&b, &a, &id, &prep, &imp).await;
    assert_ne!(side["session"]["settings"]["cwd"], dir.to_str().unwrap());
    assert_eq!(
        fs::read_to_string(dir.join("tracked")).unwrap(),
        "local edit"
    );
    a.finish().await;
    b.finish().await;
}

#[tokio::test]
async fn move_back_preserves_a_colliding_ignored_file() {
    check_ignored_collision("local.cfg", "local.cfg").await;
    let probe = tempfile::tempdir_in("/tmp").unwrap();
    fs::write(probe.path().join("local.cfg"), "").unwrap();
    if probe.path().join("LOCAL.cfg").exists() {
        check_ignored_collision("LOCAL.cfg", "local.cfg").await;
    }
}

#[tokio::test]
async fn move_back_preserves_ignored_files_at_directory_boundaries() {
    check_ignored_collision("cache/local.o", "cache").await;
    check_ignored_collision("conf/generated", "conf/generated/file").await;
}

async fn check_ignored_collision(ignored: &str, incoming: &str) {
    let a = server().await;
    let b = server().await;
    let dir = a.root.path().join("source");
    fs::create_dir(&dir).unwrap();
    git(&dir, &["init"]);
    fs::create_dir(dir.join("cache")).unwrap();
    fs::write(dir.join("cache/base"), "tracked").unwrap();
    git(&dir, &["add", "cache/base"]);
    git(&dir, &["commit", "-m", "base"]);
    fs::write(
        dir.join(".git/info/exclude"),
        format!("{ignored}\nconf/other.tmp\n"),
    )
    .unwrap();
    fs::create_dir(dir.join("conf")).unwrap();
    fs::write(dir.join("conf/other.tmp"), "unrelated").unwrap();
    let id = a.create_code(&dir, "allowAll").await.id;
    let (prep, imp) = stage(&a, &b, &id).await;
    let there = activate(&a, &b, &id, &prep, &imp).await;
    let moved = Path::new(there["session"]["settings"]["cwd"].as_str().unwrap());
    let tracked = moved.join(incoming);
    if tracked.is_dir() {
        git(moved, &["rm", "-r", "--", incoming]);
    }
    fs::create_dir_all(tracked.parent().unwrap()).unwrap();
    fs::write(&tracked, "from B").unwrap();
    git(moved, &["add", "--", incoming]);
    git(moved, &["commit", "-m", "track configuration"]);

    // The ignored file can appear after import has already chosen the original directory.
    let (prep, imp) = stage(&b, &a, &id).await;
    assert!(imp["workspaceAction"].is_null());
    let local = dir.join(ignored);
    fs::create_dir_all(local.parent().unwrap()).unwrap();
    fs::write(&local, "only on A").unwrap();
    let confirm = post(
        &b,
        &format!("{id}/move/confirm"),
        json!({"moveId":prep["moveId"],"target":"target"}),
    )
    .await;
    let response = a
        .client
        .post(format!("http://localhost/v1/sessions/{id}/move/activate"))
        .json(
            &json!({"importId":imp["importId"],"from":"source","tailEvents":confirm["tailEvents"]}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(fs::read_to_string(&local).unwrap(), "only on A");
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(
        response.json::<Value>().await.unwrap()["reason"],
        "workspaceChanged"
    );
    post(
        &a,
        &format!("move/import/{}/cancel", imp["importId"].as_str().unwrap()),
        json!({"sessionId":id}),
    )
    .await;
    post(
        &b,
        &format!("{id}/move/reclaim"),
        json!({"moveId":prep["moveId"]}),
    )
    .await;

    // On retry, import offers the choice before the source is confirmed.
    let (prep, imp) = stage(&b, &a, &id).await;
    assert_eq!(imp["workspaceAction"], "workspaceChanged");
    post(
        &a,
        &format!("move/import/{}/cancel", imp["importId"].as_str().unwrap()),
        json!({"sessionId":id}),
    )
    .await;
    post(
        &b,
        &format!("{id}/move/cancel"),
        json!({"moveId":prep["moveId"]}),
    )
    .await;
    assert_eq!(fs::read_to_string(&tracked).unwrap(), "from B");
    assert_eq!(fs::read_to_string(&local).unwrap(), "only on A");

    let (prep, imp) = stage(&b, &a, &id).await;
    assert_eq!(imp["workspaceAction"], "workspaceChanged");
    let side = activate(&b, &a, &id, &prep, &imp).await;
    let cwd = Path::new(side["session"]["settings"]["cwd"].as_str().unwrap());
    assert_ne!(cwd, dir.canonicalize().unwrap());
    assert_eq!(fs::read_to_string(cwd.join(incoming)).unwrap(), "from B");
    assert_eq!(fs::read_to_string(&local).unwrap(), "only on A");
    a.finish().await;
    b.finish().await;
}

#[tokio::test]
async fn code_precheck_identifies_unsupported_repositories() {
    let s = server().await;
    let dir = s.root.path().join("repo");
    fs::create_dir(&dir).unwrap();
    let id = s.create_code(&dir, "allowAll").await.id;
    for (file, data, reason) in [
        ("", "", "The session directory is not a Git repository."),
        (".gitmodules", "", "submodules"),
        (
            ".gitattributes",
            "*.bin filter=lfs diff=lfs merge=lfs -text",
            "LFS",
        ),
        (".git/MERGE_HEAD", "abc", "merge"),
        (".git/rebase-merge", "", "rebase"),
    ] {
        if !file.is_empty() {
            git(&dir, &["init"]);
            fs::write(dir.join(file), data).unwrap();
        }
        let check: SessionMoveCheckResponse = s
            .client
            .get(format!("http://localhost/v1/sessions/{id}/move/check"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(check.reason, Some(MoveReason::GitUnsupported));
        assert!(check.message.unwrap().contains(reason));
        if !file.is_empty() {
            fs::remove_file(dir.join(file)).unwrap();
        }
    }
    s.finish().await;
}

#[tokio::test]
async fn untracked_data_counts_towards_the_code_bundle_limit() {
    use ring::rand::{SecureRandom, SystemRandom};
    let s = MoveServer::start(vec!["fake".into()], Duration::from_secs(600), 32 * 1024).await;
    let repo = s.root.path().join("repo");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init"]);
    let id = s.create_code(&repo, "allowAll").await.id;
    let mut data = vec![0; 64 * 1024];
    SystemRandom::new().fill(&mut data).unwrap();
    fs::write(repo.join("untracked"), data).unwrap();
    let r = s
        .client
        .post(format!("http://localhost/v1/sessions/{id}/move/prepare"))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(r.json::<Value>().await.unwrap()["reason"], "tooLarge");
    assert!(!s.app.moves.is_moving(&id).await);
    assert_eq!(
        fs::read_dir(s.app.home.join("move-staging"))
            .unwrap()
            .count(),
        0
    );
    s.finish().await;
}
