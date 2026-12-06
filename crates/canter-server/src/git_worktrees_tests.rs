use super::*;

const TREES: &str = "http://localhost/v1/git/worktrees";
const BRANCHES: &str = "http://localhost/v1/git/branches";
const REMOVE: &str = "http://localhost/v1/git/worktrees/remove";

async fn query(test: &BtwTest, url: &str, path: &str) -> Value {
    let mut url = reqwest::Url::parse(url).unwrap();
    url.query_pairs_mut().append_pair("path", path);
    let response = test.client.get(url).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response.json().await.unwrap()
}

#[tokio::test]
async fn branches_describe_the_requested_worktree_and_local_refs() {
    let test = BtwTest::new().await;
    let repo = repository(&test).canonicalize().unwrap();
    let linked = repo.with_file_name("linked");
    git(&repo, &["branch", "free"]);
    git(
        &repo,
        &["worktree", "add", "-qb", "other", linked.to_str().unwrap()],
    );
    fs::create_dir(linked.join("sub")).unwrap();
    let branches = query(&test, BRANCHES, "~/linked/sub").await;
    assert_eq!(
        branches,
        json!({"repository":repo,"current":"other","base":null,
        "branches":[{"name":"free","upstream":null,"worktree":null},
                    {"name":"other","upstream":null,"worktree":linked},
                    {"name":"topic","upstream":null,"worktree":repo}], "truncated":false})
    );
    git(&repo, &["remote", "add", "origin", "."]);
    git(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git(
        &repo,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
    git(&repo, &["branch", "--set-upstream-to=origin/main", "topic"]);
    git(&linked, &["checkout", "--detach", "-q"]);
    let branches = query(&test, BRANCHES, "~/linked").await;
    assert_eq!(branches["base"], "origin/main");
    assert_eq!(branches["current"], Value::Null);
    assert_eq!(branches["branches"][1]["worktree"], Value::Null);
    assert_eq!(branches["branches"][2]["upstream"], "origin/main");
    git(&repo, &["tag", "origin/main"]);
    assert_eq!(
        query(&test, BRANCHES, "~/repo").await["base"],
        "remotes/origin/main"
    );
    assert!(
        get(&test, "http://localhost/v1/info".into()).await["features"]
            .as_array()
            .unwrap()
            .contains(&json!("gitWorktrees"))
    );
    test.finish().await;
}

#[tokio::test]
async fn worktrees_list_reports_dirty_clean_detached_locked_prunable_and_unborn() {
    let test = BtwTest::new().await;
    let repo = repository(&test).canonicalize().unwrap();
    let head = fs::read_to_string(repo.join(".git/refs/heads/topic")).unwrap();
    let linked = repo.with_file_name("other\nworktree");
    git(
        &repo,
        &["worktree", "add", "--detach", linked.to_str().unwrap()],
    );
    git(&repo, &["worktree", "lock", linked.to_str().unwrap()]);
    fs::write(repo.join("new"), "new").unwrap();
    let result = query(&test, TREES, linked.to_str().unwrap()).await;
    assert_eq!(
        result,
        json!({"repository":repo,"worktrees":[
            {"path":repo,"branch":"topic","head":&head[..7],"main":true,"locked":false,"prunable":false,"dirty":true},
            {"path":linked,"branch":null,"head":&head[..7],"main":false,"locked":true,"prunable":false,"dirty":false}
        ]})
    );
    git(&repo, &["worktree", "unlock", linked.to_str().unwrap()]);
    fs::remove_dir_all(&linked).unwrap();
    let result = query(&test, TREES, "~/repo").await;
    assert_eq!(result["worktrees"][1]["prunable"], true);
    assert_eq!(result["worktrees"][1]["dirty"], Value::Null);
    let empty = repo.with_file_name("empty");
    fs::create_dir(&empty).unwrap();
    git(&empty, &["init", "-qb", "main"]);
    let result = query(&test, TREES, "~/empty").await;
    assert_eq!(result["worktrees"][0]["head"], Value::Null);
    assert_eq!(result["worktrees"][0]["branch"], "main");
    test.finish().await;
}

#[tokio::test]
async fn creates_at_default_and_explicit_locations_and_checks_out_local_branches() {
    let test = BtwTest::new().await;
    let repo = repository(&test).canonicalize().unwrap();
    git(&repo, &["remote", "add", "origin", "."]);
    git(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git(&repo, &["commit", "--allow-empty", "-qm", "later"]);
    let created = post(
        &test,
        TREES,
        json!({"path":"~/repo","branch":"task/one","base":"origin/main"}),
        StatusCode::OK,
    )
    .await;
    let first = repo.with_file_name("repo-worktrees/task-one");
    assert_eq!(created, json!({"path":first,"branch":"task/one"}));
    let refs = query(&test, BRANCHES, first.to_str().unwrap()).await;
    let new_branch = refs["branches"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["name"] == "task/one")
        .unwrap();
    assert_eq!(new_branch["upstream"], Value::Null);
    let base = fs::read(repo.join(".git/refs/remotes/origin/main")).unwrap();
    assert_eq!(
        fs::read(repo.join(".git/refs/heads/task/one")).unwrap(),
        base
    );
    let create = post(
        &test,
        TREES,
        json!({"path":first,"location":"~/second","branch":"second"}),
        StatusCode::OK,
    )
    .await;
    assert_eq!(create["path"], json!(repo.with_file_name("second")));
    assert_eq!(fs::read(repo.join(".git/refs/heads/second")).unwrap(), base);
    git(&repo, &["branch", "free"]);
    let result = post(
        &test,
        TREES,
        json!({"path":"~/repo","branch":"free","create":false}),
        StatusCode::OK,
    )
    .await;
    assert_eq!(
        result,
        json!({"path":repo.with_file_name("repo-worktrees/free"),"branch":"free"})
    );
    assert!(test.model.0.lock().unwrap().is_empty());
    test.finish().await;
}

#[tokio::test]
async fn create_errors_identify_the_repository_branch_location_and_lock() {
    let test = BtwTest::new().await;
    let repo = repository(&test);
    fs::create_dir(repo.join("empty")).unwrap();
    fs::write(repo.join(".git/refs/heads/locked.lock"), "held").unwrap();
    for (params, status, reason) in [
        (json!({"branch":"topic"}), 409, "branchExists"),
        (
            json!({"branch":"missing","create":false}),
            400,
            "branchNotFound",
        ),
        (json!({"branch":"topic","create":false}), 409, "branchInUse"),
        (
            json!({"branch":"new","location":"~/repo/empty"}),
            409,
            "locationExists",
        ),
        (
            json!({"branch":"new","location":"~/repo/tracked"}),
            409,
            "locationExists",
        ),
        (json!({"branch":"locked"}), 409, "locked"),
        (json!({"branch":"new","path":"~"}), 400, "notGitRepository"),
    ] {
        let mut data = json!({"path":"~/repo"});
        data.as_object_mut()
            .unwrap()
            .extend(params.as_object().unwrap().clone());
        let result = post(&test, TREES, data, StatusCode::from_u16(status).unwrap()).await;
        assert_eq!(result["reason"], reason);
        assert_eq!(
            result["code"],
            if status == 409 {
                "conflict"
            } else {
                "invalid_request"
            }
        );
        if matches!(reason, "notGitRepository" | "locked") {
            assert!(!result["output"].as_str().unwrap().is_empty());
        }
        if reason == "notGitRepository" {
            assert_eq!(result["message"], "not a git repository");
        }
    }
    for data in [
        json!({"path":"~/repo","branch":"bad..name"}),
        json!({"path":"~/repo","branch":"free","create":false,"base":"HEAD"}),
        json!({"path":"relative","branch":"free"}),
        json!({"path":"~/repo","branch":"free","location":"relative"}),
    ] {
        let result = post(&test, TREES, data.clone(), StatusCode::BAD_REQUEST).await;
        if data["path"] == "relative" || data["location"] == "relative" {
            assert_eq!(result["message"], "path must be absolute");
        }
    }
    test.finish().await;
}

async fn remove(test: &BtwTest, tree: &Path, delete_branch: bool, status: StatusCode) -> Value {
    post(
        test,
        REMOVE,
        json!({"path":tree, "deleteBranch":delete_branch}),
        status,
    )
    .await
}

#[tokio::test]
async fn remove_refuses_main_dirty_locked_and_open_session_directories() {
    let test = BtwTest::new().await;
    let repo = repository(&test).canonicalize().unwrap();
    let tree = repo.with_file_name("tree");
    git(
        &repo,
        &["worktree", "add", "-qb", "linked", tree.to_str().unwrap()],
    );
    assert_eq!(
        remove(&test, &repo, true, StatusCode::CONFLICT).await["reason"],
        "mainWorktree"
    );
    for name in ["tracked", "new"] {
        fs::write(tree.join(name), "change").unwrap();
        assert_eq!(
            remove(&test, &tree, true, StatusCode::CONFLICT).await["reason"],
            "dirty"
        );
        assert_eq!(fs::read_to_string(tree.join(name)).unwrap(), "change");
        if name == "tracked" {
            git(&tree, &["restore", "--", "tracked"]);
        } else {
            fs::remove_file(tree.join(name)).unwrap();
        }
    }
    git(&repo, &["worktree", "lock", tree.to_str().unwrap()]);
    assert_eq!(
        remove(&test, &tree, true, StatusCode::CONFLICT).await["reason"],
        "worktreeLocked"
    );
    git(&repo, &["worktree", "unlock", tree.to_str().unwrap()]);
    let sub = tree.join("sub");
    fs::create_dir(&sub).unwrap();
    let alias = repo.with_file_name("alias");
    std::os::unix::fs::symlink(&sub, &alias).unwrap();
    for cwd in [&alias, &repo] {
        let created = session(&test, cwd).await;
        let url = test.url(&created.session.id);
        if cwd == &repo {
            test.client
                .patch(&url)
                .json(&json!({"addDirectories":[sub]}))
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
        }
        let before = get(&test, url.clone()).await["eventSeq"].clone();
        assert_eq!(
            remove(&test, &tree, true, StatusCode::CONFLICT).await["reason"],
            "inUse"
        );
        assert_eq!(get(&test, url.clone()).await["eventSeq"], before);
        test.client
            .delete(url)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
    }
    let result = remove(&test, &tree, true, StatusCode::OK).await;
    assert_eq!(
        result,
        json!({"path":tree,"branch":"linked","branchDeleted":true,"branchOutput":null})
    );
    assert!(!tree.exists());
    assert!(!repo.join(".git/refs/heads/linked").exists());
    assert!(test.model.0.lock().unwrap().is_empty());
    test.finish().await;
}

#[tokio::test]
async fn remove_preserves_unmerged_and_unrequested_branches_and_handles_detached() {
    let test = BtwTest::new().await;
    let repo = repository(&test).canonicalize().unwrap();
    let tree = repo.with_file_name("tree");
    for branch in ["keep", "unmerged", "detached"] {
        if branch == "detached" {
            git(
                &repo,
                &["worktree", "add", "--detach", tree.to_str().unwrap()],
            );
        } else {
            git(
                &repo,
                &["worktree", "add", "-qb", branch, tree.to_str().unwrap()],
            );
        }
        if branch == "unmerged" {
            git(&tree, &["commit", "--allow-empty", "-qm", "unmerged work"]);
        }
        let mut params = json!({"path":tree});
        if branch != "keep" {
            params["deleteBranch"] = json!(true);
        }
        let result = post(&test, REMOVE, params, StatusCode::OK).await;
        assert_eq!(result["branchDeleted"], false);
        if branch == "unmerged" {
            assert!(
                result["branchOutput"]
                    .as_str()
                    .unwrap()
                    .contains("unmerged")
            );
        } else {
            assert_eq!(result["branchOutput"], Value::Null);
        }
        if branch == "detached" {
            assert_eq!(result["branch"], Value::Null);
        } else {
            assert_eq!(result["branch"], branch);
            assert!(repo.join(".git/refs/heads").join(branch).exists());
        }
        assert!(!tree.exists());
    }
    test.finish().await;
}

#[tokio::test]
async fn writes_from_linked_worktrees_share_a_lock_and_hooks_receive_eof() {
    let test = BtwTest::new().await;
    let repo = repository(&test).canonicalize().unwrap();
    let tree = repo.with_file_name("tree");
    git(
        &repo,
        &["worktree", "add", "-qb", "other", tree.to_str().unwrap()],
    );
    executable(
        &repo.join(".git/hooks/post-checkout"),
        r#"#!/bin/sh
test "$GIT_TERMINAL_PROMPT" = 0 || exit 1
if read -r line || (exec </dev/tty) 2>/dev/null; then exit 2; fi
touch "$HOME/started"
while test ! -e "$HOME/release"; do sleep 0.02; done
"#,
    );
    let home = repo.parent().unwrap();
    let concurrent = async {
        tokio::time::timeout(Duration::from_secs(4), async {
            while !home.join("started").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let result = remove(&test, &tree, false, StatusCode::CONFLICT).await;
        fs::write(home.join("release"), "").unwrap();
        assert_eq!(result["reason"], "busy");
    };
    tokio::join!(
        post(
            &test,
            TREES,
            json!({"path":repo,"branch":"new"}),
            StatusCode::OK
        ),
        concurrent
    );
    assert!(tree.exists());
    test.finish().await;
}

#[tokio::test]
async fn branches_return_the_newest_thousand_and_report_truncation() {
    let test = BtwTest::new().await;
    let repo = repository(&test);
    let heads = repo.join(".git/refs/heads");
    let base = fs::read(heads.join("topic")).unwrap();
    for n in 1..1000 {
        fs::write(heads.join(format!("old-{n:04}")), &base).unwrap();
    }
    let exact = query(&test, BRANCHES, "~/repo").await;
    assert_eq!(exact["truncated"], false);
    assert_eq!(exact["branches"].as_array().unwrap().len(), 1000);
    let result = std::process::Command::new("git")
        .env_clear()
        .env("HOME", test.root.path().join("home"))
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_COMMITTER_DATE", "2037-01-01T00:00:00Z")
        .current_dir(&repo)
        .args(["commit", "--allow-empty", "-qm", "newest"])
        .output()
        .unwrap();
    assert!(result.status.success());
    git(&repo, &["branch", "extra", "HEAD^"]);
    let truncated = query(&test, BRANCHES, "~/repo").await;
    assert_eq!(truncated["truncated"], true);
    assert_eq!(truncated["branches"].as_array().unwrap().len(), 1000);
    assert_eq!(truncated["branches"][0]["name"], "topic");
    test.finish().await;
}
