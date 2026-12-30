//! Scheduled tasks and run history (P2-325, `schedules` feature).

use crate::{PermissionMode, ReasoningEffort, UsageCost, is_false};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema, TS,
)]
#[serde(rename_all = "lowercase")]
pub enum Weekday {
    Mon,
    Tue,
    Wed,
    Thu,
    Fri,
    Sat,
    Sun,
}

impl Weekday {
    pub const ALL: [Self; 7] = [
        Self::Mon,
        Self::Tue,
        Self::Wed,
        Self::Thu,
        Self::Fri,
        Self::Sat,
        Self::Sun,
    ];

    pub fn short_name(self) -> &'static str {
        match self {
            Self::Mon => "mon",
            Self::Tue => "tue",
            Self::Wed => "wed",
            Self::Thu => "thu",
            Self::Fri => "fri",
            Self::Sat => "sat",
            Self::Sun => "sun",
        }
    }

    pub fn cron_name(self) -> &'static str {
        match self {
            Self::Mon => "MON",
            Self::Tue => "TUE",
            Self::Wed => "WED",
            Self::Thu => "THU",
            Self::Fri => "FRI",
            Self::Sat => "SAT",
            Self::Sun => "SUN",
        }
    }

    fn index(self) -> usize {
        match self {
            Self::Mon => 0,
            Self::Tue => 1,
            Self::Wed => 2,
            Self::Thu => 3,
            Self::Fri => 4,
            Self::Sat => 5,
            Self::Sun => 6,
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        match word.trim().to_ascii_lowercase().as_str() {
            "mon" | "monday" => Some(Self::Mon),
            "tue" | "tues" | "tuesday" => Some(Self::Tue),
            "wed" | "wednesday" => Some(Self::Wed),
            "thu" | "thur" | "thurs" | "thursday" => Some(Self::Thu),
            "fri" | "friday" => Some(Self::Fri),
            "sat" | "saturday" => Some(Self::Sat),
            "sun" | "sunday" => Some(Self::Sun),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ScheduleSpec {
    Daily {
        hour: u8,
        minute: u8,
    },
    Weekly {
        days: Vec<Weekday>,
        hour: u8,
        minute: u8,
    },
    Cron {
        expression: String,
    },
    Once {
        #[ts(type = "number")]
        at: i64,
    },
    #[serde(other)]
    Unknown,
}

/// Bounds matching `jiff::Timestamp` (`-9999-01-01` ..= `+9999-12-31` in Unix ms).
const MIN_TIMESTAMP_MS: i64 = -377_705_023_201_000;
const MAX_TIMESTAMP_MS: i64 = 253_402_207_200_999;

impl ScheduleSpec {
    /// Convert into a standard 5-field cron expression (`min hour dom month dow`).
    pub fn to_cron_expression(&self) -> Result<String, String> {
        match self {
            Self::Daily { hour, minute } => {
                validate_hm(*hour, *minute)?;
                Ok(format!("{minute} {hour} * * *"))
            }
            Self::Weekly { days, hour, minute } => {
                validate_hm(*hour, *minute)?;
                let normalized = normalize_weekdays(days)?;
                let dow = normalized
                    .into_iter()
                    .map(Weekday::cron_name)
                    .collect::<Vec<_>>()
                    .join(",");
                Ok(format!("{minute} {hour} * * {dow}"))
            }
            Self::Cron { expression } => {
                let trimmed = expression.trim();
                let fields: Vec<_> = trimmed.split_whitespace().collect();
                if fields.len() != 5 {
                    return Err(
                        "cron expression must have 5 fields (minute hour day-of-month month day-of-week)"
                            .into(),
                    );
                }
                Ok(fields.join(" "))
            }
            Self::Once { .. } => Err("one-shot schedule does not have a cron expression".into()),
            Self::Unknown => Err("unknown schedule kind".into()),
        }
    }

    /// Normalize fields (deduplicate/sort weekly days, normalize cron spacing).
    pub fn normalize(&self) -> Result<Self, String> {
        match self {
            Self::Daily { hour, minute } => {
                validate_hm(*hour, *minute)?;
                Ok(Self::Daily {
                    hour: *hour,
                    minute: *minute,
                })
            }
            Self::Weekly { days, hour, minute } => {
                validate_hm(*hour, *minute)?;
                let days = normalize_weekdays(days)?;
                Ok(Self::Weekly {
                    days,
                    hour: *hour,
                    minute: *minute,
                })
            }
            Self::Cron { .. } => {
                let normalized = self.to_cron_expression()?;
                Ok(Self::Cron {
                    expression: normalized,
                })
            }
            Self::Once { at } => {
                if !(MIN_TIMESTAMP_MS..=MAX_TIMESTAMP_MS).contains(at) {
                    return Err("scheduled timestamp is out of range".into());
                }
                Ok(Self::Once { at: *at })
            }
            Self::Unknown => Err("unknown schedule kind".into()),
        }
    }

    /// Human-readable representation suitable for lists, CLI output, and editing.
    /// For `Once`, clients with server timezone information should format `at` in the server timezone.
    pub fn display(&self) -> String {
        match self {
            Self::Daily { hour, minute } => format!("daily {hour:02}:{minute:02}"),
            Self::Weekly { days, hour, minute } => {
                format!("{} {hour:02}:{minute:02}", format_weekdays(days))
            }
            Self::Cron { expression } => expression.clone(),
            Self::Once { at } => format!("once {at}"),
            Self::Unknown => "unknown".into(),
        }
    }
}

fn validate_hm(hour: u8, minute: u8) -> Result<(), String> {
    if hour > 23 {
        return Err(format!("hour must be 0-23, got {hour}"));
    }
    if minute > 59 {
        return Err(format!("minute must be 0-59, got {minute}"));
    }
    Ok(())
}

fn normalize_weekdays(days: &[Weekday]) -> Result<Vec<Weekday>, String> {
    if days.is_empty() {
        return Err("weekly schedule requires at least one weekday".into());
    }
    let mut out = days.to_vec();
    out.sort();
    out.dedup();
    Ok(out)
}

pub fn format_weekdays(days: &[Weekday]) -> String {
    if days.is_empty() {
        return String::new();
    }
    let mut sorted = days.to_vec();
    sorted.sort();
    sorted.dedup();
    if sorted.len() == 7 {
        return "daily".into();
    }
    let mut parts = Vec::new();
    let mut i = 0;
    while i < sorted.len() {
        let start = i;
        while i + 1 < sorted.len() && sorted[i + 1].index() == sorted[i].index() + 1 {
            i += 1;
        }
        if i - start >= 2 {
            parts.push(format!(
                "{}-{}",
                sorted[start].short_name(),
                sorted[i].short_name()
            ));
        } else {
            for day in &sorted[start..=i] {
                parts.push(day.short_name().to_string());
            }
        }
        i += 1;
    }
    parts.join(",")
}

/// Parse `HH:MM` (or `H:MM`, 24-hour clock). Minutes must be two digits.
pub fn parse_time_hhmm(value: &str) -> Result<(u8, u8), String> {
    let trimmed = value.trim();
    let (h, m) = trimmed
        .split_once(':')
        .ok_or_else(|| format!("invalid time '{trimmed}'; use HH:MM (24-hour)"))?;
    if h.is_empty()
        || h.len() > 2
        || m.len() != 2
        || !h.bytes().all(|b| b.is_ascii_digit())
        || !m.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(format!("invalid time '{trimmed}'; use HH:MM (24-hour)"));
    }
    let hour: u8 = h
        .parse()
        .map_err(|_| format!("invalid hour in '{trimmed}'"))?;
    let minute: u8 = m
        .parse()
        .map_err(|_| format!("invalid minute in '{trimmed}'"))?;
    validate_hm(hour, minute)?;
    Ok((hour, minute))
}

/// Parse a weekday list/range like `mon-fri`, `mon,wed,fri`, `weekdays`, `weekends`.
/// Returns `Ok(None)` for `daily` / `everyday` / `every-day`.
pub fn parse_days_spec(value: &str) -> Result<Option<Vec<Weekday>>, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err("days cannot be empty".into());
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "daily" | "everyday" | "every-day" | "all" => return Ok(None),
        "weekdays" | "weekday" => {
            return Ok(Some(vec![
                Weekday::Mon,
                Weekday::Tue,
                Weekday::Wed,
                Weekday::Thu,
                Weekday::Fri,
            ]));
        }
        "weekends" | "weekend" => return Ok(Some(vec![Weekday::Sat, Weekday::Sun])),
        _ => {}
    }
    let mut days = Vec::new();
    for part in trimmed.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return Err(format!("invalid days specification '{trimmed}'"));
        }
        if let Some((start, end)) = part.split_once('-') {
            let start = Weekday::parse(start)
                .ok_or_else(|| format!("unknown weekday '{start}' in '{trimmed}'"))?;
            let end = Weekday::parse(end)
                .ok_or_else(|| format!("unknown weekday '{end}' in '{trimmed}'"))?;
            let mut idx = start.index();
            loop {
                days.push(Weekday::ALL[idx]);
                if idx == end.index() {
                    break;
                }
                idx = (idx + 1) % 7;
            }
        } else {
            let day = Weekday::parse(part)
                .ok_or_else(|| format!("unknown weekday '{part}' in '{trimmed}'"))?;
            days.push(day);
        }
    }
    days.sort();
    days.dedup();
    Ok(Some(days))
}

