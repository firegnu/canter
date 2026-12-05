use super::*;
use std::fs;

async fn list(test: &BtwTest, path: Option<&str>) -> reqwest::Response {
    let mut url = reqwest::Url::parse("http://localhost/v1/directories").unwrap();
    if let Some(path) = path {
        url.query_pairs_mut().append_pair("path", path);
    }
    test.client.get(url).send().await.unwrap()
}

#[tokio::test]
async fn directories_default_to_info_home_without_a_session() {
    let test = BtwTest::new().await;
    let home = test.root.path().join("home");
    fs::create_dir_all(home.join("projects")).unwrap();
    let info: InfoResponse = test
        .client
        .get("http://localhost/v1/info")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(info.home.as_deref(), home.to_str());
    for path in [None, Some(""), Some("~")] {
        let response = list(&test, path).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.json::<serde_json::Value>().await.unwrap(),
            json!({
                "path": home, "git": null, "entries": [{"name": "projects", "path": home.join("projects"),
                    "git": null, "readable": true, "symlink": false, "hasSubdirectories": false}],
                "truncated": false
            })
        );
    }
    let features = info.features.unwrap();
    for name in [
        "directoryListing",
        "directoryDetails",
        "directorySearch",
        "directoryCreate",
    ] {
        assert!(features.iter().any(|feature| feature == name), "{name}");
    }
    test.finish().await;
}

