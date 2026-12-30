//! The terminal client against a real `canter serve` and a fake model, going
//! through the same path as the `canter` command: argument parsing, finding
//! (or starting) the server, opening the session, the screen. Screens are
//! ratatui's TestBackend; each test has its own temporary state directory,
//! socket and working directories, and stops the servers it started by PID.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{Json, Router, extract::State, routing::post};
use canter::{Command, Context};
use canter_protocol::{
    Item, PermissionMode, SessionCloseReason, SessionSnapshot, SessionStatus, TurnStatus,
};
use canter_tui::client::Client;
use canter_tui::{ANSWER_GUARD_MS, FrameSync, InputSender, RunError, run_on};
use crossterm::event::{Event as TermEvent, KeyCode, KeyEvent, KeyModifiers};
use nix::errno::Errno;
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use ratatui::backend::{Backend, ClearType, TestBackend, WindowSize};
use ratatui::buffer::{Buffer, Cell};
use ratatui::layout::{Position, Size};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::process::Child;
use tokio::task::JoinHandle;
use unicode_width::UnicodeWidthStr;

const WIDTH: u16 = 100;
const HEIGHT: u16 = 30;
const WAIT: Duration = Duration::from_secs(20);
/// What the shell tool writes when it runs with a session's environment.
const WRITE_ENV: &str = r#"printf '%s' "$CANTER_TEST_ENV" > env.txt"#;

#[path = "support/process_pid.rs"]
mod process_pid;
#[path = "tui/schedules.rs"]
mod schedules;
#[path = "../../canter-core/tests/support/transcript.rs"]
mod transcript;
#[path = "support/yolo.rs"]
mod yolo;

#[tokio::test]
async fn folder_trust_prompt_restricts_then_trusts_on_resume_and_covers_subfolders() {
    let mut world = World::new(vec![text_reply("Restricted still works.")]).await;
    assert!(
        std::process::Command::new("/usr/bin/git")
            .args(["init", "--quiet"])
            .arg(world.path("work"))
            .status()
            .unwrap()
            .success()
    );
    fs::create_dir(world.path("work/subfolder")).unwrap();
    world.start_server().await;
    let terminal =
        Terminal::start_with_trust(&[], world.context("trust-test", &world.path("work")), false)
            .await;
    terminal.wait_for("Trust this folder?").await;
    terminal.wait_for("Open restricted").await;
    read_the_box().await;
    let client = Client::new(&world.path("state/server.sock")).unwrap();
    assert!(client.list_sessions().await.unwrap().is_empty());
    terminal.press(KeyCode::Down).await;
    terminal.press(KeyCode::Enter).await;
    terminal
        .wait_for("Restricted mode: LSP and hooks are disabled.")
        .await;
    terminal.type_line("hello").await;
    terminal.wait_for("Restricted still works.").await;
    terminal.wait_idle().await;
    let id = terminal.quit().await;
    assert_eq!(
        world.snapshot(&id).await.settings.restricted_mode,
        Some(true)
    );
    assert!(!world.path("state/trusted_folders.json").exists());
    // A saved session is not itself evidence of trust, even across server restarts.
    world.stop_server(Signal::SIGTERM).await;
    world.start_server().await;
    let terminal = Terminal::start_with_trust(
        &["-r", &id],
        world.context("trust-resume", &world.path("work")),
        false,
    )
    .await;
    terminal.wait_for("Trust this folder?").await;
    read_the_box().await;
    terminal.press(KeyCode::Enter).await;
    terminal.wait_for("Always ask").await;
    terminal.wait_idle().await;
    assert_eq!(
        world.snapshot(&id).await.settings.restricted_mode,
        Some(false)
    );
    terminal.quit().await;
    let terminal = Terminal::start_with_trust(
        &[],
        world.context("trust-subfolder", &world.path("work/subfolder")),
        false,
    )
    .await;
    terminal.wait_for("Always ask").await;
    terminal.wait_idle().await;
    assert!(!terminal.screen().contains("Trust this folder?"));
    terminal.quit().await;
    world.stop_server(Signal::SIGTERM).await;
}

#[tokio::test]
async fn folder_trust_corrupt_record_opens_terminal_restricted_with_warning() {
    let mut world = World::new(Vec::new()).await;
    world.start_server().await;
    let path = world.path("state/trusted_folders.json");
    fs::write(&path, "[\"/tmp/a\", ]").unwrap();
    let terminal = Terminal::start_with_trust(
        &[],
        world.context("corrupt-trust", &world.path("work")),
        false,
    )
    .await;
    terminal
        .wait_for("Restricted mode: LSP and hooks are disabled.")
        .await;
    terminal
        .wait_until("trailing comma", |terminal| {
            terminal
                .screen()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .contains("trailing comma")
        })
        .await;
    assert!(terminal.screen().contains(path.to_str().unwrap()));
    assert!(!terminal.screen().contains("Trust this folder?"));
    let id = terminal.quit().await;
    assert_eq!(
        world.snapshot(&id).await.settings.restricted_mode,
        Some(true)
    );
    world.stop_server(Signal::SIGTERM).await;
}

#[tokio::test]
async fn folder_trust_deleted_directory_resumes_via_cli_and_slash_restricted() {
    let mut world = World::new(vec![text_reply("Saved conversation.")]).await;
    fs::create_dir(world.path("deleted-worktree")).unwrap();
    world.start_server().await;
    let terminal = Terminal::start(
        &["Save this session"],
        world.context("deleted-trust", &world.path("deleted-worktree")),
    )
    .await;
    terminal.wait_for("Saved conversation.").await;
    terminal.wait_idle().await;
    let id = terminal.quit().await;
    fs::remove_dir_all(world.path("deleted-worktree")).unwrap();
    // Reopen from disk as well as the already-open session used by /resume.
    world.stop_server(Signal::SIGTERM).await;
    world.start_server().await;
    let terminal = Terminal::start_with_trust(
        &["-r", &id],
        world.context("deleted-resume", &world.path("home")),
        false,
    )
    .await;
    terminal
        .wait_for("Restricted mode: LSP and hooks are disabled.")
        .await;
    terminal.wait_for("Directory does not exist").await;
    terminal.wait_for("Saved conversation.").await;
    assert_eq!(terminal.quit().await, id);
    let terminal = Terminal::start(&[], world.context("slash-resume", &world.path("home"))).await;
    terminal.wait_idle().await;
    terminal.type_line("/resume").await;
    terminal.wait_for("Which session to resume?").await;
    terminal.press(KeyCode::Tab).await;
    terminal.press(KeyCode::Down).await;
    terminal.press(KeyCode::Enter).await;
    terminal.wait_for("Saved conversation.").await;
    terminal
        .wait_for("Restricted mode: LSP and hooks are disabled.")
        .await;
    terminal.wait_for("Directory does not exist").await;
    assert_eq!(terminal.quit().await, id);
    world.stop_server(Signal::SIGTERM).await;
}