/// Parsed one-shot target before resolving against the server's clock/timezone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OnceTime {
    /// Next occurrence of `HH:MM` in the server's timezone.
    Time { hour: u8, minute: u8 },
    /// Exact wall-clock date and time (`YYYY-MM-DD HH:MM`) in the server's timezone.
    DateTime {
        year: i32,
        month: u8,
        day: u8,
        hour: u8,
        minute: u8,
    },
}

/// Parsed user schedule input before resolving relative (`in`) or wall-clock (`once`) times.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScheduleInput {
    Recurring(ScheduleSpec),
    In { duration_ms: i64 },
    Once(OnceTime),
}

/// Parse a relative duration such as `30m`, `2h`, `1h30m`, `1d2h`, or `45s` into milliseconds.
pub fn parse_duration_ms(value: &str) -> Result<i64, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err("enter a duration (e.g. 30m, 2h, 1h30m)".into());
    }
    let bytes = trimmed.as_bytes();
    let mut i = 0usize;
    let mut total_ms: i64 = 0;
    let mut seen_d = false;
    let mut seen_h = false;
    let mut seen_m = false;
    let mut seen_s = false;
    let mut segments = 0usize;

    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let num_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == num_start || i >= bytes.len() {
            return Err(format!(
                "invalid duration '{trimmed}'; use e.g. 30m, 2h, 1h30m"
            ));
        }
        let amount: i64 = trimmed[num_start..i]
            .parse()
            .map_err(|_| format!("duration '{trimmed}' is too large"))?;
        let unit = (bytes[i] as char).to_ascii_lowercase();
        i += 1;
        let (factor, seen) = match unit {
            'd' => (86_400_000i64, &mut seen_d),
            'h' => (3_600_000i64, &mut seen_h),
            'm' => (60_000i64, &mut seen_m),
            's' => (1_000i64, &mut seen_s),
            _ => {
                return Err(format!(
                    "invalid duration '{trimmed}'; use units d, h, m, s (e.g. 30m, 2h, 1h30m)"
                ));
            }
        };
        if *seen {
            return Err(format!("duplicate unit '{unit}' in duration '{trimmed}'"));
        }
        *seen = true;
        let part = amount
            .checked_mul(factor)
            .ok_or_else(|| format!("duration '{trimmed}' is too large"))?;
        total_ms = total_ms
            .checked_add(part)
            .ok_or_else(|| format!("duration '{trimmed}' is too large"))?;
        segments += 1;
    }

    if segments == 0 {
        return Err(format!(
            "invalid duration '{trimmed}'; use e.g. 30m, 2h, 1h30m"
        ));
    }
    if total_ms <= 0 {
        return Err("duration must be greater than zero".into());
    }
    Ok(total_ms)
}

