use super::*;
use canter_model::{Message, ToolCall};
use canter_tools::web_search::{WebSearch, deepseek::DeepSeek};
use std::{fs, path::Path, sync::Mutex};

#[derive(Default)]
pub(super) struct ChatModel(pub(super) Mutex<Vec<Request>>);

impl Model for ChatModel {
    fn stream(&self, request: Request, _: CancellationToken) -> ModelStream<'_> {
        let calls = match request.messages.last() {
            Some(Message::User { text }) => {
                serde_json::from_str::<Vec<ToolCall>>(text).unwrap_or_default()
            }
            _ => Vec::new(),
        };
        self.0.lock().unwrap().push(request);
        let finish = if calls.is_empty() {
            FinishReason::Stop
        } else {
            FinishReason::ToolCalls
        };
        Box::pin(futures_util::stream::iter(
            calls
                .into_iter()
                .map(ModelEvent::ToolCall)
                .chain([ModelEvent::Finished(finish)])
                .map(Ok),
        ))
    }
}

async fn create_chat(test: &Harness) -> SessionSnapshot {
    test.client.post("http://localhost/v1/sessions")
        .json(&json!({"kind":"chat","cwd":"/ignored","model":"","approvalPolicy":"allowAll","clientName":"test",
            "env":{"HOME":test.root.path(),"CANTER_HOME":test.app.home}}))
        .send().await.unwrap().error_for_status().unwrap().json::<SessionCreateResponse>().await.unwrap().session
}

