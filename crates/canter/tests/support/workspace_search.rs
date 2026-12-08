use super::{Server, fixture};
use serde_json::{Value, json};
use std::{fs, os::unix::fs::symlink};

async fn json_response(request: reqwest::RequestBuilder) -> Value {
    request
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
async fn workspace_search_returns_only_matching_workspace_lines() {
    let root = fixture();
    let home = root.path().canonicalize().unwrap().join("home");
    let extra = root.path().canonicalize().unwrap().join("extra");
    // The live state directory is physically inside the workspace.
    fs::rename(root.path().join("state"), home.join(".canter")).unwrap();
    symlink(home.join(".canter"), root.path().join("state")).unwrap();
    let server = Server::configured_in(root, Some(json!(true)), None).await;
    for dir in [&extra, &home.join(".git"), &home.join(".config/git")] {
        fs::create_dir_all(dir).unwrap();
    }
    fs::write(home.join(".gitignore"), "ignored\n").unwrap();
    fs::write(home.join(".config/git/ignore"), "global\n").unwrap();
    for name in [".git/private", ".canter/private", "ignored", "global"] {
        fs::write(home.join(name), "ä.*").unwrap();
    }
    fs::write(home.join("binary"), "ä.*\n\0").unwrap();
    fs::write(home.join("large"), "ä.*\n").unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(home.join("large"))
        .unwrap()
        .set_len(8 * 1024 * 1024 + 1)
        .unwrap();
    fs::write(
        home.join(".note"),
        [b"not a match\n\xff".as_slice(), "😀Ä.* ä.*\r\n".as_bytes()].concat(),
    )
    .unwrap();
    symlink(home.join(".note"), home.join("link")).unwrap();
    fs::write(
        extra.join("more"),
        format!("{}ä.*{}ä.*", "😀".repeat(112), "x".repeat(205)),
    )
    .unwrap();
    let id = server
        .create_in(
            &home,
            json!({"HOME": home, "XDG_CONFIG_HOME": home.join(".config")}),
        )
        .await;
    let session = format!("http://localhost/v1/sessions/{id}");
    server
        .local
        .patch(&session)
        .json(&json!({"addDirectories":[extra]}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let before = json_response(server.local.get(&session)).await;
    let url = format!("{session}/workspace/search");
    let search = |params: &[(&str, &str)]| {
        server
            .local
            .get(reqwest::Url::parse_with_params(&url, params).unwrap())
    };
    let response = search(&[("q", "  ä.* ")]).send().await.unwrap();
    assert_eq!(response.status(), 200);
    let both: Value = response.json().await.unwrap();
    assert_eq!(
        both,
        json!({
            "query":"ä.*", "truncated":false, "incomplete":false,
            "matches":[
                {"path":".note","line":2,"text":"�😀Ä.* ä.*","ranges":[[3,6],[7,10]],"clippedBefore":false,"clippedAfter":false},
                {"path":extra.join("more"),"line":1,"text":format!("{}ä.*{}", "😀".repeat(100), "x".repeat(197)),
                 "ranges":[[200,203]],"clippedBefore":true,"clippedAfter":true}
            ]
        })
    );
    let remote = server.url(&format!("/v1/sessions/{id}/workspace/search"));
    let exact_url =
        reqwest::Url::parse_with_params(&remote, [("q", "ä.*"), ("caseSensitive", "true")])
            .unwrap();
    let token = server.token("workspace-search").await;
    let exact = json_response(server.tcp.get(exact_url).bearer_auth(token)).await;
    assert_eq!(exact["matches"][0]["ranges"], json!([[7, 10]]));
    for (count, truncated) in [(500, false), (501, true)] {
        fs::write(home.join("many"), "many hits\n".repeat(count)).unwrap();
        let result = json_response(search(&[("q", "many hits")])).await;
        assert_eq!(result["matches"].as_array().unwrap().len(), 500);
        assert_eq!(result["matches"][499]["line"], 500);
        assert_eq!(result["truncated"], truncated);
        assert_eq!(result["incomplete"], false);
    }
    let empty = search(&[("q", " \t ")]).send().await.unwrap();
    assert_eq!(empty.status(), 400);
    assert_eq!(
        empty.json::<Value>().await.unwrap(),
        json!({"code":"invalid_request","message":"query must not be empty"})
    );
    let info = json_response(server.local.get("http://localhost/v1/info")).await;
    assert!(
        info["features"]
            .as_array()
            .unwrap()
            .contains(&json!("workspaceSearch"))
    );
    let after = json_response(server.local.get(&session)).await;
    assert!(before["eventSeq"].is_number());
    assert_eq!(after["eventSeq"], before["eventSeq"]);
    server
        .local
        .delete(&session)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let closed = search(&[("q", "anything")]).send().await.unwrap();
    assert_eq!(closed.status(), 409);
    assert_eq!(
        closed.json::<Value>().await.unwrap()["code"],
        "session_not_resumed"
    );
    let missing = server
        .local
        .get("http://localhost/v1/sessions/absent/workspace/search?q=any")
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);
    assert_eq!(
        missing.json::<Value>().await.unwrap()["code"],
        "session_not_found"
    );
    server.stop().await;
}