fn days_in_month(year: i32, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn parse_date_ymd(value: &str) -> Result<(i32, u8, u8), String> {
    let trimmed = value.trim();
    let parts: Vec<_> = trimmed.split('-').collect();
    if parts.len() != 3
        || parts[0].len() != 4
        || parts[1].len() != 2
        || parts[2].len() != 2
        || !parts
            .iter()
            .all(|part| part.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err(format!(
            "invalid date '{trimmed}'; use YYYY-MM-DD (e.g. 2026-12-10)"
        ));
    }
    let year: i32 = parts[0]
        .parse()
        .map_err(|_| format!("invalid year in '{trimmed}'"))?;
    let month: u8 = parts[1]
        .parse()
        .map_err(|_| format!("invalid month in '{trimmed}'"))?;
    let day: u8 = parts[2]
        .parse()
        .map_err(|_| format!("invalid day in '{trimmed}'"))?;
    if !(1..=9999).contains(&year) || !(1..=12).contains(&month) {
        return Err(format!(
            "invalid date '{trimmed}'; use YYYY-MM-DD (e.g. 2026-12-10)"
        ));
    }
    let max_day = days_in_month(year, month);
    if day == 0 || day > max_day {
        return Err(format!(
            "invalid date '{trimmed}'; day must be 01-{max_day:02}"
        ));
    }
    Ok((year, month, day))
}

/// Parse a one-shot target time: `HH:MM` (next occurrence) or `YYYY-MM-DD HH:MM` (or `YYYY-MM-DDTHH:MM`).
pub fn parse_once_time(value: &str) -> Result<OnceTime, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err("enter a time (e.g. 18:30 or 2026-12-10 09:00)".into());
    }
    let words: Vec<_> = trimmed.split_whitespace().collect();
    match words.as_slice() {
        [single] => {
            if let Some((date_str, time_str)) =
                single.split_once('T').or_else(|| single.split_once('t'))
            {
                let (year, month, day) = parse_date_ymd(date_str)?;
                let (hour, minute) = parse_time_hhmm(time_str)?;
                Ok(OnceTime::DateTime {
                    year,
                    month,
                    day,
                    hour,
                    minute,
                })
            } else {
                let (hour, minute) = parse_time_hhmm(single)?;
                Ok(OnceTime::Time { hour, minute })
            }
        }
        [date_str, time_str] => {
            let (year, month, day) = parse_date_ymd(date_str)?;
            let (hour, minute) = parse_time_hhmm(time_str)?;
            Ok(OnceTime::DateTime {
                year,
                month,
                day,
                hour,
                minute,
            })
        }
        _ => Err(format!(
            "invalid time '{trimmed}'; use HH:MM or YYYY-MM-DD HH:MM"
        )),
    }
}