#[tokio::test]
async fn directories_list_sorted_children_and_keep_symlink_paths() {
    use std::os::unix::{ffi::OsStrExt, fs::symlink};
    let test = BtwTest::new().await;
    let home = test.root.path().join("home");
    let dir = home.join("子目录");
    for name in ["z", "a", ".hidden"] {
        fs::create_dir_all(dir.join(name)).unwrap();
    }
    fs::write(dir.join("file"), []).unwrap();
    // Some filesystems reject non-UTF-8 names before they can be listed.
    if let Err(error) = fs::create_dir(dir.join(std::ffi::OsStr::from_bytes(b"bad\xff"))) {
        assert_eq!(error.raw_os_error(), Some(nix::libc::EILSEQ));
    }
    symlink("子目录", home.join("alias")).unwrap();
    symlink("a", dir.join("link-dir")).unwrap();
    symlink("file", dir.join("link-file")).unwrap();
    symlink("missing", dir.join("broken")).unwrap();
    let alias = home.join("alias");
    for (query, expected) in [("~/子目录///", &dir), (alias.to_str().unwrap(), &alias)] {
        let response = list(&test, Some(query)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let entries = [".hidden", "a", "link-dir", "z"].map(|name| {
            json!({"name": name, "path": expected.join(name), "git": null,
                "readable": true, "symlink": name == "link-dir", "hasSubdirectories": false})
        });
        assert_eq!(
            response.json::<serde_json::Value>().await.unwrap(),
            json!({"path": expected, "git": null, "entries": entries, "truncated": false})
        );
    }
    test.finish().await;
}

#[tokio::test]
async fn directories_report_path_errors() {
    use std::os::unix::fs::PermissionsExt;
    let test = BtwTest::new().await;
    let home = test.root.path().join("home");
    let locked = home.join("locked");
    fs::create_dir_all(&locked).unwrap();
    fs::write(home.join("file"), []).unwrap();
    let mut cases = vec![
        ("relative", "path must be absolute"),
        ("~user", "path must be absolute"),
        ("~/missing", "directory not found"),
        ("~/file", "not a directory"),
    ];
    // Root can read a mode-000 directory.
    if !nix::unistd::Uid::effective().is_root() {
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        cases.push(("~/locked", "permission denied"));
    }
    for (path, message) in cases {
        let response = list(&test, Some(path)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            response.json::<serde_json::Value>().await.unwrap(),
            json!({"code": "invalid_request", "message": message})
        );
    }
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
    test.finish().await;
}

#[tokio::test]
async fn directories_truncate_only_after_the_first_thousand_names() {
    let test = BtwTest::new().await;
    let home = test.root.path().join("home");
    fs::create_dir_all(&home).unwrap();
    for number in (1..=1000).rev() {
        fs::create_dir(home.join(format!("{number:04}"))).unwrap();
    }
    for truncated in [false, true] {
        if truncated {
            fs::create_dir(home.join("0000")).unwrap();
        }
        let response = list(&test, None).await.error_for_status().unwrap();
        let value: serde_json::Value = response.json().await.unwrap();
        let entries = value["entries"].as_array().unwrap();
        assert_eq!(value["truncated"], truncated);
        assert_eq!(entries.len(), 1000);
        let start = usize::from(!truncated);
        for (i, entry) in entries.iter().enumerate() {
            assert_eq!(entry["name"], format!("{:04}", start + i));
        }
    }
    test.finish().await;
}

#[tokio::test]
async fn directory_details_inspect_git_at_the_directory_itself() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let test = BtwTest::new().await;
    let home = test.root.path().join("home");
    for path in [
        "repo/.git",
        "repo/child",
        "wt",
        "sub",
        "broken",
        "locked",
        "only-hidden/.inner",
        "only-link",
        ".meta/w",
        ".meta/s",
    ] {
        fs::create_dir_all(home.join(path)).unwrap();
    }
    fs::write(home.join("repo/.git/HEAD"), "ref: refs/heads/topic/a\n").unwrap();
    fs::write(home.join("wt/.git"), "gitdir: ../.meta/w\n").unwrap();
    fs::write(home.join(".meta/w/commondir"), "..").unwrap();
    fs::write(home.join(".meta/w/HEAD"), "0123456789abcdef\n").unwrap();
    fs::write(
        home.join("sub/.git"),
        format!("gitdir: {}", home.join(".meta/s").display()),
    )
    .unwrap();
    fs::write(home.join("broken/.git"), "invalid").unwrap();
    symlink("repo", home.join("alias")).unwrap();
    symlink("../repo/child", home.join("only-link/child")).unwrap();
    fs::set_permissions(home.join("locked"), fs::Permissions::from_mode(0o000)).unwrap();
    let value: serde_json::Value = list(&test, None).await.json().await.unwrap();
    let entry = |name| {
        value["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["name"] == name)
            .unwrap()
    };
    let repo_git = json!({"kind": "repository", "branch": "topic/a"});
    assert_eq!(entry("repo")["git"], repo_git);
    assert_eq!(
        entry("alias"),
        &json!({"name":"alias", "path":home.join("alias"), "git":repo_git,
        "symlink":true, "readable":true, "hasSubdirectories":true})
    );
    assert_eq!(
        entry("wt")["git"],
        json!({"kind":"worktree", "branch":"0123456"})
    );
    assert_eq!(
        entry("sub")["git"],
        json!({"kind":"submodule", "branch":null})
    );
    assert!(entry("broken")["git"].is_null());
    assert_eq!(entry("only-hidden")["hasSubdirectories"], false);
    assert_eq!(entry("only-link")["hasSubdirectories"], true);
    if !nix::unistd::Uid::effective().is_root() {
        assert_eq!(entry("locked")["readable"], false);
        assert!(entry("locked")["hasSubdirectories"].is_null());
    }
    fs::set_permissions(home.join("locked"), fs::Permissions::from_mode(0o700)).unwrap();
    let value: serde_json::Value = list(&test, Some("~/repo")).await.json().await.unwrap();
    assert_eq!(value["git"], repo_git);
    assert!(
        value["entries"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["git"].is_null())
    );
    test.finish().await;
}

#[tokio::test]
async fn directory_details_can_query_only_the_directory() {
    let test = BtwTest::new().await;
    let home = test.root.path().join("home");
    fs::create_dir_all(home.join(".git")).unwrap();
    fs::write(home.join(".git/HEAD"), "bad head").unwrap();
    fs::write(home.join("file"), []).unwrap();
    for (path, error) in [
        ("~", None),
        ("~/file", Some("not a directory")),
        ("~/missing", Some("directory not found")),
    ] {
        let response = test
            .client
            .get(format!(
                "http://localhost/v1/directories?entries=false&path={path}"
            ))
            .send()
            .await
            .unwrap();
        if let Some(error) = error {
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert_eq!(
                response.json::<serde_json::Value>().await.unwrap(),
                json!({"code":"invalid_request","message":error})
            );
        } else {
            assert_eq!(
                response.json::<serde_json::Value>().await.unwrap(),
                json!({"path":home,
                "git":{"kind":"repository","branch":null}, "entries":[], "truncated":false})
            );
        }
    }
    test.finish().await;
}

async fn search(test: &BtwTest, q: &str) -> reqwest::Response {
    let mut url = reqwest::Url::parse("http://localhost/v1/directories/search").unwrap();
    url.query_pairs_mut().append_pair("q", q);
    test.client.get(url).send().await.unwrap()
}

#[tokio::test]
async fn directory_search_filters_ranks_and_limits_descent() {
    let test = BtwTest::new().await;
    let home = test.root.path().join("home");
    for path in [
        "alpha-MATCH/other",
        "z/mAtch/.git",
        "z/mAtch/MATCH-inside",
        "project/.git",
        "project/match",
        "one/two/three/four/match-five/match-six",
        "folder/Library/match",
        "Library/match",
        ".match/match",
        "node_modules/match",
        "target/match",
        "__pycache__/match",
    ] {
        fs::create_dir_all(home.join(path)).unwrap();
    }
    std::os::unix::fs::symlink("one", home.join("match-link")).unwrap();
    let response = search(&test, "  MatCH ").await.error_for_status().unwrap();
    let value: serde_json::Value = response.json().await.unwrap();
    let entries = value["entries"].as_array().unwrap();
    let paths: Vec<_> = entries
        .iter()
        .map(|e| e["path"].as_str().unwrap())
        .collect();
    assert_eq!(
        paths,
        [
            "z/mAtch",
            "alpha-MATCH",
            "match-link",
            "folder/Library/match",
            "one/two/three/four/match-five"
        ]
        .map(|p| home.join(p).to_str().unwrap().to_owned())
    );
    assert_eq!(
        entries[0]["git"],
        json!({"kind":"repository","branch":null})
    );
    assert_eq!(
        entries[2],
        json!({"name":"match-link","path":home.join("match-link"),
        "git":null,"readable":true,"symlink":true,"hasSubdirectories":true})
    );
    assert_eq!(value["query"], "MatCH");
    assert_eq!(value["truncated"], false);
    assert_eq!(value["incomplete"], false);
    let response = search(&test, "  ").await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response.json::<serde_json::Value>().await.unwrap(),
        json!({"code":"invalid_request","message":"query must not be empty"})
    );
    test.finish().await;
}

