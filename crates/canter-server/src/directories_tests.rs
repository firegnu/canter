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
                "path": home, "entries": [{"name": "projects", "path": home.join("projects")}],
                "truncated": false
            })
        );
    }
    assert!(
        info.features
            .unwrap()
            .iter()
            .any(|f| f == "directoryListing")
    );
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
        let entries = [".hidden", "a", "link-dir", "z"]
            .map(|name| json!({"name": name, "path": expected.join(name)}));
        assert_eq!(
            response.json::<serde_json::Value>().await.unwrap(),
            json!({"path": expected, "entries": entries, "truncated": false})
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
