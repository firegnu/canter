use axum::{Json, Router, routing::post};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    fs,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, Command},
};

const WAIT: Duration = Duration::from_secs(20);
#[path = "support/process_pid.rs"]
mod process_pid;
#[path = "../../canter-core/tests/support/transcript.rs"]
mod transcript;

#[tokio::test]
async fn exec_uses_model_default_and_reports_reasoning_reset_when_switching() {
    let world = World::new(vec![reply("First."), reply("Again.")], false).await;
    let path = world.root.path().join("state/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    config["providers"] = json!({"configured":{
        "base_url":config["base_url"],"api_key":"test-only",
        "models":{"solver":{"context_window":200000,
            "supported_reasoning_efforts":["medium","high","xhigh"],
            "default_reasoning_effort":"medium"}}
    }});
    fs::write(path, config.to_string()).unwrap();
    let client = world.client().await;
    tokio::time::timeout(WAIT, async {
        while !client
            .list_models()
            .await
            .unwrap()
            .data
            .iter()
            .any(|model| model.id == "configured/solver")
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let output = world
        .cli(&["exec", "-m", "configured/solver", "hello"], "")
        .await;
    assert!(output.status.success(), "{output:?}");
    let session = client.list_sessions().await.unwrap().remove(0);
    assert_eq!(
        client
            .read_session(&session.id)
            .await
            .unwrap()
            .session
            .settings
            .reasoning_effort,
        canter_protocol::ReasoningEffort::Medium
    );
    let output = world
        .cli(
            &["exec", "--resume", &session.id, "-m", "fake", "again"],
            "",
        )
        .await;
    assert!(output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("Thinking effort changed from medium to high for fake.")
    );
    assert_eq!(
        client
            .read_session(&session.id)
            .await
            .unwrap()
            .session
            .settings
            .reasoning_effort,
        canter_protocol::ReasoningEffort::High
    );
    assert_eq!(
        world.requests.lock().unwrap()[0]["reasoning_effort"],
        "medium"
    );
    assert_eq!(
        world.requests.lock().unwrap()[1]["reasoning_effort"],
        "high"
    );
    world.stop().await;
}

#[tokio::test]
async fn exec_stops_compaction_spin_with_a_reason_and_the_existing_interrupt_hook() {
    for json_output in [false, true] {
        let mut replies = Vec::new();
        for _ in 0..3 {
            let mut read = call("read", json!({"path":"note.txt"}));
            read["usage"] =
                json!({"prompt_tokens":41_000,"completion_tokens":1,"total_tokens":41_001});
            replies.extend([read, reply("Summary.")]);
        }
        replies.push(reply("Continued."));
        let world = World::configured(replies, false, json!({
            "auto_compact_tokens":40_000,
            "hooks":{"Interrupt":[{"hooks":[{"type":"command","command":"printf interrupted > interrupted.txt"}]}]}
        })).await;
        fs::write(world.root.path().join("project/note.txt"), "File facts.").unwrap();
        let client = world.client().await;
        client
            .trust_folder(world.root.path().join("project").to_str().unwrap())
            .await
            .unwrap();
        let args = if json_output {
            vec!["exec", "--json", "Inspect."]
        } else {
            vec!["exec", "Inspect."]
        };
        let output = world.cli(&args, "").await;
        assert_eq!(output.status.code(), Some(130), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stderr).contains("Stopped: context was compacted 3 times in a row with no file edits or completed plan steps."));
        assert_eq!(world.requests.lock().unwrap().len(), 6);
        if json_output {
            let lines: Vec<Value> = String::from_utf8(output.stdout)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(lines.last().unwrap()["outcome"], "interrupted");
            assert!(lines.iter().any(|line| {
                line["type"] == "warning"
                    && line["message"]
                        .as_str()
                        .is_some_and(|text| text.starts_with("Stopped: context was compacted"))
            }));
        }
        tokio::time::timeout(WAIT, async {
            while !world.root.path().join("project/interrupted.txt").exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        let session = client.list_sessions().await.unwrap().remove(0);
        assert_eq!(
            client
                .read_session(&session.id)
                .await
                .unwrap()
                .session
                .turns
                .last()
                .unwrap()
                .status,
            canter_protocol::TurnStatus::Interrupted
        );
        let continued = world
            .cli(&["exec", "--resume", &session.id, "Continue."], "")
            .await;
        assert!(continued.status.success(), "{continued:?}");
        assert_eq!(String::from_utf8_lossy(&continued.stdout), "Continued.\n");
        world.stop().await;
    }
}

#[tokio::test]
async fn exec_completion_emits_client_exit_and_resume_starts_a_new_pair() {
    let world = World::configured(vec![reply("First."), reply("Again.")], false,
        json!({"hooks":{
            "SessionStart":[{"hooks":[{"type":"command","command":"input=$(cat); printf '%s\\n' \"$input\" >> starts.jsonl"}]}],
            "SessionEnd":[{"hooks":[{"type":"command","command":"input=$(cat); printf '%s\\n' \"$input\" >> ends.jsonl"}]}]
        }})).await;
    let client = world.client().await;
    client
        .trust_folder(world.root.path().join("project").to_str().unwrap())
        .await
        .unwrap();
    let output = world.cli(&["exec", "hello"], "").await;
    assert!(output.status.success(), "{output:?}");
    let id = client.list_sessions().await.unwrap()[0].id.clone();
    for count in [1, 2] {
        if count == 2 {
            let output = world.cli(&["exec", "--resume", &id, "again"], "").await;
            assert!(output.status.success(), "{output:?}");
        }
        let ended = tokio::time::timeout(WAIT, async {
            loop {
                let values: Vec<Value> =
                    fs::read_to_string(world.root.path().join("project/ends.jsonl"))
                        .unwrap_or_default()
                        .lines()
                        .filter_map(|line| serde_json::from_str(line).ok())
                        .collect();
                if values.len() >= count {
                    break values;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("exec must detach its event stream after completion");
        assert_eq!(ended.len(), count);
        assert_eq!(ended[count - 1]["reason"], "client_exit");
        assert_eq!(
            client.read_session(&id).await.unwrap().session.status,
            canter_protocol::SessionStatus::Idle
        );
    }
    let starts: Vec<Value> = fs::read_to_string(world.root.path().join("project/starts.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(starts.len(), 2);
    assert_eq!(starts[0]["source"], "startup");
    assert_eq!(starts[1]["source"], "resume");
    world.stop().await;
}

#[tokio::test]
async fn exec_corrupt_folder_trust_warns_on_create_and_resume_without_exiting() {
    let world = World::new(vec![reply("First."), reply("Resumed.")], true).await;
    let path = world.root.path().join("state/trusted_folders.json");
    fs::write(&path, "[\"/tmp/a\", ]").unwrap();
    let first = world.cli(&["exec", "hello"], "").await;
    let session = world
        .client()
        .await
        .list_sessions()
        .await
        .unwrap()
        .remove(0);
    let resumed = world
        .cli(&["exec", "--resume", &session.id, "again"], "")
        .await;
    for output in [&first, &resumed] {
        assert!(output.status.success(), "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("Restricted mode: LSP and hooks are disabled."),
            "{stderr}"
        );
        assert!(stderr.contains(path.to_str().unwrap()), "{stderr}");
        assert!(stderr.contains("trailing comma"), "{stderr}");
    }
    world.stop().await;
}

#[tokio::test]
async fn exec_untrusted_folder_is_restricted_without_waiting_and_reports_it_on_stderr() {
    let world = World::new(
        vec![reply("Restricted answer."), reply("Trusted answer.")],
        true,
    )
    .await;
    let output = world.cli(&["exec", "hello"], "").await;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "Restricted answer.\n"
    );
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let client = world.client().await;
    let session = client.list_sessions().await.unwrap().remove(0);
    assert_eq!(
        client
            .read_session(&session.id)
            .await
            .unwrap()
            .session
            .settings
            .restricted_mode,
        Some(true)
    );
    assert!(
        !world
            .root
            .path()
            .join("state/trusted_folders.json")
            .exists()
    );
    client
        .trust_folder(world.root.path().join("project").to_str().unwrap())
        .await
        .unwrap();
    let trusted = world
        .cli(&["exec", "--resume", &session.id, "again"], "")
        .await;
    assert!(trusted.status.success(), "{trusted:?}");
    assert!(!String::from_utf8_lossy(&trusted.stderr).contains("Restricted mode"));
    world.stop().await;
    assert!(
        stderr.contains("Restricted mode: LSP and hooks are disabled."),
        "{stderr}"
    );
}

fn reply(text: &str) -> Value {
    json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}})
}
fn call(name: &str, arguments: Value) -> Value {
    json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"exec-call","type":"function","function":{"name":name,"arguments":arguments.to_string()}}]},"finish_reason":"tool_calls"}]})
}

