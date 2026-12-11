use super::code::{activate, post, server, stage};
use super::*;
use serde_json::Value;

#[tokio::test]
async fn work_round_trip_after_restart_resolves_each_conflict() {
    let a = server().await;
    let b = server().await;
    let dir = a.root.path().join("folder");
    fs::create_dir_all(dir.join("empty")).unwrap();
    for name in [".hidden", "edit", "delete", "conflict", "local"] {
        fs::write(dir.join(name), name).unwrap();
    }
    let report = include_bytes!("../tests/fixtures/work-report.xlsx");
    fs::write(dir.join("template.xlsx"), report).unwrap();
    let modified = std::time::UNIX_EPOCH - Duration::from_secs(1);
    fs::File::open(dir.join(".hidden"))
        .unwrap()
        .set_modified(modified)
        .unwrap();
    let id = a.create_work(&dir).await.id;
    let check = a
        .client
        .get(format!("http://localhost/v1/sessions/{id}/move/check"))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(check["requiredCapability"], "sessionMoveWork");
    a.say(&id, "start").await;
    let (prep, imp) = stage(&a, &b, &id).await;
    assert_eq!(imp["workspaceAction"], "directoryConfirmationRequired");
    let active = activate(&a, &b, &id, &prep, &imp).await;
    let moved = Path::new(active["session"]["settings"]["cwd"].as_str().unwrap());
    assert!(moved.join("empty").is_dir());
    assert_eq!(
        fs::metadata(moved.join(".hidden"))
            .unwrap()
            .modified()
            .unwrap(),
        modified
    );
    assert_eq!(fs::read(moved.join(".hidden")).unwrap(), b".hidden");
    fs::write(moved.join("edit"), "updated").unwrap();
    post(&b, &format!("{id}/resume"), json!({})).await;
    b.model.push_tool_calls(vec![ToolCall {
        id: "report".into(),
        name: "shell".into(),
        arguments: json!({"command":"cp template.xlsx sheet.xlsx && rm delete"}).to_string(),
    }]);
    post(&b, &format!("{id}/input"), json!({"approvalPolicy":"allowAll","clientName":"test",
        "input":[{"type":"text","text":"Create the spreadsheet from the template and remove the old file."}]})).await;
    b.wait_status(&id, SessionStatus::Idle).await;
    assert_eq!(
        fs::read(moved.join("sheet.xlsx")).unwrap(),
        report.as_slice()
    );
    assert!(!moved.join("delete").exists());
    fs::write(moved.join("conflict"), "B").unwrap();
    fs::write(moved.join("new"), "B new").unwrap();
    fs::write(dir.join("conflict"), "A").unwrap();
    fs::write(dir.join("local"), "A only").unwrap();
    fs::write(dir.join("new"), "A new").unwrap();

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
    let (prep, imp) = stage(&b, &a, &id).await;
    assert_eq!(imp["workspaceAction"], "workspaceChanged");
    assert_eq!(imp["workConflicts"], json!(["conflict", "local", "new"]));
    let tail = post(
        &b,
        &format!("{id}/move/confirm"),
        json!({"moveId":prep["moveId"],"target":"target"}),
    )
    .await;
    let payload =
        json!({"importId":imp["importId"],"from":"source","tailEvents":tail["tailEvents"]});
    let response = a
        .client
        .post(format!("http://localhost/v1/sessions/{id}/move/activate"))
        .json(&payload)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(fs::read(dir.join("edit")).unwrap(), b"edit");
    let mut params = payload;
    params["workChoices"] = json!({"conflict":"useIncoming","local":"keepLocal","new":"keepLocal"});
    post(&a, &format!("{id}/move/activate"), params).await;
    assert_eq!(fs::read(dir.join("edit")).unwrap(), b"updated");
    assert_eq!(fs::read(dir.join("conflict")).unwrap(), b"B");
    assert_eq!(fs::read(dir.join("new")).unwrap(), b"A new");
    assert_eq!(fs::read(dir.join("local")).unwrap(), b"A only");
    assert_eq!(fs::read(dir.join("sheet.xlsx")).unwrap(), report.as_slice());
    assert!(!dir.join("delete").exists());
    a.finish().await;
    b.finish().await;
}