#[tokio::test]
async fn open_terminal_keeps_questions_and_permissions_after_exec_resume() {
    for yolo in [false, true] {
        let mut world = World::new(vec![
            text_reply("Initial answer."),
            ask_reply(),
            text_reply("Exec done."),
            ask_reply(),
            shell_reply(WRITE_ENV),
            text_reply("Interactive done."),
        ])
        .await;
        world.start_server().await;
        let terminal = world.open(&[], "already-open").await;
        terminal.type_line("Initial task").await;
        terminal.wait_for("Initial answer.").await;
        terminal.wait_idle().await;
        let id = world.only_session().await;
        assert_eq!(
            world.snapshot(&id).await.settings.approval_policy,
            PermissionMode::AlwaysAsk
        );
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_canter"));
        command.args(["exec", "--resume", &id, "Exec task"]);
        if yolo {
            command.arg("--yolo");
        }
        let output = tokio::time::timeout(
            WAIT,
            command
                .env_clear()
                .env("HOME", world.path("home"))
                .env("CANTER_HOME", world.path("state"))
                .current_dir(world.path("work"))
                .stdin(std::process::Stdio::null())
                .kill_on_drop(true)
                .output(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(output.status.success(), "{output:?}");
        terminal.wait_for("Exec done.").await;
        terminal.wait_idle().await;
        read_the_box().await;
        terminal.type_line("Ask me and run a command.").await;
        terminal.wait_for("─ Question").await;
        read_the_box().await;
        terminal.press(KeyCode::Char('2')).await;
        terminal.wait_for("Run this command?").await;
        assert!(!world.path("work/env.txt").exists());
        read_the_box().await;
        terminal.press(KeyCode::Enter).await;
        terminal.wait_for("Interactive done.").await;
        terminal.wait_idle().await;
        assert_eq!(
            world.snapshot(&id).await.settings.approval_policy,
            PermissionMode::AlwaysAsk
        );
        terminal.quit().await;
        world.stop_server(Signal::SIGTERM).await;
    }
}

#[tokio::test]
async fn terminal_can_open_and_interrupt_a_running_exec_turn() {
    let mut world = World::new(vec![shell_reply(
        "echo $$ > command.pid; exec /bin/sleep 30",
    )])
    .await;
    world.start_server().await;
    let child = tokio::process::Command::new(env!("CARGO_BIN_EXE_canter"))
        .args(["exec", "Long task"])
        .env_clear()
        .env("HOME", world.path("home"))
        .env("CANTER_HOME", world.path("state"))
        .current_dir(world.path("work"))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let pid = tokio::time::timeout(WAIT, async {
        loop {
            if let Some(pid) = fs::read_to_string(world.path("work/command.pid"))
                .ok()
                .and_then(|text| text.trim().parse::<i32>().ok())
            {
                break pid;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let pid = process_pid::host_pid(pid, &world.path("work"))
        .expect("the fixture's command is still running");
    let id = world.only_session().await;
    let terminal = world.open(&["-r", &id], "watch-exec").await;
    terminal.wait_for("command.pid").await;
    terminal.press(KeyCode::Esc).await;
    terminal.wait_for("Turn interrupted").await;
    terminal.wait_idle().await;
    let output = tokio::time::timeout(WAIT, child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(output.status.code(), Some(130), "{output:?}");
    assert_eq!(world.snapshot(&id).await.status, SessionStatus::Idle);
    assert_eq!(kill(Pid::from_raw(pid), None), Err(Errno::ESRCH));
    terminal.quit().await;
    world.stop_server(Signal::SIGTERM).await;
}

#[tokio::test]
async fn interactive_resume_ignores_legacy_non_interactive_settings() {
    let mut world = World::new(vec![
        text_reply("Exec done."),
        shell_reply(WRITE_ENV),
        ask_reply(),
        text_reply("Interactive done."),
    ])
    .await;
    world.start_server().await;
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_canter"))
        .args(["exec", "Initial task"])
        .env_clear()
        .env("HOME", world.path("home"))
        .env("CANTER_HOME", world.path("state"))
        .current_dir(world.path("work"))
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let id = world.only_session().await;
    let client = Client::new(&world.path("state/server.sock")).unwrap();
    client
        .update(
            &id,
            &canter_protocol::SessionUpdateParams {
                approval_policy: Some(PermissionMode::AlwaysAsk),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    world.stop_server(Signal::SIGTERM).await;
    // Data from the first P2-30 implementation must not retain interaction mode.
    let path = world.path(&format!("state/sessions/{id}/events.jsonl"));
    let legacy: String = fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| {
            let mut event: Value = serde_json::from_str(line).unwrap();
            if let Some(settings) = event.get_mut("settings") {
                settings["nonInteractive"] = json!(true);
            }
            serde_json::to_string(&event).unwrap() + "\n"
        })
        .collect();
    fs::write(path, legacy).unwrap();
    world.start_server().await;
    let terminal = world.open(&["-r", &id], "interactive-resume").await;
    terminal.wait_idle().await;
    assert!(
        serde_json::to_value(world.snapshot(&id).await.settings)
            .unwrap()
            .get("nonInteractive")
            .is_none()
    );
    terminal
        .type_line("Continue with a command and a question.")
        .await;
    terminal.wait_for("Run this command?").await;
    assert!(!world.path("work/env.txt").exists());
    read_the_box().await;
    terminal.press(KeyCode::Enter).await;
    terminal.wait_for("Which storage should we use?").await;
    read_the_box().await;
    terminal.press(KeyCode::Char('2')).await;
    terminal.wait_for("Interactive done.").await;
    terminal.wait_idle().await;
    terminal.quit().await;
    assert!(world.path("work/env.txt").exists());
    world.stop_server(Signal::SIGTERM).await;
}

#[tokio::test]
async fn new_handoff_and_plan_inherit_directories_and_skip_deleted_ones() {
    for action in ["new", "handoff", "plan"] {
        for deleted in [false, true] {
            let plan = "# Change\n\nImplement and verify the change.";
            let proposal = format!(
                "data: {}\n\ndata: [DONE]\n\n",
                json!({"choices":[{"index":0,"delta":{"tool_calls":[{
                    "index":0,"id":"proposal","type":"function","function":{
                        "name":"submit_plan","arguments":json!({"plan":plan}).to_string()
                    }
                }]},"finish_reason":"tool_calls"}]})
            );
            let replies = if action == "plan" {
                vec![proposal, text_reply("Implementation ready.")]
            } else {
                vec![
                    text_reply("Original answer."),
                    text_reply("Continue the work."),
                ]
            };
            let mut world = World::new(replies).await;
            for dir in ["service-a", "removed", "service-b"] {
                fs::create_dir(world.path(dir)).unwrap();
            }
            world.start_server().await;
            let terminal = world
                .open(
                    &[
                        "--tag",
                        "task=inherit",
                        "--add-dir",
                        "../service-a",
                        "--add-dir",
                        "../removed",
                        "--add-dir",
                        "../service-b",
                    ],
                    "canter-tui inherited-directories",
                )
                .await;
            terminal.wait_for("Added directory:").await;
            terminal.wait_idle().await;
            let source = world.only_session().await;
            let original = world
                .snapshot(&source)
                .await
                .settings
                .additional_directories;
            assert_eq!(original.len(), 3);
            if deleted {
                fs::remove_dir(world.path("removed")).unwrap();
            }
            if action == "plan" {
                terminal.type_line("/plan").await;
                terminal
                    .wait_until("Plan status", |t| {
                        t.info().contains(" · Plan (then Always ask) ·")
                    })
                    .await;
                terminal.type_line("Plan this change.").await;
                terminal.wait_for("Implement this plan?").await;
                read_the_box().await;
                terminal.press(KeyCode::Char('2')).await;
                terminal.wait_for("Implementation ready.").await;
            } else {
                terminal.type_line("Original task.").await;
                terminal.wait_for("Original answer.").await;
                terminal.wait_idle().await;
                terminal.type_line(&format!("/{action}")).await;
                if action == "handoff" {
                    terminal
                        .wait_for("Edit the note and press Enter to send.")
                        .await;
                } else {
                    terminal
                        .wait_until("new session", |t| !t.screen().contains("Original task."))
                        .await;
                }
            }
            if deleted {
                terminal.wait_for("Skipped inherited directory").await;
                terminal
                    .wait_until("deleted directory and its rejection reason", |t| {
                        let text = t.screen().split_whitespace().collect::<Vec<_>>().join(" ");
                        text.contains("/removed\": No such file or directory")
                    })
                    .await;
            }
            if action == "handoff" {
                terminal
                    .press_with(KeyCode::Char('c'), KeyModifiers::CONTROL)
                    .await;
                terminal.frames_later(2).await;
            }
            terminal.wait_idle().await;
            let target = terminal.quit().await;
            let created = world.snapshot(&target).await;
            world.stop_server(Signal::SIGTERM).await;
            assert_ne!(target, source);
            assert_eq!(
                created.settings.tags.get("task").map(String::as_str),
                Some("inherit"),
                "{action}"
            );
            let expected = if deleted {
                vec![original[0].clone(), original[2].clone()]
            } else {
                original
            };
            assert_eq!(
                created.settings.additional_directories, expected,
                "{action}, deleted={deleted}"
            );
        }
    }
}

#[tokio::test]
async fn add_dir_cli_slash_resume_and_continue_share_persisted_directories() {
    let mut world = World::new(Vec::new()).await;
    for dir in [
        "service",
        "from-resume",
        "from-continue",
        "home/shared",
        "elsewhere",
    ] {
        fs::create_dir(world.path(dir)).unwrap();
    }
    fs::write(world.path("home/shared/visible-extra.rs"), "").unwrap();
    fs::write(world.path("ordinary-file"), "file").unwrap();
    world.start_server().await;
    let a = world
        .open(
            &[
                "--add-dir",
                "../service",
                "--add-dir",
                "../service/.",
                "--add-dir",
                ".",
            ],
            "canter-tui a",
        )
        .await;
    a.wait_for("Added directory:").await;
    a.wait_for("already covered").await;
    let id = world.only_session().await;
    assert_eq!(
        world
            .snapshot(&id)
            .await
            .settings
            .additional_directories
            .len(),
        1
    );
    let b = Terminal::start(
        &["--resume", &id, "--add-dir", "../from-resume"],
        world.context("canter-tui b", &world.path("elsewhere")),
    )
    .await;
    b.wait_for("Added directory:").await;
    a.type_line("/add-dir ~/shared").await;
    a.wait_for("/home/shared").await;
    for c in "@visible-extra".chars() {
        b.press(KeyCode::Char(c)).await;
    }
    b.wait_for("visible-extra.rs").await;
    b.press(KeyCode::Esc).await;
    b.press_with(KeyCode::Char('u'), KeyModifiers::CONTROL)
        .await;
    a.type_line("/add-dir ~/shared").await;
    a.wait_for("already covered").await;
    for (path, reason) in [
        ("../ordinary-file", "not a directory"),
        ("../missing", "No such file or directory"),
    ] {
        a.type_line(&format!("/add-dir {path}")).await;
        a.wait_for(reason).await;
    }
    assert_eq!(
        world
            .snapshot(&id)
            .await
            .settings
            .additional_directories
            .len(),
        3
    );
    assert_eq!(a.quit().await, id);
    assert_eq!(b.quit().await, id);
    let c = world
        .open(&["-c", "--add-dir", "../from-continue"], "canter-tui c")
        .await;
    c.wait_for("Added directory:").await;
    assert_eq!(c.quit().await, id);
    let expected = world.snapshot(&id).await.settings.additional_directories;
    assert_eq!(expected.len(), 4);
    world.stop_server(Signal::SIGTERM).await;
    world.start_server().await;
    let d = world.open(&["-c"], "canter-tui d").await;
    d.wait_idle().await;
    d.type_line("/resume").await;
    d.wait_for("Which session to resume?").await;
    d.press(KeyCode::Enter).await;
    d.wait_until("resumed session", |d| {
        !d.screen().contains("Which session to resume?")
    })
    .await;
    assert_eq!(
        world.snapshot(&id).await.settings.additional_directories,
        expected
    );
    assert_eq!(d.quit().await, id);
    assert!(world.requests.lock().unwrap().is_empty());
    world.stop_server(Signal::SIGTERM).await;
}

#[path = "support/session_file.rs"]
mod session_file;

#[path = "support/close_on_exit.rs"]
mod close_on_exit;
#[path = "support/statusline.rs"]
mod statusline;
#[path = "support/tags.rs"]
mod tags;

#[tokio::test]
async fn review_feature_is_advertised_by_the_server() {
    let mut world = World::new(Vec::new()).await;
    world.start_server().await;
    let info = Client::new(&world.path("state/server.sock"))
        .unwrap()
        .info()
        .await
        .unwrap();
    world.stop_server(Signal::SIGTERM).await;
    assert!(
        info.features
            .as_ref()
            .unwrap()
            .iter()
            .any(|feature| feature == "tags")
    );
    assert!(
        info.features
            .unwrap()
            .iter()
            .any(|feature| feature == "review")
    );
}

#[tokio::test]
async fn review_requires_the_running_servers_review_feature_before_sending() {
    use axum::{response::Sse, routing::get};
    use canter_tui::{Connected, Launch, Open, SocketConnector};
    for features in [None, Some(json!([])), Some(json!(["review"]))] {
        let root = tempfile::Builder::new()
            .prefix("review-feature-")
            .tempdir_in("/tmp")
            .unwrap();
        let home = root.path().join("home");
        let work = root.path().join("work");
        fs::create_dir(&home).unwrap();
        fs::create_dir(&work).unwrap();
        let env = BTreeMap::from([
            ("HOME".into(), home.display().to_string()),
            (
                "CANTER_HOME".into(),
                root.path().join("state").display().to_string(),
            ),
            ("PATH".into(), std::env::var("PATH").unwrap()),
            ("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()),
            ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
        ]);
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(&work)
                .env_clear()
                .envs(&env)
                .status()
                .unwrap()
                .success()
        );
        fs::write(work.join("new.txt"), "a change to review").unwrap();
        let mut snapshot = SessionSnapshot::empty("s1");
        snapshot.settings.cwd = work.display().to_string();
        snapshot.settings.model = "fake-model".into();
        snapshot.status = SessionStatus::Idle;
        let mut info = json!({"serverVersion":"old", "protocolVersion":1, "sessions":[]});
        let supported = features
            .as_ref()
            .is_some_and(|value| value == &json!(["review"]));
        let mut features = features
            .and_then(|value| value.as_array().cloned())
            .unwrap_or_default();
        features.push(json!("folderTrust"));
        features.push(json!("workspaceQueries"));
        info["features"] = json!(features);
        let saved = snapshot.clone();
        let received = Arc::new(Mutex::new(Vec::<Value>::new()));
        let requests = received.clone();
        let review_cwd = work.display().to_string();
        let review_env = env.clone();
        let app = Router::new()
            .route(
                "/v1/sessions/s1/workspace/summary",
                get(|| async { Json(json!({"branch":null,"changedLines":null})) }),
            )
            .route(
                "/v1/sessions/s1/workspace/review",
                get(
                    move |axum::extract::Query(params): axum::extract::Query<
                        canter_protocol::WorkspaceReviewParams,
                    >| {
                        let cwd = review_cwd.clone();
                        let env = review_env.clone();
                        async move {
                            Json(
                                canter_server::workspace_test_support::review(
                                    &cwd,
                                    &env,
                                    &params.target,
                                    &params.client_name,
                                )
                                .await
                                .unwrap(),
                            )
                        }
                    },
                ),
            )
            .route(
                "/v1/folderTrust",
                get(|| async { Json(json!({"path":"/fixture", "trusted":true})) }),
            )
            .route(
                "/v1/sessions/s1",
                get(move || {
                    let snapshot = saved.clone();
                    async move { Json(json!({"session":snapshot,"eventSeq":0})) }
                }),
            )
            .route(
                "/v1/info",
                get(move || {
                    let info = info.clone();
                    async move { Json(info) }
                }),
            )
            .route(
                "/v1/models",
                get(|| async { Json(json!({"data":[],"nextCursor":null})) }),
            )
            .route(
                "/v1/sessions/s1/resume",
                post(move || {
                    let snapshot = snapshot.clone();
                    async move { Json(json!({"session":snapshot,"eventSeq":0})) }
                }),
            )
            .route(
                "/v1/events",
                get(|| async {
                    Sse::new(futures_util::stream::pending::<
                        Result<axum::response::sse::Event, std::convert::Infallible>,
                    >())
                }),
            )
            .route(
                "/v1/sessions/s1/input",
                post(move |Json(input): Json<Value>| {
                    requests.lock().unwrap().push(input);
                    async { Json(json!({"eventSeq":1,"turnId":"t1"})) }
                }),
            );
        let socket = root.path().join("server.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async {
            axum::serve(listener, app).await.unwrap();
        });
        let (keys, input) = canter_tui::input();
        let frames = Frames::default();
        let backend = ratatui::Terminal::new(Screen {
            backend: Arc::new(Mutex::new(TestBackend::new(160, HEIGHT))),
            keys: keys.clone(),
            frames: frames.clone(),
        })
        .unwrap();
        let task = tokio::spawn(run_on(
            backend,
            input,
            Launch {
                kind: canter_protocol::SessionKind::Code,
                session_file: None,
                connected: Connected {
                    client: Client::new(&socket).unwrap(),
                    warning: None,
                    server: None,
                },
                connector: SocketConnector(socket),
                open: Open::Resume {
                    id: Some("s1".into()),
                    cwd: work.display().to_string(),
                    update: Default::default(),
                },
                env,
                home: Some(home.display().to_string()),
                client_name: "test".into(),
                version: canter::VERSION.to_owned(),
            },
        ));
        let terminal = Terminal { keys, frames, task };
        terminal.wait_for("Type a message").await;
        terminal.type_line("/review").await;
        const NOTICE: &str = "The running server cannot enforce read-only review; run canter serve --replace and try again";
        terminal
            .wait_until("review blocked or sent", |t| {
                t.screen().contains(NOTICE) || !received.lock().unwrap().is_empty()
            })
            .await;
        let screen = terminal.screen();
        terminal.quit().await;
        server.abort();
        let _ = server.await;
        let received = received.lock().unwrap();
        if supported {
            assert_eq!(received.len(), 1);
            assert_eq!(received[0]["review"], "Review: uncommitted changes");
        } else {
            assert!(
                received.is_empty(),
                "an unsupported server must receive no review input: {received:?}"
            );
            assert!(screen.contains(NOTICE), "{screen}");
        }
    }
}

/// One user's machine: a state directory with a config pointing at a fake
/// model, a home, a project directory, and maybe a running server.
struct World {
    root: TempDir,
    model: JoinHandle<()>,
    server: Option<Child>,
    requests: Arc<Mutex<Vec<Value>>>,
    replies: Arc<Mutex<VecDeque<String>>>,
}

impl World {
    /// `replies` are the fake model's answers, one per model request.
    async fn new(replies: Vec<String>) -> Self {
        // A short absolute path keeps the socket within macOS's length limit.
        let root = tempfile::Builder::new()
            .prefix("canter-tui-")
            .tempdir_in("/tmp")
            .unwrap();
        for dir in ["state", "home", "work"] {
            fs::create_dir(root.path().join(dir)).unwrap();
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let script = Arc::new(Mutex::new(VecDeque::from(replies)));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let app = Router::new()
            .route("/chat/completions", post(fake_model))
            .with_state((script.clone(), requests.clone()));
        let model = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let config = root.path().join("state/config.json");
        fs::write(
            &config,
            serde_json::to_vec(&json!({
                "__test_session_environment": true, "base_url": base_url, "model": "fake-model",
                "context_window": 1048576, "api_key": "test-only-canter-key",
                "prompt_suggestions": false, "sandbox": true
            }))
            .unwrap(),
        )
        .unwrap();
        fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
        Self {
            root,
            model,
            server: None,
            requests,
            replies: script,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    fn set_sandbox(&self, enabled: bool) {
        let path = self.path("state/config.json");
        let mut config: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        config["sandbox"] = json!(enabled);
        fs::write(path, serde_json::to_vec(&config).unwrap()).unwrap();
    }

    /// Starts `canter serve` the way a user would by hand.
    async fn start_server(&mut self) {
        let log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.path("server.log"))
            .unwrap();
        let child = tokio::process::Command::new(env!("CARGO_BIN_EXE_canter"))
            .arg("serve")
            .env_clear()
            .env("CANTER_HOME", self.path("state"))
            .env("HOME", self.path("home"))
            .current_dir(self.path("work"))
            .stdin(std::process::Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        self.server = Some(child);
        let state = self.path("state");
        tokio::time::timeout(WAIT, async {
            while !matches!(canter_server::discover(&state).await, Ok(Some(_))) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("server ready; log:\n{}", self.log()));
    }

    /// Stops the server this test started, by its PID.
    async fn stop_server(&mut self, signal: Signal) {
        let mut child = self.server.take().expect("a server this test started");
        kill(Pid::from_raw(child.id().unwrap() as i32), signal).unwrap();
        tokio::time::timeout(WAIT, child.wait())
            .await
            .expect("server exits")
            .unwrap();
    }

    fn log(&self) -> String {
        fs::read_to_string(self.path("server.log")).unwrap_or_default()
    }

    /// A terminal in `cwd`. Its environment holds a value the shell tool can
    /// write out, to see which terminal's environment a command ran with.
    fn context(&self, client_name: &str, cwd: &Path) -> Context {
        Context {
            server: None,
            state_dir: self.path("state"),
            executable: PathBuf::from(env!("CARGO_BIN_EXE_canter")),
            cwd: cwd.to_owned(),
            env: BTreeMap::from([
                ("HOME".to_owned(), self.path("home").display().to_string()),
                ("CANTER_TEST_ENV".to_owned(), env_value(client_name)),
            ]),
            client_name: client_name.to_owned(),
        }
    }

    /// Types `canter <args>` in a new terminal in the project directory.
    async fn open(&self, args: &[&str], client_name: &str) -> Terminal {
        Terminal::start(args, self.context(client_name, &self.path("work"))).await
    }

    async fn snapshot(&self, id: &str) -> SessionSnapshot {
        let client = Client::new(&self.path("state/server.sock")).unwrap();
        client.read_session(id).await.unwrap().session
    }

    /// Seed older/newer on-disk settings while this test's server is stopped.
    fn rewrite_settings(&self, id: &str, change: impl Fn(&mut Value)) {
        assert!(self.server.is_none());
        let path = self.path(&format!("state/sessions/{id}/events.jsonl"));
        let rewritten: String = fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(|line| {
                let mut event: Value = serde_json::from_str(line).unwrap();
                if let Some(settings) = event.get_mut("settings") {
                    change(settings);
                }
                serde_json::to_string(&event).unwrap() + "\n"
            })
            .collect();
        fs::write(path, rewritten).unwrap();
    }

    async fn only_session(&self) -> String {
        let client = Client::new(&self.path("state/server.sock")).unwrap();
        let sessions = client.list_sessions().await.unwrap();
        assert_eq!(sessions.len(), 1);
        sessions[0].id.clone()
    }

    /// Another client closes the session: `DELETE /v1/sessions/{id}`.
    async fn close_session(&self, id: &str) {
        let http = reqwest::Client::builder()
            .unix_socket(self.path("state/server.sock"))
            .build()
            .unwrap();
        let response = http
            .delete(format!("http://localhost/v1/sessions/{id}"))
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success(), "{response:?}");
    }
}

impl Drop for World {
    fn drop(&mut self) {
        self.model.abort();
    }
}

fn env_value(client_name: &str) -> String {
    format!("environment of {client_name}")
}

/// A terminal running the client, with a screen the test can look at.
struct Terminal {
    keys: InputSender,
    frames: Frames,
    task: JoinHandle<Result<Option<String>, RunError>>,
}

impl Terminal {
    async fn start(args: &[&str], context: Context) -> Self {
        Self::start_with_trust(args, context, true).await
    }

    async fn start_with_trust(args: &[&str], context: Context, trusted: bool) -> Self {
        let cwd = context.cwd.to_str().unwrap().to_owned();
        let Command::Chat(args) = canter::parse(args.iter().map(OsString::from)).unwrap() else {
            panic!("not a chat command");
        };
        let launch = canter::prepare(args, context).await.unwrap();
        // Existing interaction tests start in a trusted fixture; trust tests
        // exercise the actual first-open flow without this setup grant.
        if trusted {
            launch.connected.client.trust_folder(&cwd).await.unwrap();
        }
        Self::launch(launch)
    }

    fn launch(launch: canter_tui::Launch<impl canter_tui::Connector>) -> Self {
        let (keys, input) = canter_tui::input();
        let frames = Frames::default();
        let terminal = ratatui::Terminal::new(Screen {
            backend: Arc::new(Mutex::new(TestBackend::new(WIDTH, HEIGHT))),
            keys: keys.clone(),
            frames: frames.clone(),
        })
        .unwrap();
        let task = tokio::spawn(run_on(terminal, input, launch));
        Self { keys, frames, task }
    }

    /// Sends `key` while the first frame showing `text` is drawn, before that
    /// frame is on screen. Returns whether it has been sent.
    fn press_while_drawing(&self, text: &str, key: KeyCode) -> Arc<AtomicBool> {
        let sent = Arc::new(AtomicBool::new(false));
        *self.frames.trap.lock().unwrap() = Some(Trap {
            text: text.to_owned(),
            key: TermEvent::Key(KeyEvent::new(key, KeyModifiers::NONE)),
            sent: sent.clone(),
        });
        sent
    }

    /// Waits until the client has put `count` more frames on screen.
    async fn frames_later(&self, count: u64) {
        let target = self.frames.done.load(Ordering::SeqCst) + count;
        self.wait_until("frames", |terminal| {
            terminal.frames.done.load(Ordering::SeqCst) >= target
        })
        .await;
    }

    async fn press(&self, code: KeyCode) {
        self.press_with(code, KeyModifiers::NONE).await;
    }

    /// Like a user, presses a key on what the test has seen: first waits
    /// until the client counts the frames the test saw as on screen.
    async fn press_with(&self, code: KeyCode, modifiers: KeyModifiers) {
        let seen = self.frames.done.load(Ordering::SeqCst);
        self.wait_until("the frame to be on screen", |terminal| {
            terminal.keys.frames() >= seen
        })
        .await;
        self.keys
            .send(TermEvent::Key(KeyEvent::new(code, modifiers)));
    }

    async fn type_line(&self, text: &str) {
        for c in text.chars() {
            self.press(KeyCode::Char(c)).await;
        }
        self.press(KeyCode::Enter).await;
    }

    /// The screen as of the last frame on screen.
    fn screen(&self) -> String {
        self.frames.visible.lock().unwrap().clone()
    }

    /// The screen's status line: the row above the input or approval box.
    /// Before the first frame there is none.
    fn status(&self) -> String {
        let screen = self.screen();
        let lines: Vec<&str> = screen.lines().collect();
        let mut boxes = lines
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, line)| line.starts_with('╭'));
        let mut top = boxes.next().map(|(top, _)| top);
        // `/agents` and `/ps` open under the info rows (P2-240): the box
        // that ends on the last row; the input box is the one above it.
        if lines.last().is_some_and(|line| line.starts_with('╰')) {
            top = boxes.next().map(|(top, _)| top);
        }
        match top {
            Some(top) if top > 0 => lines[top - 1].trim().to_owned(),
            _ => "（还没画出来）".to_owned(),
        }
    }

    async fn wait_idle(&self) {
        self.wait_until("idle", |terminal| terminal.status().is_empty())
            .await;
    }

    async fn wait_until(&self, what: &str, done: impl Fn(&Self) -> bool) {
        let waited = tokio::time::timeout(WAIT, async {
            while !done(self) {
                assert!(!self.task.is_finished(), "the client stopped");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        if waited.is_err() {
            panic!("waited for {what}; the terminal shows:\n{}", self.screen());
        }
    }

    async fn wait_for(&self, text: &str) {
        self.wait_until(text, |terminal| terminal.screen().contains(text))
            .await;
    }

    /// Ctrl+C on an empty input quits; returns the session id the client had.
    async fn quit(self) -> String {
        self.press_with(KeyCode::Char('c'), KeyModifiers::CONTROL)
            .await;
        self.finished().await
    }

    /// Waits for the client to stop; returns the session id it had, the one
    /// `canter` prints how to resume.
    async fn finished(self) -> String {
        tokio::time::timeout(WAIT, self.task)
            .await
            .expect("client quits")
            .unwrap()
            .unwrap()
            .expect("a session was open")
    }

    /// The rows under the input box, joined by ` · `: model, thinking,
    /// permission mode and cost; context use and cache hits once there is
    /// usage; then directory and branch (P2-245).
    fn info(&self) -> String {
        let screen = self.screen();
        let lines: Vec<&str> = screen.lines().collect();
        let bottom = lines
            .iter()
            .rposition(|row| row.starts_with('╰'))
            .map_or(lines.len().saturating_sub(2), |at| at + 1);
        lines[bottom..]
            .iter()
            .map(|row| row.trim())
            .collect::<Vec<_>>()
            .join(" · ")
    }
}

/// The client draws on a TestBackend. Like a terminal with synchronized
/// output, a frame is on screen only once `end_frame` is done; the test sees
/// only frames on screen.
struct Screen {
    backend: Arc<Mutex<TestBackend>>,
    keys: InputSender,
    frames: Frames,
}

/// What is on screen, how many frames the client finished, and a key to send
/// while a frame is drawn.
#[derive(Clone, Default)]
struct Frames {
    visible: Arc<Mutex<String>>,
    done: Arc<AtomicU64>,
    trap: Arc<Mutex<Option<Trap>>>,
}

/// Send `key` while the frame showing `text` is drawn but not yet on screen.
struct Trap {
    text: String,
    key: TermEvent,
    sent: Arc<AtomicBool>,
}

impl FrameSync for Screen {
    fn end_frame(&mut self) -> Result<(), Self::Error> {
        let screen = rows(self.backend.lock().unwrap().buffer());
        let mut trap = self.frames.trap.lock().unwrap();
        if trap
            .as_ref()
            .is_some_and(|trap| screen.contains(&trap.text))
        {
            let trap = trap.take().unwrap();
            self.keys.send(trap.key);
            trap.sent.store(true, Ordering::SeqCst);
        }
        drop(trap);
        *self.frames.visible.lock().unwrap() = screen;
        self.frames.done.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

impl Backend for Screen {
    type Error = std::convert::Infallible;

    /// Like a terminal, a wide character also covers the cell after it.
    /// TestBackend alone would keep what was there, and ratatui, which
    /// counts on the terminal clearing it, never redraws that cell.
    fn draw<'a, I>(&mut self, content: I) -> Result<(), Self::Error>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        let mut backend = self.backend.lock().unwrap();
        let width = backend.size()?.width;
        let blank = Cell::default();
        for (x, y, cell) in content {
            backend.draw(std::iter::once((x, y, cell)))?;
            if cell.symbol().width() > 1 && x + 1 < width {
                backend.draw(std::iter::once((x + 1, y, &blank)))?;
            }
        }
        Ok(())
    }
    fn hide_cursor(&mut self) -> Result<(), Self::Error> {
        self.backend.lock().unwrap().hide_cursor()
    }
    fn show_cursor(&mut self) -> Result<(), Self::Error> {
        self.backend.lock().unwrap().show_cursor()
    }
    fn get_cursor_position(&mut self) -> Result<Position, Self::Error> {
        self.backend.lock().unwrap().get_cursor_position()
    }
    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> Result<(), Self::Error> {
        self.backend.lock().unwrap().set_cursor_position(position)
    }
    fn clear(&mut self) -> Result<(), Self::Error> {
        self.backend.lock().unwrap().clear()
    }
    fn clear_region(&mut self, clear_type: ClearType) -> Result<(), Self::Error> {
        self.backend.lock().unwrap().clear_region(clear_type)
    }
    fn size(&self) -> Result<Size, Self::Error> {
        self.backend.lock().unwrap().size()
    }
    fn window_size(&mut self) -> Result<WindowSize, Self::Error> {
        self.backend.lock().unwrap().window_size()
    }
    fn flush(&mut self) -> Result<(), Self::Error> {
        self.backend.lock().unwrap().flush()
    }
}

/// The buffer as text, one row per line, trailing spaces trimmed. Cells
/// hidden under a wide character are skipped.
fn rows(buffer: &Buffer) -> String {
    let mut out = String::new();
    for y in 0..buffer.area.height {
        let mut row = String::new();
        let mut x = 0;
        while x < buffer.area.width {
            let symbol = buffer[(x, y)].symbol();
            row.push_str(symbol);
            x += symbol.width().max(1) as u16;
        }
        out += row.trim_end();
        out.push('\n');
    }
    out
}

/// Like a user who reads an approval box before answering it: waits until
/// the box takes answers, ANSWER_GUARD_MS after it appeared.
async fn read_the_box() {
    tokio::time::sleep(Duration::from_millis(ANSWER_GUARD_MS as u64 + 200)).await;
}

type ModelScript = (Arc<Mutex<VecDeque<String>>>, Arc<Mutex<Vec<Value>>>);

async fn fake_model(
    State((script, requests)): State<ModelScript>,
    Json(body): Json<Value>,
) -> impl axum::response::IntoResponse {
    requests.lock().unwrap().push(body);
    let reply = script
        .lock()
        .unwrap()
        .pop_front()
        .expect("unexpected model request");
    use futures_util::StreamExt;
    let hold = reply.starts_with("hold:");
    let reply = reply.strip_prefix("hold:").unwrap_or(&reply).to_owned();
    let first = futures_util::stream::once(async move { Ok::<_, std::convert::Infallible>(reply) });
    let rest = futures_util::stream::pending().take(if hold { 1 } else { 0 });
    (
        [("content-type", "text/event-stream")],
        axum::body::Body::from_stream(first.chain(rest)),
    )
}

fn text_reply(text: &str) -> String {
    format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":"stop"}]})
    )
}

// A complete 1×1 PNG; the literal data URL independently checks unchanged bytes.
const PNG: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 4, 0,
    0, 0, 181, 28, 12, 2, 0, 0, 0, 11, 73, 68, 65, 84, 120, 218, 99, 100, 248, 15, 0, 1, 5, 1, 1,
    39, 24, 227, 102, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];
const PNG_URL: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

#[tokio::test]
async fn chat_uploads_and_reads_a_pdf_then_resumes_without_folder_trust() {
    let mut world = World::new(vec![text_reply("Received the attachment.")]).await;
    let pdf = world.path("work/notes.pdf");
    // A single text-only page, with a complete cross-reference table.
    fs::write(&pdf, concat!(
        "%PDF-1.4\n",
        "1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n",
        "2 0 obj\n<< /Type /Pages /Count 1 /Kids [3 0 R] >>\nendobj\n",
        "3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>\nendobj\n",
        "4 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n",
        "5 0 obj\n<< /Length 43 >>\nstream\nBT /F1 12 Tf 72 720 Td (Paper cranes) Tj ET\nendstream\nendobj\n",
        "xref\n0 6\n",
        "0000000000 65535 f\r\n",
        "0000000009 00000 n\r\n",
        "0000000058 00000 n\r\n",
        "0000000115 00000 n\r\n",
        "0000000241 00000 n\r\n",
        "0000000311 00000 n\r\n",
        "trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n404\n%%EOF\n",
    )).unwrap();
    world.start_server().await;
    let terminal =
        Terminal::start_with_trust(&["chat"], world.context("chat", &world.path("work")), false)
            .await;
    terminal.wait_for("fake-model").await;
    terminal
        .keys
        .send(TermEvent::Paste(pdf.to_string_lossy().into_owned()));
    terminal.press(KeyCode::Enter).await;
    terminal.wait_for("Received the attachment.").await;
    let id = world.only_session().await;
    let snapshot = world.snapshot(&id).await;
    let [canter_protocol::UserInput::Text { text }] = snapshot.turns[0].input.as_slice() else {
        panic!("missing attachment")
    };
    let path = text.strip_prefix("Attached files:\n").unwrap();
    assert!(Path::new(path).starts_with(world.path("state-uploads").join(&id)));
    let call = json!({"index":0,"id":"pdf","type":"function","function":{"name":"read","arguments":json!({"path":path}).to_string()}});
    let reply =
        json!({"choices":[{"index":0,"delta":{"tool_calls":[call]},"finish_reason":"tool_calls"}]});
    world.replies.lock().unwrap().extend([
        format!("data: {reply}\n\ndata: [DONE]\n\n"),
        text_reply("Finished reading."),
    ]);
    terminal.type_line("Read the file").await;
    terminal.wait_for("Finished reading.").await;
    assert!(
        world.requests.lock().unwrap().last().unwrap()["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["role"] == "tool"
                && message["content"].to_string().contains("Paper cranes"))
    );
    assert_eq!(terminal.quit().await, id);
    let another =
        Terminal::start_with_trust(&["chat"], world.context("chat", &world.path("work")), false)
            .await;
    another.wait_for("fake-model").await;
    another.type_line("/resume").await;
    another.wait_for("Which session to resume?").await;
    another.press(KeyCode::Down).await;
    another.press(KeyCode::Enter).await;
    another.wait_for("Finished reading.").await;
    another.type_line("/plan").await;
    another
        .wait_for("/plan is unavailable in chat sessions.")
        .await;
    another
        .press_with(KeyCode::Char('u'), KeyModifiers::CONTROL)
        .await;
    another.type_line("/new").await;
    another
        .wait_until("empty chat", |terminal| {
            let screen = terminal.screen();
            screen.contains("Type a message") && !screen.contains("Finished reading.")
        })
        .await;
    let new_id = another.quit().await;
    assert_ne!(new_id, id);
    assert_eq!(
        world.snapshot(&new_id).await.kind(),
        canter_protocol::SessionKind::Chat
    );
    world.stop_server(Signal::SIGTERM).await;
}

#[tokio::test]
async fn work_command_opens_and_keeps_a_work_session() {
    let mut world = World::new(vec![text_reply("Ready.")]).await;
    world.start_server().await;
    let terminal = world.open(&["work", "Summarize"], "office").await;
    terminal.wait_for("Ready.").await;
    terminal
        .wait_until("idle Work status", |term| term.status() == "work")
        .await;
    let id = world.only_session().await;
    let snapshot = world.snapshot(&id).await;
    assert_eq!(snapshot.kind(), canter_protocol::SessionKind::Work);
    assert_eq!(snapshot.settings.cwd, world.path("work").to_str().unwrap());
    assert_eq!(
        snapshot.settings.approval_policy,
        canter_protocol::PermissionMode::AutoReview
    );
    terminal.type_line("/new").await;
    terminal
        .wait_until("new Work session", |term| {
            term.screen().contains("Type a message") && !term.screen().contains("Ready.")
        })
        .await;
    let new_id = terminal.quit().await;
    assert_ne!(new_id, id);
    assert_eq!(
        world.snapshot(&new_id).await.kind(),
        canter_protocol::SessionKind::Work
    );
    world.stop_server(Signal::SIGTERM).await;
}

#[tokio::test]
async fn pasted_image_reaches_the_model_as_original_png() {
    let mut world = World::new(vec![text_reply("这是一张图片")]).await;
    let path = world.path("work/screenshot.png");
    fs::write(&path, PNG).unwrap();
    world.start_server().await;
    let terminal = world.open(&["-m", "deepseek-flash"], "image").await;
    terminal.wait_for("deepseek-flash").await;
    terminal
        .keys
        .send(TermEvent::Paste(format!("'{}'", path.display())));
    terminal.type_line("这是什么").await;
    terminal.wait_for("这是一张图片").await;
    terminal.wait_idle().await;
    let request = world.requests.lock().unwrap()[0].clone();
    let user = request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "user")
        .unwrap();
    assert_eq!(
        user["content"],
        json!([
            {"type":"image_url", "image_url":{"url":PNG_URL}},
            {"type":"text", "text":"这是什么"}
        ])
    );
    assert!(terminal.screen().contains("[Image #1 screenshot.png]"));
    let id = world.only_session().await;
    let snapshot = world.snapshot(&id).await;
    let canter_protocol::UserInput::LocalImage { path: saved, .. } = &snapshot.turns[0].input[0]
    else {
        panic!("image input persisted");
    };
    assert_eq!(Path::new(saved).file_name().unwrap(), saved.as_str());
    let saved = world.path(&format!("state/sessions/{id}")).join(saved);
    assert_eq!(fs::read(&saved).unwrap(), PNG);
    assert_eq!(
        fs::metadata(&saved).unwrap().permissions().mode() & 0o777,
        0o600
    );
    terminal.quit().await;
    world.stop_server(Signal::SIGTERM).await;
}

#[tokio::test]
async fn image_history_preserves_images_until_compaction_and_placeholders_after_restart() {
    let mut world = World::new(
        (1..=6)
            .map(|n| text_reply(&format!("image reply {n}")))
            .collect(),
    )
    .await;
    let path = world.path("work/screenshot.png");
    fs::write(&path, PNG).unwrap();
    world.start_server().await;
    let terminal = world.open(&["-m", "deepseek-flash"], "image").await;
    terminal.wait_for("deepseek-flash").await;
    terminal
        .keys
        .send(TermEvent::Paste(path.display().to_string()));
    terminal.type_line("这是什么").await;
    terminal.wait_for("image reply 1").await;
    terminal.wait_idle().await;
    fs::remove_file(&path).unwrap();
    terminal.type_line("继续").await;
    terminal.wait_for("image reply 2").await;
    terminal.wait_idle().await;
    terminal.type_line("/model deepseek-v4-pro").await;
    terminal
        .wait_until("pro selected", |t| {
            t.info().starts_with("◆ deepseek-v4-pro")
        })
        .await;
    terminal.type_line("继续文字").await;
    terminal.wait_for("image reply 3").await;
    terminal.wait_idle().await;
    terminal.type_line("/model deepseek-flash").await;
    terminal
        .wait_until("flash selected", |t| {
            t.info().starts_with("◆ deepseek-flash")
        })
        .await;
    terminal.type_line("再看图片").await;
    terminal.wait_for("image reply 4").await;
    terminal.wait_idle().await;
    terminal.type_line("/compact").await;
    terminal.wait_for("Context compacted").await;
    terminal.wait_idle().await;
    let id = terminal.quit().await;
    world.stop_server(Signal::SIGTERM).await;
    world.start_server().await;
    let terminal = world.open(&["--resume", &id], "image-reopened").await;
    terminal.wait_for("deepseek-flash").await;
    terminal.type_line("重开后再看").await;
    terminal.wait_for("image reply 6").await;
    terminal.wait_idle().await;
    let requests = world.requests.lock().unwrap().clone();
    for index in [0, 1, 3, 4] {
        assert!(
            requests[index]["messages"].to_string().contains(PNG_URL),
            "request {index} lost the image"
        );
    }
    assert!(!requests[2]["messages"].to_string().contains("data:image"));
    assert!(
        requests[2]["messages"]
            .to_string()
            .contains("[image omitted: screenshot.png]")
    );
    assert!(!requests[5]["messages"].to_string().contains("data:image"));
    assert!(
        requests[5]["messages"]
            .to_string()
            .contains("[image: screenshot.png]")
    );
    terminal.quit().await;
    world.stop_server(Signal::SIGTERM).await;
}

#[tokio::test]
async fn rejected_images_leave_the_whole_message_out_and_the_draft_can_be_retried() {
    let mut world = World::new(vec![text_reply("image accepted")]).await;
    let path = world.path("work/screenshot.png");
    fs::write(&path, PNG).unwrap();
    world.start_server().await;
    let terminal = world.open(&["-m", "deepseek-flash"], "image").await;
    terminal.wait_for("deepseek-flash").await;
    terminal
        .keys
        .send(TermEvent::Paste(path.display().to_string()));
    terminal.wait_for("[Image #1 screenshot.png]").await;
    let id = world.only_session().await;
    let before = world.snapshot(&id).await;
    let assert_no_images = || {
        assert!(
            fs::read_dir(world.path(&format!("state/sessions/{id}")))
                .unwrap()
                .all(|entry| !entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("image-"))
        )
    };
    fs::write(&path, b"not an image").unwrap();
    terminal.type_line("这是什么").await;
    terminal
        .wait_for("image must be JPEG, PNG, GIF or WebP")
        .await;
    assert!(
        terminal
            .screen()
            .contains("[Image #1 screenshot.png]这是什么")
    );
    assert_eq!(world.snapshot(&id).await, before);
    assert!(world.requests.lock().unwrap().is_empty());
    assert_no_images();

    fs::write(&path, PNG).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(8 * 1024 * 1024 + 1)
        .unwrap();
    terminal.press(KeyCode::Enter).await;
    terminal.wait_for("image exceeds the 8 MiB limit").await;
    assert_no_images();
    assert!(
        terminal
            .screen()
            .contains("[Image #1 screenshot.png]这是什么")
    );
    assert_eq!(world.snapshot(&id).await, before);

    fs::remove_file(&path).unwrap();
    terminal.press(KeyCode::Enter).await;
    terminal.wait_for("cannot read image file").await;
    assert_no_images();
    assert!(
        terminal
            .screen()
            .contains("[Image #1 screenshot.png]这是什么")
    );
    assert_eq!(world.snapshot(&id).await, before);

    fs::write(&path, PNG).unwrap();
    terminal.press(KeyCode::Enter).await;
    terminal.wait_for("image accepted").await;
    terminal.wait_idle().await;
    assert!(
        world.requests.lock().unwrap()[0]["messages"]
            .to_string()
            .contains(PNG_URL)
    );
    terminal.quit().await;
    world.stop_server(Signal::SIGTERM).await;
}

#[tokio::test]
async fn configured_image_models_control_attachments_and_history_fallback() {
    let mut world = World::new(vec![
        text_reply("custom image accepted"),
        text_reply("text accepted"),
    ])
    .await;
    let config = world.path("state/config.json");
    let mut value: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    value["image_models"] = json!(["fake-model"]);
    fs::write(config, serde_json::to_vec(&value).unwrap()).unwrap();
    let path = world.path("work/screenshot.png");
    fs::write(&path, PNG).unwrap();
    world.start_server().await;
    let terminal = world.open(&[], "image").await;
    terminal.wait_for("fake-model").await;
    terminal
        .keys
        .send(TermEvent::Paste(path.display().to_string()));
    terminal.type_line("这是什么").await;
    terminal.wait_for("custom image accepted").await;
    terminal.wait_idle().await;
    terminal.type_line("/model deepseek-flash").await;
    terminal
        .wait_until("flash selected", |t| {
            t.info().starts_with("◆ deepseek-flash")
        })
        .await;
    terminal
        .keys
        .send(TermEvent::Paste(path.display().to_string()));
    terminal
        .wait_for("deepseek-flash does not accept images; switch with /model fake-model")
        .await;
    terminal.type_line("just text").await;
    terminal.wait_for("text accepted").await;
    terminal.wait_idle().await;
    let requests = world.requests.lock().unwrap().clone();
    assert!(requests[0]["messages"].to_string().contains(PNG_URL));
    assert!(!requests[1]["messages"].to_string().contains("data:image"));
    assert!(
        requests[1]["messages"]
            .to_string()
            .contains("[image omitted: screenshot.png]")
    );
    assert_eq!(
        requests[1]["messages"].as_array().unwrap().last().unwrap()["content"],
        "just text"
    );
    terminal.quit().await;
    world.stop_server(Signal::SIGTERM).await;
}

fn ask_reply() -> String {
    format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({"choices":[{"index":0,"delta":{"tool_calls":[{
            "index":0,"id":"ask-1","type":"function","function":{
                "name":"ask_user","arguments":json!({
                    "question":"Which storage should we use?",
                    "options":[
                        {"label":"SQLite","description":"Keep the data locally."},
                        {"label":"PostgreSQL","description":"Share data between servers."}
                    ]
                }).to_string()
            }
        }]},"finish_reason":"tool_calls"}]})
    )
}

#[tokio::test]
async fn ask_user_second_option_returns_to_the_model_and_continues() {
    let mut world = World::new(vec![ask_reply(), text_reply("Using PostgreSQL now.")]).await;
    world.start_server().await;
    let a = world.open(&["Choose storage"], "canter-tui a").await;
    // Fail directly on the missing tool, before waiting for its dialog.
    a.wait_until("the first model request", |_| {
        !world.requests.lock().unwrap().is_empty()
    })
    .await;
    {
        let requests = world.requests.lock().unwrap();
        let names: Vec<_> = requests[0]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["function"]["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "read",
                "ast_grep",
                "write",
                "edit",
                "shell",
                "ask_user",
                "web_fetch",
                "update_plan",
                "submit_plan",
                "shell_output",
                "shell_stop",
                "monitor",
                "get_goal",
                "update_goal",
                "spawn_agent",
                "wait_agent",
                "send_input",
                "close_agent"
            ]
        );
    }
    a.wait_for("Which storage should we use?").await;
    a.wait_for("1. SQLite").await;
    a.wait_for("2. PostgreSQL").await;
    a.wait_for("Share data between servers.").await;
    a.wait_for("3. Write your own").await;
    read_the_box().await;
    a.press(KeyCode::Char('2')).await;
    a.wait_for("Using PostgreSQL now.").await;
    a.wait_idle().await;
    {
        let requests = world.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let result = requests[1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["tool_call_id"] == "ask-1")
            .unwrap();
        let result: Value = serde_json::from_str(result["content"].as_str().unwrap()).unwrap();
        assert_eq!(
            result,
            json!({"question":"Which storage should we use?",
            "answer":{"type":"option","label":"PostgreSQL"}})
        );
        let previous = requests[0]["messages"].as_array().unwrap();
        let next = requests[1]["messages"].as_array().unwrap();
        assert_eq!(&next[..previous.len()], previous);
        assert_eq!(requests[0]["tools"], requests[1]["tools"]);
    }
    a.wait_for("Which storage should we use? → PostgreSQL")
        .await;
    a.quit().await;
    world.stop_server(Signal::SIGTERM).await;
}

#[tokio::test]
async fn ask_user_accepts_custom_text_even_with_allow_all() {
    let mut world = World::new(vec![ask_reply(), text_reply("Using your suggestion.")]).await;
    world.start_server().await;
    let a = world
        .open(&["--yolo", "Choose storage"], "canter-tui a")
        .await;
    a.wait_for("─ Question").await;
    assert!(a.info().contains("Allow all"));
    read_the_box().await;
    a.press(KeyCode::Down).await;
    a.press(KeyCode::Down).await;
    a.press(KeyCode::Up).await;
    a.press(KeyCode::Down).await;
    a.press(KeyCode::Enter).await;
    a.wait_for("Write your own:").await;
    a.type_line("Use plain files for now.").await;
    a.wait_for("Using your suggestion.").await;
    a.wait_idle().await;
    a.wait_for("Own answer: Use plain files for now.").await;
    {
        let requests = world.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let result = requests[1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["tool_call_id"] == "ask-1")
            .unwrap();
        let result: Value = serde_json::from_str(result["content"].as_str().unwrap()).unwrap();
        assert_eq!(
            result["answer"],
            json!({"type":"text","text":"Use plain files for now."})
        );
    }
    let id = a.quit().await;
    let resumed = world.open(&["--resume", &id], "canter-tui b").await;
    resumed
        .wait_for("Which storage should we use? → Own answer: Use plain files for now.")
        .await;
    resumed.quit().await;
    world.stop_server(Signal::SIGTERM).await;
}

#[tokio::test]
async fn ask_user_escape_interrupts_and_closes_the_question() {
    let mut world = World::new(vec![ask_reply()]).await;
    world.start_server().await;
    let a = world.open(&["Choose storage"], "canter-tui a").await;
    a.wait_for("─ Question").await;
    a.press(KeyCode::Esc).await;
    a.wait_for("No answer").await;
    a.wait_for("Turn interrupted").await;
    a.wait_idle().await;
    assert!(!a.screen().contains("─ Question"));
    let snapshot = world.snapshot(&world.only_session().await).await;
    assert!(snapshot.pending_requests.is_empty());
    assert_eq!(snapshot.turns[0].status, TurnStatus::Interrupted);
    assert_eq!(world.requests.lock().unwrap().len(), 1);
    a.quit().await;
    world.stop_server(Signal::SIGTERM).await;
}

#[tokio::test]
async fn ask_user_restart_cancels_the_unanswered_request() {
    for signal in [Signal::SIGKILL, Signal::SIGTERM] {
        let mut world =
            World::new(vec![ask_reply(), text_reply("Continuing after restart.")]).await;
        world.start_server().await;
        let a = world.open(&["Choose storage"], "canter-tui a").await;
        a.wait_for("─ Question").await;
        let id = world.only_session().await;
        let request = world.snapshot(&id).await.pending_requests[0].id.clone();
        world.stop_server(signal).await;
        a.wait_until("Reconnecting", |a| a.status().contains("Reconnecting"))
            .await;
        world.start_server().await;
        a.wait_until("question closed after reconnect", |a| {
            !a.screen().contains("─ Question") && !a.status().contains("Reconnecting")
        })
        .await;
        a.wait_for("No answer").await;
        a.wait_for("Turn interrupted").await;
        a.wait_idle().await;
        let snapshot = world.snapshot(&id).await;
        assert!(snapshot.pending_requests.is_empty());
        assert_eq!(snapshot.status, SessionStatus::Idle);
        assert_eq!(snapshot.turns[0].status, TurnStatus::Interrupted);
        let late = answer_request(
            &world,
            &id,
            &request,
            json!({"answer":{"type":"option","label":"SQLite"}}),
        )
        .await;
        assert_eq!(late.0, 200);
        assert_eq!(late.1["alreadyResolved"], true);
        read_the_box().await;
        a.type_line("Continue").await;
        a.wait_for("Continuing after restart.").await;
        {
            let requests = world.requests.lock().unwrap();
            let result = requests[1]["messages"]
                .as_array()
                .unwrap()
                .iter()
                .find(|message| message["tool_call_id"] == "ask-1")
                .unwrap();
            assert!(
                result["content"]
                    .as_str()
                    .unwrap()
                    .to_lowercase()
                    .contains("interrupt")
            );
        }
        a.quit().await;
        world.stop_server(Signal::SIGTERM).await;
    }
}

async fn answer_request(
    world: &World,
    session: &str,
    request: &str,
    mut body: Value,
) -> (u16, Value) {
    body["clientName"] = json!("late-terminal");
    let response = reqwest::Client::builder()
        .unix_socket(world.path("state/server.sock"))
        .build()
        .unwrap()
        .post(format!(
            "http://localhost/v1/sessions/{session}/requests/{request}"
        ))
        .json(&body)
        .send()
        .await
        .unwrap();
    (response.status().as_u16(), response.json().await.unwrap())
}

#[tokio::test]
async fn ask_user_first_terminal_wins_and_the_other_keeps_its_draft() {
    let mut world = World::new(vec![
        ask_reply(),
        text_reply("Choice received."),
        text_reply("Draft received."),
    ])
    .await;
    world.start_server().await;
    let a = world.open(&[], "canter-tui a").await;
    a.wait_idle().await;
    let id = world.only_session().await;
    let b = world.open(&["--resume", &id], "canter-tui b").await;
    b.wait_idle().await;
    for c in "草稿".chars() {
        b.press(KeyCode::Char(c)).await;
    }
    b.wait_for("› 草稿").await;
    a.type_line("Choose storage").await;
    for terminal in [&a, &b] {
        terminal.wait_for("─ Question").await;
    }
    let request = world.snapshot(&id).await.pending_requests[0].id.clone();
    read_the_box().await;
    a.press(KeyCode::Char('2')).await;
    b.wait_for("› 草稿").await;
    b.press(KeyCode::Enter).await;
    for terminal in [&a, &b] {
        terminal.wait_for("Choice received.").await;
        terminal.wait_idle().await;
    }
    let before = world.snapshot(&id).await;
    let late = answer_request(
        &world,
        &id,
        &request,
        json!({"answer":{"type":"option","label":"SQLite"}}),
    )
    .await;
    assert_eq!(late.0, 200);
    assert_eq!(late.1["alreadyResolved"], true);
    let repeat = answer_request(
        &world,
        &id,
        &request,
        json!({"answer":{"type":"text","text":"Late"}}),
    )
    .await;
    assert_eq!(repeat, late);
    assert_eq!(world.snapshot(&id).await, before);
    tokio::time::sleep(Duration::from_secs(1)).await;
    let snapshot = world.snapshot(&id).await;
    assert_eq!((snapshot.turns.len(), snapshot.queued_inputs.len()), (1, 0));
    assert!(snapshot.pending_requests.is_empty());
    assert!(!b.screen().contains("─ Question"));
    assert!(b.screen().contains("› 草稿"));
    assert!(
        b.screen()
            .contains("Which storage should we use? → PostgreSQL")
    );
    b.press(KeyCode::Enter).await;
    b.wait_for("Draft received.").await;
    a.wait_for("Draft received.").await;
    a.quit().await;
    b.quit().await;
    world.stop_server(Signal::SIGTERM).await;
}

#[tokio::test]
async fn ask_user_wrong_and_empty_answers_leave_requests_unchanged() {
    let mut world = World::new(vec![
        ask_reply(),
        shell_reply("printf done > approved.txt"),
        text_reply("Done."),
    ])
    .await;
    world.start_server().await;
    let a = world.open(&["Choose storage"], "canter-tui a").await;
    a.wait_for("─ Question").await;
    let id = world.only_session().await;
    let before = world.snapshot(&id).await;
    let request = &before.pending_requests[0].id;
    for body in [
        json!({"decision":"accept"}),
        json!({"answer":{"type":"text","text":""}}),
        json!({"answer":{"type":"text","text":"   "}}),
        json!({"answer":{"type":"option","label":""}}),
        json!({"answer":{"type":"option","label":"Not offered"}}),
        json!({"decision":"accept","answer":{"type":"option","label":"SQLite"}}),
        json!({}),
    ] {
        let (status, error) = answer_request(&world, &id, request, body).await;
        assert_eq!(status, 400);
        assert_eq!(error["code"], "invalid_request");
        assert_eq!(world.snapshot(&id).await, before);
    }
    read_the_box().await;
    a.press(KeyCode::Char('2')).await;
    a.wait_for("Run this command?").await;
    let before = world.snapshot(&id).await;
    let request = &before.pending_requests[0].id;
    for body in [json!({"answer":{"type":"text","text":"yes"}}), json!({})] {
        let (status, error) = answer_request(&world, &id, request, body).await;
        assert_eq!(status, 400);
        assert_eq!(error["code"], "invalid_request");
        assert_eq!(world.snapshot(&id).await, before);
    }
    read_the_box().await;
    a.press(KeyCode::Char('1')).await;
    a.wait_for("Done.").await;
    a.quit().await;
    world.stop_server(Signal::SIGTERM).await;
}

#[tokio::test]
async fn slash_think_and_model_apply_to_the_next_request_and_info_line() {
    let mut world = World::new(vec![text_reply("回答一"), text_reply("回答二")]).await;
    world.start_server().await;
    let a = world.open(&["第一句"], "canter-tui a").await;
    a.wait_for("回答一").await;
    a.wait_idle().await;

    a.type_line("/think max").await;
    a.wait_until("think max", |a| a.info().contains("think max"))
        .await;
    a.type_line("/model deepseek-v4-pro").await;
    a.wait_until("new model and effort", |a| {
        a.info()
            .starts_with("◆ deepseek-v4-pro · ◐ think max · Always ask")
    })
    .await;
    a.type_line("第二句").await;
    a.wait_for("回答二").await;
    a.wait_idle().await;
    {
        let requests = world.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0]["reasoning_effort"], "high");
        assert_eq!(requests[1]["model"], "deepseek-v4-pro");
        assert_eq!(requests[1]["thinking"], json!({"type":"enabled"}));
        assert_eq!(requests[1]["reasoning_effort"], "max");
        assert_eq!(requests[1]["max_tokens"], 65_536);
        let first = requests[0]["messages"].as_array().unwrap();
        let next = requests[1]["messages"].as_array().unwrap();
        assert!(next.len() > first.len());
        assert_eq!(&next[..first.len()], first);
        assert_eq!(requests[0]["tools"], requests[1]["tools"]);
        let mut previous = requests[0].clone();
        let mut next = requests[1].clone();
        for field in ["messages", "model", "thinking", "reasoning_effort"] {
            previous.as_object_mut().unwrap().remove(field);
            next.as_object_mut().unwrap().remove(field);
        }
        assert_eq!(
            previous, next,
            "only the model and thinking options may change"
        );
    }
    a.quit().await;
    world.stop_server(Signal::SIGTERM).await;
}

fn shell_reply(command: &str) -> String {
    let arguments = json!({ "command": command }).to_string();
    format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({"choices":[{"index":0,"delta":{"tool_calls":[{
            "index":0,"id":"call-shell","type":"function",
            "function":{"name":"shell","arguments":arguments}
        }]},"finish_reason":"tool_calls"}]})
    )
}

#[tokio::test]
async fn killing_server_with_sigkill_also_kills_background_process_groups() {
    struct Cleanup(Vec<i32>);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            for pid in &self.0 {
                let _ = nix::sys::signal::killpg(Pid::from_raw(*pid), Signal::SIGKILL);
            }
        }
    }
    let mut world = World::new(Vec::new()).await;
    world.start_server().await;
    let terminal = world.open(&["--yolo"], "guard-test").await;
    terminal.wait_idle().await;
    terminal
        .type_line("!echo $$ > leader.pid; /bin/sleep 60 & echo $! > child.pid; printf guard-ready; wait &")
        .await;
    terminal.wait_for("▸ 1 background commands").await;
    terminal.wait_for("└ guard-ready").await;
    let leader: i32 = fs::read_to_string(world.path("work/leader.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let child: i32 = fs::read_to_string(world.path("work/child.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let mut cleanup = Cleanup(vec![leader]);
    terminal.quit().await;
    world.stop_server(Signal::SIGKILL).await;
    let gone = tokio::time::timeout(Duration::from_secs(2), async {
        while kill(Pid::from_raw(leader), None) != Err(Errno::ESRCH)
            || kill(Pid::from_raw(child), None) != Err(Errno::ESRCH)
            || nix::sys::signal::killpg(Pid::from_raw(leader), None) != Err(Errno::ESRCH)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        gone.is_ok(),
        "server SIGKILL must remove the command's entire group within two seconds"
    );
    cleanup.0.clear();
}

#[tokio::test]
async fn background_shell_controls_work_through_terminal_and_survive_client_exit() {
    struct Cleanup(Vec<PathBuf>);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            for path in &self.0 {
                if let Ok(text) = fs::read_to_string(path)
                    && let Ok(pid) = text.trim().parse::<i32>()
                    && let Some(pid) = process_pid::host_pid(pid, path.parent().unwrap())
                {
                    let _ = kill(Pid::from_raw(pid), Signal::SIGKILL);
                }
            }
        }
    }
    let mut world = World::new(vec![
        shell_reply("echo $$ > model.pid; printf model-ready; exec /bin/sleep 60"),
        text_reply("continued after backgrounding"),
    ])
    .await;
    let mut cleanup = Cleanup(vec![
        world.path("work/user.pid"),
        world.path("work/model.pid"),
    ]);
    world.start_server().await;
    let a = world.open(&["--yolo"], "background-a").await;
    a.wait_idle().await;
    a.type_line("!echo $$ > user.pid; printf user-ready; exec /bin/sleep 60 &")
        .await;
    a.wait_for("▸ 1 background commands").await;
    a.wait_for("user-ready").await;
    let id = world.only_session().await;
    let b = world.open(&["--resume", &id], "background-b").await;
    b.wait_for("Background #1 · running").await;
    assert_eq!(a.quit().await, id);
    assert!(world.snapshot(&id).await.background_commands[0].running);
    b.type_line("/ps").await;
    b.wait_for("Enter choose · s stop · Esc cancel").await;
    b.press(KeyCode::Enter).await;
    b.wait_for("s stop · r refresh").await;
    assert!(b.screen().contains("user-ready"));
    b.press(KeyCode::Char('s')).await;
    b.wait_for("exit code:").await;
    b.press(KeyCode::Esc).await;
    b.wait_idle().await;
    let user_pid: i32 = fs::read_to_string(world.path("work/user.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(kill(Pid::from_raw(user_pid), None), Err(Errno::ESRCH));
    cleanup.0.remove(0);
    assert!(world.requests.lock().unwrap().is_empty());

    b.type_line("start model command").await;
    b.wait_for("Ctrl+B to run in background").await;
    // Match streamed output, not the command text shown before spawn completes.
    b.wait_for("└ model-ready").await;
    b.press_with(KeyCode::Char('b'), KeyModifiers::CONTROL)
        .await;
    b.wait_for("continued after backgrounding").await;
    b.wait_for("▸ 1 background commands").await;
    let model_pid: i32 = fs::read_to_string(world.path("work/model.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let model_pid = process_pid::host_pid(model_pid, &world.path("work"))
        .expect("the fixture's model command is still running");
    b.type_line("/stop").await;
    b.wait_for("Enter choose · s stop · Esc cancel").await;
    assert!(
        world
            .snapshot(&id)
            .await
            .background_commands
            .iter()
            .all(|command| !command.running)
    );
    b.press(KeyCode::Esc).await;
    b.wait_idle().await;
    b.quit().await;
    assert_eq!(kill(Pid::from_raw(model_pid), None), Err(Errno::ESRCH));
    cleanup.0.clear();
    world.stop_server(Signal::SIGTERM).await;
    let raw = transcript::read(world.path(&format!("state/sessions/{id}")));
    let [_, user, _, model] = transcript::items(&raw, "commandExecution");
    assert_eq!(user["item"]["source"], "userShell");
    assert!(model["item"].get("source").is_none());
    for done in [user, model] {
        assert_eq!(done["type"], "item.completed");
        assert_eq!(done["item"]["status"], "completed");
        assert!(done["item"]["durationMs"].is_u64());
        let updates: Vec<_> = raw
            .iter()
            .filter(|e| e["type"] == "backgroundCommand.updated")
            .map(|e| &e["command"])
            .filter(|command| command["itemId"] == done["item"]["id"])
            .collect();
        assert!(updates.iter().any(|command| command["running"] == true));
        let last = updates.last().unwrap();
        assert_eq!(last["running"], false);
        assert!(last["startedAt"].is_i64());
        assert!(last["completedAt"].is_i64());
        assert_eq!(last.get("exitCode"), Some(&Value::Null));
    }
}

#[tokio::test]
async fn thinking_none_low_and_compaction_preserve_their_wire_options() {
    let reasoning = "  original reasoning\nkept verbatim  ";
    let first = format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({
            "choices":[{"index":0,"delta":{"reasoning_content":reasoning,"content":"回答一"},"finish_reason":"stop"}]
        })
    );
    let mut world = World::new(vec![
        first,
        text_reply("回答二"),
        text_reply("回答三"),
        text_reply("摘要"),
    ])
    .await;
    world.start_server().await;
    let a = world.open(&["第一句"], "canter-tui a").await;
    a.wait_for("回答一").await;
    a.wait_idle().await;
    for (effort, prompt, answer) in [("none", "第二句", "回答二"), ("low", "第三句", "回答三")]
    {
        a.type_line(&format!("/think {effort}")).await;
        a.wait_until(effort, |a| a.info().contains(&format!("think {effort}")))
            .await;
        a.type_line(prompt).await;
        a.wait_for(answer).await;
        a.wait_idle().await;
    }
    a.type_line("/think max").await;
    a.wait_until("think max", |a| a.info().contains("think max"))
        .await;
    a.type_line("/compact").await;
    a.wait_for("Context compacted").await;
    a.wait_idle().await;
    {
        let requests = world.requests.lock().unwrap();
        assert_eq!(requests.len(), 4);
        assert_eq!(requests[1]["thinking"], json!({"type":"disabled"}));
        assert!(requests[1].get("reasoning_effort").is_none());
        assert_eq!(requests[2]["thinking"], json!({"type":"enabled"}));
        assert_eq!(requests[2]["reasoning_effort"], "low");
        for request in &requests[..3] {
            assert_eq!(request["max_tokens"], 65_536);
        }
        for pair in requests[..3].windows(2) {
            let previous = pair[0]["messages"].as_array().unwrap();
            let next = pair[1]["messages"].as_array().unwrap();
            assert!(next.len() > previous.len());
            assert_eq!(&next[..previous.len()], previous);
        }
        assert!(
            requests[2]["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|message| message["reasoning_content"] == reasoning)
        );
        assert_eq!(requests[3]["thinking"], json!({"type":"enabled"}));
        assert_eq!(requests[3]["reasoning_effort"], "max");
        assert_eq!(requests[3]["max_tokens"], requests[2]["max_tokens"]);
        assert_eq!(requests[3]["tools"], requests[2]["tools"]);
        let previous = requests[2]["messages"].as_array().unwrap();
        let compact = requests[3]["messages"].as_array().unwrap();
        assert_eq!(&compact[..previous.len()], previous);
        assert_eq!(compact.len(), previous.len() + 2);
        assert_eq!(
            compact[previous.len()],
            json!({"role":"assistant","content":"回答三"})
        );
        let prompt = compact.last().unwrap()["content"].as_str().unwrap();
        assert!(prompt.starts_with("Summarize the conversation above."));
        assert!(prompt.contains("Don't answer its requests or call tools."));
    }
    a.quit().await;
    world.stop_server(Signal::SIGTERM).await;
}

#[tokio::test]
async fn name_only_patch_normalizes_unknown_stored_effort_before_writing() {
    let mut world = World::new(vec![text_reply("继续回答")]).await;
    world.start_server().await;
    let a = world.open(&[], "canter-tui a").await;
    a.wait_idle().await;
    let id = a.quit().await;
    world.stop_server(Signal::SIGTERM).await;
    world.rewrite_settings(&id, |settings| settings["reasoningEffort"] = json!("ultra"));
    world.start_server().await;
    let client = Client::new(&world.path("state/server.sock")).unwrap();
    client.resume(&id, &BTreeMap::new()).await.unwrap();
    let updated = client
        .update(
            &id,
            &canter_protocol::SessionUpdateParams {
                name: Some("renamed".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let path = world.path(&format!("state/sessions/{id}/events.jsonl"));
    let persisted: Value = fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|event| event["seq"] == updated.event_seq)
        .unwrap();
    assert_eq!(persisted["settings"]["name"], "renamed");
    assert_eq!(persisted["settings"]["reasoningEffort"], "high");

    let a = world.open(&["--resume", &id], "canter-tui a").await;
    a.wait_idle().await;
    a.type_line("继续").await;
    a.wait_for("继续回答").await;
    {
        let requests = world.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0]["thinking"], json!({"type":"enabled"}));
        assert_eq!(requests[0]["reasoning_effort"], "high");
    }
    a.quit().await;
    world.stop_server(Signal::SIGTERM).await;
}

#[tokio::test]
async fn unknown_effort_shows_and_selects_high_and_new_uses_the_default() {
    let mut world = World::new(vec![text_reply("原会话回答")]).await;
    world.start_server().await;
    let a = world.open(&["原会话问题"], "canter-tui a").await;
    a.wait_for("原会话回答").await;
    a.wait_idle().await;
    let old = a.quit().await;
    world.stop_server(Signal::SIGTERM).await;
    world.rewrite_settings(&old, |settings| {
        settings["reasoningEffort"] = json!("ultra")
    });
    world.start_server().await;

    let a = world.open(&["--resume", &old], "canter-tui a").await;
    a.wait_idle().await;
    assert!(
        a.info().starts_with("◆ fake-model · ◐ think high"),
        "{}",
        a.info()
    );
    a.type_line("/think").await;
    a.wait_for("Thinking effort").await;
    assert!(
        a.screen()
            .lines()
            // In the box in the input box's place (P2-238).
            .any(|line| line.starts_with("│ › high (current)")),
        "{}",
        a.screen()
    );
    a.press(KeyCode::Esc).await;
    // Cancel the choice so /new still receives Unknown from the old session.
    a.type_line("/new").await;
    a.wait_until("new session", |a| !a.screen().contains("原会话问题"))
        .await;
    assert!(
        a.info().starts_with("◆ fake-model · ◐ think high"),
        "{}",
        a.info()
    );
    let new = a.quit().await;
    assert_ne!(new, old);
    assert_eq!(
        world.snapshot(&new).await.settings.reasoning_effort,
        canter_protocol::ReasoningEffort::High
    );
    assert_eq!(
        world.snapshot(&old).await.settings.reasoning_effort,
        canter_protocol::ReasoningEffort::Unknown
    );
    world.stop_server(Signal::SIGTERM).await;
}

#[tokio::test]
async fn new_session_retries_with_default_model_when_previous_model_was_removed() {
    let mut world = World::new(vec![text_reply("原会话回答"), text_reply("默认模型回答")]).await;
    world.start_server().await;
    let a = world
        .open(
            &["--yolo", "-m", "deepseek-v4-pro", "原会话问题"],
            "canter-tui a",
        )
        .await;
    a.wait_for("原会话回答").await;
    a.wait_idle().await;
    a.type_line("/think max").await;
    a.wait_until("think max", |a| a.info().contains("think max"))
        .await;
    let old = a.quit().await;
    let old_settings = world.snapshot(&old).await.settings;
    world.stop_server(Signal::SIGTERM).await;
    let config_path = world.path("state/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    config["models"] = json!(["fake-model"]);
    config["sandbox"] = json!(true);
    fs::write(config_path, serde_json::to_vec(&config).unwrap()).unwrap();
    world.start_server().await;

    let a = world.open(&["--resume", &old], "canter-tui a").await;
    a.wait_idle().await;
    a.type_line("/new").await;
    a.wait_for("Model deepseek-v4-pro is no longer available")
        .await;
    assert!(
        a.screen()
            .contains("new session uses default model fake-model"),
        "{}",
        a.screen()
    );
    assert!(
        a.info()
            .starts_with("◆ fake-model · ◐ think max · ▲ Allow all"),
        "{}",
        a.info()
    );
    assert!(!a.screen().contains("原会话问题"));
    a.type_line("继续").await;
    a.wait_for("默认模型回答").await;
    a.wait_idle().await;
    let new = a.quit().await;
    assert_ne!(new, old);
    // Resuming without --yolo restores the configured sandbox for both sessions.
    let mut resumed_settings = old_settings;
    resumed_settings.sandbox_enabled = Some(true);
    let mut expected = resumed_settings.clone();
    expected.model = "fake-model".into();
    expected.name = Some("继续".into());
    assert_eq!(world.snapshot(&new).await.settings, expected);
    assert_eq!(world.snapshot(&old).await.settings, resumed_settings);
    let client = Client::new(&world.path("state/server.sock")).unwrap();
    assert_eq!(client.list_sessions().await.unwrap().len(), 2);
    {
        let requests = world.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1]["model"], "fake-model");
        assert_eq!(requests[1]["reasoning_effort"], "max");
    }
    world.stop_server(Signal::SIGTERM).await;
}

#[tokio::test]
async fn legacy_session_without_effort_and_with_unlisted_model_can_resume() {
    let mut world = World::new(vec![text_reply("回答一"), text_reply("旧会话继续回答")]).await;
    world.start_server().await;
    let a = world.open(&["第一句"], "canter-tui a").await;
    a.wait_for("回答一").await;
    a.wait_idle().await;
    let id = a.quit().await;
    world.stop_server(Signal::SIGTERM).await;
    let path = world.path(&format!("state/sessions/{id}/events.jsonl"));
    let legacy: String = fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| {
            let mut event: Value = serde_json::from_str(line).unwrap();
            if let Some(settings) = event.get_mut("settings") {
                settings.as_object_mut().unwrap().remove("reasoningEffort");
                settings["model"] = json!("legacy-model");
            }
            serde_json::to_string(&event).unwrap() + "\n"
        })
        .collect();
    fs::write(path, legacy).unwrap();
    world.start_server().await;
    let a = world.open(&["--resume", &id], "canter-tui a").await;
    a.wait_until("legacy model, default high", |a| {
        a.info().starts_with("◆ legacy-model · ◐ think high")
    })
    .await;
    a.type_line("继续").await;
    a.wait_for("旧会话继续回答").await;
    a.wait_idle().await;
    let settings = serde_json::to_value(world.snapshot(&id).await.settings).unwrap();
    assert_eq!(settings["reasoningEffort"], "high");
    {
        let requests = world.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1]["model"], "legacy-model");
        assert_eq!(requests[1]["thinking"], json!({"type":"enabled"}));
        assert_eq!(requests[1]["reasoning_effort"], "high");
        assert!(
            requests[1]["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|message| message["content"] == "回答一")
        );
    }
    a.quit().await;
    world.stop_server(Signal::SIGTERM).await;
}

#[tokio::test]
async fn think_and_model_choosers_only_accept_keys_after_their_frame_is_shown() {
    let mut world = World::new(Vec::new()).await;
    world.start_server().await;
    let a = world.open(&[], "canter-tui a").await;
    a.wait_idle().await;
    let id = world.only_session().await;
    for (command, title, current, downs, expected) in [
        (
            "/think",
            "Thinking effort",
            "high (current)",
            1,
            "◆ fake-model · ◐ think max",
        ),
        (
            "/model",
            "Model",
            "fake-model (current)",
            2,
            "◆ deepseek-v4-pro · ◐ think max",
        ),
    ] {
        let before = world.snapshot(&id).await.last_event_seq;
        let sent = a.press_while_drawing(title, KeyCode::Enter);
        a.type_line(command).await;
        a.wait_until("Enter sent before chooser was on screen", |_| {
            sent.load(Ordering::SeqCst)
        })
        .await;
        a.frames_later(2).await;
        assert!(a.screen().contains(current), "{}", a.screen());
        if command == "/think" {
            for effort in ["none", "low", "high (current)", "max"] {
                assert!(a.screen().contains(effort), "{}", a.screen());
            }
        }
        assert_eq!(world.snapshot(&id).await.last_event_seq, before);
        for _ in 0..downs {
            a.press(KeyCode::Down).await;
        }
        a.press(KeyCode::Enter).await;
        a.wait_until(expected, |a| a.info().starts_with(expected))
            .await;
    }
    let settings = world.snapshot(&id).await.settings;
    a.type_line("/think medium").await;
    a.wait_for("Unknown thinking effort: medium").await;
    assert_eq!(world.snapshot(&id).await.settings, settings);
    a.press_with(KeyCode::Char('c'), KeyModifiers::CONTROL)
        .await;
    a.type_line("/model unlisted").await;
    a.wait_for("model is not in the configured model list")
        .await;
    assert_eq!(world.snapshot(&id).await.settings, settings);
    a.quit().await;
    world.stop_server(Signal::SIGTERM).await;
}

/// 「这样我随时可以在任何terminal中启动。」: with no server running, `canter`
/// in some directory starts one in the background, opens a session there
/// with this terminal's environment, and talks.
#[tokio::test]
async fn canter_opens_in_any_directory_and_starts_the_server() {
    let world = World::new(vec![shell_reply(WRITE_ENV), text_reply("写好了")]).await;
    let anywhere = world.path("somewhere/else/deep");
    fs::create_dir_all(&anywhere).unwrap();
    assert!(!world.path("state/server.json").exists(), "no server yet");

    let terminal = Terminal::start(&[], world.context("canter-tui a", &anywhere)).await;
    // The info rows: default model, asking each time, this directory.
    terminal
        .wait_until("the info rows", |terminal| {
            let sandbox = "Sandbox on";
            terminal.info().starts_with(&format!(
                "◆ fake-model · ◐ think high · Always ask · {sandbox} · /tmp/canter-tui-",
            ))
        })
        .await;
    assert!(terminal.screen().contains("somewhere/else/deep"));
    let registration: Value =
        serde_json::from_slice(&fs::read(world.path("state/server.json")).unwrap()).unwrap();
    let daemon = Pid::from_raw(registration["pid"].as_u64().unwrap() as i32);
    assert_ne!(daemon.as_raw() as u32, std::process::id());

    terminal.type_line("把环境写出来").await;
    terminal.wait_for("Run this command?").await;
    assert!(terminal.screen().contains(WRITE_ENV), "the whole command");
    read_the_box().await;
    terminal.press(KeyCode::Enter).await;
    terminal.wait_for("写好了").await;
    assert!(
        !terminal.screen().contains("You chose"),
        "Allow once shows no line"
    );
    assert_eq!(
        fs::read_to_string(anywhere.join("env.txt")).unwrap(),
        env_value("canter-tui a"),
        "the command ran in that directory with this terminal's environment"
    );
    let id = terminal.quit().await;
    let snapshot = world.snapshot(&id).await;
    assert_eq!(snapshot.settings.cwd, anywhere.display().to_string());
    assert_eq!(snapshot.settings.name.as_deref(), Some("把环境写出来"));

    // The background server is this test's to stop.
    kill(daemon, Signal::SIGTERM).unwrap();
    tokio::time::timeout(WAIT, async {
        while kill(daemon, None) != Err(Errno::ESRCH) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("background server exits");
}

/// Two terminals on one session see the same conversation, each message
/// marked with the terminal it came from.
#[tokio::test]
async fn two_terminals_share_one_session() {
    let mut world = World::new(vec![text_reply("回答一"), text_reply("回答二")]).await;
    world.start_server().await;
    let a = world.open(&["第一句"], "canter-tui a").await;
    a.wait_for("回答一").await;
    let id = world.only_session().await;
    let b = world.open(&["--resume", &id], "canter-tui b").await;
    // B first shows what the session already has.
    b.wait_for("回答一").await;
    assert!(b.screen().contains("› 第一句  (from canter-tui a)"));

    b.type_line("第二句").await;
    for terminal in [&a, &b] {
        terminal.wait_for("回答二").await;
    }
    assert!(a.screen().contains("› 第二句  (from canter-tui b)"));
    assert!(
        b.screen().contains("› 第二句\n"),
        "own messages are not marked"
    );
    assert!(a.screen().contains("› 第一句\n"));
    // Apart from the marks, both show the same conversation.
    let conversation = |terminal: &Terminal| {
        let text = terminal
            .screen()
            .replace("  (from canter-tui a)", "")
            .replace("  (from canter-tui b)", "");
        let start = text.find("› 第一句").unwrap();
        let end = text.find("回答二").unwrap();
        text[start..end].to_owned()
    };
    assert_eq!(conversation(&a), conversation(&b));

    assert_eq!(a.quit().await, id);
    assert_eq!(b.quit().await, id);
    world.stop_server(Signal::SIGTERM).await;
}

/// After the server restarts, the client reconnects by itself and carries on
/// from where its stream broke: nothing lost, nothing twice.
#[tokio::test]
async fn client_reconnects_after_the_server_restarts() {
    reconnect_after_restart(false).await;
}

#[tokio::test]
async fn client_reconnects_to_a_legacy_session_without_a_close_reason() {
    reconnect_after_restart(true).await;
}

async fn reconnect_after_restart(legacy: bool) {
    let mut world = World::new(vec![text_reply("回答一"), text_reply("回答二")]).await;
    world.start_server().await;
    let a = world.open(&[], "canter-tui a").await;
    a.type_line("第一句").await;
    a.wait_for("回答一").await;
    let id = world.only_session().await;

    world.stop_server(Signal::SIGTERM).await;
    a.wait_until("Reconnecting", |a| a.status().contains("Reconnecting"))
        .await;
    let path = world.path(&format!("state/sessions/{id}/events.jsonl"));
    let mut events: Vec<Value> = fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let closed = events.last().unwrap();
    assert_eq!(closed["type"], "session.status");
    assert_eq!(closed["status"], "closed");
    assert_eq!(closed["closeReason"], "serverShutdown");
    if legacy {
        // Reproduce a pre-closeReason event log while its server is stopped.
        let lines = events
            .iter_mut()
            .map(|event| {
                event.as_object_mut().unwrap().remove("closeReason");
                serde_json::to_string(event).unwrap()
            })
            .collect::<Vec<_>>();
        fs::write(path, lines.join("\n") + "\n").unwrap();
    }
    world.start_server().await;
    a.wait_until("reconnected", |a| !a.status().contains("Reconnecting"))
        .await;
    a.type_line("第二句").await;
    a.wait_for("回答二").await;
    a.wait_idle().await;
    let snapshot = world.snapshot(&id).await;
    assert_eq!(snapshot.status, SessionStatus::Idle);
    assert_eq!(snapshot.close_reason, None);
    assert_eq!(snapshot.turns.len(), 2);

    // A fresh terminal on the session shows exactly what A shows.
    let fresh = world.open(&["--resume", &id], "canter-tui a").await;
    fresh.wait_for("回答二").await;
    fresh.wait_idle().await;
    assert_eq!(a.screen().trim_end(), fresh.screen().trim_end());
    assert!(!a.screen().contains("does not fit"));

    assert_eq!(a.quit().await, id);
    assert_eq!(fresh.quit().await, id);
    world.stop_server(Signal::SIGTERM).await;
}

/// Two terminals answer the same approval at once: the first answer counts;
/// the other box closes and says who answered.
#[tokio::test]
async fn the_later_answer_to_an_approval_closes_and_names_the_first() {
    let mut world = World::new(vec![shell_reply(WRITE_ENV), text_reply("做完了")]).await;
    world.start_server().await;
    let a = world.open(&[], "canter-tui a").await;
    a.wait_idle().await;
    // B opens the session from the list: this directory's sessions come first.
    let b = world.open(&["--resume"], "canter-tui b").await;
    b.wait_for("Which session to resume?").await;
    b.press(KeyCode::Enter).await;
    b.wait_idle().await;

    a.type_line("跑一下").await;
    for terminal in [&a, &b] {
        terminal.wait_for("Run this command?").await;
    }
    // This command has expansions/redirection, so only one-time approval is offered.
    // A allows (option 1), B declines (key 2), at the same moment.
    read_the_box().await;
    a.press(KeyCode::Enter).await;
    b.press(KeyCode::Char('2')).await;
    for terminal in [&a, &b] {
        terminal
            .wait_until("the box to close", |t| {
                !t.screen().contains("Run this command?")
            })
            .await;
        terminal.wait_for("做完了").await;
    }

    let id = world.only_session().await;
    assert!(world.snapshot(&id).await.pending_requests.is_empty());
    // Allow once chosen here shows no line; a decline says so.
    let (winner, loser, label) = if b.screen().contains("canter-tui a answered: Allow once") {
        assert!(!a.screen().contains("You chose"), "{}", a.screen());
        (&a, &b, "canter-tui a answered: Allow once")
    } else {
        assert!(b.screen().contains("You chose: Decline"), "{}", b.screen());
        (&b, &a, "canter-tui b answered: Decline")
    };
    assert!(
        loser.screen().contains(label),
        "the later terminal names who answered:\n{}",
        loser.screen()
    );
    assert!(
        loser
            .screen()
            .contains("Your answer came too late and was ignored")
    );
    assert!(!winner.screen().contains("too late"));
    assert!(!winner.screen().contains(" answered: "));

    a.quit().await;
    b.quit().await;
    world.stop_server(Signal::SIGTERM).await;
}

/// The box shows exactly what will run: a carriage return in the command does
/// not hide what comes before it, it shows as `\r`.
#[tokio::test]
async fn approval_box_shows_control_characters_in_the_command() {
    let hidden = "printf review-proof > approval-proof.txt #\recho safe";
    let mut world = World::new(vec![shell_reply(hidden), text_reply("跑完了")]).await;
    world.start_server().await;
    let a = world.open(&["跑一下"], "canter-tui a").await;
    a.wait_for("Run this command?").await;
    assert!(
        a.screen()
            .contains(r"printf review-proof > approval-proof.txt #\recho safe"),
        "the whole command:\n{}",
        a.screen()
    );

    read_the_box().await;
    a.press(KeyCode::Enter).await;
    a.wait_for("跑完了").await;
    assert_eq!(
        fs::read_to_string(world.path("work/approval-proof.txt")).unwrap(),
        "review-proof",
        "what ran is what the box showed"
    );
    a.quit().await;
    world.stop_server(Signal::SIGTERM).await;
}

/// Another client closes the session on the same server. The terminal
/// watching it does not open it again and says it is closed; opening it on
/// purpose with `--resume` still works, and the watching terminal follows.
#[tokio::test]
async fn a_session_closed_by_another_client_stays_closed() {
    let mut world = World::new(vec![text_reply("回答一"), text_reply("回答二")]).await;
    world.start_server().await;
    let a = world.open(&["第一句"], "canter-tui a").await;
    a.wait_for("回答一").await;
    a.wait_idle().await;
    let id = world.only_session().await;

    world.close_session(&id).await;
    // Long enough for the watching terminal to reconnect a few times over.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        world.snapshot(&id).await.status,
        SessionStatus::Closed,
        "the watching terminal opened the session again"
    );
    a.wait_until("Session closed", |a| a.status().contains("Session closed"))
        .await;

    let b = world.open(&["--resume", &id], "canter-tui b").await;
    b.wait_idle().await;
    a.wait_idle().await;
    b.type_line("第二句").await;
    a.wait_for("回答二").await;
    assert!(a.screen().contains("› 第二句  (from canter-tui b)"));

    assert_eq!(a.quit().await, id);
    assert_eq!(b.quit().await, id);
    world.stop_server(Signal::SIGTERM).await;
}

/// A watching terminal must not undo an explicit close when the server restarts.
#[tokio::test]
async fn a_session_closed_by_another_client_stays_closed_after_restart() {
    let mut world = World::new(vec![text_reply("回答一"), text_reply("回答二")]).await;
    world.start_server().await;
    let a = world.open(&["第一句"], "canter-tui a").await;
    a.wait_for("回答一").await;
    a.wait_idle().await;
    let id = world.only_session().await;

    world.close_session(&id).await;
    assert_eq!(
        world.snapshot(&id).await.close_reason,
        Some(SessionCloseReason::ClientRequest)
    );
    a.wait_until("Session closed", |a| a.status().contains("Session closed"))
        .await;
    world.stop_server(Signal::SIGTERM).await;
    a.wait_until("Reconnecting", |a| a.status().contains("Reconnecting"))
        .await;
    world.start_server().await;
    a.wait_until("reconnected", |a| !a.status().contains("Reconnecting"))
        .await;
    assert_eq!(
        world.snapshot(&id).await.status,
        SessionStatus::Closed,
        "the watching terminal reopened a session closed by another client"
    );
    assert_eq!(
        world.snapshot(&id).await.close_reason,
        Some(SessionCloseReason::ClientRequest),
        "the reason survives replay and the later server shutdown"
    );
    a.wait_until("Session closed", |a| a.status().contains("Session closed"))
        .await;

    let b = world.open(&["--resume", &id], "canter-tui b").await;
    b.wait_idle().await;
    a.wait_idle().await;
    assert_eq!(world.snapshot(&id).await.close_reason, None);
    b.type_line("第二句").await;
    a.wait_for("回答二").await;
    assert_eq!(a.quit().await, id);
    assert_eq!(b.quit().await, id);
    world.stop_server(Signal::SIGTERM).await;
}

/// Enter comes in while the approval box's first frame is drawn but not yet
/// on screen: it was pressed on the input box still showing, so it does not
/// answer the approval. Enter pressed once the box is on screen does.
#[tokio::test]
async fn a_key_that_comes_in_while_the_box_is_drawn_does_not_answer_it() {
    let mut world = World::new(vec![
        shell_reply("printf B > second-proof.txt"),
        text_reply("跑完了"),
    ])
    .await;
    world.start_server().await;
    let a = world.open(&[], "canter-tui a").await;
    a.wait_idle().await;
    let sent = a.press_while_drawing("Run this command?", KeyCode::Enter);
    a.type_line("跑一下").await;
    a.wait_until("Enter sent mid-frame", |_| sent.load(Ordering::SeqCst))
        .await;
    a.frames_later(2).await;
    // Give a wrong answer every chance to land.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let id = world.only_session().await;
    assert_eq!(
        world.snapshot(&id).await.pending_requests.len(),
        1,
        "the Enter answered a box that was not on screen yet"
    );
    assert!(!world.path("work/second-proof.txt").exists());

    a.press(KeyCode::Enter).await;
    a.wait_for("跑完了").await;
    assert_eq!(
        fs::read_to_string(world.path("work/second-proof.txt")).unwrap(),
        "B"
    );
    a.quit().await;
    world.stop_server(Signal::SIGTERM).await;
}

/// The user's decision after review round 2: a terminal can still show the
/// input box for a moment after the client has sent the approval box, so an
/// Enter that comes in just after the box's frame was sent may not be meant
/// for it. For a short guard after the box appears, answer keys are dropped,
/// not kept for later; Enter pressed after that answers it.
#[tokio::test]
async fn enter_right_after_the_box_appears_does_not_answer_it() {
    let mut world = World::new(vec![
        shell_reply("printf B > second-proof.txt"),
        text_reply("跑完了"),
    ])
    .await;
    world.start_server().await;
    let a = world.open(&[], "canter-tui a").await;
    a.wait_idle().await;
    a.type_line("跑一下").await;
    a.wait_for("Run this command?").await;
    // Comes in after the box's frame, so the frame check lets it through.
    a.press(KeyCode::Enter).await;
    // Give a wrong answer every chance to land, also after the guard.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let id = world.only_session().await;
    assert_eq!(
        world.snapshot(&id).await.pending_requests.len(),
        1,
        "the Enter right after the box appeared answered it"
    );
    assert!(!world.path("work/second-proof.txt").exists());
    assert!(a.screen().contains("Run this command?"));

    a.press(KeyCode::Enter).await;
    a.wait_for("跑完了").await;
    assert_eq!(
        fs::read_to_string(world.path("work/second-proof.txt")).unwrap(),
        "B"
    );
    a.quit().await;
    world.stop_server(Signal::SIGTERM).await;
}

/// The other way round: terminal A answers the box, and terminal B, which
/// has a draft in its input box, gets the input box back. An Enter B presses
/// right then was meant for the box, so it does not send the draft; Enter
/// pressed after the guard does.
#[tokio::test]
async fn enter_right_after_another_terminal_answers_does_not_send_the_draft() {
    let mut world = World::new(vec![
        shell_reply("printf A > first-proof.txt"),
        text_reply("跑完了"),
        text_reply("收到草稿"),
    ])
    .await;
    world.start_server().await;
    let a = world.open(&[], "canter-tui a").await;
    a.wait_idle().await;
    let b = world.open(&["--resume"], "canter-tui b").await;
    b.wait_for("Which session to resume?").await;
    b.press(KeyCode::Enter).await;
    b.wait_idle().await;
    for c in "草稿".chars() {
        b.press(KeyCode::Char(c)).await;
    }
    b.wait_until("the draft", |b| b.screen().contains("› 草稿"))
        .await;

    a.type_line("跑一下").await;
    for terminal in [&a, &b] {
        terminal.wait_for("Run this command?").await;
    }
    read_the_box().await;
    a.press(KeyCode::Enter).await;
    b.wait_until("the input box", |b| b.screen().contains("› 草稿"))
        .await;
    // Comes in after the input box's frame, so the frame check lets it through.
    b.press(KeyCode::Enter).await;
    a.wait_for("跑完了").await;
    // Give a wrong send every chance to land, also after the guard.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let id = world.only_session().await;
    let snapshot = world.snapshot(&id).await;
    assert_eq!(
        (snapshot.turns.len(), snapshot.queued_inputs.len()),
        (1, 0),
        "the Enter right after the box closed sent the draft"
    );
    assert!(b.screen().contains("› 草稿"));

    b.press(KeyCode::Enter).await;
    b.wait_for("收到草稿").await;
    a.wait_for("收到草稿").await;
    assert_eq!(world.snapshot(&id).await.turns.len(), 2);
    a.quit().await;
    b.quit().await;
    world.stop_server(Signal::SIGTERM).await;
}

/// The server dies while the box is open. After reconnecting, the box and the
/// session's state agree with the server: the request was cancelled, the turn
/// interrupted, the session idle. The resumed session runs commands with this
/// terminal's environment.
#[tokio::test]
async fn approval_box_matches_the_server_after_a_restart() {
    let mut world = World::new(vec![
        shell_reply("echo never > approval-proof.txt"),
        shell_reply(WRITE_ENV),
        text_reply("跑完了"),
    ])
    .await;
    world.start_server().await;
    let a = world.open(&[], "canter-tui a").await;
    a.type_line("跑一下").await;
    a.wait_for("Run this command?").await;
    assert!(a.status().contains("Waiting for approval"));

    world.stop_server(Signal::SIGKILL).await;
    a.wait_until("Reconnecting", |a| a.status().contains("Reconnecting"))
        .await;
    world.start_server().await;
    a.wait_until("the box to close", |a| {
        !a.screen().contains("Run this command?") && !a.status().contains("Reconnecting")
    })
    .await;
    a.wait_for("Approval request cancelled").await;
    a.wait_for("Turn interrupted").await;
    assert_eq!(a.status(), "", "idle");

    let id = world.only_session().await;
    let snapshot = world.snapshot(&id).await;
    assert!(snapshot.pending_requests.is_empty());
    assert_eq!(snapshot.status, SessionStatus::Idle);
    assert_eq!(snapshot.turns[0].status, TurnStatus::Interrupted);

    assert!(!world.path("work/approval-proof.txt").exists());

    // The input box came back when the box closed: Enter sends once the
    // guard is over, like a user who sees the box gone before typing on.
    read_the_box().await;
    a.type_line("再跑一下").await;
    a.wait_for("Run this command?").await;
    read_the_box().await;
    a.press(KeyCode::Char('1')).await;
    a.wait_for("跑完了").await;
    a.wait_idle().await;
    assert_eq!(
        fs::read_to_string(world.path("work/env.txt")).unwrap(),
        env_value("canter-tui a"),
        "the reconnected session has this terminal's environment"
    );
    let snapshot = world.snapshot(&id).await;
    assert!(matches!(snapshot.turns[1].status, TurnStatus::Completed));

    a.quit().await;
    world.stop_server(Signal::SIGTERM).await;
}

/// `/exit` quits like Ctrl+D on an empty input: the session stays on the
/// server, and `canter` prints how to resume it.
#[tokio::test]
async fn slash_exit_quits_and_keeps_the_session() {
    let mut world = World::new(vec![text_reply("回答一")]).await;
    world.start_server().await;
    let a = world.open(&["第一句"], "canter-tui a").await;
    a.wait_for("回答一").await;
    a.wait_idle().await;
    let id = world.only_session().await;

    a.type_line("/exit").await;
    assert_eq!(a.finished().await, id);
    assert_eq!(
        world.snapshot(&id).await.status,
        SessionStatus::Idle,
        "the session stays on the server"
    );
    world.stop_server(Signal::SIGTERM).await;
}

/// `/new` opens a new session in the same terminal, with the directory,
/// model and permission mode of the one before. The old session stays open;
/// the screen shows the new one, and quitting names it.
#[tokio::test]
async fn slash_new_opens_a_new_session_in_this_terminal() {
    let mut world = World::new(vec![text_reply("回答一"), text_reply("回答二")]).await;
    world.start_server().await;
    let a = world
        .open(
            &["--yolo", "-m", "deepseek-v4-pro", "第一句"],
            "canter-tui a",
        )
        .await;
    a.wait_for("回答一").await;
    a.wait_idle().await;
    let old = world.only_session().await;

    a.type_line("/think max").await;
    a.wait_until("think max", |a| a.info().contains("think max"))
        .await;

    a.type_line("/new").await;
    a.wait_until("the new session", |a| !a.screen().contains("第一句"))
        .await;
    assert!(
        a.info().starts_with(
            "◆ deepseek-v4-pro · ◐ think max · ▲ Allow all · ▲ Sandbox off · /tmp/canter-tui-"
        ),
        "{}",
        a.screen()
    );
    let client = Client::new(&world.path("state/server.sock")).unwrap();
    let sessions = client.list_sessions().await.unwrap();
    assert_eq!(sessions.len(), 2);
    let new = sessions.iter().find(|s| s.id != old).unwrap().id.clone();
    let settings = world.snapshot(&new).await.settings;
    assert_eq!(settings.cwd, world.path("work").display().to_string());
    assert_eq!(settings.model, "deepseek-v4-pro");
    assert_eq!(
        settings.reasoning_effort,
        canter_protocol::ReasoningEffort::Max
    );
    assert_eq!(settings.approval_policy, PermissionMode::AllowAll);
    assert_eq!(
        world.snapshot(&old).await.status,
        SessionStatus::Idle,
        "the old session stays open"
    );

    a.type_line("第二句").await;
    a.wait_for("回答二").await;
    assert_eq!(world.snapshot(&new).await.turns.len(), 1);
    assert_eq!(world.snapshot(&old).await.turns.len(), 1);
    assert_eq!(a.quit().await, new, "quitting names the session on screen");
    world.stop_server(Signal::SIGTERM).await;
}

#[tokio::test]
async fn ordinary_terminal_new_keeps_configured_sandbox_even_after_allow_all() {
    let mut world = World::new(Vec::new()).await;
    world.set_sandbox(true);
    world.start_server().await;
    let terminal = world.open(&[], "ordinary").await;
    terminal.wait_for("Sandbox on").await;
    let old = world.only_session().await;
    terminal.press(KeyCode::BackTab).await;
    terminal.wait_for("Ask for execution").await;
    terminal.press(KeyCode::BackTab).await;
    terminal.wait_for("Auto review").await;
    terminal.press(KeyCode::BackTab).await;
    terminal.wait_for("Allow all").await;
    assert!(terminal.info().contains("Sandbox on"));
    terminal.type_line("/new").await;
    terminal.wait_idle().await;
    let new = terminal.quit().await;
    assert_ne!(new, old);
    assert_eq!(
        world.snapshot(&new).await.settings.sandbox_enabled,
        Some(true)
    );
    assert_eq!(
        world.snapshot(&new).await.settings.approval_policy,
        PermissionMode::AllowAll
    );
    world.stop_server(Signal::SIGTERM).await;
}

/// `/resume` shows the session list; the session picked replaces the one on
/// screen, and the conversation goes on there.
#[tokio::test]
async fn slash_resume_switches_to_the_session_picked() {
    let mut world = World::new(vec![
        text_reply("回答一"),
        text_reply("回答二"),
        text_reply("回答三"),
    ])
    .await;
    world.start_server().await;
    let b = world.open(&["第一句"], "canter-tui b").await;
    b.wait_for("回答一").await;
    b.wait_idle().await;
    let first = world.only_session().await;
    b.quit().await;
    let a = world.open(&["第二句"], "canter-tui a").await;
    a.wait_for("回答二").await;
    a.wait_idle().await;

    a.type_line("/resume").await;
    a.wait_for("Which session to resume?").await;
    // Most recently updated first: the session on screen, then the first one.
    a.press(KeyCode::Down).await;
    a.press(KeyCode::Enter).await;
    a.wait_for("回答一").await;
    a.wait_idle().await;
    assert!(
        !a.screen().contains("第二句"),
        "only the session switched to:\n{}",
        a.screen()
    );

    a.type_line("第三句").await;
    a.wait_for("回答三").await;
    assert_eq!(world.snapshot(&first).await.turns.len(), 2);
    assert_eq!(
        a.quit().await,
        first,
        "quitting names the session on screen"
    );
    world.stop_server(Signal::SIGTERM).await;
}

/// `-c` and `--continue` take no first message and do not go with
/// `--resume`; `canter --help` lists them.
#[test]
fn continue_parses_without_a_prompt() {
    let parse = |args: &[&str]| canter::parse(args.iter().map(OsString::from));
    for flag in ["-c", "--continue"] {
        let Ok(Command::Chat(args)) = parse(&[flag, "--yolo"]) else {
            panic!("{flag}");
        };
        assert!(args.continue_latest && args.yolo && args.first.is_none());
        assert!(parse(&[flag, "hello"]).is_err());
        assert!(parse(&[flag, "--resume"]).is_err());
    }
    assert!(canter::USAGE.contains("-c, --continue"));
}

/// `canter -c` (or `--continue`) opens this directory's latest session at
/// once, the first row of the `/resume` list, with no list shown; a newer
/// session in another directory does not count.
#[tokio::test]
async fn continue_opens_the_latest_session_in_this_directory() {
    let mut world = World::new(vec![
        text_reply("回答一"),
        text_reply("回答二"),
        text_reply("别处的回答"),
    ])
    .await;
    world.start_server().await;
    let a = world.open(&["第一句"], "canter-tui a").await;
    a.wait_for("回答一").await;
    a.wait_idle().await;
    let first = a.quit().await;
    let b = world.open(&["第二句"], "canter-tui b").await;
    b.wait_for("回答二").await;
    b.wait_idle().await;
    let second = b.quit().await;
    assert_ne!(first, second);
    fs::create_dir(world.path("elsewhere")).unwrap();
    let context = world.context("canter-tui c", &world.path("elsewhere"));
    let c = Terminal::start(&["别处"], context).await;
    c.wait_for("别处的回答").await;
    c.wait_idle().await;
    c.quit().await;

    for flag in ["-c", "--continue"] {
        let d = world.open(&[flag], "canter-tui d").await;
        d.wait_for("回答二").await;
        d.wait_idle().await;
        let screen = d.screen();
        assert!(!screen.contains("Which session to resume?"), "{screen}");
        assert!(
            !screen.contains("回答一") && !screen.contains("别处"),
            "{screen}"
        );
        assert_eq!(d.quit().await, second, "{flag}");
    }
    world.stop_server(Signal::SIGTERM).await;
}

/// Without a session in this directory, `canter -c` says so and starts a
/// new one there.
#[tokio::test]
async fn continue_without_a_session_here_starts_a_new_one() {
    let mut world = World::new(Vec::new()).await;
    world.start_server().await;
    let a = world.open(&["-c"], "canter-tui a").await;
    a.wait_for("No session in this directory yet; started a new one")
        .await;
    let id = world.only_session().await;
    let snapshot = world.snapshot(&id).await;
    assert!(snapshot.turns.is_empty());
    assert_eq!(
        snapshot.settings.cwd,
        world.path("work").display().to_string()
    );
    assert_eq!(a.quit().await, id);
    world.stop_server(Signal::SIGTERM).await;
}

/// Esc on the `/resume` list goes back to the session on screen.
#[tokio::test]
async fn slash_resume_esc_goes_back_to_the_same_session() {
    let mut world = World::new(vec![text_reply("回答一"), text_reply("回答二")]).await;
    world.start_server().await;
    let a = world.open(&["第一句"], "canter-tui a").await;
    a.wait_for("回答一").await;
    a.wait_idle().await;
    let id = world.only_session().await;

    a.type_line("/resume").await;
    a.wait_for("Which session to resume?").await;
    a.press(KeyCode::Esc).await;
    a.wait_until("the conversation again", |a| {
        !a.screen().contains("Which session to resume?") && a.screen().contains("回答一")
    })
    .await;
    a.type_line("第二句").await;
    a.wait_for("回答二").await;
    assert_eq!(world.snapshot(&id).await.turns.len(), 2);
    assert_eq!(a.quit().await, id);
    world.stop_server(Signal::SIGTERM).await;
}

/// `/retry` after a turn failed goes on in the same session: the model gets
/// what the failed turn already did, then `Continue`.
#[tokio::test]
async fn slash_retry_continues_after_a_failed_turn() {
    let mut world = World::new(vec![
        shell_reply("echo step-one-done"),
        // A malformed reply is a model error that is not retried.
        "data: {\"choices\":\"invalid\"}\n\n".into(),
        text_reply("Finished the rest."),
    ])
    .await;
    world.start_server().await;
    let a = world
        .open(&["--yolo", "do two steps"], "canter-tui a")
        .await;
    a.wait_for("✗ ").await;
    a.wait_idle().await;
    let id = world.only_session().await;
    let turns = world.snapshot(&id).await.turns;
    assert_eq!(turns.last().unwrap().status, TurnStatus::Failed);

    a.type_line("/retry").await;
    a.wait_for("Finished the rest.").await;
    a.wait_idle().await;
    let turns = world.snapshot(&id).await.turns;
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[1].status, TurnStatus::Completed);
    {
        let requests = world.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        let messages = requests[2]["messages"].as_array().unwrap();
        assert!(
            messages.iter().any(|message| message["role"] == "tool"
                && message.to_string().contains("step-one-done")),
            "{messages:?}"
        );
        assert!(
            messages.last().unwrap().to_string().contains("Continue"),
            "{messages:?}"
        );
    }

    a.quit().await;
    world.stop_server(Signal::SIGTERM).await;
}

/// `/compact` compacts the session; the screen shows it the way it shows
/// any compaction.
#[tokio::test]
async fn slash_compact_compacts_the_session() {
    let mut world = World::new(vec![
        text_reply("回答一"),
        text_reply("SUMMARY-OF-THE-CHAT"),
    ])
    .await;
    world.start_server().await;
    let a = world.open(&["第一句"], "canter-tui a").await;
    a.wait_for("回答一").await;
    a.wait_idle().await;
    let id = world.only_session().await;

    a.type_line("/compact").await;
    a.wait_for("Context compacted").await;
    a.wait_idle().await;
    let snapshot = world.snapshot(&id).await;
    assert_eq!(snapshot.turns.len(), 2);
    assert_eq!(snapshot.turns[1].status, TurnStatus::Completed);
    assert!(
        snapshot.turns[1].items.iter().any(|item| matches!(
            item,
            Item::ContextCompaction { summary, .. } if summary == "SUMMARY-OF-THE-CHAT"
        )),
        "{:?}",
        snapshot.turns[1]
    );
    assert_eq!(a.quit().await, id);
    world.stop_server(Signal::SIGTERM).await;
}

/// The server refuses to compact while the model is answering: the screen
/// shows its error as a warning and carries on.
#[tokio::test]
async fn slash_compact_during_an_answer_shows_the_server_error() {
    let mut world = World::new(vec![shell_reply("sleep 5"), text_reply("睡好了")]).await;
    world.start_server().await;
    let a = world.open(&["--yolo", "睡一会"], "canter-tui a").await;
    a.wait_until("the command running", |a| {
        // The command card's title while it is on screen (11-13: the extra
        // P2-197 row above the status line only shows once the title scrolls away).
        a.screen()
            .lines()
            .any(|line| line.starts_with("• Running sleep 5"))
            && a.status().contains("Ctrl+B to run in background")
    })
    .await;

    a.type_line("/compact").await;
    a.wait_for("cannot compact while a turn is active").await;
    a.wait_for("睡好了").await;
    a.wait_idle().await;
    let id = world.only_session().await;
    assert_eq!(
        world.snapshot(&id).await.turns.len(),
        1,
        "nothing compacted"
    );
    assert_eq!(a.quit().await, id);
    world.stop_server(Signal::SIGTERM).await;
}

/// `/mode <mode>` changes the permission mode, `/mode` alone offers the three
/// modes, and an unknown name changes nothing. The info line follows.
#[tokio::test]
async fn slash_mode_changes_the_permission_mode() {
    let mut world = World::new(Vec::new()).await;
    world.start_server().await;
    let a = world.open(&[], "canter-tui a").await;
    a.wait_idle().await;
    assert!(
        a.info()
            .starts_with("◆ fake-model · ◐ think high · Always ask"),
        "{}",
        a.info()
    );
    let id = world.only_session().await;
    let mode = async || world.snapshot(&id).await.settings.approval_policy;

    a.type_line("/mode allow-all").await;
    a.wait_until("Allow all", |a| {
        a.info()
            .starts_with("◆ fake-model · ◐ think high · ▲ Allow all")
    })
    .await;
    assert_eq!(mode().await, PermissionMode::AllowAll);

    a.type_line("/mode").await;
    a.wait_for("(current)").await;
    a.press(KeyCode::Up).await;
    a.press(KeyCode::Up).await;
    a.press(KeyCode::Up).await;
    a.press(KeyCode::Enter).await;
    a.wait_until("Always ask", |a| {
        a.info()
            .starts_with("◆ fake-model · ◐ think high · Always ask")
    })
    .await;
    assert_eq!(mode().await, PermissionMode::AlwaysAsk);

    a.type_line("/mode yolo").await;
    a.wait_for("Unknown mode: yolo").await;
    assert_eq!(mode().await, PermissionMode::AlwaysAsk);
    assert!(
        a.info()
            .starts_with("◆ fake-model · ◐ think high · Always ask")
    );
    // The first Ctrl+C clears the draft left in the input box.
    a.press_with(KeyCode::Char('c'), KeyModifiers::CONTROL)
        .await;
    assert_eq!(a.quit().await, id);
    world.stop_server(Signal::SIGTERM).await;
}

/// The user's decision: `/` and Enter only completes the input to the first
/// command (`/add-dir`, the list being by name), and `/co` and Enter to
/// `/compact`; nothing is compacted and the model gets no request. Enter on
/// the whole name compacts.
#[tokio::test]
async fn slash_and_enter_only_completes_compact() {
    let mut world = World::new(vec![
        text_reply("回答一"),
        text_reply("SUMMARY-OF-THE-CHAT"),
    ])
    .await;
    world.start_server().await;
    let a = world.open(&["第一句"], "canter-tui a").await;
    a.wait_for("回答一").await;
    a.wait_idle().await;
    let id = world.only_session().await;
    let turns = async || world.snapshot(&id).await.turns.len();

    a.type_line("/").await;
    a.wait_for("│ › /add-dir").await;
    // Give a wrong compaction every chance to start.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(turns().await, 1, "/ and Enter compacted");
    a.press_with(KeyCode::Char('c'), KeyModifiers::CONTROL)
        .await;
    a.wait_for("Type a message").await;

    a.type_line("/co").await;
    a.wait_for("│ › /compact").await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(turns().await, 1, "/co and Enter compacted");

    a.press(KeyCode::Enter).await;
    a.wait_for("Context compacted").await;
    a.wait_idle().await;
    assert_eq!(turns().await, 2);
    assert_eq!(a.quit().await, id);
    world.stop_server(Signal::SIGTERM).await;
}

/// Shift+Tab in the input box cycles the permission mode with the same change
/// `/mode` makes: from allow all to always ask, ask for execution, allow all,
/// and back to always ask. The info rows follow each change.
#[tokio::test]
async fn shift_tab_cycles_the_permission_mode() {
    let mut world = World::new(Vec::new()).await;
    world.start_server().await;
    let a = world.open(&["--yolo"], "canter-tui a").await;
    a.wait_idle().await;
    assert!(
        a.info()
            .starts_with("◆ fake-model · ◐ think high · ▲ Allow all ·"),
        "{}",
        a.info()
    );
    let id = world.only_session().await;

    for (mode, shown) in [
        (PermissionMode::AllowAll, "Plan (then Allow all)"),
        (PermissionMode::AlwaysAsk, "Always ask"),
        (PermissionMode::AskForExecution, "Ask for execution"),
        (PermissionMode::AutoReview, "Auto review"),
        (PermissionMode::AllowAll, "▲ Allow all"),
        (PermissionMode::AllowAll, "Plan (then Allow all)"),
        (PermissionMode::AlwaysAsk, "Always ask"),
    ] {
        a.press_with(KeyCode::BackTab, KeyModifiers::SHIFT).await;
        let info = format!("◆ fake-model · ◐ think high · {shown} ·");
        a.wait_until(shown, |a| a.info().starts_with(&info)).await;
        assert_eq!(world.snapshot(&id).await.settings.approval_policy, mode);
        assert_eq!(
            world.snapshot(&id).await.settings.plan_mode,
            shown == "Plan (then Allow all)"
        );
    }
    assert_eq!(a.quit().await, id);
    world.stop_server(Signal::SIGTERM).await;
}

/// Cross review 2: `/resume`'s session list is drawn in the screen's place.
/// Shift+Tab pressed on it right after Esc, and so handled once the list is
/// gone, changes nothing; back on the input box it works.
#[tokio::test]
async fn shift_tab_pressed_on_the_session_list_changes_nothing() {
    let mut world = World::new(Vec::new()).await;
    world.start_server().await;
    let a = world.open(&[], "canter-tui a").await;
    a.wait_idle().await;
    let id = world.only_session().await;
    // With the space the command list is gone: the frame before the session
    // list is the bare input box.
    for c in "/resume ".chars() {
        a.press(KeyCode::Char(c)).await;
    }
    a.wait_until("/resume without the command list", |a| {
        a.screen().contains("│ › /resume") && !a.screen().contains("Switch to another session")
    })
    .await;
    a.press(KeyCode::Enter).await;
    a.wait_for("Which session to resume?").await;
    // Esc waits for the list's frame to be on screen; Shift+Tab follows on
    // the same frame, with no chance for the client to run in between.
    a.press(KeyCode::Esc).await;
    a.keys.send(TermEvent::Key(KeyEvent::new(
        KeyCode::BackTab,
        KeyModifiers::SHIFT,
    )));
    a.wait_until("the conversation again", |a| {
        !a.screen().contains("Which session to resume?")
    })
    .await;
    // Give a wrong change every chance to arrive.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let mode = async || world.snapshot(&id).await.settings.approval_policy;
    assert_eq!(mode().await, PermissionMode::AlwaysAsk);
    assert!(a.info().contains("· Always ask ·"), "{}", a.info());

    a.press_with(KeyCode::BackTab, KeyModifiers::SHIFT).await;
    a.wait_until("Ask for execution", |a| {
        a.info().contains("· Ask for execution ·")
    })
    .await;
    assert_eq!(mode().await, PermissionMode::AskForExecution);
    assert_eq!(a.quit().await, id);
    world.stop_server(Signal::SIGTERM).await;
}

#[tokio::test]
async fn handoff_opens_matching_session_with_an_editable_unsent_note() {
    let note = format!(
        "交接说明开始\n{}\n下一步继续实现",
        "已确认的工作和文件\n".repeat(24)
    );
    let mut world = World::new(vec![
        text_reply("原会话回答"),
        text_reply(&note),
        text_reply("收到修改后的说明"),
    ])
    .await;
    world.start_server().await;
    let a = world
        .open(&["--yolo", "-m", "deepseek-flash", "原任务"], "handoff")
        .await;
    a.wait_for("原会话回答").await;
    a.wait_idle().await;
    let original = world.only_session().await;
    a.type_line("/think low").await;
    a.wait_until("think low", |a| a.info().contains("think low"))
        .await;
    let before = world.snapshot(&original).await;
    a.type_line("/handoff 继续实现").await;
    a.wait_for("Edit the note and press Enter to send.").await;
    a.wait_for("下一步继续实现").await;
    let client = Client::new(&world.path("state/server.sock")).unwrap();
    let sessions = client.list_sessions().await.unwrap();
    assert_eq!(sessions.len(), 2);
    let new = sessions
        .iter()
        .find(|s| s.id != original)
        .unwrap()
        .id
        .clone();
    let created = world.snapshot(&new).await;
    assert_eq!(created.settings.sandbox_enabled, Some(false));
    a.wait_for("Sandbox off").await;
    assert_eq!(created.settings.cwd, before.settings.cwd);
    assert_eq!(created.settings.model, before.settings.model);
    assert_eq!(
        created.settings.reasoning_effort,
        before.settings.reasoning_effort
    );
    assert_eq!(
        created.settings.approval_policy,
        before.settings.approval_policy
    );
    assert!(created.turns.is_empty());
    assert_eq!(
        world.requests.lock().unwrap().len(),
        2,
        "never send the draft automatically"
    );
    assert_eq!(world.snapshot(&original).await, before);
    for _ in 0..27 {
        a.press(KeyCode::Up).await;
    }
    a.wait_for("交接说明开始").await;
    for _ in 0..27 {
        a.press(KeyCode::Down).await;
    }
    a.press(KeyCode::End).await;
    a.type_line("，先补测试").await;
    a.wait_for("收到修改后的说明").await;
    assert_eq!(
        world.snapshot(&new).await.turns[0].input,
        vec![canter_protocol::UserInput::Text {
            text: format!("{note}，先补测试")
        }]
    );
    assert_eq!(a.quit().await, new);
    let resumed = world.open(&["--resume", &original], "handoff-resume").await;
    resumed.wait_for("原会话回答").await;
    assert_eq!(resumed.quit().await, original);
    world.stop_server(Signal::SIGTERM).await;
}

#[tokio::test]
async fn handoff_cancellation_and_errors_leave_the_original_session_open() {
    let partial = format!(
        "data: {}\n\n",
        json!({"choices":[{"index":0,"delta":{"content":"unshown partial note"},"finish_reason":null}]})
    );
    let model_error = format!(
        "data: {}\n\n",
        json!({"choices":[{"index":0,"delta":{"content":"unshown model error"},"finish_reason":"aborted"}]})
    );
    let mut world = World::new(vec![
        text_reply("Original answer"),
        format!("hold:{partial}"),
        text_reply("   "),
        partial.clone(),
        partial,
        model_error.clone(),
        model_error,
    ])
    .await;
    // Exercise the final error after a real retry without waiting for ten backoffs.
    let config = world.path("state/config.json");
    let mut value: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    value["model_max_retries"] = json!(1);
    fs::write(config, serde_json::to_vec(&value).unwrap()).unwrap();
    world.start_server().await;
    let a = world.open(&["original task"], "handoff-errors").await;
    a.wait_for("Original answer").await;
    a.wait_idle().await;
    let original = world.only_session().await;
    let before = world.snapshot(&original).await;
    a.type_line("/handoff").await;
    a.wait_for("Writing the handoff note").await;
    tokio::time::timeout(WAIT, async {
        while world.requests.lock().unwrap().len() < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    a.frames_later(2).await;
    assert!(!a.screen().contains("unshown partial note"));
    a.press(KeyCode::Esc).await;
    a.wait_for("handoff  Stopped").await;
    assert_eq!(world.only_session().await, original);
    assert_eq!(world.snapshot(&original).await, before);
    // Let the cancelled HTTP response reach the server before retrying.
    a.frames_later(2).await;
    for expected in ["handoff note is empty", "network error", "server error"] {
        a.type_line("/handoff").await;
        a.wait_until(expected, |a| {
            a.screen()
                .lines()
                .any(|line| line.contains("Error:") && line.contains(expected))
        })
        .await;
        assert_eq!(world.only_session().await, original);
        assert_eq!(world.snapshot(&original).await, before);
        assert!(!a.screen().contains("unshown"));
    }
    assert_eq!(world.requests.lock().unwrap().len(), 7);
    assert_eq!(a.quit().await, original);
    world.stop_server(Signal::SIGTERM).await;
}

#[tokio::test]
async fn btw_is_private_streams_and_escape_cancels_it_before_the_main_tool() {
    let partial = format!(
        "data: {}\n\n",
        json!({"choices":[{"index":0,"delta":{"content":"**side answer**"},"finish_reason":null}]})
    );
    let mut world = World::new(vec![
        shell_reply("sleep 60"),
        format!("hold:{partial}"),
        text_reply("private final answer"),
        partial.clone(), // EOF after text: retry, then report exhaustion privately.
        partial,
    ])
    .await;
    let config = world.path("state/config.json");
    let mut value: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    value["model_max_retries"] = json!(1);
    fs::write(config, serde_json::to_vec(&value).unwrap()).unwrap();
    world.start_server().await;
    let a = world.open(&["--yolo", "start tool"], "btw-a").await;
    a.wait_until("running tool", |a| {
        // The command card's title while it is on screen (11-13: the extra
        // P2-197 row above the status line only shows once the title scrolls away).
        a.screen()
            .lines()
            .any(|line| line.starts_with("• Running sleep 60"))
            && a.status().contains("Ctrl+B to run in background")
    })
    .await;
    let id = world.only_session().await;
    let b = world.open(&["--resume", &id], "btw-b").await;
    b.wait_for("sleep 60").await;
    a.type_line("/btw private question").await;
    a.wait_for("btw  side answer").await;
    assert!(!b.screen().contains("private question"));
    assert!(!b.screen().contains("side answer"));
    a.type_line("/btw overlap").await;
    a.wait_for("already in progress").await;
    assert_eq!(world.requests.lock().unwrap().len(), 2);
    a.press_with(KeyCode::Char('c'), KeyModifiers::CONTROL)
        .await;
    a.frames_later(1).await;
    a.press(KeyCode::Esc).await;
    a.wait_for("Stopped").await;
    assert_eq!(
        world.snapshot(&id).await.turns[0].status,
        TurnStatus::InProgress
    );
    a.press(KeyCode::Esc).await;
    a.wait_for("Turn interrupted").await;
    a.wait_idle().await;
    assert_eq!(
        world.snapshot(&id).await.turns[0].status,
        TurnStatus::Interrupted
    );
    a.type_line("/btw").await;
    a.wait_for("Usage: /btw <question>").await;
    assert_eq!(world.requests.lock().unwrap().len(), 2);
    a.press_with(KeyCode::Char('c'), KeyModifiers::CONTROL)
        .await;
    a.frames_later(1).await;
    a.type_line("/btw try again").await;
    a.wait_for("private final answer").await;
    a.type_line("/btw broken connection").await;
    a.wait_for("retrying in").await;
    assert!(!b.screen().contains("retrying in"));
    a.wait_for("Error:").await;
    assert!(a.screen().contains("after 1 retry"));
    assert_eq!(world.requests.lock().unwrap().len(), 5);
    assert_eq!(world.snapshot(&id).await.turns.len(), 1);
    let events =
        fs::read_to_string(world.path(&format!("state/sessions/{id}/events.jsonl"))).unwrap();
    assert!(!events.contains("private question"));
    assert!(!events.contains("side answer"));
    assert!(!events.contains("private final answer"));
    a.quit().await;
    b.quit().await;
    let reopened = world.open(&["--resume", &id], "btw-reopened").await;
    reopened.wait_for("Turn interrupted").await;
    assert!(!reopened.screen().contains("private final answer"));
    reopened.quit().await;
    world.stop_server(Signal::SIGTERM).await;
}

#[tokio::test]
async fn rewind_conflict_repreviews_the_changed_file_before_confirming_delete() {
    let write = format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({"choices":[{"index":0,"delta":{"tool_calls":[{
            "index":0,"id":"write","type":"function",
            "function":{"name":"write","arguments":json!({"path":"rewind.txt","content":"model content"}).to_string()}
        }]},"finish_reason":"tool_calls"}]})
    );
    let mut world = World::new(vec![write, text_reply("file ready")]).await;
    world.start_server().await;
    let terminal = world.open(&["--yolo", "make file"], "rewind").await;
    terminal.wait_for("file ready").await;
    terminal.wait_idle().await;
    let id = world.only_session().await;
    let before = world.snapshot(&id).await;
    terminal.type_line("/rewind").await;
    terminal.wait_for("Rewind before which message?").await;
    terminal.press(KeyCode::Enter).await;
    terminal.wait_for("What should be rewound?").await;
    terminal.press(KeyCode::Enter).await;
    terminal.wait_for("Confirm rewind?").await;
    terminal.wait_for("will delete").await;
    fs::write(world.path("work/rewind.txt"), "user saved after preview").unwrap();
    terminal.press(KeyCode::Enter).await;
    terminal.wait_for("Changes since preview").await;
    terminal.wait_for("changed outside canter since then").await;
    assert_eq!(
        fs::read_to_string(world.path("work/rewind.txt")).unwrap(),
        "user saved after preview"
    );
    assert_eq!(world.snapshot(&id).await, before);
    terminal.press(KeyCode::Enter).await;
    terminal.wait_for("Deleted").await;
    assert!(!world.path("work/rewind.txt").exists());
    assert_eq!(world.requests.lock().unwrap().len(), 2);
    terminal
        .press_with(KeyCode::Char('c'), KeyModifiers::CONTROL)
        .await;
    terminal.frames_later(2).await;
    terminal.quit().await;
    world.stop_server(Signal::SIGTERM).await;
}

/// The welcome header is the terminal's own: on screen at the top of every
/// session opened, with that session's directory, but never in the session
/// on disk or in what the model is sent.
#[tokio::test]
async fn the_welcome_header_is_on_screen_only() {
    let mut world = World::new(vec![text_reply("回答一"), text_reply("回答二")]).await;
    world.start_server().await;
    let other = world.path("other");
    fs::create_dir(&other).unwrap();
    let title = format!("canter {}", canter::VERSION);
    let header = |terminal: &Terminal, dir: &Path| {
        let screen = terminal.screen();
        let lines: Vec<&str> = screen.lines().collect();
        assert!(lines[1].ends_with(&title), "{screen}");
        assert!(lines[2].ends_with(&dir.display().to_string()), "{screen}");
        assert!(lines[4].contains("Shift+Tab permissions"), "{screen}");
    };

    let b = Terminal::start(&["第一句"], world.context("canter-tui b", &other)).await;
    b.wait_for("回答一").await;
    b.wait_idle().await;
    header(&b, &other);
    let first = world.only_session().await;
    b.quit().await;

    let a = world.open(&["第二句"], "canter-tui a").await;
    a.wait_for("回答二").await;
    a.wait_idle().await;
    header(&a, &world.path("work"));
    // Switching sessions draws the header for the one switched to.
    a.type_line("/resume").await;
    a.wait_for("Which session to resume?").await;
    // The other directory's sessions show after Tab.
    a.press(KeyCode::Tab).await;
    a.wait_for("Tab this directory only").await;
    a.press(KeyCode::Down).await;
    a.press(KeyCode::Enter).await;
    a.wait_until("the first session", |a| {
        a.screen().contains("回答一") && !a.screen().contains("第二句")
    })
    .await;
    header(&a, &other);
    let second = a.quit().await;
    assert_eq!(second, first);

    // Resuming opens with it too.
    let c = world.open(&["--resume", &first], "canter-tui c").await;
    c.wait_for("回答一").await;
    header(&c, &other);
    c.quit().await;
    world.stop_server(Signal::SIGTERM).await;

    let sent = serde_json::to_string(&*world.requests.lock().unwrap()).unwrap();
    assert_eq!(world.requests.lock().unwrap().len(), 2);
    let mut stored = String::new();
    for entry in fs::read_dir(world.path("state/sessions")).unwrap() {
        stored += &fs::read_to_string(entry.unwrap().path().join("events.jsonl")).unwrap();
    }
    assert!(stored.contains("第二句"), "the sessions are on disk");
    for text in [
        title.as_str(),
        "Shift+Tab permissions",
        "Ctrl+F find",
        "▀",
        "▄",
    ] {
        assert!(!sent.contains(text), "{text:?} sent to the model");
        assert!(!stored.contains(text), "{text:?} in a session on disk");
    }
}

#[tokio::test]
async fn plan_approval_implements_in_place_or_starts_the_plan_in_a_fresh_session() {
    for choice in ['1', '2'] {
        let plan = "# Approved change\n\n1. Implement the change.\n2. Verify the behavior.";
        let proposal = format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{
            "index":0,"id":"proposal","type":"function","function":{"name":"submit_plan","arguments":json!({"plan":plan}).to_string()}
        }]},"finish_reason":"tool_calls"}]})
        );
        let mut world =
            World::new(vec![proposal, text_reply("Implementation session ready.")]).await;
        world.start_server().await;
        let terminal = world.open(&[], "canter-tui plan-test").await;
        terminal.wait_idle().await;
        let source = world.only_session().await;
        terminal.type_line("/plan").await;
        terminal
            .wait_until("Plan status", |t| {
                t.info().contains(" · Plan (then Always ask) ·")
            })
            .await;
        terminal.type_line("Plan this change.").await;
        terminal.wait_for("Implement this plan?").await;
        terminal.wait_for("Mode: Always ask").await;
        if choice == '2' {
            let client = Client::new(&world.path("state/server.sock")).unwrap();
            for (mode, text) in [
                ("queue", "Queued follow-up"),
                ("steer", "Steering correction"),
            ] {
                client.send_input(&source, &serde_json::from_value(json!({
                    "input":[{"type":"text","text":text}],"mode":mode,"clientName":"other terminal"
                })).unwrap()).await.unwrap();
            }
        }
        read_the_box().await;
        terminal
            .press_with(KeyCode::BackTab, KeyModifiers::SHIFT)
            .await;
        terminal.wait_for("Mode: Ask for execution").await;
        terminal.press(KeyCode::Char(choice)).await;
        terminal.wait_for("Implementation session ready.").await;
        if choice == '2' {
            terminal.wait_for("2 inputs withdrawn to draft").await;
            assert!(terminal.screen().contains("Queued follow-up"));
            assert!(terminal.screen().contains("Steering correction"));
            terminal
                .press_with(KeyCode::Char('c'), KeyModifiers::CONTROL)
                .await;
            terminal.frames_later(2).await;
        }
        terminal.wait_idle().await;
        let target = terminal.quit().await;
        let original = world.snapshot(&source).await;
        assert_eq!(original.status, SessionStatus::Idle);
        assert!(original.queued_inputs.is_empty());
        assert_eq!(original.turns.len(), 1);
        assert_eq!(world.requests.lock().unwrap().len(), 2);
        assert_eq!(
            original.turns[0].status,
            canter_protocol::TurnStatus::Completed
        );
        assert!(!original.settings.plan_mode);
        assert_eq!(
            original.settings.approval_policy,
            PermissionMode::AskForExecution
        );
        if choice == '1' {
            assert_eq!(target, source);
            let requests = world.requests.lock().unwrap();
            let messages = requests[1]["messages"].as_array().unwrap();
            assert!(messages.iter().any(|message| {
                message["role"] == "tool"
                    && message["content"]
                        .as_str()
                        .is_some_and(|text| text.contains("update_plan"))
            }));
        } else {
            assert_ne!(target, source);
            let fresh = world.snapshot(&target).await;
            assert_eq!(fresh.settings.cwd, original.settings.cwd);
            assert_eq!(
                fresh.settings.approval_policy,
                PermissionMode::AskForExecution
            );
            assert!(!fresh.settings.plan_mode);
            let canter_protocol::UserInput::Text { text } = &fresh.turns[0].input[0] else {
                panic!("first message must contain the plan")
            };
            assert!(text.contains(plan));
            assert!(text.contains("Implement this plan"));
            assert!(text.contains("update_plan"));
            assert!(!text.contains("Queued follow-up"));
            assert!(!text.contains("Steering correction"));
            let client = Client::new(&world.path("state/server.sock")).unwrap();
            assert_eq!(client.list_sessions().await.unwrap().len(), 2);
        }
        world.stop_server(Signal::SIGTERM).await;
    }
}

