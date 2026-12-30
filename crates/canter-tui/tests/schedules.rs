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
                kind: Default::default(),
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
                kind: Default::default(),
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
        counts: Default::default(),
        timezone: "Asia/Shanghai".into(),
        data: vec![
            ScheduleRun {
                id: "run-1".into(),
                schedule_id: "sched-1".into(),
                schedule_name: "Morning check".into(),
                trigger: ScheduleTrigger::Scheduled,
                status: ScheduleRunStatus::Completed,
                read: true,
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
                read: true,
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

    // Repeat Once -> Daily -> Weekdays, tab to Time, type "09:00", tab to Prompt (already filled),
    // tab to Name, type "CI check", tab to Mode, press Right once -> Ask for execution, Enter.
    assert_eq!(key(&mut ui, KeyCode::Right), None); // -> Daily
    assert_eq!(key(&mut ui, KeyCode::Right), None); // -> Weekdays
    assert_eq!(key(&mut ui, KeyCode::Tab), None); // -> Time
    type_str(&mut ui, "09:00");
    assert!(
        text(&ui).contains("Runs every weekday at 09:00"),
        "{}",
        text(&ui)
    );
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
            kind: Default::default(),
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
    assert!(edit_screen.contains("Daily"), "{edit_screen}");
    assert!(edit_screen.contains("09:00"), "{edit_screen}");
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
                    counts: Default::default(),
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

/// 2026-12-09 23:00:00Z == 2026-12-09 18:00 America/New_York (-05:00).
const NY_EVENING_MS: i64 = 1_796_857_200_000;

fn open_ny_form(ui: &mut Ui<TestBackend>, prompt: &str, now_ms: i64) {
    ui.app_mut().open_schedule_form_with_timezone(
        prompt,
        "America/New_York".into(),
        Some(-5 * 3600),
    );
    ui.app_mut().set_schedule_form_clock(now_ms);
    ui.draw(1000).unwrap();
}

fn form_ui() -> Ui<TestBackend> {
    let mut snapshot = SessionSnapshot::empty("s1");
    snapshot.settings.cwd = "/work/repo".into();
    snapshot.settings.model = "deepseek-flash".into();
    let mut ui = Ui::new(TestBackend::new(110, 35), App::new(snapshot, None, 0)).unwrap();
    ui.draw(1000).unwrap();
    ui
}

fn created_spec(action: Option<Action>) -> ScheduleSpec {
    match action {
        Some(Action::CreateSchedule(params)) => params.schedule,
        other => panic!("expected CreateSchedule, got {other:?}"),
    }
}

#[test]
fn schedule_form_supports_in_and_once_with_server_timezone() {
    use canter_protocol::{OnceTime, ScheduleInput};
    use canter_tui::schedules::resolve_schedule_input;

    let now_ms = NY_EVENING_MS;
    let mut ui = form_ui();

    // New form: Repeat Once, At In 30 minutes, live preview in server time.
    open_ny_form(&mut ui, "Ping CI", now_ms);
    let shown = text(&ui);
    for expected in [
        "Repeat:",
        "Once",
        "In 30 minutes",
        "Runs once at Wed 12-09 18:30 (in 30 min)",
        "server time America/New_York",
    ] {
        assert!(shown.contains(expected), "missing '{expected}':\n{shown}");
    }
    let action = key(&mut ui, KeyCode::Enter);
    assert_eq!(
        action,
        Some(Action::CreateSchedule(ScheduleCreateParams {
            name: None,
            kind: Default::default(),
            cwd: "/work/repo".into(),
            prompt: "Ping CI".into(),
            schedule: ScheduleSpec::Once {
                at: now_ms + 30 * 60_000,
            },
            model: Some("deepseek-flash".into()),
            reasoning_effort: Some(ReasoningEffort::High),
            approval_policy: Some(PermissionMode::AutoReview),
            paused: false,
        }))
    );

    // Custom… `18:30` at 18:00 NY -> same day 18:30 NY.
    open_ny_form(&mut ui, "Evening check", now_ms);
    assert_eq!(key(&mut ui, KeyCode::Tab), None); // -> At
    assert_eq!(key(&mut ui, KeyCode::Left), None); // In 30 minutes -> Custom…
    assert_eq!(key(&mut ui, KeyCode::Tab), None); // -> custom text
    type_str(&mut ui, "18:30");
    assert_eq!(
        created_spec(key(&mut ui, KeyCode::Enter)),
        ScheduleSpec::Once {
            at: now_ms + 30 * 60_000
        }
    );

    // Custom… also takes `in 1h30m`.
    open_ny_form(&mut ui, "Later", now_ms);
    assert_eq!(key(&mut ui, KeyCode::Tab), None);
    assert_eq!(key(&mut ui, KeyCode::Left), None);
    assert_eq!(key(&mut ui, KeyCode::Tab), None);
    type_str(&mut ui, "in 1h30m");
    assert_eq!(
        created_spec(key(&mut ui, KeyCode::Enter)),
        ScheduleSpec::Once {
            at: now_ms + 90 * 60_000
        }
    );

    // `17:30` at 18:00 NY -> rolls to next day 17:30 NY (+23h30m).
    let next_day_1730 = resolve_schedule_input(
        &ScheduleInput::Once(OnceTime::Time {
            hour: 17,
            minute: 30,
        }),
        now_ms,
        "America/New_York",
        Some(-5 * 3600),
    )
    .unwrap();
    assert_eq!(
        next_day_1730,
        ScheduleSpec::Once {
            at: now_ms + (23 * 60 + 30) * 60_000,
        }
    );

    // Custom… `2026-12-10 09:00` in Asia/Shanghai (+08:00) -> 2026-12-10 01:00:00Z.
    ui.app_mut().open_schedule_form_with_timezone(
        "Morning deploy",
        "Asia/Shanghai".into(),
        Some(8 * 3600),
    );
    ui.app_mut().set_schedule_form_clock(now_ms);
    ui.draw(1000).unwrap();
    assert_eq!(key(&mut ui, KeyCode::Tab), None);
    assert_eq!(key(&mut ui, KeyCode::Left), None);
    assert_eq!(key(&mut ui, KeyCode::Tab), None);
    type_str(&mut ui, "2026-12-10 09:00");
    assert_eq!(
        created_spec(key(&mut ui, KeyCode::Enter)),
        ScheduleSpec::Once {
            at: 1_796_864_400_000
        }
    );
}

#[test]
fn schedule_form_once_presets_hide_tonight_after_22_and_flag_past_times() {
    let now_ms = NY_EVENING_MS;
    let mut ui = form_ui();

    // In 1 hour.
    open_ny_form(&mut ui, "p", now_ms);
    assert_eq!(key(&mut ui, KeyCode::Tab), None);
    assert_eq!(key(&mut ui, KeyCode::Right), None);
    assert!(text(&ui).contains("In 1 hour"), "{}", text(&ui));
    assert_eq!(
        created_spec(key(&mut ui, KeyCode::Enter)),
        ScheduleSpec::Once {
            at: now_ms + 60 * 60_000
        }
    );

    // Tonight 22:00 at 18:00 NY -> +4h.
    open_ny_form(&mut ui, "p", now_ms);
    assert_eq!(key(&mut ui, KeyCode::Tab), None);
    assert_eq!(key(&mut ui, KeyCode::Right), None);
    assert_eq!(key(&mut ui, KeyCode::Right), None);
    assert!(text(&ui).contains("Tonight 22:00"), "{}", text(&ui));
    assert_eq!(
        created_spec(key(&mut ui, KeyCode::Enter)),
        ScheduleSpec::Once {
            at: now_ms + 4 * 3_600_000
        }
    );

    // Tomorrow 09:00 NY = 2026-12-10 14:00Z = +15h.
    open_ny_form(&mut ui, "p", now_ms);
    assert_eq!(key(&mut ui, KeyCode::Tab), None);
    for _ in 0..3 {
        assert_eq!(key(&mut ui, KeyCode::Right), None);
    }
    assert!(text(&ui).contains("Tomorrow 09:00"), "{}", text(&ui));
    assert_eq!(
        created_spec(key(&mut ui, KeyCode::Enter)),
        ScheduleSpec::Once {
            at: now_ms + 15 * 3_600_000
        }
    );

    // At 22:30 NY, Tonight 22:00 is not offered: In 1 hour -> Tomorrow 09:00.
    let late_ms = now_ms + 4 * 3_600_000 + 30 * 60_000;
    open_ny_form(&mut ui, "p", late_ms);
    assert_eq!(key(&mut ui, KeyCode::Tab), None);
    assert_eq!(key(&mut ui, KeyCode::Right), None);
    assert_eq!(key(&mut ui, KeyCode::Right), None);
    let shown = text(&ui);
    assert!(shown.contains("Tomorrow 09:00"), "{shown}");
    assert!(!shown.contains("Tonight"), "{shown}");

    // A past custom date is flagged live and blocks saving.
    open_ny_form(&mut ui, "p", now_ms);
    assert_eq!(key(&mut ui, KeyCode::Tab), None);
    assert_eq!(key(&mut ui, KeyCode::Left), None);
    assert_eq!(key(&mut ui, KeyCode::Tab), None);
    type_str(&mut ui, "2026-12-01 09:00");
    assert!(
        text(&ui).contains("That time has already passed."),
        "{}",
        text(&ui)
    );
    assert_eq!(key(&mut ui, KeyCode::Enter), None);
}

#[test]
fn schedule_form_builds_daily_weekly_and_cron_with_live_preview() {
    let now_ms = NY_EVENING_MS;
    let mut ui = form_ui();

    // Daily: empty time is flagged live, then 07:15.
    open_ny_form(&mut ui, "p", now_ms);
    assert_eq!(key(&mut ui, KeyCode::Right), None); // -> Daily
    assert_eq!(key(&mut ui, KeyCode::Tab), None); // -> Time
    assert!(
        text(&ui).contains("Enter a time like 09:00."),
        "{}",
        text(&ui)
    );
    type_str(&mut ui, "07:15");
    assert!(
        text(&ui).contains("Runs daily at 07:15 · next Thu 12-10 07:15 (in 13h 15m)"),
        "{}",
        text(&ui)
    );
    assert_eq!(
        created_spec(key(&mut ui, KeyCode::Enter)),
        ScheduleSpec::Daily {
            hour: 7,
            minute: 15
        }
    );

    // Weekly starts from Mon–Fri; Space turns Mon off, Sat on -> Tue–Sat at 08:00.
    open_ny_form(&mut ui, "p", now_ms);
    for _ in 0..3 {
        assert_eq!(key(&mut ui, KeyCode::Right), None); // -> Weekly
    }
    assert_eq!(key(&mut ui, KeyCode::Tab), None); // -> Days
    assert_eq!(key(&mut ui, KeyCode::Char(' ')), None); // Mon off
    for _ in 0..5 {
        assert_eq!(key(&mut ui, KeyCode::Right), None);
    }
    assert_eq!(key(&mut ui, KeyCode::Char(' ')), None); // Sat on
    assert_eq!(key(&mut ui, KeyCode::Tab), None); // -> Time
    type_str(&mut ui, "08:00");
    assert!(
        text(&ui).contains("Runs on Tue, Wed, Thu, Fri, Sat at 08:00"),
        "{}",
        text(&ui)
    );
    assert_eq!(
        created_spec(key(&mut ui, KeyCode::Enter)),
        ScheduleSpec::Weekly {
            days: vec![
                Weekday::Tue,
                Weekday::Wed,
                Weekday::Thu,
                Weekday::Fri,
                Weekday::Sat
            ],
            hour: 8,
            minute: 0,
        }
    );

    // Weekly with no day picked is flagged and blocks saving.
    open_ny_form(&mut ui, "p", now_ms);
    for _ in 0..3 {
        assert_eq!(key(&mut ui, KeyCode::Right), None);
    }
    assert_eq!(key(&mut ui, KeyCode::Tab), None); // -> Days
    for step in 0..5 {
        assert_eq!(key(&mut ui, KeyCode::Char(' ')), None);
        if step < 4 {
            assert_eq!(key(&mut ui, KeyCode::Right), None);
        }
    }
    assert!(
        text(&ui).contains("Pick at least one day."),
        "{}",
        text(&ui)
    );
    assert_eq!(key(&mut ui, KeyCode::Enter), None);

    // Cron: a bad expression is flagged live, a good one previews the next run.
    open_ny_form(&mut ui, "p", now_ms);
    for _ in 0..4 {
        assert_eq!(key(&mut ui, KeyCode::Right), None); // -> Cron
    }
    assert_eq!(key(&mut ui, KeyCode::Tab), None);
    type_str(&mut ui, "99 * * * *");
    assert!(
        text(&ui).contains("Invalid cron expression"),
        "{}",
        text(&ui)
    );
    for _ in 0.."99 * * * *".len() {
        assert_eq!(key(&mut ui, KeyCode::Backspace), None);
    }
    type_str(&mut ui, "0 9 * * 1-5");
    assert!(
        text(&ui).contains("Cron · next Thu 12-10 09:00 (in 15h)"),
        "{}",
        text(&ui)
    );
    assert_eq!(
        created_spec(key(&mut ui, KeyCode::Enter)),
        ScheduleSpec::Cron {
            expression: "0 9 * * 1-5".into()
        }
    );
}

#[test]
fn schedule_edit_form_backfills_each_kind_and_keeps_time_when_untouched() {
    let base = sample_schedules().data.remove(0);
    let with = |id: &str, spec: ScheduleSpec| Schedule {
        id: id.into(),
        name: format!("task {id}"),
        schedule: spec,
        ..base.clone()
    };
    let schedules = ScheduleListResponse {
        timezone: "Asia/Shanghai".into(),
        data: vec![
            with("daily", ScheduleSpec::Daily { hour: 9, minute: 0 }),
            with(
                "weekdays",
                ScheduleSpec::Weekly {
                    days: vec![
                        Weekday::Mon,
                        Weekday::Tue,
                        Weekday::Wed,
                        Weekday::Thu,
                        Weekday::Fri,
                    ],
                    hour: 8,
                    minute: 30,
                },
            ),
            with(
                "weekly",
                ScheduleSpec::Weekly {
                    days: vec![Weekday::Mon, Weekday::Fri],
                    hour: 10,
                    minute: 30,
                },
            ),
            with(
                "cron",
                ScheduleSpec::Cron {
                    expression: "0 9 * * 1-5".into(),
                },
            ),
            // 2026-12-10 09:00 Asia/Shanghai.
            with(
                "once",
                ScheduleSpec::Once {
                    at: 1_796_864_400_000,
                },
            ),
        ],
    };
    let runs = ScheduleRunListResponse {
        counts: Default::default(),
        timezone: "Asia/Shanghai".into(),
        data: Vec::new(),
    };
    let expected: [(&str, &[&str]); 5] = [
        ("daily", &["Repeat: < Daily >", "Time:   09:00"]),
        ("weekdays", &["Repeat: < Weekdays >", "Time:   08:30"]),
        (
            "weekly",
            &[
                "Repeat: < Weekly >",
                "[Mon]",
                "[Fri]",
                " Tue ",
                "Time:   10:30",
            ],
        ),
        ("cron", &["Repeat: < Cron >", "0 9 * * 1-5"]),
        ("once", &["Repeat: < Once >", "Custom…", "2026-12-10 09:00"]),
    ];

    let mut ui = form_ui();
    for (idx, (id, lines)) in expected.iter().enumerate() {
        ui.app_mut()
            .show_schedules(Ok((schedules.clone(), runs.clone())), None);
        ui.draw(1000).unwrap();
        // The list keeps its selection across refreshes: one row down from the last edited task.
        if idx > 0 {
            assert_eq!(key(&mut ui, KeyCode::Down), None);
        }
        assert_eq!(key(&mut ui, KeyCode::Char('e')), None);
        let shown = text(&ui);
        assert!(shown.contains("Edit schedule"), "{shown}");
        for line in *lines {
            assert!(shown.contains(line), "{id}: missing '{line}':\n{shown}");
        }
        // Only the name changes: the schedule is left out of the update.
        assert_eq!(key(&mut ui, KeyCode::Up), None); // Repeat -> Mode (wraps)
        assert_eq!(key(&mut ui, KeyCode::Up), None); // -> Name
        type_str(&mut ui, "!");
        match key(&mut ui, KeyCode::Enter) {
            Some(Action::UpdateSchedule {
                id: got, params, ..
            }) => {
                assert_eq!(&got, id);
                assert_eq!(params.name.as_deref(), Some(format!("task {id}!").as_str()));
                assert_eq!(params.schedule, None, "{id}");
            }
            other => panic!("{id}: expected UpdateSchedule, got {other:?}"),
        }
    }

    // Changing the time does send the new schedule (back up to the daily task first).
    ui.app_mut()
        .show_schedules(Ok((schedules.clone(), runs.clone())), None);
    ui.draw(1000).unwrap();
    for _ in 0..4 {
        assert_eq!(key(&mut ui, KeyCode::Up), None);
    }
    assert_eq!(key(&mut ui, KeyCode::Char('e')), None);
    assert_eq!(key(&mut ui, KeyCode::Tab), None); // -> Time
    assert_eq!(key(&mut ui, KeyCode::Backspace), None);
    type_str(&mut ui, "5");
    match key(&mut ui, KeyCode::Enter) {
        Some(Action::UpdateSchedule { params, .. }) => {
            assert_eq!(
                params.schedule,
                Some(ScheduleSpec::Daily { hour: 9, minute: 5 })
            );
        }
        other => panic!("expected UpdateSchedule, got {other:?}"),
    }
}

#[test]
fn schedules_list_shows_once_done_unknown_and_resume_error() {
    // 2026-12-09 18:30 Asia/Shanghai (+08:00) == 2026-12-09 10:30:00Z
    let done_at = 1_796_812_200_000i64;
    // 2026-12-10 09:00 Asia/Shanghai (+08:00) == 2026-12-10 01:00:00Z
    let upcoming_at = 1_796_864_400_000i64;

    let schedules = ScheduleListResponse {
        timezone: "Asia/Shanghai".into(),
        data: vec![
            Schedule {
                id: "sched-once-active".into(),
                name: "Upcoming once".into(),
                kind: Default::default(),
                cwd: "/work/repo".into(),
                prompt: "Run tomorrow".into(),
                schedule: ScheduleSpec::Once { at: upcoming_at },
                model: None,
                reasoning_effort: None,
                approval_policy: PermissionMode::AutoReview,
                paused: false,
                next_run_at: Some(upcoming_at),
                next_run_utc_offset_seconds: Some(8 * 3600),
                created_at: done_at - 60_000,
                updated_at: done_at - 60_000,
            },
            Schedule {
                id: "sched-once-done".into(),
                name: "Finished once".into(),
                kind: Default::default(),
                cwd: "/work/repo".into(),
                prompt: "Already ran".into(),
                schedule: ScheduleSpec::Once { at: done_at },
                model: None,
                reasoning_effort: None,
                approval_policy: PermissionMode::AutoReview,
                paused: true,
                next_run_at: None,
                next_run_utc_offset_seconds: None,
                created_at: done_at - 60_000,
                updated_at: done_at,
            },
            Schedule {
                id: "sched-unknown".into(),
                name: "Future type".into(),
                kind: Default::default(),
                cwd: "/work/repo".into(),
                prompt: "Keep schedule intact".into(),
                schedule: ScheduleSpec::Unknown,
                model: None,
                reasoning_effort: None,
                approval_policy: PermissionMode::AutoReview,
                paused: false,
                next_run_at: None,
                next_run_utc_offset_seconds: None,
                created_at: done_at - 60_000,
                updated_at: done_at - 60_000,
            },
        ],
    };
    let runs = ScheduleRunListResponse {
        counts: Default::default(),
        timezone: "Asia/Shanghai".into(),
        data: vec![ScheduleRun {
            id: "run-done".into(),
            schedule_id: "sched-once-done".into(),
            schedule_name: "Finished once".into(),
            trigger: ScheduleTrigger::Scheduled,
            status: ScheduleRunStatus::Completed,
            read: true,
            scheduled_at: done_at,
            started_at: Some(done_at),
            utc_offset_seconds: Some(8 * 3600),
            completed_at: Some(done_at + 5_000),
            missed_until: None,
            missed_count: None,
            session_id: Some("sess-done".into()),
            reason: None,
            cost: None,
        }],
    };

    let mut ui = Ui::new(
        TestBackend::new(120, 35),
        App::new(SessionSnapshot::empty("s1"), None, 0),
    )
    .unwrap();
    ui.app_mut().show_schedules(
        Ok((schedules, runs)),
        Some("scheduled time has passed; edit the time first".into()),
    );
    ui.draw(1000).unwrap();
    let shown = text(&ui);
    for expected in [
        "scheduled time has passed; edit the time first",
        "Upcoming once · once 12-10 09:00 · next 12-10 09:00",
        "Finished once · once 12-09 18:30 · done",
        "Future type · unknown · no next run",
    ] {
        assert!(shown.contains(expected), "missing '{expected}':\n{shown}");
    }

    // Editing the `unknown` task locks its schedule field and submits `schedule: None`.
    assert_eq!(key(&mut ui, KeyCode::Down), None); // Finished once
    assert_eq!(key(&mut ui, KeyCode::Down), None); // Future type
    assert_eq!(key(&mut ui, KeyCode::Char('e')), None);
    let edit_shown = text(&ui);
    assert!(
        edit_shown.contains("unknown (cannot edit schedule time)"),
        "{edit_shown}"
    );
    let update = key(&mut ui, KeyCode::Enter);
    assert!(
        matches!(
            update,
            Some(Action::UpdateSchedule {
                ref id,
                ref params,
                ..
            }) if id == "sched-unknown" && params.schedule.is_none()
        ),
        "expected UpdateSchedule with schedule: None for unknown task, got {update:?}"
    );
}
