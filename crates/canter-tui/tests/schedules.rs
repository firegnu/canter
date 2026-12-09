use canter_protocol::{
    PermissionMode, ReasoningEffort, Schedule, ScheduleCreateParams, ScheduleListResponse,
    ScheduleResponse, ScheduleRun, ScheduleRunListResponse, ScheduleRunStatus, ScheduleSpec,
    ScheduleTrigger, SessionSnapshot, UsageCost, Weekday,
};
use canter_tui::{Action, App, Ui};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::backend::TestBackend;

fn key(ui: &mut Ui<TestBackend>, code: KeyCode) -> Option<Action> {
    let result = ui
        .app_mut()
        .handle_key(KeyEvent::new(code, KeyModifiers::NONE), 1000);
    ui.draw(1000).unwrap();
    result
}

fn type_str(ui: &mut Ui<TestBackend>, s: &str) {
    for c in s.chars() {
        assert_eq!(key(ui, KeyCode::Char(c)), None);
    }
}

fn text(ui: &Ui<TestBackend>) -> String {
    let buffer = ui.backend().buffer();
    (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn sample_schedules() -> ScheduleListResponse {
    ScheduleListResponse {
        timezone: "Asia/Shanghai".into(),
        data: vec![
            Schedule {
                id: "sched-1".into(),
                name: "Morning check".into(),
                cwd: "/work/repo".into(),
                prompt: "Summarize git log".into(),
                schedule: ScheduleSpec::Daily { hour: 9, minute: 0 },
                model: Some("deepseek-flash".into()),
                reasoning_effort: Some(ReasoningEffort::High),
                approval_policy: PermissionMode::AutoReview,
                paused: false,
                next_run_at: Some(1_796_864_400_000),
                next_run_utc_offset_seconds: Some(8 * 3600),
                created_at: 1_796_800_000_000,
                updated_at: 1_796_800_000_000,
            },
            Schedule {
                id: "sched-2".into(),
                name: "Weekly audit".into(),
                cwd: "/work/repo".into(),
                prompt: "Audit deps".into(),
                schedule: ScheduleSpec::Weekly {
                    days: vec![Weekday::Mon, Weekday::Fri],
                    hour: 10,
                    minute: 30,
                },
                model: None,
                reasoning_effort: None,
                approval_policy: PermissionMode::AskForExecution,
                paused: true,
                next_run_at: None,
                next_run_utc_offset_seconds: None,
                created_at: 1_796_800_000_000,
                updated_at: 1_796_800_000_000,
            },
        ],
    }
}

fn sample_runs() -> ScheduleRunListResponse {
    ScheduleRunListResponse {
        timezone: "Asia/Shanghai".into(),
        data: vec![
            ScheduleRun {
                id: "run-1".into(),
                schedule_id: "sched-1".into(),
                schedule_name: "Morning check".into(),
                trigger: ScheduleTrigger::Scheduled,
                status: ScheduleRunStatus::Completed,
                scheduled_at: 1_796_800_000_000,
                started_at: Some(1_796_800_001_000),
                utc_offset_seconds: Some(8 * 3600),
                completed_at: Some(1_796_800_030_000),
                missed_until: None,
                missed_count: None,
                session_id: Some("sess-42".into()),
                reason: None,
                cost: Some(UsageCost {
                    usd: 0.12,
                    unknown: false,
                    chatgpt_plan: false,
                }),
            },
            ScheduleRun {
                id: "run-2".into(),
                schedule_id: "sched-2".into(),
                schedule_name: "Weekly audit".into(),
                trigger: ScheduleTrigger::Manual,
                status: ScheduleRunStatus::WaitingApproval,
                scheduled_at: 1_796_800_500_000,
                started_at: Some(1_796_800_500_000),
                utc_offset_seconds: Some(8 * 3600),
                completed_at: None,
                missed_until: None,
                missed_count: None,
                session_id: Some("sess-99".into()),
                reason: None,
                cost: Some(UsageCost {
                    usd: 0.0,
                    unknown: true,
                    chatgpt_plan: false,
                }),
            },
        ],
    }
}

#[test]
fn schedule_slash_command_opens_form_prefills_prompt_and_submits() {
    let mut snapshot = SessionSnapshot::empty("s1");
    snapshot.settings.cwd = "/work/repo".into();
    snapshot.settings.model = "deepseek-flash".into();
    snapshot.settings.reasoning_effort = ReasoningEffort::Medium;

    let mut ui = Ui::new(TestBackend::new(110, 35), App::new(snapshot, None, 0)).unwrap();
    ui.draw(1000).unwrap();

    // Typing `/schedule Check CI status` dispatches OpenScheduleForm with prefilled text.
    type_str(&mut ui, "/schedule Check CI status");
    assert_eq!(
        key(&mut ui, KeyCode::Enter),
        Some(Action::OpenScheduleForm("Check CI status".into()))
    );

    // Opening the form displays session directory, model, effort, prefilled prompt, and Auto review default.
    ui.app_mut().open_schedule_form("Check CI status");
    ui.draw(1000).unwrap();
    let shown = text(&ui);
    for expected in [
        "New schedule",
        "/work/repo",
        "deepseek-flash",
        "medium",
        "Check CI status",
        "Auto review",
    ] {
        assert!(shown.contains(expected), "missing '{expected}':\n{shown}");
    }

    // Fill When = "mon-fri 09:00", tab to Prompt (already filled), tab to Name, type "CI check",
    // tab to Mode, press Right once -> Ask for execution, press Enter -> CreateSchedule.
    type_str(&mut ui, "mon-fri 09:00");
    assert_eq!(key(&mut ui, KeyCode::Tab), None); // -> Prompt
    assert_eq!(key(&mut ui, KeyCode::Tab), None); // -> Name
    type_str(&mut ui, "CI check");
    assert_eq!(key(&mut ui, KeyCode::Tab), None); // -> Mode
    assert_eq!(key(&mut ui, KeyCode::Right), None); // -> AskForExecution
    assert!(text(&ui).contains("Ask for execution"));

    let action = key(&mut ui, KeyCode::Enter);
    assert_eq!(
        action,
        Some(Action::CreateSchedule(ScheduleCreateParams {
            name: Some("CI check".into()),
            cwd: "/work/repo".into(),
            prompt: "Check CI status".into(),
            schedule: ScheduleSpec::Weekly {
                days: vec![
                    Weekday::Mon,
                    Weekday::Tue,
                    Weekday::Wed,
                    Weekday::Thu,
                    Weekday::Fri,
                ],
                hour: 9,
                minute: 0,
            },
            model: Some("deepseek-flash".into()),
            reasoning_effort: Some(ReasoningEffort::Medium),
            approval_policy: Some(PermissionMode::AskForExecution),
            paused: false,
        }))
    );

    // On creation success, confirmation line with next run time is shown.
    ui.app_mut().schedule_created(&ScheduleResponse {
        timezone: "Asia/Shanghai".into(),
        schedule: sample_schedules().data.remove(0),
    });
    ui.draw(1000).unwrap();
    let after = text(&ui);
    assert!(after.contains("Scheduled \"Morning check\""), "{after}");
    assert!(after.contains("next run:"), "{after}");
}

#[test]
fn schedules_manager_supports_pause_run_edit_delete_confirm_and_open_session() {
    let mut ui = Ui::new(
        TestBackend::new(110, 35),
        App::new(SessionSnapshot::empty("s1"), None, 0),
    )
    .unwrap();
    ui.app_mut()
        .show_schedules(Ok((sample_schedules(), sample_runs())), None);
    ui.draw(1000).unwrap();

    let shown = text(&ui);
    for expected in [
        "Schedules · 2 tasks · Asia/Shanghai",
        "Morning check",
        "daily 09:00",
        "auto-review",
        "Weekly audit",
        "paused",
        "Recent runs",
        "completed",
        "$0.12",
        "waiting approval",
        "unknown",
        "p pause/resume · r run · e edit · d delete",
    ] {
        assert!(shown.contains(expected), "missing '{expected}':\n{shown}");
    }

    // Pause task 0 (`sched-1`, currently active).
    assert_eq!(
        key(&mut ui, KeyCode::Char('p')),
        Some(Action::ToggleSchedulePause {
            id: "sched-1".into(),
            pause: true,
        })
    );

    // Run task 0 now.
    assert_eq!(
        key(&mut ui, KeyCode::Char('r')),
        Some(Action::RunSchedule("sched-1".into()))
    );

    // Edit task 0 opens the same form prefilled with its values, and Enter submits UpdateSchedule.
    assert_eq!(key(&mut ui, KeyCode::Char('e')), None);
    let edit_screen = text(&ui);
    assert!(edit_screen.contains("Edit schedule"), "{edit_screen}");
    assert!(edit_screen.contains("daily 09:00"), "{edit_screen}");
    assert!(edit_screen.contains("Morning check"), "{edit_screen}");
    let update = key(&mut ui, KeyCode::Enter);
    assert!(
        matches!(
            update,
            Some(Action::UpdateSchedule {
                ref id,
                return_to_list: true,
                ..
            }) if id == "sched-1"
        ),
        "expected UpdateSchedule, got {update:?}"
    );

    // Reopen list, move to task 1 (`sched-2`, paused), test delete confirmation (Esc cancels, y confirms).
    ui.app_mut()
        .show_schedules(Ok((sample_schedules(), sample_runs())), None);
    ui.draw(1000).unwrap();
    assert_eq!(key(&mut ui, KeyCode::Down), None); // -> sched-2
    assert_eq!(
        key(&mut ui, KeyCode::Char('p')),
        Some(Action::ToggleSchedulePause {
            id: "sched-2".into(),
            pause: false,
        })
    );
    assert_eq!(key(&mut ui, KeyCode::Char('d')), None);
    assert!(text(&ui).contains("Delete schedule \"Weekly audit\"?"));
    assert_eq!(key(&mut ui, KeyCode::Esc), None); // cancel confirm
    assert!(text(&ui).contains("Recent runs"));
    assert_eq!(key(&mut ui, KeyCode::Char('d')), None);
    assert_eq!(
        key(&mut ui, KeyCode::Char('y')),
        Some(Action::DeleteSchedule("sched-2".into()))
    );

    // Close and reopen list, navigate down to run 0 (`run-1`, session `sess-42`) and press Enter -> opens session.
    assert_eq!(key(&mut ui, KeyCode::Esc), None);
    ui.app_mut()
        .show_schedules(Ok((sample_schedules(), sample_runs())), None);
    ui.draw(1000).unwrap();
    assert_eq!(key(&mut ui, KeyCode::Down), None); // sched-2
    assert_eq!(key(&mut ui, KeyCode::Down), None); // run-1
    assert!(text(&ui).contains("Enter open session"));
    assert_eq!(
        key(&mut ui, KeyCode::Enter),
        Some(Action::OpenScheduledSession("sess-42".into()))
    );
}

#[test]
fn schedules_shows_upgrade_hint_on_old_server_error() {
    let mut ui = Ui::new(
        TestBackend::new(110, 35),
        App::new(SessionSnapshot::empty("s1"), None, 0),
    )
    .unwrap();
    ui.app_mut().show_schedules(
        Err("This server does not support schedules; run canter serve --replace and retry".into()),
        None,
    );
    ui.draw(1000).unwrap();
    let shown = text(&ui);
    assert!(
        shown.contains("This server does not support schedules"),
        "{shown}"
    );
}

// Rework item 12 / Re-review item 3 (TUI side): creation confirmation, schedule list,
// and run history format timestamps using the server-provided per-instant UTC offset
// rather than client-bundled timezone rules.
#[test]
fn schedules_display_converts_timestamps_to_server_timezone() {
    // 1. 2026-12-10T01:00:00Z with Asia/Shanghai (+08:00) => 2026-12-10 09:00
    // 2. 2026-12-10T16:00:00Z with America/Vancouver (-07:00, 2026f permanent DST) => 2026-12-10 09:00
    for (tz, fixed_ms, offset_secs, expected_full, expected_short) in [
        (
            "Asia/Shanghai",
            1_796_864_400_000i64,
            8 * 3600,
            "2026-12-10 09:00 (Asia/Shanghai)",
            "12-10 09:00",
        ),
        (
            "America/Vancouver",
            1_796_918_400_000i64,
            -7 * 3600,
            "2026-12-10 09:00 (America/Vancouver)",
            "12-10 09:00",
        ),
        (
            "America/New_York",
            1_796_864_400_000i64,
            -5 * 3600,
            "2026-12-09 20:00 (America/New_York)",
            "12-09 20:00",
        ),
    ] {
        let mut ui = Ui::new(
            TestBackend::new(120, 35),
            App::new(SessionSnapshot::empty("s1"), None, 0),
        )
        .unwrap();

        let mut task = sample_schedules().data.remove(0);
        task.next_run_at = Some(fixed_ms);
        task.next_run_utc_offset_seconds = Some(offset_secs);
        ui.app_mut().schedule_created(&ScheduleResponse {
            timezone: tz.into(),
            schedule: task.clone(),
        });
        ui.draw(1000).unwrap();
        let notice = text(&ui);
        assert!(
            notice.contains(expected_full),
            "expected creation notice '{expected_full}' for {tz}:\n{notice}"
        );

        let mut run = sample_runs().data.remove(0);
        run.scheduled_at = fixed_ms;
        run.started_at = Some(fixed_ms);
        run.utc_offset_seconds = Some(offset_secs);
        ui.app_mut().show_schedules(
            Ok((
                ScheduleListResponse {
                    timezone: tz.into(),
                    data: vec![task],
                },
                ScheduleRunListResponse {
                    timezone: tz.into(),
                    data: vec![run],
                },
            )),
            None,
        );
        ui.draw(1000).unwrap();
        let view = text(&ui);
        assert!(
            view.contains(&format!("Schedules · 1 task · {tz}")),
            "expected timezone header for {tz}:\n{view}"
        );
        assert!(
            view.contains(&format!("next {expected_short}")),
            "expected next run '{expected_short}' for {tz}:\n{view}"
        );
        assert!(
            view.contains(&format!("{expected_short}  Morning check")),
            "expected run timestamp '{expected_short}' for {tz}:\n{view}"
        );
    }
}
