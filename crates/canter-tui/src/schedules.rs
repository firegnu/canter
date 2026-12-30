//! `/schedule` creation/edit form and `/schedules` task & run manager (P2-325).

use crate::{
    app::Action,
    approval::shorten_home,
    report::{Part, Report, clean},
    theme,
    usage::format_cost,
};
use canter_protocol::{
    OnceTime, PermissionMode, ReasoningEffort, Schedule, ScheduleCreateParams, ScheduleInput,
    ScheduleKind, ScheduleListResponse, ScheduleRun, ScheduleRunListResponse, ScheduleRunStatus,
    ScheduleSpec, ScheduleTrigger, ScheduleUpdateParams, SessionKind, SessionSnapshot, Weekday,
    parse_duration_ms, parse_once_time, parse_time_hhmm,
};
use chrono::{DateTime, FixedOffset, Local, Utc};
use croner::{
    Cron,
    parser::{CronParser, Seconds, Year},
};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{
    style::{Modifier, Style},
    text::Span,
};

const MODES: [PermissionMode; 4] = [
    PermissionMode::AutoReview,
    PermissionMode::AskForExecution,
    PermissionMode::AlwaysAsk,
    PermissionMode::AllowAll,
];

/// How often a schedule repeats, picked with ←→ in the form's first row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Repeat {
    Once,
    Daily,
    Weekdays,
    Weekly,
    Cron,
}

impl Repeat {
    const ALL: [Self; 5] = [
        Self::Once,
        Self::Daily,
        Self::Weekdays,
        Self::Weekly,
        Self::Cron,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Once => "Once",
            Self::Daily => "Daily",
            Self::Weekdays => "Weekdays",
            Self::Weekly => "Weekly",
            Self::Cron => "Cron",
        }
    }
}

/// Quick choices for a one-shot run; `Custom` opens a text row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OncePreset {
    In30Minutes,
    In1Hour,
    Tonight,
    Tomorrow,
    Custom,
}

impl OncePreset {
    const ALL: [Self; 5] = [
        Self::In30Minutes,
        Self::In1Hour,
        Self::Tonight,
        Self::Tomorrow,
        Self::Custom,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::In30Minutes => "In 30 minutes",
            Self::In1Hour => "In 1 hour",
            Self::Tonight => "Tonight 22:00",
            Self::Tomorrow => "Tomorrow 09:00",
            Self::Custom => "Custom…",
        }
    }
}