#[tokio::test]
async fn directory_search_truncates_after_sorting() {
    let test = BtwTest::new().await;
    let home = test.root.path().join("home");
    fs::create_dir_all(&home).unwrap();
    for i in (0..50).rev() {
        fs::create_dir(home.join(format!("hit{i:02}"))).unwrap();
    }
    for truncated in [false, true] {
        if truncated {
            fs::create_dir_all(home.join("hit99/.git")).unwrap();
        }
        let value: serde_json::Value = search(&test, "hit").await.json().await.unwrap();
        assert_eq!(value["truncated"], truncated);
        let entries = value["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 50);
        assert_eq!(
            entries[0]["name"],
            if truncated { "hit99" } else { "hit00" }
        );
        assert_eq!(
            entries[49]["name"],
            if truncated { "hit48" } else { "hit49" }
        );
    }
    test.finish().await;
}

#[tokio::test]
async fn directory_create_makes_one_layer_and_reports_errors() {
    use std::os::unix::fs::PermissionsExt;
    let test = BtwTest::new().await;
    let home = test.root.path().join("home");
    fs::create_dir_all(home.join("locked")).unwrap();
    fs::write(home.join("file"), []).unwrap();
    let create = |path: &str| {
        test.client
            .post("http://localhost/v1/directories")
            .json(&json!({"path":path}))
            .send()
    };
    let response = create("~/new///")
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(
        response.json::<serde_json::Value>().await.unwrap(),
        json!({"path":home.join("new")})
    );
    assert_eq!(home.join("new").read_dir().unwrap().count(), 0);
    let long = format!("~/{}", "a".repeat(256));
    let mut cases = vec![
        ("", "path must be absolute"),
        ("~user", "path must be absolute"),
        ("relative", "path must be absolute"),
        ("~/new/./dot", "invalid directory name"),
        ("~/new/../dot", "invalid directory name"),
        ("~/bad\0name", "invalid directory name"),
        (&long, "invalid directory name"),
        ("~/missing/sub", "parent directory not found"),
        ("~/file/sub", "not a directory"),
        ("~/new", "already exists"),
        ("~/file", "already exists"),
    ];
    if !nix::unistd::Uid::effective().is_root() {
        fs::set_permissions(home.join("locked"), fs::Permissions::from_mode(0o500)).unwrap();
        cases.push(("~/locked/sub", "permission denied"));
    }
    for (path, message) in cases {
        let response = create(path).await.unwrap();
        let (status, code) = if message == "already exists" {
            (StatusCode::CONFLICT, "conflict")
        } else {
            (StatusCode::BAD_REQUEST, "invalid_request")
        };
        assert_eq!(response.status(), status, "{path:?}");
        assert_eq!(
            response.json::<serde_json::Value>().await.unwrap(),
            json!({"code":code,"message":message}),
            "{path:?}"
        );
    }
    assert!(!home.join("missing").exists());
    assert!(!home.join("dot").exists());
    assert!(!home.join("new/dot").exists());
    fs::set_permissions(home.join("locked"), fs::Permissions::from_mode(0o700)).unwrap();
    test.finish().await;
}