#[tokio::test]
async fn shell_prefix_approval_saves_exact_compound_prefixes_and_other_commands_still_ask() {
    let mut world = World::new(vec![
        shell_reply("touch first && mkdir first-dir"),
        shell_reply("touch second && mkdir second-dir"),
        shell_reply("cp first copied"),
        text_reply("Prefix rules checked."),
    ])
    .await;
    world.start_server().await;
    let terminal = world.open(&[], "canter-tui rules").await;
    terminal.type_line("Create markers").await;
    terminal
        .wait_for("Always allow commands starting with:")
        .await;
    terminal.wait_for(r#"["touch"]"#).await;
    terminal.wait_for(r#"["mkdir"]"#).await;
    read_the_box().await;
    terminal.press(KeyCode::Char('3')).await;
    terminal.wait_for("cp first copied").await;
    terminal.wait_for("Run this command?").await;
    let rules: Value =
        serde_json::from_slice(&fs::read(world.path("state/rules.json")).unwrap()).unwrap();
    assert_eq!(
        rules,
        json!({"rules":[{"pattern":["touch"],"decision":"allow"},{"pattern":["mkdir"],"decision":"allow"}]})
    );
    assert_eq!(
        fs::metadata(world.path("state/rules.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    for path in [
        "work/first",
        "work/first-dir",
        "work/second",
        "work/second-dir",
    ] {
        assert!(world.path(path).exists(), "{path}");
    }
    assert!(
        !world.path("home/.canter/rules.json").exists(),
        "server CANTER_HOME determines the global file"
    );
    read_the_box().await;
    terminal.press(KeyCode::Char('4')).await;
    terminal.wait_for("Prefix rules checked.").await;
    terminal.wait_idle().await;
    assert!(!world.path("work/copied").exists());
    terminal.quit().await;
    world.stop_server(Signal::SIGTERM).await;
}

/// Both last-session entry points ignore a newer persisted child in this cwd.
#[tokio::test]
async fn continue_and_exec_last_skip_child_sessions_after_restart() {
    use std::io::Write;
    let mut world = World::new(vec![
        text_reply("Parent answer"),
        text_reply("Continued parent"),
    ])
    .await;
    world.start_server().await;
    let cwd = world.path("work").canonicalize().unwrap();
    let terminal = Terminal::start(&["Parent task"], world.context("parent", &cwd)).await;
    terminal.wait_for("Parent answer").await;
    terminal.wait_idle().await;
    let parent_id = terminal.quit().await;
    let parent = world.snapshot(&parent_id).await;
    world.stop_server(Signal::SIGTERM).await;
    let directory = world.path("state/sessions/newer-child");
    fs::create_dir(&directory).unwrap();
    let mut file = fs::File::create(directory.join("events.jsonl")).unwrap();
    for (index, payload) in [
        json!({"type":"session.updated","settings":parent.settings}),
        json!({"type":"session.parent","parent":{"sessionId":parent_id,"turnId":parent.turns[0].id,"task":"Child task"}}),
    ].into_iter().enumerate() {
        let mut event = json!({"sessionId":"newer-child","seq":index+1,"timestamp":parent.updated_at+1000+index as i64});
        event.as_object_mut().unwrap().extend(payload.as_object().unwrap().clone());
        writeln!(file, "{event}").unwrap();
    }
    drop(file);
    world.start_server().await;
    let child = world.snapshot("newer-child").await;
    assert_eq!(
        child.agent.unwrap().status,
        canter_protocol::AgentStatus::Interrupted
    );
    for flag in ["-c", "--continue"] {
        let terminal = Terminal::start(&[flag], world.context("continue", &cwd)).await;
        terminal.wait_for("Parent answer").await;
        terminal.wait_idle().await;
        assert_eq!(terminal.quit().await, parent_id);
    }
    let client = Client::new(&world.path("state/server.sock")).unwrap();
    client
        .resume("newer-child", &world.context("child", &cwd).env)
        .await
        .unwrap();
    assert!(
        world.snapshot("newer-child").await.updated_at
            > world.snapshot(&parent_id).await.updated_at
    );
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_canter"))
        .args(["exec", "--last", "Continue parent"])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", world.path("home"))
        .env("CANTER_HOME", world.path("state"))
        .current_dir(&cwd)
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(world.snapshot(&parent_id).await.turns.len(), 2);
    assert!(world.snapshot("newer-child").await.turns.is_empty());
    world.stop_server(Signal::SIGTERM).await;
}

fn usage_reply(text: &str, prompt_tokens: u64) -> String {
    format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":"stop"}],
               "usage":{"prompt_tokens":prompt_tokens,"completion_tokens":1,
                        "total_tokens":prompt_tokens + 1}})
    )
}

/// P2-201: with two providers beside the top-level model, `-m` takes a
/// provider's model, `/model` goes provider first, the status bar follows
/// the new model at once, and the compaction its smaller window needs says
/// why. A model never configured says where to look.
#[tokio::test]
async fn model_choice_crosses_providers_and_the_status_bar_follows() {
    let mut world = World::new(vec![
        usage_reply("first answer", 50_000),
        text_reply("Summary."),
        usage_reply("after the switch", 2_000),
    ])
    .await;
    let path = world.path("state/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    config["providers"] = json!({
        "big": {"base_url": config["base_url"], "api_key": "test-only-big",
                "models": {"alpha": {"context_window": 1_048_576}}},
        "small": {"base_url": config["base_url"], "api_key": "test-only-small",
                  "models": {"beta": {"context_window": 100_000, "auto_compact_tokens": 15_000},
                             "gamma": {"context_window": 200_000, "image": true}}},
    });
    fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    world.start_server().await;

    let a = world
        .open(&["-m", "big/alpha", "hello"], "canter-tui a")
        .await;
    a.wait_for("first answer").await;
    a.wait_idle().await;
    assert!(
        a.info().starts_with("◆ big/alpha · ◐ think high"),
        "{}",
        a.info()
    );
    assert_eq!(world.requests.lock().unwrap()[0]["model"], "alpha");

    a.type_line("/model").await;
    a.wait_for(" Provider").await;
    let screen = a.screen();
    for row in [
        "default         3 models",
        "big (current)   1 model",
        "small           2 models",
    ] {
        assert!(screen.contains(row), "{screen}");
    }
    a.press(KeyCode::Down).await;
    a.press(KeyCode::Enter).await;
    a.wait_for(" Model · small").await;
    let screen = a.screen();
    for row in ["beta    100k context", "gamma   200k context · images"] {
        assert!(screen.contains(row), "{screen}");
    }
    a.press(KeyCode::Esc).await;
    a.wait_until("back to the providers", |a| {
        a.screen().contains(" Provider") && !a.screen().contains(" Model · small")
    })
    .await;
    a.press(KeyCode::Enter).await;
    a.wait_for(" Model · small").await;
    a.press(KeyCode::Enter).await;
    // The window and compaction line change before any request.
    a.wait_until("the status bar follows", |a| {
        a.info().starts_with("◆ small/beta · ◐ think high") && a.info().contains("50k/15k")
    })
    .await;
    assert_eq!(world.requests.lock().unwrap().len(), 1);

    a.type_line("go on").await;
    a.wait_for("after the switch").await;
    a.wait_idle().await;
    let screen = a.screen();
    let fit = screen
        .find("Compacting to fit small/beta (100k context)")
        .unwrap_or_else(|| panic!("{screen}"));
    assert!(fit < screen.find("Context compacted").unwrap(), "{screen}");
    {
        let requests = world.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(
            requests[1..]
                .iter()
                .all(|request| request["model"] == "beta")
        );
    }
    let id = a.quit().await;

    for args in [vec!["-m", "nope/x"], vec!["--resume", &id, "-m", "nope/x"]] {
        let terminal = world.open(&args, "canter-tui b").await;
        let error = tokio::time::timeout(WAIT, terminal.task)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("model is not in the configured model list")
                && error.ends_with(". Run /model to see configured models"),
            "{error}"
        );
    }
    world.stop_server(Signal::SIGTERM).await;
}
