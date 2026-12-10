use super::*;
use canter_model::{Message, ToolCall};
use std::{fs, path::Path};

#[tokio::test]
async fn work_session_lifecycle() {
    let test = Harness::new().await;
    let sessions = "http://localhost/v1/sessions";
    let cwd = test.root.path().join("office");
    std::fs::create_dir(&cwd).unwrap();
    let params = json!({"kind":"work","cwd":cwd,"model":"","clientName":"test"});
    let response = test
        .client
        .post(sessions)
        .json(&params)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let initial: serde_json::Value = response.json().await.unwrap();
    let snapshot = &initial["session"];
    assert_eq!(snapshot["kind"], "work");
    assert_eq!(snapshot["settings"]["approvalPolicy"], "autoReview");
    assert_eq!(snapshot["settings"]["restrictedMode"], true);
    let id = snapshot["id"].as_str().unwrap();
    let url = format!("{sessions}/{id}");
    let files = test.root.path().join("state-work-skills");
    assert!(files.join(id).join("xlsx/SKILL.md").is_file());
    test.client
        .delete(&url)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(
        serde_json::to_value(test.read(&url).await.session).unwrap()["kind"],
        "work"
    );
    for action in ["resume", "fork"] {
        let result: serde_json::Value = test
            .client
            .post(format!("{url}/{action}"))
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let opened = &result["session"];
        assert_eq!(opened["kind"], "work");
        assert_eq!(opened["settings"]["cwd"], snapshot["settings"]["cwd"]);
        let other = opened["id"].as_str().unwrap();
        assert_eq!(other == id, action == "resume");
        let skills: SkillListResponse = test
            .client
            .get(format!("{sessions}/{other}/skills"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            skills
                .data
                .iter()
                .map(|skill| skill.name.as_str())
                .collect::<Vec<_>>(),
            ["docx", "pptx", "xlsx"]
        );
        for skill in skills.data {
            assert_eq!(skill.source, SkillSource::Bundled);
            assert_eq!(
                Path::new(&skill.path),
                files.join(other).join(skill.name).join("SKILL.md")
            );
            assert!(Path::new(&skill.path).is_file());
        }
    }
    test.client
        .post(format!("{url}/trash"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    super::super::cleanup::cleanup_at(&test.app, 1, i64::MAX).await;
    assert!(!files.join(id).exists());
    assert_eq!(files.read_dir().unwrap().count(), 1);
    test.stop().await;
}

#[tokio::test]
async fn work_prompt_skills_hooks_and_code_compatibility() {
    let model = Arc::new(chat_sessions::ChatModel::default());
    let hooks: BTreeMap<_, _> = [
        "SessionStart",
        "UserPromptSubmit",
        "PreToolUse",
        "PostToolUse",
        "Stop",
        "SessionEnd",
    ]
    .into_iter()
    .map(|event| {
        (
            event,
            json!([{"hooks":[{"type":"command","command":"echo ran >> hook-log"}]}]),
        )
    })
    .collect();
    let test = Harness::with_options(
        model.clone(),
        CoreOptions {
            sandbox: true,
            hooks: serde_json::from_value(json!(hooks)).unwrap(),
            ..Default::default()
        },
    )
    .await;
    let cwd = test.root.path().join("office");
    let home = test.root.path().join("home");
    for (dir, name) in [(&cwd, "docx"), (&home, "pptx")] {
        let skill = dir.join(".agents/skills").join(name);
        fs::create_dir_all(&skill).unwrap();
        fs::write(
            skill.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: User {name}\n---\nUser's skill."),
        )
        .unwrap();
    }
    fs::write(cwd.join("AGENTS.md"), "Office folder instructions").unwrap();
    fs::write(
        test.app.home.join("AGENTS.md"),
        "Global engineering instructions",
    )
    .unwrap();
    test.client
        .post("http://localhost/v1/folderTrust")
        .json(&json!({"cwd":cwd}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let mut tool_lists = Vec::new();
    for work in [true, false] {
        let mut params = json!({"cwd":cwd,"model":"","approvalPolicy":"allowAll","clientName":"test","env":{"HOME":home,"CANTER_HOME":test.app.home}});
        if work {
            params["kind"] = json!("work");
        }
        let created: SessionCreateResponse = test
            .client
            .post("http://localhost/v1/sessions")
            .json(&params)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            created.session.settings.approval_policy,
            PermissionMode::AllowAll
        );
        assert_eq!(created.session.settings.restricted_mode, Some(false));
        let url = format!("http://localhost/v1/sessions/{}", created.session.id);
        let skills: SkillListResponse = test
            .client
            .get(format!("{url}/skills"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let names: Vec<_> = skills
            .data
            .iter()
            .map(|skill| skill.name.as_str())
            .collect();
        assert_eq!(
            names,
            if work {
                vec!["docx", "pptx", "xlsx"]
            } else {
                vec!["docx", "pptx"]
            }
        );
        assert_eq!(skills.data[0].source, SkillSource::Project);
        assert_eq!(skills.data[1].source, SkillSource::Global);
        let skill = skills.data.last().unwrap();
        if work {
            assert_eq!(skill.source, SkillSource::Bundled);
        }
        let calls = [ToolCall {
            id: "read-skill".into(),
            name: "read".into(),
            arguments: json!({"path":skill.path}).to_string(),
        }];
        test.client.post(format!("{url}/input")).json(&json!({"input":[{"type":"text","text":serde_json::to_string(&calls).unwrap()}],"clientName":"test"}))
            .send().await.unwrap().error_for_status().unwrap();
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let snap = test.read(&url).await.session;
                if snap.status == SessionStatus::Idle && !snap.turns.is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        test.client
            .delete(&url)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        assert_eq!(cwd.join("hook-log").exists(), !work);
        let requests = std::mem::take(&mut *model.0.lock().unwrap());
        let first = &requests[0];
        let Some(Message::System { text }) = first.messages.first() else {
            panic!("missing system prompt")
        };
        assert!(text.contains("Office folder instructions"));
        assert!(
            text.contains("Working directory:")
                && text.contains("Session opened:")
                && text.contains("Platform:")
        );
        assert_eq!(text.contains("Global engineering instructions"), !work);
        assert_eq!(text.contains("You are canter, a coding agent"), !work);
        assert_eq!(
            text.contains(include_str!("../../canter-core/src/prompt/work.txt").trim_end()),
            work
        );
        assert!(text.contains(&skill.path));
        assert!(requests.last().unwrap().messages.iter().any(|message| matches!(message, Message::ToolResult {text, ..} if text.contains(if work {"name: xlsx"} else {"User's skill."}))));
        tool_lists.push(serde_json::to_value(&first.tools).unwrap());
        assert!(Path::new(&skill.path).is_file());
    }
    assert_eq!(tool_lists[0], tool_lists[1]);
    test.stop().await;
}
