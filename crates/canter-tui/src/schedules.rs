//! `/schedule` creation/edit form and `/schedules` task & run manager (P2-325).

use crate::{
    app::Action,
    approval::shorten_home,
    report::{Part, Report, clean},
    theme,
    usage::format_cost,
};
use canter_protocol::{
    PermissionMode, ReasoningEffort, Schedule, ScheduleCreateParams, ScheduleListResponse,
    ScheduleRun, ScheduleRunListResponse, ScheduleRunStatus, ScheduleTrigger, ScheduleUpdateParams,
    SessionSnapshot, parse_schedule_input,
};
use chrono::{DateTime, FixedOffset, Local};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{style::Style, text::Span};

const MODES: [PermissionMode; 4] = [
    PermissionMode::AutoReview,
    PermissionMode::AskForExecution,
    PermissionMode::AlwaysAsk,
    PermissionMode::AllowAll,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FormField {
    When,
    Prompt,
    Name,
    Mode,
}

impl FormField {
    const ALL: [Self; 4] = [Self::When, Self::Prompt, Self::Name, Self::Mode];

    fn next(self) -> Self {
        let idx = Self::ALL.iter().position(|&f| f == self).unwrap_or(0);
        Self::ALL[(idx + 1) % Self::ALL.len()]
    }

    fn prev(self) -> Self {
        let idx = Self::ALL.iter().position(|&f| f == self).unwrap_or(0);
        Self::ALL[(idx + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

pub(crate) struct Form {
    pub editing_id: Option<String>,
    pub return_to_list: bool,
    pub cwd: String,
    pub model: Option<String>,
    pub effort: Option<ReasoningEffort>,
    pub when: String,
    pub prompt: String,
    pub name: String,
    pub mode: PermissionMode,
    pub field: FormField,
    pub error: Option<String>,
}

impl Form {
    pub fn new_from_session(snapshot: &SessionSnapshot, prefill_prompt: &str) -> Self {
        let model =
            (!snapshot.settings.model.trim().is_empty()).then(|| snapshot.settings.model.clone());
        let effort = (snapshot.settings.reasoning_effort != ReasoningEffort::Unknown)
            .then_some(snapshot.settings.reasoning_effort);
        Self {
            editing_id: None,
            return_to_list: false,
            cwd: snapshot.settings.cwd.clone(),
            model,
            effort,
            when: String::new(),
            prompt: prefill_prompt.trim().to_string(),
            name: String::new(),
            mode: PermissionMode::AutoReview,
            field: FormField::When,
            error: None,
        }
    }

    pub fn from_schedule(schedule: &Schedule) -> Self {
        Self {
            editing_id: Some(schedule.id.clone()),
            return_to_list: true,
            cwd: schedule.cwd.clone(),
            model: schedule.model.clone(),
            effort: schedule.reasoning_effort,
            when: schedule.schedule.display(),
            prompt: schedule.prompt.clone(),
            name: schedule.name.clone(),
            mode: if schedule.approval_policy == PermissionMode::Unknown {
                PermissionMode::AutoReview
            } else {
                schedule.approval_policy
            },
            field: FormField::When,
            error: None,
        }
    }

    pub fn paste(&mut self, text: &str) {
        let cleaned = text.replace(['\r', '\n'], " ");
        match self.field {
            FormField::When => self.when.push_str(&cleaned),
            FormField::Prompt => self.prompt.push_str(&cleaned),
            FormField::Name => self.name.push_str(&cleaned),
            FormField::Mode => {}
        }
        self.error = None;
    }

    fn cycle_mode(&mut self, forward: bool) {
        let idx = MODES.iter().position(|&m| m == self.mode).unwrap_or(0);
        let next = if forward {
            (idx + 1) % MODES.len()
        } else {
            (idx + MODES.len() - 1) % MODES.len()
        };
        self.mode = MODES[next];
        self.error = None;
    }

    fn active_text_mut(&mut self) -> Option<&mut String> {
        match self.field {
            FormField::When => Some(&mut self.when),
            FormField::Prompt => Some(&mut self.prompt),
            FormField::Name => Some(&mut self.name),
            FormField::Mode => None,
        }
    }

    /// Returns `Some(action)` when the form should submit or close, `None` to keep editing.
    pub fn handle_key(&mut self, key: KeyEvent) -> Option<FormOutcome> {
        if key.kind != KeyEventKind::Press {
            return None;
        }
        if key.code == KeyCode::Esc {
            return Some(if self.return_to_list {
                FormOutcome::Action(Action::Schedules)
            } else {
                FormOutcome::Close
            });
        }
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('c' | 'd'))
        {
            return Some(FormOutcome::Close);
        }
        match key.code {
            KeyCode::Tab | KeyCode::Down => {
                self.field = self.field.next();
            }
            KeyCode::BackTab | KeyCode::Up => {
                self.field = self.field.prev();
            }
            KeyCode::Left if self.field == FormField::Mode => self.cycle_mode(false),
            KeyCode::Right | KeyCode::Char(' ') if self.field == FormField::Mode => {
                self.cycle_mode(true);
            }
            KeyCode::Backspace => {
                if let Some(buf) = self.active_text_mut() {
                    buf.pop();
                    self.error = None;
                }
            }
            KeyCode::Enter => {
                return self.submit();
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                if let Some(buf) = self.active_text_mut() {
                    buf.push(c);
                    self.error = None;
                }
            }
            _ => {}
        }
        None
    }

    fn submit(&mut self) -> Option<FormOutcome> {
        let schedule = match parse_schedule_input(&self.when) {
            Ok(spec) => spec,
            Err(error) => {
                self.error = Some(error);
                self.field = FormField::When;
                return None;
            }
        };
        if self.prompt.trim().is_empty() {
            self.error = Some("Enter a prompt for this schedule.".into());
            self.field = FormField::Prompt;
            return None;
        }
        let name = {
            let trimmed = self.name.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        };
        if let Some(id) = &self.editing_id {
            let params = ScheduleUpdateParams {
                name: Some(name.unwrap_or_default()),
                cwd: None,
                prompt: Some(self.prompt.trim().to_string()),
                schedule: Some(schedule),
                model: None,
                reasoning_effort: None,
                clear_reasoning_effort: false,
                approval_policy: Some(self.mode),
                paused: None,
            };
            Some(FormOutcome::Action(Action::UpdateSchedule {
                id: id.clone(),
                params,
                return_to_list: self.return_to_list,
            }))
        } else {
            let params = ScheduleCreateParams {
                name,
                cwd: self.cwd.clone(),
                prompt: self.prompt.trim().to_string(),
                schedule,
                model: self.model.clone(),
                reasoning_effort: self.effort,
                approval_policy: Some(self.mode),
                paused: false,
            };
            Some(FormOutcome::Action(Action::CreateSchedule(params)))
        }
    }

    pub fn report(&self, home: Option<&str>) -> Report {
        let heading = if self.editing_id.is_some() {
            "Edit schedule"
        } else {
            "New schedule"
        };
        let cwd_shown = shorten_home(&self.cwd, home);
        let model_shown = self.model.as_deref().unwrap_or("server default");
        let effort_shown = self.effort.map(|e| e.as_str()).unwrap_or("model default");
        let mut body = vec![
            Part::Line(vec![
                Span::styled("   Directory: ", theme::secondary()),
                Span::styled(clean(&cwd_shown), theme::secondary()),
            ]),
            Part::Line(vec![
                Span::styled("   Model:     ", theme::secondary()),
                Span::styled(
                    format!("{} · Effort: {effort_shown}", clean(model_shown)),
                    theme::secondary(),
                ),
            ]),
            Part::blank(),
            field_line(
                self.field == FormField::When,
                "When:  ",
                &self.when,
                "09:00, mon-fri 09:00, or 5-field cron",
            ),
            field_line(
                self.field == FormField::Prompt,
                "Prompt:",
                &self.prompt,
                "what should canter do?",
            ),
            field_line(
                self.field == FormField::Name,
                "Name:  ",
                &self.name,
                "(optional; derived from prompt)",
            ),
            mode_line(self.field == FormField::Mode, self.mode),
        ];
        if let Some(error) = &self.error {
            body.push(Part::blank());
            body.push(Part::Wrap {
                indent: 3,
                text: clean(error),
                style: theme::failure(),
                rows: 4,
            });
        }
        Report::new(crate::report::title(heading, ""), body, Vec::new())
            .keys(" Tab/↑↓ field · ←→ mode · Enter save · Esc cancel")
    }
}

pub(crate) enum FormOutcome {
    Close,
    Action(Action),
}

fn field_line(active: bool, label: &str, value: &str, placeholder: &str) -> Part {
    let marker = if active { " › " } else { "   " };
    let label_style = if active {
        theme::accent().bold()
    } else {
        Style::default()
    };
    let mut spans = vec![Span::styled(format!("{marker}{label} "), label_style)];
    if value.is_empty() {
        if active {
            spans.push(Span::styled("▏", theme::accent()));
        }
        spans.push(Span::styled(placeholder.to_string(), theme::secondary()));
    } else {
        spans.push(Span::raw(clean(value)));
        if active {
            spans.push(Span::styled("▏", theme::accent()));
        }
    }
    Part::Line(spans)
}

fn mode_line(active: bool, mode: PermissionMode) -> Part {
    let marker = if active { " › " } else { "   " };
    let label_style = if active {
        theme::accent().bold()
    } else {
        Style::default()
    };
    let text = mode_label(mode);
    let value_span = if active {
        Span::styled(format!("< {text} >"), theme::accent().bold())
    } else {
        Span::raw(text.to_string())
    };
    Part::Line(vec![
        Span::styled(format!("{marker}Mode:   "), label_style),
        value_span,
    ])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Entry {
    Task(usize),
    Run(usize),
}

pub(crate) struct View {
    pub schedules: ScheduleListResponse,
    pub runs: ScheduleRunListResponse,
    pub selected: usize,
    pub confirming_delete: Option<String>,
    pub message: Option<String>,
}

impl View {
    pub fn new(schedules: ScheduleListResponse, runs: ScheduleRunListResponse) -> Self {
        Self {
            schedules,
            runs,
            selected: 0,
            confirming_delete: None,
            message: None,
        }
    }

    pub fn entries(&self) -> Vec<Entry> {
        let mut out = Vec::with_capacity(self.schedules.data.len() + self.runs.data.len());
        for i in 0..self.schedules.data.len() {
            out.push(Entry::Task(i));
        }
        for i in 0..self.runs.data.len() {
            out.push(Entry::Run(i));
        }
        out
    }

    pub fn clamp_selection(&mut self) {
        let len = self.schedules.data.len() + self.runs.data.len();
        if len == 0 {
            self.selected = 0;
        } else {
            self.selected = self.selected.min(len - 1);
        }
    }

    pub fn selected_entry(&self) -> Option<Entry> {
        self.entries().get(self.selected).copied()
    }

    pub fn selected_task(&self) -> Option<&Schedule> {
        match self.selected_entry()? {
            Entry::Task(i) => self.schedules.data.get(i),
            Entry::Run(_) => None,
        }
    }

    pub fn selected_run(&self) -> Option<&ScheduleRun> {
        match self.selected_entry()? {
            Entry::Run(i) => self.runs.data.get(i),
            Entry::Task(_) => None,
        }
    }

    pub fn report(&self) -> Report {
        let count = self.schedules.data.len();
        let count_label = if count == 1 {
            "1 task".to_string()
        } else {
            format!("{count} tasks")
        };
        let sample_task = self
            .schedules
            .data
            .iter()
            .find_map(|s| s.next_run_at.map(|ms| (ms, s.next_run_utc_offset_seconds)));
        let sample_run = self
            .runs
            .data
            .first()
            .map(|r| (r.started_at.unwrap_or(r.scheduled_at), r.utc_offset_seconds));
        let (sample_ms, sample_offset) = match sample_task.or(sample_run) {
            Some((ms, off)) => (Some(ms), off),
            None => (None, None),
        };
        let tz_label = timezone_label(&self.schedules.timezone, sample_ms, sample_offset);
        let detail = format!("{count_label} · {}", clean(&tz_label));

        if let Some(id) = &self.confirming_delete {
            let name = self
                .schedules
                .data
                .iter()
                .find(|s| &s.id == id)
                .map(|s| s.name.as_str())
                .unwrap_or(id.as_str());
            return Report::new(
                crate::report::title("Schedules", &detail),
                vec![
                    Part::Wrap {
                        indent: 1,
                        text: format!("Delete schedule \"{}\"?", clean(name)),
                        style: Style::default(),
                        rows: usize::MAX,
                    },
                    Part::Line(vec![Span::styled(
                        " Past run records will be kept.",
                        theme::secondary(),
                    )]),
                ],
                Vec::new(),
            )
            .keys(" y confirm · n/Esc cancel");
        }

        let mut body = Vec::new();
        let mut focus = None;

        if let Some(message) = &self.message {
            body.push(Part::Wrap {
                indent: 1,
                text: clean(message),
                style: theme::accent(),
                rows: 2,
            });
            body.push(Part::blank());
        }

        body.push(Part::Line(vec![Span::styled(
            " Tasks",
            Style::new().bold(),
        )]));
        if self.schedules.data.is_empty() {
            body.push(Part::Line(vec![Span::styled(
                "   (no scheduled tasks — use /schedule to create one)",
                theme::secondary(),
            )]));
        } else {
            for (idx, task) in self.schedules.data.iter().enumerate() {
                let is_selected = self.selected == idx;
                if is_selected {
                    focus = Some(body.len());
                }
                let marker = if is_selected { " › " } else { "   " };
                let name_style = if is_selected {
                    theme::accent().bold()
                } else {
                    Style::default()
                };
                let next_span = if task.paused {
                    Span::styled("paused", theme::warning())
                } else if let Some(next) = task.next_run_at {
                    Span::styled(
                        format!(
                            "next {}",
                            format_timestamp_in(
                                next,
                                task.next_run_utc_offset_seconds,
                                &self.schedules.timezone,
                                "%m-%d %H:%M",
                            )
                        ),
                        theme::secondary(),
                    )
                } else {
                    Span::styled("no next run", theme::secondary())
                };
                body.push(Part::Line(vec![
                    Span::styled(format!("{marker}{}", clean(&task.name)), name_style),
                    Span::styled(
                        format!(" · {} · ", clean(&task.schedule.display())),
                        theme::secondary(),
                    ),
                    next_span,
                    Span::styled(
                        format!(" · {}", mode_short(task.approval_policy)),
                        theme::secondary(),
                    ),
                ]));
            }
        }

        body.push(Part::blank());
        body.push(Part::Line(vec![Span::styled(
            " Recent runs",
            Style::new().bold(),
        )]));
        if self.runs.data.is_empty() {
            body.push(Part::Line(vec![Span::styled(
                "   (no recent runs)",
                theme::secondary(),
            )]));
        } else {
            let task_count = self.schedules.data.len();
            for (idx, run) in self.runs.data.iter().enumerate() {
                let entry_idx = task_count + idx;
                let is_selected = self.selected == entry_idx;
                if is_selected {
                    focus = Some(body.len());
                }
                let marker = if is_selected { " › " } else { "   " };
                let run_tz = if self.runs.timezone.trim().is_empty() {
                    self.schedules.timezone.as_str()
                } else {
                    self.runs.timezone.as_str()
                };
                let when = format_timestamp_in(
                    run.started_at.unwrap_or(run.scheduled_at),
                    run.utc_offset_seconds,
                    run_tz,
                    "%m-%d %H:%M",
                );
                let trigger = if run.trigger == ScheduleTrigger::Manual {
                    " · manual"
                } else {
                    ""
                };
                let (status_text, status_style) = run_status_display(run.status);
                let cost_text = run
                    .cost
                    .as_ref()
                    .map(format_cost)
                    .unwrap_or_else(|| "—".into());
                let lead_style = if is_selected {
                    theme::accent().bold()
                } else {
                    Style::default()
                };
                body.push(Part::Line(vec![
                    Span::styled(
                        format!("{marker}{when}  {}", clean(&run.schedule_name)),
                        lead_style,
                    ),
                    Span::styled(format!("{trigger} · "), theme::secondary()),
                    Span::styled(status_text, status_style),
                    Span::styled(format!(" · {cost_text}"), theme::secondary()),
                ]));
                if let Some(reason) = &run.reason {
                    body.push(Part::Wrap {
                        indent: 5,
                        text: clean(reason),
                        style: theme::secondary(),
                        rows: 2,
                    });
                }
            }
        }

        let keys = match self.selected_entry() {
            Some(Entry::Task(_)) => {
                " ↑↓ select · p pause/resume · r run · e edit · d delete · Esc close"
            }
            Some(Entry::Run(i)) => {
                if self
                    .runs
                    .data
                    .get(i)
                    .is_some_and(|run| run.session_id.is_some())
                {
                    " ↑↓ select · Enter open session · Esc close"
                } else {
                    " ↑↓ select · Esc close"
                }
            }
            None => " Esc close",
        };

        Report::new(crate::report::title("Schedules", &detail), body, Vec::new())
            .keys(keys)
            .focus(focus)
    }
}

pub(crate) fn error(error: &str) -> Report {
    Report::new(
        crate::report::title("Schedules", ""),
        vec![Part::Wrap {
            indent: 1,
            text: clean(error),
            style: theme::failure(),
            rows: usize::MAX,
        }],
        Vec::new(),
    )
}

pub(crate) fn created_notice(schedule: &Schedule, timezone: &str) -> String {
    let next = if schedule.paused {
        "paused".to_string()
    } else if let Some(ms) = schedule.next_run_at {
        format!(
            "next run: {}",
            format_timestamp_with_tz(
                ms,
                schedule.next_run_utc_offset_seconds,
                timezone,
                "%Y-%m-%d %H:%M",
            )
        )
    } else {
        "no upcoming run".to_string()
    };
    format!(
        "Scheduled \"{}\" ({}) · {next}",
        clean(&schedule.name),
        schedule.schedule.display(),
    )
}

fn parse_fixed_or_utc(timezone: &str) -> Option<FixedOffset> {
    let trimmed = timezone.trim();
    if trimmed.eq_ignore_ascii_case("UTC")
        || trimmed.eq_ignore_ascii_case("Etc/UTC")
        || trimmed == "Z"
    {
        return FixedOffset::east_opt(0);
    }
    trimmed.parse::<FixedOffset>().ok()
}

fn resolved_offset(offset_seconds: Option<i32>, timezone: &str) -> Option<FixedOffset> {
    offset_seconds
        .and_then(FixedOffset::east_opt)
        .or_else(|| parse_fixed_or_utc(timezone))
}

fn format_offset_label(ms: i64, offset_seconds: Option<i32>, timezone: &str) -> String {
    let trimmed = timezone.trim();
    if let Some(offset) = resolved_offset(offset_seconds, trimmed) {
        if trimmed.is_empty() {
            offset.to_string()
        } else {
            trimmed.to_string()
        }
    } else {
        let local_offset = DateTime::from_timestamp_millis(ms)
            .map(|utc| utc.with_timezone(&Local).offset().to_string())
            .unwrap_or_else(|| Local::now().offset().to_string());
        if trimmed.is_empty() {
            format!("local {local_offset}")
        } else {
            format!("local {local_offset}; server: {trimmed}")
        }
    }
}

/// Formats a Unix millisecond timestamp using the server-provided UTC offset for
/// that timestamp (falling back to fixed-offset parsing, or client local time at
/// that target date — never client-bundled timezone rules).
pub fn format_timestamp_in(
    ms: i64,
    offset_seconds: Option<i32>,
    timezone: &str,
    pattern: &str,
) -> String {
    let Some(utc) = DateTime::from_timestamp_millis(ms) else {
        return ms.to_string();
    };
    if let Some(offset) = resolved_offset(offset_seconds, timezone) {
        utc.with_timezone(&offset).format(pattern).to_string()
    } else {
        utc.with_timezone(&Local).format(pattern).to_string()
    }
}

/// Formats a Unix millisecond timestamp using the server-provided UTC offset and
/// appends the matching timezone label (never mislabeling client local time).
pub fn format_timestamp_with_tz(
    ms: i64,
    offset_seconds: Option<i32>,
    timezone: &str,
    pattern: &str,
) -> String {
    let formatted = format_timestamp_in(ms, offset_seconds, timezone, pattern);
    let label = format_offset_label(ms, offset_seconds, timezone);
    format!("{formatted} ({label})")
}

/// Returns the timezone label matching [`format_timestamp_in`] for a list header.
pub fn timezone_label(
    timezone: &str,
    sample_ms: Option<i64>,
    sample_offset_seconds: Option<i32>,
) -> String {
    let trimmed = timezone.trim();
    if let Some(offset) = resolved_offset(sample_offset_seconds, trimmed) {
        if trimmed.is_empty() {
            offset.to_string()
        } else {
            trimmed.to_string()
        }
    } else if sample_ms.is_none() && !trimmed.is_empty() {
        trimmed.to_string()
    } else {
        let local_offset = sample_ms
            .and_then(DateTime::from_timestamp_millis)
            .map(|utc| utc.with_timezone(&Local).offset().to_string())
            .unwrap_or_else(|| Local::now().offset().to_string());
        if trimmed.is_empty() {
            format!("local {local_offset}")
        } else {
            format!("local {local_offset}; server: {trimmed}")
        }
    }
}

fn mode_label(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::AutoReview => "Auto review",
        PermissionMode::AskForExecution => "Ask for execution",
        PermissionMode::AlwaysAsk => "Always ask",
        PermissionMode::AllowAll => "Allow all",
        PermissionMode::Unknown => "Unknown",
    }
}

fn mode_short(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::AutoReview => "auto-review",
        PermissionMode::AskForExecution => "ask-for-execution",
        PermissionMode::AlwaysAsk => "always-ask",
        PermissionMode::AllowAll => "allow-all",
        PermissionMode::Unknown => "unknown",
    }
}

fn run_status_display(status: ScheduleRunStatus) -> (&'static str, Style) {
    match status {
        ScheduleRunStatus::Running => ("running", theme::accent()),
        ScheduleRunStatus::WaitingApproval => ("waiting approval", theme::warning()),
        ScheduleRunStatus::Completed => ("completed", theme::success()),
        ScheduleRunStatus::Failed => ("failed", theme::failure()),
        ScheduleRunStatus::Interrupted => ("interrupted", theme::secondary()),
        ScheduleRunStatus::Skipped => ("skipped", theme::warning()),
        ScheduleRunStatus::Missed => ("missed", theme::warning()),
        ScheduleRunStatus::Unknown => ("unknown", theme::secondary()),
    }
}