#[tokio::test]
async fn work_limits_and_unreadable_links_release_the_source() {
    use ring::rand::{SecureRandom, SystemRandom};
    let a = MoveServer::start(vec!["fake".into()], Duration::from_secs(600), 16 * 1024).await;
    let dir = a.root.path().join("project");
    fs::create_dir(&dir).unwrap();
    let id = a.create_work(&dir).await.id;
    let prepare = || async {
        let res = a
            .client
            .post(format!("http://localhost/v1/sessions/{id}/move/prepare"))
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        (res.status(), res.json::<Value>().await.unwrap())
    };
    let outside = a.root.path().join("private");
    fs::write(&outside, "only outside").unwrap();
    std::os::unix::fs::symlink(outside, dir.join("link")).unwrap();
    let (status, error) = prepare().await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(error["message"].as_str().unwrap().contains("link"));
    fs::remove_file(dir.join("link")).unwrap();

    let large = dir.join("sparse");
    fs::File::create(&large)
        .unwrap()
        .set_len(1024 * 1024 * 1024 + 1)
        .unwrap();
    let (status, error) = prepare().await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(error["reason"], "tooLarge");
    assert!(error["message"].as_str().unwrap().contains("uncompressed"));
    fs::remove_file(large).unwrap();
    let mut noise = [0u8; 32 * 1024];
    SystemRandom::new().fill(&mut noise).unwrap();
    fs::write(dir.join("binary"), noise).unwrap();
    let (status, error) = prepare().await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(error["reason"], "tooLarge");
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("16384 compressed bytes")
    );
    fs::remove_file(dir.join("binary")).unwrap();
    for n in 0..10_000 {
        fs::File::create(dir.join(n.to_string())).unwrap();
    }
    let (status, error) = prepare().await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(error["reason"], "tooLarge");
    assert!(error["message"].as_str().unwrap().contains("entries"));
    a.finish().await;
}

#[tokio::test]
async fn work_rechecks_target_after_review_and_rolls_back_on_bad_tail() {
    let a = server().await;
    let b = server().await;
    let dir = a.root.path().join("project");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("one"), "base").unwrap();
    let id = a.create_work(&dir).await.id;
    let (prep, imp) = stage(&a, &b, &id).await;
    let active = activate(&a, &b, &id, &prep, &imp).await;
    let moved = Path::new(active["session"]["settings"]["cwd"].as_str().unwrap());
    fs::write(moved.join("one"), "remote").unwrap();
    fs::write(moved.join("new"), "remote").unwrap();
    let (prep, imp) = stage(&b, &a, &id).await;
    assert!(imp["workConflicts"].is_null());
    let tail = post(
        &b,
        &format!("{id}/move/confirm"),
        json!({"moveId":prep["moveId"],"target":"local"}),
    )
    .await;
    let mut params =
        json!({"importId":imp["importId"],"from":"remote","tailEvents":tail["tailEvents"]});
    let endpoint = format!("http://localhost/v1/sessions/{id}/move/activate");
    fs::write(dir.join("new"), "local late").unwrap();
    let error = a.client.post(&endpoint).json(&params).send().await.unwrap();
    assert_eq!(error.status(), StatusCode::CONFLICT);
    assert_eq!(
        error.json::<Value>().await.unwrap()["reason"],
        "workspaceChanged"
    );
    assert_eq!(fs::read(dir.join("new")).unwrap(), b"local late");
    assert_eq!(fs::read(dir.join("one")).unwrap(), b"base");
    fs::remove_file(dir.join("new")).unwrap();
    params["tailEvents"][0]["sessionId"] = json!("different");
    let error = a.client.post(&endpoint).json(&params).send().await.unwrap();
    assert_eq!(error.status(), StatusCode::BAD_REQUEST);
    assert_eq!(fs::read(dir.join("one")).unwrap(), b"base");
    assert!(!dir.join("new").exists());
    params["tailEvents"] = tail["tailEvents"].clone();
    post(&a, &format!("{id}/move/activate"), params).await;
    assert_eq!(fs::read(dir.join("one")).unwrap(), b"remote");
    a.finish().await;
    b.finish().await;
}