/// Parse a user schedule string supporting recurring (`09:00`, `daily 09:00`,
/// `mon-fri 09:00`, 5-field cron) as well as one-shot (`in 30m`, `once 18:30`,
/// `once 2026-12-10 09:00`) forms.
pub fn parse_schedule_when(value: &str) -> Result<ScheduleInput, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(
            "enter a schedule (e.g. 09:00, mon-fri 09:00, in 30m, once 18:30, or 5-field cron)"
                .into(),
        );
    }
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let head = parts.next().unwrap_or_default();
    let rest = parts.next().unwrap_or_default().trim();
    if head.eq_ignore_ascii_case("in") {
        let duration_ms = parse_duration_ms(rest)?;
        return Ok(ScheduleInput::In { duration_ms });
    }
    if head.eq_ignore_ascii_case("once") {
        let once = parse_once_time(rest)?;
        return Ok(ScheduleInput::Once(once));
    }
    parse_schedule_input(trimmed).map(ScheduleInput::Recurring)
}

/// Parse a compact user schedule string: `09:00`, `daily 09:00`, `mon-fri 09:00`,
/// or a 5-field cron expression (`0 9 * * 1-5`).
pub fn parse_schedule_input(value: &str) -> Result<ScheduleSpec, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(
            "enter a schedule (e.g. 09:00, mon-fri 09:00, in 30m, once 18:30, or 5-field cron)"
                .into(),
        );
    }
    let words: Vec<_> = trimmed.split_whitespace().collect();
    match words.as_slice() {
        [time] => {
            let (hour, minute) = parse_time_hhmm(time)?;
            Ok(ScheduleSpec::Daily { hour, minute })
        }
        [days, time] => {
            let (hour, minute) = parse_time_hhmm(time)?;
            match parse_days_spec(days)? {
                None => Ok(ScheduleSpec::Daily { hour, minute }),
                Some(days) => Ok(ScheduleSpec::Weekly { days, hour, minute }),
            }
        }
        fields if fields.len() == 5 => Ok(ScheduleSpec::Cron {
            expression: fields.join(" "),
        }),
        _ => Err(
            "invalid schedule; use HH:MM, '<days> HH:MM', 'in 30m', 'once 18:30', 'once YYYY-MM-DD HH:MM', or a 5-field cron expression"
                .into(),
        ),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub enum ScheduleTrigger {
    Scheduled,
    Manual,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub enum ScheduleRunStatus {
    Running,
    WaitingApproval,
    Completed,
    Failed,
    Interrupted,
    Skipped,
    Missed,
    #[serde(other)]
    Unknown,
}

/// Origin metadata attached to sessions started by a scheduled task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct SessionSchedule {
    pub schedule_id: String,
    pub schedule_name: String,
    pub run_id: String,
    pub trigger: ScheduleTrigger,
}

/// Session kind for each run. Missing and unfamiliar values on read mean code.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "lowercase")]
pub enum ScheduleKind {
    Chat,
    #[default]
    #[serde(other)]
    Code,
}

impl ScheduleKind {
    pub fn is_code(&self) -> bool {
        *self == Self::Code
    }
}

// Never apply the read fallback to a request that could grant coding tools.
fn create_kind<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<ScheduleKind, D::Error> {
    match String::deserialize(deserializer)?.as_str() {
        "code" => Ok(ScheduleKind::Code),
        "chat" => Ok(ScheduleKind::Chat),
        other => Err(serde::de::Error::unknown_variant(other, &["code", "chat"])),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct Schedule {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "ScheduleKind::is_code")]
    #[ts(optional = nullable)]
    pub kind: ScheduleKind,
    /// Always present. Empty for chat.
    pub cwd: String,
    pub prompt: String,
    pub schedule: ScheduleSpec,
    /// Explicit model override; None uses the server default when the run starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub model: Option<String>,
    /// Explicit reasoning effort override; None uses the model default when the run starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub reasoning_effort: Option<ReasoningEffort>,
    pub approval_policy: PermissionMode,
    pub paused: bool,
    /// Next upcoming run time in Unix milliseconds; None when paused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub next_run_at: Option<i64>,
    /// Server UTC offset in seconds at `next_run_at` (east of UTC), evaluated
    /// with the server's system timezone database for that target date.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub next_run_utc_offset_seconds: Option<i32>,
    #[ts(type = "number")]
    pub created_at: i64,
    #[ts(type = "number")]
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleRun {
    pub id: String,
    pub schedule_id: String,
    pub schedule_name: String,
    pub trigger: ScheduleTrigger,
    pub status: ScheduleRunStatus,
    /// Older servers and persisted histories predate the inbox.
    #[serde(default = "previously_read")]
    pub read: bool,
    /// Intended fire time (Unix ms); equals `started_at` for manual runs.
    #[ts(type = "number")]
    pub scheduled_at: i64,
    /// Actual start time (Unix ms); absent for skipped or missed runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub started_at: Option<i64>,
    /// Server UTC offset in seconds at `started_at.unwrap_or(scheduled_at)` (east
    /// of UTC), evaluated with the server's system timezone database.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub utc_offset_seconds: Option<i32>,
    /// Completion/recording time (Unix ms); absent while running or waiting approval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub completed_at: Option<i64>,
    /// End of a collapsed missed-run window (Unix ms), set for `missed` runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub missed_until: Option<i64>,
    /// Number of occurrences collapsed into a `missed` run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub missed_count: Option<u32>,
    /// Ordinary session ID opened for this run, if one was created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub session_id: Option<String>,
    /// Explanation for skipped, missed, failed, or interrupted runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub reason: Option<String>,
    /// Run cost from session usage (including autoReview); absent when no usage was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub cost: Option<UsageCost>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleCreateParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub name: Option<String>,
    #[serde(
        default,
        deserialize_with = "create_kind",
        skip_serializing_if = "ScheduleKind::is_code"
    )]
    #[schemars(with = "ScheduleKind")]
    #[ts(optional = nullable)]
    pub kind: ScheduleKind,
    /// Required for code (the default). Omit for chat.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    #[ts(optional = nullable)]
    pub cwd: String,
    pub prompt: String,
    pub schedule: ScheduleSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Defaults to `autoReview` when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub approval_policy: Option<PermissionMode>,
    #[serde(default, skip_serializing_if = "is_false")]
    #[ts(optional = nullable)]
    pub paused: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleUpdateParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub schedule: Option<ScheduleSpec>,
    /// Empty string clears the model override back to server default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub reasoning_effort: Option<ReasoningEffort>,
    /// When true, clears the reasoning effort override back to model default.
    #[serde(default, skip_serializing_if = "is_false")]
    #[ts(optional = nullable)]
    pub clear_reasoning_effort: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub approval_policy: Option<PermissionMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub paused: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleListResponse {
    /// IANA timezone name (or offset fallback) of the server machine.
    pub timezone: String,
    pub data: Vec<Schedule>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleResponse {
    pub timezone: String,
    pub schedule: Schedule,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleDeleteResponse {
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleRunResponse {
    pub run: ScheduleRun,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleRunsParams {
    /// Return only unread results, with counts before filtering and limiting.
    #[serde(default, skip_serializing_if = "crate::types::is_false")]
    #[ts(optional = nullable)]
    pub unread: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub schedule_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleRunListResponse {
    pub timezone: String,
    pub data: Vec<ScheduleRun>,
    #[serde(flatten)]
    pub counts: ScheduleInboxCounts,
}

fn previously_read() -> bool {
    true
}

/// Unread and waiting-approval counts over all retained schedule runs.
#[derive(Debug, Copy, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleInboxCounts {
    #[serde(default)]
    pub unread_count: usize,
    #[serde(default)]
    pub waiting_approval_count: usize,
}

/// Live data from GET /v1/scheduleEvents. Each connection starts with a snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct ScheduleEvent {
    #[serde(flatten)]
    pub counts: ScheduleInboxCounts,
    #[serde(flatten)]
    pub change: ScheduleEventKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ScheduleEventKind {
    Snapshot,
    RunChanged {
        run_id: String,
        schedule_id: String,
        status: ScheduleRunStatus,
        read: bool,
    },
    AllRead,
    #[serde(other)]
    Unknown,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_daily_weekly_and_cron_inputs() {
        assert_eq!(
            parse_schedule_input("09:00").unwrap(),
            ScheduleSpec::Daily { hour: 9, minute: 0 }
        );
        assert_eq!(
            parse_schedule_input("daily 9:30").unwrap(),
            ScheduleSpec::Daily {
                hour: 9,
                minute: 30
            }
        );
        assert_eq!(
            parse_schedule_input("mon-fri 08:15").unwrap(),
            ScheduleSpec::Weekly {
                days: vec![
                    Weekday::Mon,
                    Weekday::Tue,
                    Weekday::Wed,
                    Weekday::Thu,
                    Weekday::Fri,
                ],
                hour: 8,
                minute: 15,
            }
        );
        assert_eq!(
            parse_schedule_input("mon,wed,fri 18:00").unwrap(),
            ScheduleSpec::Weekly {
                days: vec![Weekday::Mon, Weekday::Wed, Weekday::Fri],
                hour: 18,
                minute: 0,
            }
        );
        assert_eq!(
            parse_schedule_input("*/15 9-17 * * 1-5").unwrap(),
            ScheduleSpec::Cron {
                expression: "*/15 9-17 * * 1-5".into(),
            }
        );
    }

    #[test]
    fn formats_and_converts_specs_to_cron() {
        let daily = ScheduleSpec::Daily { hour: 9, minute: 5 };
        assert_eq!(daily.display(), "daily 09:05");
        assert_eq!(daily.to_cron_expression().unwrap(), "5 9 * * *");

        let weekly = ScheduleSpec::Weekly {
            days: vec![
                Weekday::Fri,
                Weekday::Mon,
                Weekday::Wed,
                Weekday::Tue,
                Weekday::Thu,
            ],
            hour: 9,
            minute: 0,
        };
        assert_eq!(weekly.display(), "mon-fri 09:00");
        assert_eq!(
            weekly.to_cron_expression().unwrap(),
            "0 9 * * MON,TUE,WED,THU,FRI"
        );
    }

    #[test]
    fn rejects_invalid_times_days_and_cron_field_counts() {
        assert!(parse_time_hhmm("24:00").is_err());
        assert!(parse_time_hhmm("9:5").is_err());
        assert!(parse_days_spec("funday").is_err());
        assert!(parse_schedule_input("0 9 * * * *").is_err());
    }

    #[test]
    fn parses_durations_and_once_times() {
        assert_eq!(parse_duration_ms("30m").unwrap(), 30 * 60 * 1_000);
        assert_eq!(parse_duration_ms("2h").unwrap(), 2 * 3_600 * 1_000);
        assert_eq!(parse_duration_ms("1h30m").unwrap(), 90 * 60 * 1_000);
        assert_eq!(parse_duration_ms("1h 30m").unwrap(), 90 * 60 * 1_000);
        assert_eq!(
            parse_duration_ms("1d2h3m4s").unwrap(),
            (86_400 + 7_200 + 180 + 4) * 1_000
        );
        assert!(parse_duration_ms("").is_err());
        assert!(parse_duration_ms("0m").is_err());
        assert!(parse_duration_ms("30").is_err());
        assert!(parse_duration_ms("1h2h").is_err());
        assert!(parse_duration_ms("-5m").is_err());

        assert_eq!(
            parse_once_time("18:30").unwrap(),
            OnceTime::Time {
                hour: 18,
                minute: 30,
            }
        );
        assert_eq!(
            parse_once_time("2026-12-10 09:00").unwrap(),
            OnceTime::DateTime {
                year: 2026,
                month: 12,
                day: 10,
                hour: 9,
                minute: 0,
            }
        );
        assert_eq!(
            parse_once_time("2028-02-29T08:15").unwrap(),
            OnceTime::DateTime {
                year: 2028,
                month: 2,
                day: 29,
                hour: 8,
                minute: 15,
            }
        );
        assert!(parse_once_time("2026-02-29 09:00").is_err());
        assert!(parse_once_time("2026-13-01 09:00").is_err());
        assert!(parse_once_time("25:00").is_err());

        assert_eq!(
            parse_schedule_when("in 30m").unwrap(),
            ScheduleInput::In {
                duration_ms: 30 * 60 * 1_000,
            }
        );
        assert_eq!(
            parse_schedule_when("once 18:30").unwrap(),
            ScheduleInput::Once(OnceTime::Time {
                hour: 18,
                minute: 30,
            })
        );
        assert_eq!(
            parse_schedule_when("once 2026-12-10 09:00").unwrap(),
            ScheduleInput::Once(OnceTime::DateTime {
                year: 2026,
                month: 12,
                day: 10,
                hour: 9,
                minute: 0,
            })
        );
    }

    #[test]
    fn once_and_unknown_schedule_spec_serde_and_validation() {
        let once_json = serde_json::json!({"kind": "once", "at": 1_796_864_400_000i64});
        let parsed: ScheduleSpec = serde_json::from_value(once_json.clone()).unwrap();
        assert_eq!(
            parsed,
            ScheduleSpec::Once {
                at: 1_796_864_400_000
            }
        );
        assert_eq!(serde_json::to_value(&parsed).unwrap(), once_json);
        assert_eq!(parsed.normalize().unwrap(), parsed);
        assert!(parsed.to_cron_expression().is_err());

        let future_json = serde_json::json!({"kind": "interval", "seconds": 300});
        let unknown: ScheduleSpec = serde_json::from_value(future_json).unwrap();
        assert_eq!(unknown, ScheduleSpec::Unknown);
        assert_eq!(unknown.display(), "unknown");
        assert!(unknown.normalize().is_err());
        assert!(unknown.to_cron_expression().is_err());
    }
}