#[tokio::test]
async fn chat_session_directory_kind_resume_fork_and_cleanup() {
    let test = Harness::new().await;
    let snapshot = create_chat(&test).await;
    let id = &snapshot.id;
    let cwd = Path::new(&snapshot.settings.cwd);
    assert_eq!(snapshot.kind, Some(SessionKind::Chat));
    assert_eq!(cwd, test.root.path().join("state-chats").join(id));
    assert_eq!(fs::read_dir(cwd).unwrap().count(), 0);
    assert_eq!(snapshot.settings.restricted_mode, Some(false));
    assert_eq!(snapshot.settings.model, "fake-model");
    assert!(!test.app.home.join("projects").exists());
    let info: InfoResponse = test
        .client
        .get("http://localhost/v1/info")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        info.features
            .unwrap()
            .iter()
            .any(|feature| feature == "chatSessions")
    );
    assert!(
        info.sessions
            .iter()
            .any(|session| session.id == *id && session.kind == SessionKind::Chat)
    );
    let url = format!("http://localhost/v1/sessions/{id}");
    test.client
        .delete(&url)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert!(cwd.is_dir());
    assert_eq!(test.read(&url).await.session.kind, Some(SessionKind::Chat));
    let reopened: SessionResumeResponse = test
        .client
        .post(format!("{url}/resume"))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(reopened.session.kind, Some(SessionKind::Chat));
    assert_eq!(reopened.session.settings.cwd, snapshot.settings.cwd);
    let fork: SessionCreateResponse = test
        .client
        .post(format!("{url}/fork"))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(fork.session.kind, Some(SessionKind::Chat));
    assert_ne!(fork.session.settings.cwd, snapshot.settings.cwd);
    test.client
        .post(format!("{url}/trash"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert!(cwd.is_dir());
    super::super::cleanup::cleanup_at(&test.app, 1, i64::MAX).await;
    assert!(!cwd.exists());
    assert!(Path::new(&fork.session.settings.cwd).is_dir());
    let bad = test.client.post("http://localhost/v1/sessions").json(&json!({"kind":"unknown","cwd":test.root.path(),"model":"","approvalPolicy":"allowAll","clientName":"test"})).send().await.unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    assert!(
        bad.json::<ErrorResponse>()
            .await
            .unwrap()
            .message
            .contains("kind")
    );
    let code_url = test.create().await;
    let code = test.read(&code_url).await.session;
    assert_eq!(code.kind, Some(SessionKind::Code));
    assert_eq!(Path::new(&code.settings.cwd), test.root.path());
    test.stop().await;
}

#[tokio::test]
async fn chat_session_limits_prompt_hooks_tools_and_file_access() {
    let model = Arc::new(ChatModel::default());
    let hooks = [
        "SessionStart",
        "UserPromptSubmit",
        "PreToolUse",
        "PostToolUse",
        "Stop",
        "SessionEnd",
    ]
    .map(|event| {
        (
            event,
            json!([{"hooks":[{"type":"command","command":"echo hook >> hook-ran"}]}]),
        )
    });
    let test = Harness::with_options(
        model.clone(),
        CoreOptions {
            sandbox: true,
            hooks: serde_json::from_value(json!(std::collections::BTreeMap::from(hooks))).unwrap(),
            web_search: Some(WebSearch::new(Arc::new(DeepSeek::new(
                String::new(),
                "http://127.0.0.1/unused".parse().unwrap(),
            )))),
            ..Default::default()
        },
    )
    .await;
    fs::write(test.app.home.join("AGENTS.md"), "global instruction marker").unwrap();
    let memory = test.app.home.join("memory");
    fs::create_dir(&memory).unwrap();
    fs::write(
        memory.join("prior.md"),
        "# Prior preference\nExisting memory marker\n",
    )
    .unwrap();
    let snapshot = create_chat(&test).await;
    let url = format!("http://localhost/v1/sessions/{}", snapshot.id);
    let file: SessionFile = test
        .client
        .post(format!("{url}/files?name=notes.txt"))
        .body("uploaded chat notes")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let side_effect = test.root.path().join("outside");
    let private = test.root.path().join("unattached.txt");
    fs::write(&private, "unattached content marker").unwrap();
    let note = memory.join("preference.md");
    let calls = [
        ("shell", json!({"command":"echo hello"})),
        ("write", json!({"path":side_effect,"content":"outside"})),
        ("read", json!({"path":file.path})),
        (
            "write",
            json!({"path":note,"content":"# Language\nAnswer in English\n"}),
        ),
        ("read", json!({"path":test.app.home.join("AGENTS.md")})),
        ("read", json!({"path":private})),
        ("write", json!({"path":file.path,"content":"replacement"})),
    ]
    .into_iter()
    .enumerate()
    .map(|(i, (name, args))| ToolCall {
        id: format!("call-{i}"),
        name: name.into(),
        arguments: args.to_string(),
    })
    .collect::<Vec<_>>();
    test.client.post(format!("{url}/input")).json(&json!({"input":[{"type":"text","text":serde_json::to_string(&calls).unwrap()}],"clientName":"test"})).send().await.unwrap().error_for_status().unwrap();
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
    {
        let requests = model.0.lock().unwrap();
        let first = &requests[0];
        let mut tools: Vec<_> = first.tools.iter().map(|tool| tool.name.as_str()).collect();
        tools.sort();
        assert_eq!(
            tools,
            [
                "ask_user",
                "edit",
                "read",
                "web_fetch",
                "web_search",
                "write"
            ]
        );
        let Some(Message::System { text }) = first.messages.first() else {
            panic!("missing system prompt")
        };
        assert!(text.contains(include_str!("../../canter-core/src/prompt/chat.txt").trim_end()));
        assert!(text.contains("Existing memory marker"));
        assert!(
            text.contains("Session opened: "),
            "chat prompt carries the opening date"
        );
        assert!(!text.contains("Working directory:"));
        for excluded in [
            "global instruction marker",
            "Project memories:",
            "coding agent",
            "<skills>",
            "Scratch directory:",
        ] {
            assert!(!text.contains(excluded), "{excluded}");
        }
        let results: std::collections::BTreeMap<_, _> = requests
            .last()
            .unwrap()
            .messages
            .iter()
            .filter_map(|message| match message {
                Message::ToolResult { tool_call_id, text } => {
                    Some((tool_call_id.as_str(), text.as_str()))
                }
                _ => None,
            })
            .collect();
        assert!(results["call-0"].contains("unavailable"));
        assert!(results["call-2"].contains("uploaded chat notes"));
        assert!(!results["call-4"].contains("global instruction marker"));
        assert!(results["call-5"].contains("Chat can read only"));
    }
    assert!(!side_effect.exists());
    assert_eq!(
        fs::read_to_string(&file.path).unwrap(),
        "uploaded chat notes"
    );
    assert_eq!(
        fs::read_to_string(note).unwrap(),
        "# Language\nAnswer in English\n"
    );
    assert!(!test.app.home.join("projects").exists());
    assert!(!Path::new(&snapshot.settings.cwd).join("hook-ran").exists());
    test.stop().await;
}