#[tokio::test]
async fn review_work_conflicts_describe_each_side_of_the_move() {
    let a = server().await;
    let b = server().await;
    let dir = a.root.path().join("work");
    fs::create_dir(&dir).unwrap();
    for name in ["draft", "removed-here", "modified-there", "removed-there"] {
        fs::write(dir.join(name), "before the move").unwrap();
    }
    let id = a.create_work(&dir).await.id;
    let (prep, import) = stage(&a, &b, &id).await;
    let active = activate(&a, &b, &id, &prep, &import).await;
    let moved = Path::new(active["session"]["settings"]["cwd"].as_str().unwrap());
    fs::write(dir.join("draft"), "local edit").unwrap();
    fs::write(dir.join("new-here"), "local addition").unwrap();
    fs::remove_file(dir.join("removed-here")).unwrap();
    fs::remove_file(dir.join("modified-there")).unwrap();
    fs::write(moved.join("modified-there"), "source edit").unwrap();
    fs::write(dir.join("removed-there"), "keep this?").unwrap();
    fs::remove_file(moved.join("removed-there")).unwrap();
    let (_, import) = stage(&b, &a, &id).await;
    assert_eq!(
        import["workConflictDetails"],
        json!({
            "draft": {"local":"modified","incoming":"unchanged"},
            "new-here": {"local":"added","incoming":"unchanged"},
            "removed-here": {"local":"deleted","incoming":"unchanged"},
            "modified-there": {"local":"deleted","incoming":"modified"},
            "removed-there": {"local":"modified","incoming":"deleted"}
        })
    );
    a.finish().await;
    b.finish().await;
}

#[tokio::test]
async fn review_work_directory_choices_cannot_discard_source_entries() {
    let a = server().await;
    let b = server().await;
    let dir = a.root.path().join("work");
    fs::create_dir_all(dir.join("first")).unwrap();
    fs::create_dir(dir.join("second")).unwrap();
    let id = a.create_work(&dir).await.id;
    let (prep, import) = stage(&a, &b, &id).await;
    let active = activate(&a, &b, &id, &prep, &import).await;
    let moved = Path::new(active["session"]["settings"]["cwd"].as_str().unwrap());
    fs::remove_dir(dir.join("first")).unwrap();
    fs::write(moved.join("first/new"), "new on source").unwrap();
    fs::write(dir.join("second/local"), "target addition").unwrap();
    fs::remove_dir(moved.join("second")).unwrap();
    fs::write(moved.join("second"), "source replaced directory").unwrap();

    let (prep, import) = stage(&b, &a, &id).await;
    let tail = post(
        &b,
        &format!("{id}/move/confirm"),
        json!({"moveId":prep["moveId"],"target":"local"}),
    )
    .await;
    let mut params =
        json!({"importId":import["importId"],"from":"source","tailEvents":tail["tailEvents"]});
    for (choices, blocked) in [
        (
            json!({"first":"keepLocal","second/local":"useIncoming"}),
            ["first", "first/new"],
        ),
        (
            json!({"first":"useIncoming","second/local":"keepLocal"}),
            ["second", "second/local"],
        ),
    ] {
        params["workChoices"] = choices;
        let response = a
            .client
            .post(format!("http://localhost/v1/sessions/{id}/move/activate"))
            .json(&params)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let reason = response.json::<Value>().await.unwrap();
        assert_eq!(reason["code"], "invalid_decision");
        let message = reason["message"].as_str().unwrap();
        assert!(
            blocked.iter().all(|p| message.contains(&format!("{p:?}"))),
            "{message}"
        );
        assert!(!dir.join("first").exists());
        assert_eq!(
            fs::read(dir.join("second/local")).unwrap(),
            b"target addition"
        );
        assert_eq!(fs::read(moved.join("first/new")).unwrap(), b"new on source");
        assert_eq!(
            fs::read(moved.join("second")).unwrap(),
            b"source replaced directory"
        );
    }
    params["workChoices"] = json!({"first":"useIncoming","second/local":"useIncoming"});
    post(&a, &format!("{id}/move/activate"), params).await;
    assert_eq!(fs::read(dir.join("first/new")).unwrap(), b"new on source");
    assert_eq!(
        fs::read(dir.join("second")).unwrap(),
        b"source replaced directory"
    );
    a.finish().await;
    b.finish().await;
}