const WEEKDAY_SET: [Weekday; 5] = [
    Weekday::Mon,
    Weekday::Tue,
    Weekday::Wed,
    Weekday::Thu,
    Weekday::Fri,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FormField {
    Repeat,
    At,
    Custom,
    Days,
    Time,
    Cron,
    Prompt,
    Name,
    Mode,
}

impl FormField {
    fn is_when(self) -> bool {
        matches!(
            self,
            Self::Repeat | Self::At | Self::Custom | Self::Days | Self::Time | Self::Cron
        )
    }
}

pub(crate) struct Form {
    pub editing_id: Option<String>,
    pub return_to_list: bool,
    /// Chat schedules have no directory, even when the session has one.
    cwd: Option<String>,
    pub model: Option<String>,
    pub effort: Option<ReasoningEffort>,
    pub repeat: Repeat,
    pub once_preset: OncePreset,
    pub custom: String,
    pub time: String,
    pub days: [bool; 7],
    pub day_cursor: usize,
    pub cron: String,
    pub when_readonly: bool,
    pub when_modified: bool,
    pub server_timezone: String,
    pub server_offset_seconds: Option<i32>,
    pub clock_override_ms: Option<i64>,
    pub prompt: String,
    pub name: String,
    pub mode: PermissionMode,
    pub field: FormField,
    pub error: Option<String>,
}

impl Form {
    pub fn new_from_session_with_tz(
        snapshot: &SessionSnapshot,
        prefill_prompt: &str,
        server_timezone: String,
        server_offset_seconds: Option<i32>,
    ) -> Self {
        let model =
            (!snapshot.settings.model.trim().is_empty()).then(|| snapshot.settings.model.clone());
        let effort = (snapshot.settings.reasoning_effort != ReasoningEffort::Unknown)
            .then_some(snapshot.settings.reasoning_effort);
        Self {
            editing_id: None,
            return_to_list: false,
            cwd: (snapshot.kind() != SessionKind::Chat).then(|| snapshot.settings.cwd.clone()),
            model,
            effort,
            repeat: Repeat::Once,
            once_preset: OncePreset::In30Minutes,
            custom: String::new(),
            time: String::new(),
            days: [false; 7],
            day_cursor: 0,
            cron: String::new(),
            when_readonly: false,
            when_modified: true,
            server_timezone,
            server_offset_seconds,
            clock_override_ms: None,
            prompt: prefill_prompt.trim().to_string(),
            name: String::new(),
            mode: PermissionMode::AutoReview,
            field: FormField::Repeat,
            error: None,
        }
    }

    pub fn from_schedule(
        schedule: &Schedule,
        server_timezone: &str,
        fallback_offset_seconds: Option<i32>,
    ) -> Self {
        let when_readonly = matches!(schedule.schedule, ScheduleSpec::Unknown);
        let offset = schedule
            .next_run_utc_offset_seconds
            .or(fallback_offset_seconds);
        let mut form = Self {
            editing_id: Some(schedule.id.clone()),
            return_to_list: true,
            cwd: schedule.kind.is_code().then(|| schedule.cwd.clone()),
            model: schedule.model.clone(),
            effort: schedule.reasoning_effort,
            repeat: Repeat::Once,
            once_preset: OncePreset::In30Minutes,
            custom: String::new(),
            time: String::new(),
            days: [false; 7],
            day_cursor: 0,
            cron: String::new(),
            when_readonly,
            when_modified: false,
            server_timezone: server_timezone.to_string(),
            server_offset_seconds: offset,
            clock_override_ms: None,
            prompt: schedule.prompt.clone(),
            name: schedule.name.clone(),
            mode: if schedule.approval_policy == PermissionMode::Unknown {
                PermissionMode::AutoReview
            } else {
                schedule.approval_policy
            },
            field: if when_readonly {
                FormField::Prompt
            } else {
                FormField::Repeat
            },
            error: None,
        };
        match &schedule.schedule {
            ScheduleSpec::Daily { hour, minute } => {
                form.repeat = Repeat::Daily;
                form.time = format!("{hour:02}:{minute:02}");
            }
            ScheduleSpec::Weekly { days, hour, minute } => {
                form.repeat = if days.as_slice() == WEEKDAY_SET {
                    Repeat::Weekdays
                } else {
                    Repeat::Weekly
                };
                for day in days {
                    if let Some(idx) = Weekday::ALL.iter().position(|d| d == day) {
                        form.days[idx] = true;
                    }
                }
                form.time = format!("{hour:02}:{minute:02}");
            }
            ScheduleSpec::Cron { expression } => {
                form.repeat = Repeat::Cron;
                form.cron = expression.clone();
            }
            ScheduleSpec::Once { at } => {
                form.repeat = Repeat::Once;
                form.once_preset = OncePreset::Custom;
                form.custom = format_timestamp_in(*at, offset, server_timezone, "%Y-%m-%d %H:%M");
            }
            ScheduleSpec::Unknown => {}
        }
        form
    }

    pub fn paste(&mut self, text: &str) {
        let cleaned = text.replace(['\r', '\n'], " ");
        let is_when = self.field.is_when();
        if let Some(buf) = self.active_text_mut() {
            buf.push_str(&cleaned);
            if is_when {
                self.when_modified = true;
            }
        }
        self.error = None;
    }

    fn now_ms(&self) -> i64 {
        self.clock_override_ms
            .unwrap_or_else(|| Utc::now().timestamp_millis())
    }

    /// Rows shown for the current repeat choice, top to bottom.
    fn visible_fields(&self) -> Vec<FormField> {
        let mut fields = Vec::new();
        if !self.when_readonly {
            fields.push(FormField::Repeat);
            match self.repeat {
                Repeat::Once => {
                    fields.push(FormField::At);
                    if self.once_preset == OncePreset::Custom {
                        fields.push(FormField::Custom);
                    }
                }
                Repeat::Daily | Repeat::Weekdays => fields.push(FormField::Time),
                Repeat::Weekly => {
                    fields.push(FormField::Days);
                    fields.push(FormField::Time);
                }
                Repeat::Cron => fields.push(FormField::Cron),
            }
        }
        fields.extend([FormField::Prompt, FormField::Name, FormField::Mode]);
        fields
    }

    fn advance_field(&mut self, forward: bool) {
        let fields = self.visible_fields();
        let idx = fields.iter().position(|&f| f == self.field).unwrap_or(0);
        let next = if forward {
            (idx + 1) % fields.len()
        } else {
            (idx + fields.len() - 1) % fields.len()
        };
        self.field = fields[next];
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

    fn cycle_repeat(&mut self, forward: bool) {
        let all = Repeat::ALL;
        let idx = all.iter().position(|&r| r == self.repeat).unwrap_or(0);
        let next = if forward {
            (idx + 1) % all.len()
        } else {
            (idx + all.len() - 1) % all.len()
        };
        self.repeat = all[next];
        if self.repeat == Repeat::Weekly && !self.days.iter().any(|&d| d) {
            for (idx, day) in Weekday::ALL.iter().enumerate() {
                self.days[idx] = WEEKDAY_SET.contains(day);
            }
        }
        self.when_modified = true;
        self.error = None;
    }

    /// `Tonight 22:00` is offered only before 22:00 server time.
    fn tonight_available(&self, now_ms: i64) -> bool {
        match resolve_client_timezone(&self.server_timezone, self.server_offset_seconds) {
            Ok(tz) => {
                ms_to_jiff_timestamp(now_ms)
                    .to_zoned_datetime(tz)
                    .datetime()
                    .hour()
                    < 22
            }
            Err(_) => true,
        }
    }

    fn available_presets(&self, now_ms: i64) -> Vec<OncePreset> {
        let tonight = self.tonight_available(now_ms);
        OncePreset::ALL
            .into_iter()
            .filter(|&preset| preset != OncePreset::Tonight || tonight)
            .collect()
    }

    fn cycle_preset(&mut self, forward: bool) {
        let presets = self.available_presets(self.now_ms());
        let next = match presets.iter().position(|&p| p == self.once_preset) {
            Some(idx) if forward => (idx + 1) % presets.len(),
            Some(idx) => (idx + presets.len() - 1) % presets.len(),
            None => 0,
        };
        self.once_preset = presets[next];
        self.when_modified = true;
        self.error = None;
    }

    fn toggle_day(&mut self) {
        self.days[self.day_cursor] = !self.days[self.day_cursor];
        self.when_modified = true;
        self.error = None;
    }

    fn active_text_mut(&mut self) -> Option<&mut String> {
        match self.field {
            FormField::Custom => Some(&mut self.custom),
            FormField::Time => Some(&mut self.time),
            FormField::Cron => Some(&mut self.cron),
            FormField::Prompt => Some(&mut self.prompt),
            FormField::Name => Some(&mut self.name),
            FormField::Repeat | FormField::At | FormField::Days | FormField::Mode => None,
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
            KeyCode::Tab | KeyCode::Down => self.advance_field(true),
            KeyCode::BackTab | KeyCode::Up => self.advance_field(false),
            KeyCode::Left | KeyCode::Right => {
                let forward = key.code == KeyCode::Right;
                match self.field {
                    FormField::Repeat => self.cycle_repeat(forward),
                    FormField::At => self.cycle_preset(forward),
                    FormField::Days => {
                        self.day_cursor = if forward {
                            (self.day_cursor + 1) % 7
                        } else {
                            (self.day_cursor + 6) % 7
                        };
                    }
                    FormField::Mode => self.cycle_mode(forward),
                    _ => {}
                }
            }
            KeyCode::Char(' ') if self.field == FormField::Repeat => self.cycle_repeat(true),
            KeyCode::Char(' ') if self.field == FormField::At => self.cycle_preset(true),
            KeyCode::Char(' ') if self.field == FormField::Days => self.toggle_day(),
            KeyCode::Char(' ') if self.field == FormField::Mode => self.cycle_mode(true),
            KeyCode::Backspace => {
                let is_when = self.field.is_when();
                if let Some(buf) = self.active_text_mut() {
                    buf.pop();
                    if is_when {
                        self.when_modified = true;
                    }
                    self.error = None;
                }
            }
            KeyCode::Enter => return self.submit(),
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                let is_when = self.field.is_when();
                if let Some(buf) = self.active_text_mut() {
                    buf.push(c);
                    if is_when {
                        self.when_modified = true;
                    }
                    self.error = None;
                }
            }
            _ => {}
        }
        None
    }

    /// The row to focus when the schedule part of the form is invalid.
    fn when_field(&self) -> FormField {
        match self.repeat {
            Repeat::Once if self.once_preset == OncePreset::Custom => FormField::Custom,
            Repeat::Once => FormField::At,
            Repeat::Daily | Repeat::Weekdays => FormField::Time,
            Repeat::Weekly if !self.days.iter().any(|&d| d) => FormField::Days,
            Repeat::Weekly => FormField::Time,
            Repeat::Cron => FormField::Cron,
        }
    }

    fn once_at(&self, now_ms: i64) -> Result<i64, String> {
        let tz = self.server_timezone.as_str();
        let offset = self.server_offset_seconds;
        match self.once_preset {
            OncePreset::In30Minutes => Ok(now_ms + 30 * 60_000),
            OncePreset::In1Hour => Ok(now_ms + 60 * 60_000),
            OncePreset::Tonight => {
                if !self.tonight_available(now_ms) {
                    return Err("It is already past 22:00; pick another time.".into());
                }
                resolve_once_time_ms(
                    &OnceTime::Time {
                        hour: 22,
                        minute: 0,
                    },
                    now_ms,
                    tz,
                    offset,
                )
            }
            OncePreset::Tomorrow => {
                let zone = resolve_client_timezone(tz, offset)?;
                let tomorrow = ms_to_jiff_timestamp(now_ms)
                    .to_zoned_datetime(zone)
                    .date()
                    .tomorrow()
                    .map_err(|error| format!("date overflow: {error}"))?;
                resolve_once_time_ms(
                    &OnceTime::DateTime {
                        year: i32::from(tomorrow.year()),
                        month: tomorrow.month() as u8,
                        day: tomorrow.day() as u8,
                        hour: 9,
                        minute: 0,
                    },
                    now_ms,
                    tz,
                    offset,
                )
            }
            OncePreset::Custom => {
                let value = self.custom.trim();
                if value.is_empty() {
                    return Err("Enter a time like 18:30, 2026-12-10 09:00, or in 1h30m.".into());
                }
                let lower = value.to_ascii_lowercase();
                if let Some(rest) = lower.strip_prefix("in ") {
                    let duration = parse_duration_ms(rest)?;
                    return now_ms
                        .checked_add(duration)
                        .ok_or_else(|| "scheduled timestamp is out of range".to_string());
                }
                let value = lower.strip_prefix("once ").unwrap_or(&lower);
                let once = parse_once_time(value)?;
                resolve_once_time_ms(&once, now_ms, tz, offset)
            }
        }
    }

    fn time_of_day(&self) -> Result<(u8, u8), String> {
        if self.time.trim().is_empty() {
            return Err("Enter a time like 09:00.".into());
        }
        parse_time_hhmm(self.time.trim())
    }

    /// The schedule the current choices describe, checked the way the server will check it.
    fn spec(&self, now_ms: i64) -> Result<ScheduleSpec, String> {
        match self.repeat {
            Repeat::Once => {
                let at = self.once_at(now_ms)?;
                if at <= now_ms {
                    return Err("That time has already passed.".into());
                }
                Ok(ScheduleSpec::Once { at })
            }
            Repeat::Daily => {
                let (hour, minute) = self.time_of_day()?;
                Ok(ScheduleSpec::Daily { hour, minute })
            }
            Repeat::Weekdays => {
                let (hour, minute) = self.time_of_day()?;
                Ok(ScheduleSpec::Weekly {
                    days: WEEKDAY_SET.to_vec(),
                    hour,
                    minute,
                })
            }
            Repeat::Weekly => {
                let days: Vec<Weekday> = Weekday::ALL
                    .into_iter()
                    .zip(self.days)
                    .filter_map(|(day, on)| on.then_some(day))
                    .collect();
                if days.is_empty() {
                    return Err("Pick at least one day.".into());
                }
                let (hour, minute) = self.time_of_day()?;
                Ok(ScheduleSpec::Weekly { days, hour, minute })
            }
            Repeat::Cron => {
                if self.cron.trim().is_empty() {
                    return Err("Enter a 5-field cron expression like 0 9 * * 1-5.".into());
                }
                let spec = ScheduleSpec::Cron {
                    expression: self.cron.trim().to_string(),
                }
                .normalize()?;
                parse_cron(&spec)?;
                Ok(spec)
            }
        }
    }

    /// Live line under the schedule rows: when it runs next, or what is wrong.
    fn preview(&self) -> Result<String, String> {
        let now_ms = self.now_ms();
        let tz = resolve_client_timezone(&self.server_timezone, self.server_offset_seconds)?;
        let label =
            |ms: i64| format_offset_label(ms, self.server_offset_seconds, &self.server_timezone);
        let when = |ms: i64| {
            ms_to_jiff_timestamp(ms)
                .to_zoned_datetime(tz.clone())
                .strftime("%a %m-%d %H:%M")
                .to_string()
        };
        if self.editing_id.is_some() && !self.when_modified && self.repeat == Repeat::Once {
            let at = self.once_at(now_ms)?;
            if at <= now_ms {
                return Ok(format!(
                    "Was due {} · change the time to run it again · server time {}",
                    when(at),
                    label(at)
                ));
            }
        }
        let spec = self.spec(now_ms)?;
        let next = match &spec {
            ScheduleSpec::Once { at } => *at,
            _ => {
                let cron = parse_cron(&spec)?;
                cron.find_next_occurrence(
                    &ms_to_jiff_timestamp(now_ms).to_zoned_datetime(tz.clone()),
                    false,
                )
                .map_err(|error| format!("cannot find the next run: {error}"))?
                .timestamp()
                .as_millisecond()
            }
        };
        let next_text = format!("{} ({})", when(next), format_until(next - now_ms));
        let summary = match &spec {
            ScheduleSpec::Once { .. } => format!("Runs once at {next_text}"),
            ScheduleSpec::Daily { hour, minute } => {
                format!("Runs daily at {hour:02}:{minute:02} · next {next_text}")
            }
            ScheduleSpec::Weekly { days, hour, minute } if days.as_slice() == WEEKDAY_SET => {
                format!("Runs every weekday at {hour:02}:{minute:02} · next {next_text}")
            }
            ScheduleSpec::Weekly { days, hour, minute } => {
                let names: Vec<&str> = days.iter().map(|d| weekday_label(*d)).collect();
                format!(
                    "Runs on {} at {hour:02}:{minute:02} · next {next_text}",
                    names.join(", ")
                )
            }
            _ => format!("Cron · next {next_text}"),
        };
        Ok(format!("{summary} · server time {}", label(next)))
    }

    fn submit(&mut self) -> Option<FormOutcome> {
        let now_ms = self.now_ms();
        let schedule = if self.editing_id.is_some() && (self.when_readonly || !self.when_modified) {
            None
        } else {
            match self.spec(now_ms) {
                Ok(spec) => Some(spec),
                Err(error) => {
                    self.error = Some(error);
                    self.field = self.when_field();
                    return None;
                }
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
                schedule,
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
            let (kind, cwd) = match &self.cwd {
                Some(cwd) => (ScheduleKind::Code, cwd.clone()),
                None => (ScheduleKind::Chat, String::new()),
            };
            let params = ScheduleCreateParams {
                name,
                kind,
                cwd,
                prompt: self.prompt.trim().to_string(),
                schedule: schedule.expect("new schedule requires a schedule spec"),
                model: self.model.clone(),
                reasoning_effort: self.effort,
                approval_policy: Some(self.mode),
                paused: false,
            };
            Some(FormOutcome::Action(Action::CreateSchedule(params)))
        }
    }

    fn keys_hint(&self) -> &'static str {
        match self.field {
            FormField::Repeat | FormField::At => {
                " Tab/↑↓ field · ←→ change · Enter save · Esc cancel"
            }
            FormField::Days => " ←→ day · Space select · Tab/↑↓ field · Enter save · Esc cancel",
            FormField::Mode => " Tab/↑↓ field · ←→ mode · Enter save · Esc cancel",
            _ => " Tab/↑↓ field · Enter save · Esc cancel",
        }
    }

    pub fn report(&self, home: Option<&str>) -> Report {
        let heading = if self.editing_id.is_some() {
            "Edit schedule"
        } else {
            "New schedule"
        };
        let cwd_shown = shorten_home(self.cwd.as_deref().unwrap_or("chat"), home);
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
        ];
        if self.when_readonly {
            body.push(Part::Line(vec![
                Span::styled("   Repeat: ", theme::secondary()),
                Span::styled("unknown (cannot edit schedule time)", theme::secondary()),
            ]));
        } else {
            body.push(choice_line(
                self.field == FormField::Repeat,
                "Repeat:",
                self.repeat.label(),
            ));
            match self.repeat {
                Repeat::Once => {
                    body.push(choice_line(
                        self.field == FormField::At,
                        "At:    ",
                        self.once_preset.label(),
                    ));
                    if self.once_preset == OncePreset::Custom {
                        body.push(field_line(
                            self.field == FormField::Custom,
                            "       ",
                            &self.custom,
                            "18:30, 2026-12-10 09:00, or in 1h30m",
                        ));
                    }
                }
                Repeat::Daily | Repeat::Weekdays => body.push(field_line(
                    self.field == FormField::Time,
                    "Time:  ",
                    &self.time,
                    "09:00",
                )),
                Repeat::Weekly => {
                    body.push(days_line(
                        self.field == FormField::Days,
                        &self.days,
                        self.day_cursor,
                    ));
                    body.push(field_line(
                        self.field == FormField::Time,
                        "Time:  ",
                        &self.time,
                        "09:00",
                    ));
                }
                Repeat::Cron => body.push(field_line(
                    self.field == FormField::Cron,
                    "Cron:  ",
                    &self.cron,
                    "0 9 * * 1-5 (minute hour day month weekday)",
                )),
            }
            body.push(match self.preview() {
                Ok(text) => Part::Line(vec![Span::styled(
                    format!("           → {}", clean(&text)),
                    theme::secondary(),
                )]),
                Err(error) => Part::Line(vec![Span::styled(
                    format!("           {}", clean(&error)),
                    theme::failure(),
                )]),
            });
        }
        body.push(field_line(
            self.field == FormField::Prompt,
            "Prompt:",
            &self.prompt,
            "what should canter do?",
        ));
        body.push(field_line(
            self.field == FormField::Name,
            "Name:  ",
            &self.name,
            "(optional; derived from prompt)",
        ));
        body.push(mode_line(self.field == FormField::Mode, self.mode));
        if let Some(error) = &self.error {
            body.push(Part::blank());
            body.push(Part::Wrap {
                indent: 3,
                text: clean(error),
                style: theme::failure(),
                rows: 4,
            });
        }
        Report::new(crate::report::title(heading, ""), body, Vec::new()).keys(self.keys_hint())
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

fn choice_line(active: bool, label: &str, value: &str) -> Part {
    let marker = if active { " › " } else { "   " };
    let label_style = if active {
        theme::accent().bold()
    } else {
        Style::default()
    };
    let value_span = if active {
        Span::styled(format!("< {value} >"), theme::accent().bold())
    } else {
        Span::raw(value.to_string())
    };
    Part::Line(vec![
        Span::styled(format!("{marker}{label} "), label_style),
        value_span,
    ])
}

fn days_line(active: bool, days: &[bool; 7], cursor: usize) -> Part {
    let marker = if active { " › " } else { "   " };
    let label_style = if active {
        theme::accent().bold()
    } else {
        Style::default()
    };
    let mut spans = vec![Span::styled(format!("{marker}Days:   "), label_style)];
    for (idx, day) in Weekday::ALL.into_iter().enumerate() {
        let name = weekday_label(day);
        let text = if days[idx] {
            format!("[{name}]")
        } else {
            format!(" {name} ")
        };
        let mut style = if days[idx] {
            theme::accent()
        } else {
            theme::secondary()
        };
        if active && idx == cursor {
            style = style.add_modifier(Modifier::REVERSED);
        }
        spans.push(Span::styled(text, style));
    }
    Part::Line(spans)
}

fn weekday_label(day: Weekday) -> &'static str {
    match day {
        Weekday::Mon => "Mon",
        Weekday::Tue => "Tue",
        Weekday::Wed => "Wed",
        Weekday::Thu => "Thu",
        Weekday::Fri => "Fri",
        Weekday::Sat => "Sat",
        Weekday::Sun => "Sun",
    }
}

/// `in 30 min`, `in 14h 20m`, `in 2d 3h` for a positive span.
fn format_until(delta_ms: i64) -> String {
    let minutes = (delta_ms.max(0) + 59_999) / 60_000;
    if minutes < 60 {
        return format!("in {minutes} min");
    }
    let hours = minutes / 60;
    if hours < 24 {
        let rest = minutes % 60;
        return if rest == 0 {
            format!("in {hours}h")
        } else {
            format!("in {hours}h {rest}m")
        };
    }
    let days = hours / 24;
    let rest = hours % 24;
    if rest == 0 {
        format!("in {days}d")
    } else {
        format!("in {days}d {rest}h")
    }
}

/// Parses a recurring spec with the same cron rules as the server (5 fields, no seconds or year).
fn parse_cron(spec: &ScheduleSpec) -> Result<Cron, String> {
    let expr = spec.to_cron_expression()?;
    CronParser::builder()
        .seconds(Seconds::Disallowed)
        .year(Year::Disallowed)
        .build()
        .parse(&expr)
        .map_err(|error| format!("Invalid cron expression: {error}"))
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

    pub fn replace_runs(&mut self, runs: ScheduleRunListResponse) {
        if let Some(selected) = self.selected_run()
            && let Some(index) = runs.data.iter().position(|run| run.id == selected.id)
        {
            self.selected = self.schedules.data.len() + index;
        }
        self.runs = runs;
        self.clamp_selection();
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
                let done = is_once_done(task, &self.runs.data);
                let next_span = if done {
                    Span::styled("done", theme::success())
                } else if task.paused {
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
                let spec_offset = task
                    .next_run_utc_offset_seconds
                    .or_else(|| run_offset_for_once(task, &self.runs.data));
                let spec_text =
                    format_schedule_spec(&task.schedule, spec_offset, &self.schedules.timezone);
                body.push(Part::Line(vec![
                    Span::styled(format!("{marker}{}", clean(&task.name)), name_style),
                    Span::styled(format!(" · {} · ", clean(&spec_text)), theme::secondary()),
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
                let unread = if run.read { "" } else { "[unread] " };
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
                        format!("{marker}{unread}{when}  {}", clean(&run.schedule_name)),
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
    let next = if is_once_done(schedule, &[]) {
        "done".to_string()
    } else if schedule.paused {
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
    let spec_text = format_schedule_spec(
        &schedule.schedule,
        schedule.next_run_utc_offset_seconds,
        timezone,
    );
    format!(
        "Scheduled \"{}\" ({}) · {next}",
        clean(&schedule.name),
        clean(&spec_text),
    )
}

/// Whether a one-shot schedule has already fired and auto-paused.
pub fn is_once_done(schedule: &Schedule, runs: &[ScheduleRun]) -> bool {
    if !schedule.paused {
        return false;
    }
    let ScheduleSpec::Once { at } = schedule.schedule else {
        return false;
    };
    if runs.iter().any(|run| {
        run.schedule_id == schedule.id
            && run.trigger == ScheduleTrigger::Scheduled
            && run.scheduled_at == at
    }) {
        return true;
    }
    schedule.updated_at >= at
}

fn run_offset_for_once(schedule: &Schedule, runs: &[ScheduleRun]) -> Option<i32> {
    let ScheduleSpec::Once { at } = schedule.schedule else {
        return None;
    };
    runs.iter()
        .find(|run| {
            run.schedule_id == schedule.id
                && run.trigger == ScheduleTrigger::Scheduled
                && run.scheduled_at == at
        })
        .and_then(|run| run.utc_offset_seconds)
}

pub fn schedule_directory_label(schedule: &Schedule) -> &str {
    if schedule.kind.is_code() {
        &schedule.cwd
    } else {
        "chat"
    }
}

/// Formats a `ScheduleSpec` for list display, rendering `Once` as `once MM-DD HH:MM`
/// in the server timezone and `Unknown` as `unknown`.
pub fn format_schedule_spec(
    spec: &ScheduleSpec,
    offset_seconds: Option<i32>,
    timezone: &str,
) -> String {
    match spec {
        ScheduleSpec::Once { at } => format!(
            "once {}",
            format_timestamp_in(*at, offset_seconds, timezone, "%m-%d %H:%M")
        ),
        ScheduleSpec::Unknown => "unknown".into(),
        _ => spec.display(),
    }
}

/// Formats a `ScheduleSpec` for pre-filling an edit form (`once YYYY-MM-DD HH:MM`
/// in the server timezone so re-submitting preserves the date).
pub fn format_schedule_for_edit(
    spec: &ScheduleSpec,
    offset_seconds: Option<i32>,
    timezone: &str,
) -> String {
    match spec {
        ScheduleSpec::Once { at } => format!(
            "once {}",
            format_timestamp_in(*at, offset_seconds, timezone, "%Y-%m-%d %H:%M")
        ),
        ScheduleSpec::Unknown => "unknown".into(),
        _ => spec.display(),
    }
}

fn ms_to_jiff_timestamp(ms: i64) -> jiff::Timestamp {
    let secs = ms.div_euclid(1_000);
    let nanos = (ms.rem_euclid(1_000) * 1_000_000) as i32;
    jiff::Timestamp::new(secs, nanos).unwrap_or(jiff::Timestamp::UNIX_EPOCH)
}

fn offset_to_jiff_tz(secs: i32) -> Result<jiff::tz::TimeZone, String> {
    jiff::tz::Offset::from_seconds(secs)
        .map(jiff::tz::TimeZone::fixed)
        .map_err(|_| format!("invalid UTC offset {secs}"))
}

fn resolve_client_timezone(
    server_timezone: &str,
    fallback_offset_seconds: Option<i32>,
) -> Result<jiff::tz::TimeZone, String> {
    let trimmed = server_timezone.trim();
    if trimmed.is_empty() {
        if let Some(secs) = fallback_offset_seconds {
            return offset_to_jiff_tz(secs);
        }
        return Ok(jiff::tz::TimeZone::system());
    }
    if trimmed.eq_ignore_ascii_case("UTC")
        || trimmed.eq_ignore_ascii_case("Etc/UTC")
        || trimmed == "Z"
    {
        return Ok(jiff::tz::TimeZone::UTC);
    }
    if let Ok(tz) = jiff::tz::TimeZone::get(trimmed) {
        return Ok(tz);
    }
    if let Ok(offset) = trimmed.parse::<FixedOffset>() {
        return offset_to_jiff_tz(offset.local_minus_utc());
    }
    if let Ok(tz) = jiff::tz::TimeZone::posix(trimmed) {
        return Ok(tz);
    }
    if let Some(secs) = fallback_offset_seconds {
        return offset_to_jiff_tz(secs);
    }
    Err(format!(
        "cannot resolve server timezone '{trimmed}'; use a relative duration (e.g. in 30m) instead"
    ))
}

/// Resolves a parsed [`OnceTime`] into a Unix millisecond timestamp in the server's timezone.
/// For `HH:MM`, picks the next upcoming occurrence strictly after `now_ms`.
pub fn resolve_once_time_ms(
    once: &OnceTime,
    now_ms: i64,
    server_timezone: &str,
    fallback_offset_seconds: Option<i32>,
) -> Result<i64, String> {
    let tz = resolve_client_timezone(server_timezone, fallback_offset_seconds)?;
    match *once {
        OnceTime::DateTime {
            year,
            month,
            day,
            hour,
            minute,
        } => {
            let date = jiff::civil::Date::new(year as i16, month as i8, day as i8)
                .map_err(|_| format!("invalid date {year:04}-{month:02}-{day:02}"))?;
            let dt = date.at(hour as i8, minute as i8, 0, 0);
            let ts = tz
                .to_ambiguous_timestamp(dt)
                .compatible()
                .map_err(|error| format!("invalid timestamp: {error}"))?;
            Ok(ts.as_millisecond())
        }
        OnceTime::Time { hour, minute } => {
            let now_ts = ms_to_jiff_timestamp(now_ms);
            let today = now_ts.to_zoned_datetime(tz.clone()).date();
            let dt_today = today.at(hour as i8, minute as i8, 0, 0);
            let amb = tz.to_ambiguous_timestamp(dt_today);
            if let Ok(ts) = amb.compatible()
                && ts.as_millisecond() > now_ms
            {
                return Ok(ts.as_millisecond());
            }
            if let Ok(ts) = amb.later()
                && ts.as_millisecond() > now_ms
            {
                return Ok(ts.as_millisecond());
            }
            let tomorrow = today
                .tomorrow()
                .map_err(|error| format!("date overflow: {error}"))?;
            let dt_tomorrow = tomorrow.at(hour as i8, minute as i8, 0, 0);
            let ts = tz
                .to_ambiguous_timestamp(dt_tomorrow)
                .compatible()
                .map_err(|error| format!("invalid timestamp: {error}"))?;
            Ok(ts.as_millisecond())
        }
    }
}

/// Resolves a parsed [`ScheduleInput`] (recurring, relative `in`, or wall-clock `once`)
/// into a protocol [`ScheduleSpec`].
pub fn resolve_schedule_input(
    input: &ScheduleInput,
    now_ms: i64,
    server_timezone: &str,
    fallback_offset_seconds: Option<i32>,
) -> Result<ScheduleSpec, String> {
    match input {
        ScheduleInput::Recurring(spec) => Ok(spec.clone()),
        ScheduleInput::In { duration_ms } => {
            let at = now_ms
                .checked_add(*duration_ms)
                .ok_or_else(|| "scheduled timestamp is out of range".to_string())?;
            Ok(ScheduleSpec::Once { at })
        }
        ScheduleInput::Once(once) => {
            let at = resolve_once_time_ms(once, now_ms, server_timezone, fallback_offset_seconds)?;
            Ok(ScheduleSpec::Once { at })
        }
    }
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

fn resolved_offset_at(ms: i64, offset_seconds: Option<i32>, timezone: &str) -> Option<FixedOffset> {
    if let Some(offset) = offset_seconds.and_then(FixedOffset::east_opt) {
        return Some(offset);
    }
    if let Some(offset) = parse_fixed_or_utc(timezone) {
        return Some(offset);
    }
    let trimmed = timezone.trim();
    if trimmed.is_empty() {
        return None;
    }
    let tz = jiff::tz::TimeZone::get(trimmed)
        .or_else(|_| jiff::tz::TimeZone::posix(trimmed))
        .ok()?;
    let secs = tz.to_offset(ms_to_jiff_timestamp(ms)).seconds();
    FixedOffset::east_opt(secs)
}

fn format_offset_label(ms: i64, offset_seconds: Option<i32>, timezone: &str) -> String {
    let trimmed = timezone.trim();
    if let Some(offset) = resolved_offset_at(ms, offset_seconds, trimmed) {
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
/// that timestamp (falling back to fixed-offset or host system tzdb lookup, or
/// client local time at that target date — never client-bundled timezone rules).
pub fn format_timestamp_in(
    ms: i64,
    offset_seconds: Option<i32>,
    timezone: &str,
    pattern: &str,
) -> String {
    let Some(utc) = DateTime::from_timestamp_millis(ms) else {
        return ms.to_string();
    };
    if let Some(offset) = resolved_offset_at(ms, offset_seconds, timezone) {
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
    let ref_ms = sample_ms.unwrap_or_else(|| Utc::now().timestamp_millis());
    if let Some(offset) = resolved_offset_at(ref_ms, sample_offset_seconds, trimmed) {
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

pub(crate) fn inbox_line(
    counts: canter_protocol::ScheduleInboxCounts,
) -> Option<ratatui::text::Line<'static>> {
    let mut labels = Vec::new();
    let unread = counts.unread_count;
    if unread > 0 {
        let suffix = if unread == 1 { "" } else { "s" };
        labels.push(format!("{unread} new scheduled result{suffix}"));
    }
    let waiting = counts.waiting_approval_count;
    if waiting > 0 {
        let suffix = if waiting == 1 { "" } else { "s" };
        labels.push(format!(
            "{waiting} scheduled run{suffix} waiting for approval"
        ));
    }
    (!labels.is_empty())
        .then(|| ratatui::text::Line::styled(format!(" {}", labels.join(" · ")), theme::accent()))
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