struct World {
    root: tempfile::TempDir,
    server: Child,
    model: tokio::task::JoinHandle<()>,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl World {
    async fn new(replies: Vec<Value>, sandbox: bool) -> Self {
        Self::configured(replies, sandbox, json!({})).await
    }
    async fn configured(replies: Vec<Value>, sandbox: bool, extra: Value) -> Self {
        let root = tempfile::Builder::new()
            .prefix("canter-exec-")
            .tempdir_in("/tmp")
            .unwrap();
        for dir in ["home", "state", "project", "extra"] {
            fs::create_dir(root.path().join(dir)).unwrap();
        }
        let requests = Arc::new(Mutex::new(Vec::new()));
        let received = requests.clone();
        let replies = Arc::new(Mutex::new(VecDeque::from(replies)));
        let router = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(request): Json<Value>| {
                let received = received.clone();
                let replies = replies.clone();
                async move {
                    received.lock().unwrap().push(request);
                    let response = replies
                        .lock()
                        .unwrap()
                        .pop_front()
                        .expect("unexpected model request");
                    (
                        [("content-type", "text/event-stream")],
                        format!("data: {response}\n\ndata: [DONE]\n\n"),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = json!({"__test_session_environment":true,"base_url":format!("http://{}/v1",listener.local_addr().unwrap()),"model":"fake","models":["fake"],"api_key":"test-only","context_window":1048576,"sandbox":sandbox});
        config
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        fs::write(root.path().join("state/config.json"), config.to_string()).unwrap();
        let model = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let server = Self::command(root.path())
            .arg("serve")
            .stdout(Stdio::null())
            .stderr(fs::File::create(root.path().join("server.log")).unwrap())
            .spawn()
            .unwrap();
        let mut world = Self {
            root,
            server,
            model,
            requests,
        };
        tokio::time::timeout(WAIT, async {
            loop {
                if canter_server::discover(&world.root.path().join("state"))
                    .await
                    .ok()
                    .flatten()
                    .is_some()
                {
                    break;
                }
                assert!(
                    world.server.try_wait().unwrap().is_none(),
                    "{}",
                    fs::read_to_string(world.root.path().join("server.log")).unwrap()
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        world
    }
    fn command(root: &std::path::Path) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_canter"));
        command
            .env_clear()
            .env("HOME", root.join("home"))
            .env("CANTER_HOME", root.join("state"))
            .env("PATH", "/usr/bin:/bin")
            .current_dir(root.join("project"))
            .stdin(Stdio::null())
            .kill_on_drop(true);
        command
    }
    async fn cli(&self, args: &[&str], stdin: &str) -> std::process::Output {
        let mut child = Self::command(self.root.path())
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .await
            .unwrap();
        tokio::time::timeout(WAIT, child.wait_with_output())
            .await
            .expect("CLI must exit without interaction")
            .unwrap()
    }
    async fn client(&self) -> canter_tui::client::Client {
        let connection = canter_server::discover(&self.root.path().join("state"))
            .await
            .unwrap()
            .unwrap();
        canter_tui::client::Client::new(&connection.registration.socket_path).unwrap()
    }
    async fn stop(mut self) {
        self.server.kill().await.unwrap();
        self.server.wait().await.unwrap();
        self.model.abort();
        let _ = (&mut self.model).await;
    }
}
impl Drop for World {
    fn drop(&mut self) {
        self.model.abort();
    }
}

#[tokio::test]
async fn exec_announces_stdin_before_waiting_for_eof() {
    let world = World::new(vec![reply("Read task.")], true).await;
    let mut child = World::command(world.root.path())
        .args(["exec", "Task argument"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stderr = BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    tokio::time::timeout(WAIT, stderr.read_line(&mut line))
        .await
        .expect("stdin notice must precede EOF")
        .unwrap();
    assert_eq!(line, "Reading additional input from stdin...\n");
    assert!(world.requests.lock().unwrap().is_empty());
    stdin.write_all(b"Piped context").await.unwrap();
    drop(stdin);
    let output = tokio::time::timeout(WAIT, child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "Read task.\n");
    world.stop().await;
}

#[tokio::test]
async fn exec_reads_stdin_and_appends_piped_context() {
    for (args, expected) in [
        (vec!["exec"], "Task from stdin"),
        (vec!["exec", "-"], "Task from stdin"),
        (
            vec!["exec", "Task argument"],
            "Task argument\n\n<stdin>\nTask from stdin\n</stdin>",
        ),
    ] {
        let world = World::new(vec![reply("Read task.")], true).await;
        let output = world.cli(&args, "Task from stdin").await;
        assert!(output.status.success(), "{output:?}");
        {
            let requests = world.requests.lock().unwrap();
            let messages = requests[0]["messages"].as_array().unwrap();
            assert_eq!(messages.last().unwrap()["content"], expected);
        }
        world.stop().await;
    }
}

#[tokio::test]
async fn exec_runs_one_turn_prints_final_answer_and_keeps_the_session() {
    let mut world = World::new(
        vec![
            call(
                "write",
                json!({"path":"result.txt","content":"workspace write"}),
            ),
            call(
                "write",
                json!({"path":"../extra/result.txt","content":"additional directory write"}),
            ),
            reply("Finished the task."),
        ],
        true,
    )
    .await;
    // No server now: exec must use the normal automatic startup path.
    world.server.kill().await.unwrap();
    world.server.wait().await.unwrap();
    let output = world
        .cli(
            &[
                "exec",
                "--model",
                "fake",
                "--tag",
                "task=example",
                "--add-dir",
                "../extra",
                "Do the task",
            ],
            "",
        )
        .await;
    let registration = canter_server::discover(&world.root.path().join("state"))
        .await
        .unwrap()
        .unwrap()
        .registration;
    struct Daemon(nix::unistd::Pid);
    impl Drop for Daemon {
        fn drop(&mut self) {
            let _ = nix::sys::signal::kill(self.0, nix::sys::signal::Signal::SIGKILL);
        }
    }
    let daemon = Daemon(nix::unistd::Pid::from_raw(registration.pid as i32));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "Finished the task.\n"
    );
    let client = world.client().await;
    let sessions = client.list_sessions().await.unwrap();
    assert_eq!(sessions.len(), 1);
    let snapshot = client.read_session(&sessions[0].id).await.unwrap().session;
    assert_eq!(snapshot.turns.len(), 1);
    assert_eq!(
        snapshot.settings.approval_policy,
        canter_protocol::PermissionMode::AlwaysAsk
    );
    assert!(
        serde_json::to_value(&snapshot.settings)
            .unwrap()
            .get("nonInteractive")
            .is_none()
    );
    assert_eq!(snapshot.settings.tags["task"], "example");
    assert_eq!(snapshot.settings.additional_directories.len(), 1);
    let stats = world.cli(&["stats", &snapshot.id, "--json"], "").await;
    assert!(stats.status.success());
    assert_eq!(world.requests.lock().unwrap().len(), 3);
    assert_eq!(
        fs::read_to_string(world.root.path().join("project/result.txt")).unwrap(),
        "workspace write"
    );
    assert_eq!(
        fs::read_to_string(world.root.path().join("extra/result.txt")).unwrap(),
        "additional directory write"
    );
    nix::sys::signal::kill(daemon.0, nix::sys::signal::Signal::SIGTERM).unwrap();
    tokio::time::timeout(WAIT, async {
        while nix::sys::signal::kill(daemon.0, None) != Err(nix::errno::Errno::ESRCH) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    std::mem::forget(daemon);
}

#[tokio::test]
async fn exec_declines_approval_on_the_server_without_writing_outside_workspace() {
    for tool in [
        call(
            "write",
            json!({"path":"../outside.txt","content":"must not be written"}),
        ),
        call(
            "shell",
            json!({"command":"printf must-not-run > sandbox-request.txt","sandboxRequest":{"network":true},"justification":"Test the ordinary network approval path"}),
        ),
        call("read", json!({"path":"prompt.txt"})),
        call(
            "web_fetch",
            json!({"url":"http://127.0.0.1:9/ordinary-page"}),
        ),
    ] {
        let world = World::new(vec![tool, reply("Could not perform the action.")], true).await;
        fs::write(
            world.root.path().join("project/prompt.txt"),
            "synthetic protected content",
        )
        .unwrap();
        fs::write(
            world.root.path().join("state/rules.json"),
            json!({"fileRules":[{"pattern":"prompt.txt","decision":"prompt"}]}).to_string(),
        )
        .unwrap();
        let output = world.cli(&["exec", "Change a file"], "").await;
        assert_eq!(output.status.code(), Some(3), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stderr).contains("approval"));
        assert!(!world.root.path().join("outside.txt").exists());
        assert!(
            !world
                .root
                .path()
                .join("project/sandbox-request.txt")
                .exists()
        );
        {
            let requests = world.requests.lock().unwrap();
            assert_eq!(requests.len(), 2);
            assert!(
                requests[1]["messages"]
                    .to_string()
                    .contains("No one is available to approve")
            );
        }
        world.stop().await;
    }
}

#[tokio::test]
async fn exec_answers_questions_without_a_client_reply() {
    let world = World::new(vec![call("ask_user", json!({"question":"Which way?","options":[{"label":"A","description":"First"},{"label":"B","description":"Second"}]})), reply("Chose A.")], true).await;
    let output = world.cli(&["exec", "Make a choice"], "").await;
    assert!(output.status.success(), "{output:?}");
    assert!(
        world.requests.lock().unwrap()[1]["messages"]
            .to_string()
            .contains("No one is available. Use your own judgment and continue.")
    );
    world.stop().await;
}

#[tokio::test]
async fn exec_json_outputs_events_and_a_final_usage_cost_and_session_record() {
    let world = World::new(vec![reply("JSON result.")], true).await;
    let output = world.cli(&["exec", "--json", "Report results"], "").await;
    assert!(output.status.success(), "{output:?}");
    let events: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(events[0]["type"], "exec.started");
    assert!(
        events
            .iter()
            .any(|event| event["type"] == "item.completed"
                && event["item"]["text"] == "JSON result.")
    );
    assert!(
        events
            .iter()
            .any(|event| event["type"] == "telemetry.modelRequest"
                && event["settings"]["approvalPolicy"] == "askForExecution")
    );
    let result = events.last().unwrap();
    assert_eq!(result["type"], "exec.completed");
    assert_eq!(result["outcome"], "completed");
    assert_eq!(result["exitCode"], 0);
    assert_eq!(result["usage"]["inputTokens"], 10);
    assert_eq!(result["usage"]["outputTokens"], 5);
    assert_eq!(result["cost"]["unknown"], true);
    assert_eq!(result["sessionId"], events[0]["sessionId"]);
    assert!(result["turnId"].as_str().is_some());
    let invalid = world.cli(&["exec", "--json", "--invalid"], "").await;
    assert_eq!(invalid.status.code(), Some(1));
    let result: Value = serde_json::from_slice(&invalid.stdout).unwrap();
    assert_eq!(result["type"], "exec.completed");
    assert_eq!(result["outcome"], "error");
    assert!(result["sessionId"].is_null());
    world.stop().await;
}

#[tokio::test]
async fn exec_resumes_by_id_and_last_only_in_the_current_directory() {
    let world = World::new(
        vec![reply("First."), reply("Second."), reply("Third.")],
        true,
    )
    .await;
    assert!(
        world
            .cli(&["exec", "First task"], "")
            .await
            .status
            .success()
    );
    let client = world.client().await;
    let id = client.list_sessions().await.unwrap()[0].id.clone();
    let output = world
        .cli(&["exec", "--resume", &id, "Second task"], "")
        .await;
    assert!(output.status.success(), "{output:?}");
    let params = serde_json::from_value(json!({"cwd":world.root.path().join("extra"),"env":{},"model":"fake","approvalPolicy":"alwaysAsk","clientName":"test"})).unwrap();
    client.create_session(&params).await.unwrap();
    // A newer Work session in the same folder must not be continued by exec --last.
    let params = serde_json::from_value(json!({"kind":"work","cwd":world.root.path().join("project").canonicalize().unwrap(),"env":{},"model":"fake","clientName":"test"})).unwrap();
    client.create_session(&params).await.unwrap();
    let output = world.cli(&["exec", "--last", "Third task"], "").await;
    assert!(output.status.success(), "{output:?}");
    let snapshot = client.read_session(&id).await.unwrap().session;
    assert_eq!(snapshot.turns.len(), 3);
    assert_eq!(
        snapshot.turns[2].input,
        vec![canter_protocol::UserInput::Text {
            text: "Third task".into()
        }]
    );
    {
        let requests = world.requests.lock().unwrap();
        assert!(requests[2]["messages"].to_string().contains("First task"));
        assert!(requests[2]["messages"].to_string().contains("Second task"));
    }
    world.stop().await;
}

#[tokio::test]
async fn exec_rejects_old_servers_before_any_session_request() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let root = tempfile::Builder::new()
        .prefix("canter-exec-old-")
        .tempdir_in("/tmp")
        .unwrap();
    for dir in ["home", "state", "project"] {
        fs::create_dir(root.path().join(dir)).unwrap();
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    let old_feature = Arc::new(AtomicBool::new(false));
    let advertised = old_feature.clone();
    let router = Router::new().route("/v1/info", axum::routing::get(move || {
        let advertised = advertised.clone();
        async move {
            let mut info = json!({"serverVersion":canter_server::VERSION,"protocolVersion":1,"sessions":[]});
            if advertised.load(Ordering::SeqCst) {
                info["features"] = json!(["nonInteractive"]);
            }
            Json(info)
        }
    })).fallback(move || { observed.fetch_add(1,Ordering::SeqCst); async { axum::http::StatusCode::NOT_FOUND } });
    let socket = root.path().join("old.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let lock = fs::File::create(root.path().join("state/server.lock")).unwrap();
    lock.lock().unwrap();
    fs::write(
        root.path().join("state/server.json"),
        serde_json::to_vec(&canter_server::Registration {
            pid: std::process::id(),
            version: canter_server::VERSION.into(),
            protocol_version: 1,
            socket_path: socket,
            instance: "old-test".into(),
        })
        .unwrap(),
    )
    .unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    for advertise_old_setting in [false, true] {
        old_feature.store(advertise_old_setting, Ordering::SeqCst);
        for args in [
            vec!["exec", "--json", "Task"],
            vec!["exec", "--resume", "s1", "Task"],
            vec!["exec", "--last", "Task"],
        ] {
            let output = World::command(root.path())
                .args(args)
                .output()
                .await
                .unwrap();
            assert_eq!(output.status.code(), Some(1));
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("canter serve --replace"),
                "{output:?}"
            );
        }
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn exec_yolo_disables_configured_sandbox_for_create_resume_and_last() {
    for configured in [true, false] {
        let world = World::new(
            vec![
                call(
                    "shell",
                    json!({"command":"printf new > ../created-outside"}),
                ),
                reply("Created."),
                reply("Resumed ordinarily."),
                call(
                    "shell",
                    json!({"command":"printf resumed > ../resumed-outside"}),
                ),
                reply("Resumed with yolo."),
            ],
            configured,
        )
        .await;
        let output = world
            .cli(&["exec", "--yolo", "Write outside the project"], "")
            .await;
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            fs::read_to_string(world.root.path().join("created-outside")).unwrap(),
            "new"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("Sandbox is off (--yolo)"), "{stderr}");
        assert!(!stderr.contains("will be denied"), "{stderr}");
        let client = world.client().await;
        let id = client.list_sessions().await.unwrap()[0].id.clone();
        let snapshot = client.read_session(&id).await.unwrap().session;
        assert_eq!(snapshot.settings.sandbox_enabled, Some(false));
        assert_eq!(
            snapshot.settings.approval_policy,
            canter_protocol::PermissionMode::AlwaysAsk
        );
        let output = world
            .cli(&["exec", "--resume", &id, "Continue ordinarily"], "")
            .await;
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            client
                .read_session(&id)
                .await
                .unwrap()
                .session
                .settings
                .sandbox_enabled,
            Some(configured)
        );
        let output = world
            .cli(&["exec", "--yolo", "--last", "Write outside again"], "")
            .await;
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            fs::read_to_string(world.root.path().join("resumed-outside")).unwrap(),
            "resumed"
        );
        assert_eq!(
            client
                .read_session(&id)
                .await
                .unwrap()
                .session
                .settings
                .sandbox_enabled,
            Some(false)
        );
        world.stop().await;
    }
}

#[tokio::test]
async fn exec_respects_disabled_sandbox_and_yolo_while_preserving_forbidden_rules() {
    let shell = call("shell", json!({"command":"printf allowed > result.txt"}));
    let world = World::new(
        vec![
            shell.clone(),
            reply("Declined."),
            shell,
            reply("Written."),
            call("write", json!({"path":"blocked.txt","content":"forbidden"})),
            reply("Blocked."),
        ],
        false,
    )
    .await;
    let output = world.cli(&["exec", "Run a command"], "").await;
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(stderr.matches("Sandbox is off").count(), 1, "{stderr}");
    assert!(stderr.contains("--yolo"));
    assert!(!world.root.path().join("project/result.txt").exists());
    let output = world.cli(&["exec", "--yolo", "Run a command"], "").await;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        fs::read_to_string(world.root.path().join("project/result.txt")).unwrap(),
        "allowed"
    );
    fs::write(
        world.root.path().join("state/rules.json"),
        json!({"fileRules":[{"pattern":"blocked.txt","decision":"forbidden"}]}).to_string(),
    )
    .unwrap();
    let output = world
        .cli(&["exec", "--yolo", "Write a forbidden file"], "")
        .await;
    assert!(output.status.success(), "{output:?}");
    assert!(!world.root.path().join("project/blocked.txt").exists());
    world.stop().await;
}

#[tokio::test]
async fn exec_declines_plan_approval_and_keeps_plan_mode() {
    let world = World::new(
        vec![
            call("submit_plan", json!({"plan":"Implement the change."})),
            reply("Waiting for a person to approve."),
        ],
        true,
    )
    .await;
    let client = world.client().await;
    let params = serde_json::from_value(json!({"cwd":world.root.path().join("project"),"env":{},"model":"fake","approvalPolicy":"alwaysAsk","clientName":"test"})).unwrap();
    let id = client.create_session(&params).await.unwrap().session.id;
    client
        .update(
            &id,
            &canter_protocol::SessionUpdateParams {
                plan_mode: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let output = world
        .cli(&["exec", "--resume", &id, "Propose the plan"], "")
        .await;
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert!(
        client
            .read_session(&id)
            .await
            .unwrap()
            .session
            .settings
            .plan_mode
    );
    assert!(
        world.requests.lock().unwrap()[1]["messages"]
            .to_string()
            .contains("No one is available to approve")
    );
    world.stop().await;
}

#[tokio::test]
async fn exec_reports_final_model_failure_with_a_distinct_exit_code() {
    let failed = json!({"choices":[{"index":0,"delta":{},"finish_reason":"network_error"}]});
    let world = World::configured(vec![failed], true, json!({"model_max_retries":0})).await;
    let output = world.cli(&["exec", "--json", "Task"], "").await;
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let last: Value = serde_json::from_str(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .last()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(last["outcome"], "failed");
    assert!(
        last["error"]
            .as_str()
            .is_some_and(|error| !error.is_empty())
    );
    assert!(!output.stderr.is_empty());
    world.stop().await;
}

#[tokio::test]
async fn exec_reports_goal_budget_limit_after_the_same_turn_summary() {
    let world = World::configured(
        vec![
            call(
                "shell",
                json!({"command":"touch ready; while [ ! -e release ]; do /bin/sleep 0.05; done"}),
            ),
            reply("Initial step."),
            reply("Reached limit."),
            reply("Budget summary."),
        ],
        true,
        json!({"prices":{"fake":{"peak":{"cache_hit":0,"cache_miss":0,"output":1000000}}}}),
    )
    .await;
    let client = world.client().await;
    let params = serde_json::from_value(json!({"cwd":world.root.path().join("project"),"env":{"HOME":world.root.path().join("home"),"PATH":"/usr/bin:/bin"},"model":"fake","approvalPolicy":"alwaysAsk","clientName":"test"})).unwrap();
    let id = client.create_session(&params).await.unwrap().session.id;
    let policy = "askForExecution";
    client.send_input(&id, &serde_json::from_value(json!({"nonInteractive":true,"approvalPolicy":policy,"input":[{"type":"text","text":"Initial step"}],"clientName":"test"})).unwrap()).await.unwrap();
    tokio::time::timeout(WAIT, async {
        while !world.root.path().join("project/ready").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    client
        .goal(
            &id,
            &canter_tui::GoalCommand::Set(
                serde_json::from_value(json!({"objective":"Finish task","budgetUsd":10})).unwrap(),
            ),
        )
        .await
        .unwrap();
    fs::write(world.root.path().join("project/release"), "").unwrap();
    tokio::time::timeout(WAIT, async {
        loop {
            if client.read_session(&id).await.unwrap().session.status
                == canter_protocol::SessionStatus::Idle
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let output = world
        .cli(&["exec", "--resume", &id, "--json", "Continue task"], "")
        .await;
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    let last: Value = serde_json::from_str(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .last()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(last["outcome"], "budgetLimited");
    assert_eq!(last["cost"]["usd"], 10.0);
    let snapshot = client.read_session(&id).await.unwrap().session;
    assert_eq!(snapshot.turns.len(), 2);
    assert_eq!(
        snapshot.goal.unwrap().status,
        canter_protocol::GoalStatus::BudgetLimited
    );
    assert_eq!(world.requests.lock().unwrap().len(), 4);
    world.stop().await;
}

#[tokio::test]
async fn exec_ctrl_c_waits_for_the_turn_and_command_to_stop() {
    assert_signal_stops_turn(nix::sys::signal::Signal::SIGINT).await;
}

#[tokio::test]
async fn exec_termination_signals_wait_for_the_turn_and_command_to_stop() {
    for signal in [
        nix::sys::signal::Signal::SIGTERM,
        nix::sys::signal::Signal::SIGHUP,
    ] {
        assert_signal_stops_turn(signal).await;
    }
}

async fn assert_signal_stops_turn(signal: nix::sys::signal::Signal) {
    use nix::{sys::signal::kill, unistd::Pid};
    let world = World::new(
        vec![call(
            "shell",
            json!({"command":"echo $$ > command.pid; exec sleep 30"}),
        )],
        true,
    )
    .await;
    let child = World::command(world.root.path())
        .args(["exec", "--json", "Run a long command"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let command_pid = tokio::time::timeout(WAIT, async {
        loop {
            if let Some(pid) = fs::read_to_string(world.root.path().join("project/command.pid"))
                .ok()
                .and_then(|text| text.trim().parse::<i32>().ok())
            {
                break pid;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let command_pid = process_pid::host_pid(command_pid, &world.root.path().join("project"))
        .expect("the fixture's command is still running");
    kill(Pid::from_raw(child.id().unwrap() as i32), signal).unwrap();
    let output = tokio::time::timeout(WAIT, child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(output.status.code(), Some(130), "{output:?}");
    let client = world.client().await;
    let id = client.list_sessions().await.unwrap()[0].id.clone();
    let snapshot = client.read_session(&id).await.unwrap().session;
    assert_eq!(snapshot.status, canter_protocol::SessionStatus::Idle);
    assert_eq!(
        snapshot.turns[0].status,
        canter_protocol::TurnStatus::Interrupted
    );
    assert_eq!(
        kill(Pid::from_raw(command_pid), None),
        Err(nix::errno::Errno::ESRCH)
    );
    let result: Value = serde_json::from_str(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .last()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(result["outcome"], "interrupted");
    world.stop().await;
}

#[tokio::test]
async fn exec_reports_tools_and_retries_on_stderr_and_only_the_final_answer_on_stdout() {
    let failed = json!({"choices":[{"index":0,"delta":{"content":"Discarded partial answer."},"finish_reason":"network_error"}]});
    let world = World::configured(
        vec![
            failed,
            call("shell", json!({"command":"printf tool-output; exit 7"})),
            reply("Final answer."),
        ],
        true,
        json!({"model_max_retries":1}),
    )
    .await;
    let output = world.cli(&["exec", "Retry and run"], "").await;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "Final answer.\n");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Network error · retrying in 1s (1/1)"),
        "{stderr}"
    );
    assert!(stderr.contains("shell: printf tool-output"), "{stderr}");
    assert!(stderr.contains("Tool failed"), "{stderr}");
    let session = world
        .client()
        .await
        .list_sessions()
        .await
        .unwrap()
        .remove(0);
    let raw = transcript::read(world.root.path().join("state/sessions").join(session.id));
    let [start, done] = transcript::items(&raw, "commandExecution");
    assert_eq!(done["type"], "item.completed");
    assert_eq!(start["item"]["id"], done["item"]["id"]);
    assert_eq!(done["item"]["status"], "failed");
    assert_eq!(done["item"]["exitCode"], 7);
    assert_eq!(done["item"]["aggregatedOutput"], "tool-output");
    world.stop().await;
}

/// P2-201: `exec -m` takes `<provider>/<model>`; a model never configured
/// fails as before and says where to see the configured ones.
#[tokio::test]
async fn exec_model_takes_a_provider_and_an_unknown_one_points_to_model() {
    let world = World::new(vec![reply("From two.")], false).await;
    let path = world.root.path().join("state/config.json");
    let mut config: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    config["providers"] = json!({"two":{"base_url":config["base_url"],"api_key":"test-only-two",
        "models":{"small":{"context_window":100000}}}});
    fs::write(&path, config.to_string()).unwrap();
    let client = world.client().await;
    tokio::time::timeout(WAIT, async {
        while !client
            .list_models()
            .await
            .unwrap()
            .data
            .iter()
            .any(|model| model.id == "two/small")
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    client
        .trust_folder(world.root.path().join("project").to_str().unwrap())
        .await
        .unwrap();
    let output = world.cli(&["exec", "-m", "two/small", "hi"], "").await;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "From two.\n");
    assert_eq!(world.requests.lock().unwrap()[0]["model"], "small");
    let id = client.list_sessions().await.unwrap()[0].id.clone();
    assert_eq!(
        client
            .read_session(&id)
            .await
            .unwrap()
            .session
            .settings
            .model,
        "two/small"
    );
    for args in [
        vec!["exec", "-m", "nope/x", "hi"],
        vec!["exec", "--resume", &id, "-m", "nope/x", "hi"],
    ] {
        let output = world.cli(&args, "").await;
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("model is not in the configured model list")
                && stderr.contains(". Run /model to see configured models"),
            "{stderr}"
        );
    }
    assert_eq!(world.requests.lock().unwrap().len(), 1);
    world.stop().await;
}
