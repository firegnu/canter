//! Scheduled tasks: durable storage, wall-clock ticker, run tracking, and HTTP endpoints (P2-325).

use std::{
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::{
        Arc, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use axum::{
    Json,
    extract::{
        Query, State,
        rejection::{JsonRejection, QueryRejection},
    },
};
use canter_core::Session;
use canter_protocol::*;
use chrono::FixedOffset;
use croner::{
    Cron,
    parser::{CronParser, Seconds, Year},
};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, broadcast};

use super::{ApiError, ApiPath, App, body};

const FILE_NAME: &str = "schedules.json";
const SCHEMA_VERSION: u32 = 2;
const MAX_STORED_RUNS: usize = 500;
const DEFAULT_RUNS_LIMIT: usize = 50;
const TICK_INTERVAL: Duration = Duration::from_secs(1);
/// Occurrences within this window of wall-clock `now` fire on time; older ones are marked missed.
const FIRE_GRACE_MS: i64 = 60_000;
/// Persist idle watermark at most once per minute to bound disk writes while preserving crash accuracy.
const IDLE_PERSIST_INTERVAL_MS: i64 = 60_000;
/// Cap counting iterations when collapsing very long downtime into a single missed run record.
const MAX_MISSED_COUNT_STEPS: u32 = 10_000;

pub(crate) trait Clock: Send + Sync {
    fn now_ms(&self) -> i64;
}

struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        chrono::Utc::now().timestamp_millis()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredState {
    version: u32,
    #[serde(default)]
    last_tick_at: Option<i64>,
    #[serde(default)]
    schedules: Vec<StoredSchedule>,
    #[serde(default)]
    runs: Vec<ScheduleRun>,
}

impl Default for StoredState {
    fn default() -> Self {
        Self {
            version: SCHEMA_VERSION,
            last_tick_at: None,
            schedules: Vec::new(),
            runs: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredSchedule {
    id: String,
    name: String,
    #[serde(default, skip_serializing_if = "ScheduleKind::is_code")]
    kind: ScheduleKind,
    cwd: String,
    prompt: String,
    schedule: ScheduleSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<ReasoningEffort>,
    approval_policy: PermissionMode,
    paused: bool,
    created_at: i64,
    updated_at: i64,
    last_checked_at: i64,
}

impl StoredSchedule {
    async fn validate_run_cwd(&self, home: &Path) -> Result<(), ApiError> {
        if self.kind.is_code() {
            validate_schedule_cwd(home, &self.cwd).await?;
        }
        Ok(())
    }

    fn to_public(&self, now_ms: i64, tz: &ServerTimezone) -> Schedule {
        let next_run_at = if self.paused {
            None
        } else {
            tz.next_occurrence_ms(&self.schedule, now_ms)
        };
        let next_run_utc_offset_seconds = next_run_at.map(|ms| tz.offset_seconds_at(ms));
        Schedule {
            id: self.id.clone(),
            name: self.name.clone(),
            kind: self.kind,
            cwd: self.cwd.clone(),
            prompt: self.prompt.clone(),
            schedule: self.schedule.clone(),
            model: self.model.clone(),
            reasoning_effort: self.reasoning_effort,
            approval_policy: self.approval_policy,
            paused: self.paused,
            next_run_at,
            next_run_utc_offset_seconds,
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }
}

struct Inner {
    loaded: bool,
    last_persisted_tick_ms: Option<i64>,
    data: StoredState,
    inbox: broadcast::Sender<ScheduleEvent>,
}

fn run_change(run: &ScheduleRun) -> ScheduleEventKind {
    ScheduleEventKind::RunChanged {
        run_id: run.id.clone(),
        schedule_id: run.schedule_id.clone(),
        status: run.status,
        read: run.read,
    }
}

impl Inner {
    // Mutations, counts and subscription snapshots share this lock.
    fn notify(&self, change: ScheduleEventKind) -> ScheduleInboxCounts {
        let counts = inbox_counts(self.data.runs.iter());
        let _ = self.inbox.send(ScheduleEvent { counts, change });
        counts
    }

    fn push_run(&mut self, run: ScheduleRun) {
        let change = run_change(&run);
        self.data.runs.insert(0, run);
        trim_runs(&mut self.data.runs);
        self.notify(change);
    }
}

/// Server timezone backed by the host system's timezone database via `jiff`
/// (no bundled timezone rules). Evaluates cron occurrences directly on
/// `jiff::ZonedDateTime` via `croner`'s `jiff` backend so cross-DST searches
/// and fall-back repeats always retain full host timezone transition rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ServerTimezone(jiff::tz::TimeZone);

impl ServerTimezone {
    pub(crate) fn current() -> Self {
        let tz_env = std::env::var("TZ").ok();
        resolve_server_timezone(tz_env.as_deref())
    }

    #[cfg(test)]
    pub(crate) fn from_iana(name: &str) -> Self {
        Self(
            jiff::tz::TimeZone::get(name)
                .unwrap_or_else(|error| panic!("system tzdb missing timezone '{name}': {error}")),
        )
    }

    fn zoned_at(&self, ms: i64) -> jiff::ZonedDateTime {
        ms_to_jiff_timestamp(ms).to_zoned_datetime(self.0.clone())
    }

    pub(crate) fn offset_seconds_at(&self, ms: i64) -> i32 {
        self.0.to_offset(ms_to_jiff_timestamp(ms)).seconds()
    }

    /// Returns the IANA name when known, or the fixed UTC offset string
    /// evaluated at `target_ms` (target date, never an unrelated current date).
    pub(crate) fn name_at(&self, target_ms: i64) -> String {
        if let Some(name) = self.0.iana_name() {
            return name.to_string();
        }
        format_utc_offset_seconds(self.offset_seconds_at(target_ms))
    }

    pub(crate) fn next_occurrence_ms(&self, spec: &ScheduleSpec, after_ms: i64) -> Option<i64> {
        match spec {
            ScheduleSpec::Once { at } => Some(*at),
            ScheduleSpec::Unknown => None,
            ScheduleSpec::Daily { .. }
            | ScheduleSpec::Weekly { .. }
            | ScheduleSpec::Cron { .. } => {
                let cron = parse_cron(spec).ok()?;
                let start = self.zoned_at(after_ms);
                cron.find_next_occurrence(&start, false)
                    .ok()
                    .map(|next| next.timestamp().as_millisecond())
            }
        }
    }

    /// Find `(first_ms, last_ms, count)` of occurrences strictly in `(after_ms, up_to_ms]`,
    /// sharing the exact same `jiff::ZonedDateTime` cron evaluation path as `next_occurrence_ms`.
    pub(crate) fn missed_window(
        &self,
        spec: &ScheduleSpec,
        after_ms: i64,
        up_to_ms: i64,
    ) -> Option<(i64, i64, u32)> {
        if up_to_ms <= after_ms {
            return None;
        }
        if matches!(spec, ScheduleSpec::Once { .. } | ScheduleSpec::Unknown) {
            return None;
        }
        let cron = parse_cron(spec).ok()?;
        let after_dt = self.zoned_at(after_ms);
        let up_to_dt = self.zoned_at(up_to_ms);
        let first = cron.find_next_occurrence(&after_dt, false).ok()?;
        let first_ms = first.timestamp().as_millisecond();
        if first_ms > up_to_ms {
            return None;
        }
        let last_ms = cron
            .find_previous_occurrence(&up_to_dt, true)
            .ok()
            .map(|dt| dt.timestamp().as_millisecond())
            .filter(|&ms| ms >= first_ms)
            .unwrap_or(first_ms);
        let mut count: u32 = 1;
        let mut cursor = first;
        while count < MAX_MISSED_COUNT_STEPS {
            match cron.find_next_occurrence(&cursor, false) {
                Ok(next) if next.timestamp().as_millisecond() <= up_to_ms => {
                    count += 1;
                    cursor = next;
                }
                _ => break,
            }
        }
        Some((first_ms, last_ms, count))
    }

    fn format_minute(&self, ms: i64) -> String {
        let dt = self.zoned_at(ms).datetime();
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}",
            dt.year(),
            dt.month(),
            dt.day(),
            dt.hour(),
            dt.minute()
        )
    }
}

fn ms_to_jiff_timestamp(ms: i64) -> jiff::Timestamp {
    let secs = ms.div_euclid(1_000);
    let nanos = (ms.rem_euclid(1_000) * 1_000_000) as i32;
    jiff::Timestamp::new(secs, nanos).unwrap_or(jiff::Timestamp::UNIX_EPOCH)
}

fn format_utc_offset_seconds(secs: i32) -> String {
    FixedOffset::east_opt(secs)
        .map(|offset| offset.to_string())
        .unwrap_or_else(|| "+00:00".to_string())
}

pub(crate) fn resolve_server_timezone(tz_env: Option<&str>) -> ServerTimezone {
    if let Some(raw) = tz_env {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return ServerTimezone(jiff::tz::TimeZone::UTC);
        }
        let cleaned = trimmed.strip_prefix(':').unwrap_or(trimmed);
        if let Ok(tz) = jiff::tz::TimeZone::get(cleaned) {
            return ServerTimezone(tz);
        }
        if let Some((_, after)) = cleaned.rsplit_once("zoneinfo/")
            && let Ok(tz) = jiff::tz::TimeZone::get(after)
        {
            return ServerTimezone(tz);
        }
        if cleaned.starts_with('/')
            && let Ok(bytes) = fs::read(cleaned)
            && let Ok(tz) = jiff::tz::TimeZone::tzif("", &bytes)
        {
            return ServerTimezone(tz);
        }
        if let Ok(tz) = jiff::tz::TimeZone::posix(cleaned) {
            return ServerTimezone(tz);
        }
    }
    ServerTimezone(jiff::tz::TimeZone::system())
}

pub(crate) struct Scheduler {
    clock: Arc<dyn Clock>,
    timezone: Option<ServerTimezone>,
    state: Arc<Mutex<Inner>>,
    /// Serializes disk persistence; held inside the blocking writer so cancellation
    /// of a caller cannot release it while an older snapshot is still being written.
    write_lock: Arc<Mutex<()>>,
}

impl Default for Scheduler {
    fn default() -> Self {
        Self::with_clock(Arc::new(SystemClock))
    }
}

impl Scheduler {
    pub(crate) fn with_clock(clock: Arc<dyn Clock>) -> Self {
        Self {
            clock,
            timezone: None,
            state: Arc::new(Mutex::new(Inner {
                loaded: false,
                last_persisted_tick_ms: None,
                data: StoredState::default(),
                inbox: broadcast::channel(256).0,
            })),
            write_lock: Arc::new(Mutex::new(())),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_clock_and_timezone(clock: Arc<dyn Clock>, timezone: ServerTimezone) -> Self {
        Self {
            timezone: Some(timezone),
            ..Self::with_clock(clock)
        }
    }

    #[cfg(test)]
    pub(crate) async fn push_test_runs(&self, runs: Vec<ScheduleRun>) {
        let mut guard = self.state.lock().await;
        for run in runs {
            guard.push_run(run);
        }
    }

    #[cfg(test)]
    pub(crate) async fn stored_runs(&self) -> Vec<ScheduleRun> {
        self.state.lock().await.data.runs.clone()
    }

    pub(crate) fn timezone(&self) -> ServerTimezone {
        self.timezone
            .clone()
            .unwrap_or_else(ServerTimezone::current)
    }

    pub(crate) async fn persist(&self, app: &Arc<App>) -> Result<(), ApiError> {
        let write_lock = self.write_lock.clone();
        let state = self.state.clone();
        let home = app.home.clone();
        #[cfg(test)]
        let pauses = app.pauses.clone();
        // Run persistence in a server-owned task and move the write guard into
        // spawn_blocking so dropping a caller future cannot release the lock
        // while an older snapshot is still replacing schedules.json.
        tokio::spawn(async move {
            let write_guard = write_lock.lock_owned().await;
            let data = state.lock().await.data.clone();
            tokio::task::spawn_blocking(move || {
                let _write_guard = write_guard;
                #[cfg(test)]
                tokio::runtime::Handle::current()
                    .block_on(pauses.hit("schedules", "schedule_save"));
                save_file(&home, &data)
            })
            .await
            .map_err(|_| ApiError::internal())?
            .map_err(|error| {
                ApiError::new(
                    ErrorCode::Internal,
                    &format!("Could not save schedules file: {error}"),
                )
            })
        })
        .await
        .map_err(|_| ApiError::internal())?
    }

    pub(crate) fn now_ms(&self) -> i64 {
        self.clock.now_ms()
    }

    async fn ensure_loaded(&self, home: &Path) -> Result<(), ApiError> {
        let mut guard = self.state.lock().await;
        if guard.loaded {
            return Ok(());
        }
        let path = home.join(FILE_NAME);
        let loaded = tokio::task::spawn_blocking(move || load_file(&path))
            .await
            .map_err(|_| ApiError::internal())?
            .map_err(|error| {
                ApiError::new(
                    ErrorCode::Internal,
                    &format!("Could not read schedules file: {error}"),
                )
            })?;
        guard.last_persisted_tick_ms = loaded.last_tick_at;
        guard.data = loaded;
        guard.loaded = true;
        Ok(())
    }

    /// Reconcile persisted state on server startup:
    /// - Any runs left `running` / `waitingApproval` become `interrupted` (never resumed).
    /// - Any occurrences due while the server was stopped are collapsed into one `missed`
    ///   record per unpaused schedule (never caught up).
    /// - Next occurrences are evaluated starting from `now`.
    pub(crate) async fn reconcile_startup(&self, app: &Arc<App>) -> Result<(), ApiError> {
        self.ensure_loaded(&app.home).await?;
        let now = self.now_ms();
        let mut interrupted_any = false;
        let mut interrupted_sessions = Vec::new();
        {
            let mut guard = self.state.lock().await;
            let predates_inbox = guard.data.version < SCHEMA_VERSION;
            if predates_inbox {
                guard.data.version = SCHEMA_VERSION;
            }
            for run in &mut guard.data.runs {
                if matches!(
                    run.status,
                    ScheduleRunStatus::Running | ScheduleRunStatus::WaitingApproval
                ) {
                    interrupted_any = true;
                    run.status = ScheduleRunStatus::Interrupted;
                    run.read = predates_inbox;
                    run.completed_at = Some(now);
                    if run.reason.is_none() {
                        run.reason = Some("Interrupted: server stopped".into());
                    }
                    if let Some(session_id) = &run.session_id {
                        interrupted_sessions.push((run.id.clone(), session_id.clone()));
                    }
                }
            }
        }
        // Best-effort cost recovery for any runs interrupted by a crash before shutdown flushed.
        for (run_id, session_id) in interrupted_sessions {
            if let Some(cost) = session_cost_from_store(app, &session_id).await {
                let mut guard = self.state.lock().await;
                if let Some(run) = guard.data.runs.iter_mut().find(|r| r.id == run_id) {
                    run.cost = Some(cost);
                }
            }
        }
        let tz = self.timezone();
        let (to_launch, should_persist) = {
            let mut guard = self.state.lock().await;
            let mut dirty = interrupted_any;
            let mut new_runs = Vec::new();
            let mut to_launch = Vec::new();
            for schedule in &mut guard.data.schedules {
                if schedule.paused {
                    continue;
                }
                match schedule.schedule {
                    ScheduleSpec::Unknown => {
                        if schedule.last_checked_at != now {
                            schedule.last_checked_at = now;
                            dirty = true;
                        }
                        continue;
                    }
                    ScheduleSpec::Once { at } => {
                        if at <= now {
                            let reason = (now > at).then(|| {
                                "Ran late: server was not running at the scheduled time".into()
                            });
                            let run = ScheduleRun {
                                id: new_run_id(),
                                schedule_id: schedule.id.clone(),
                                schedule_name: schedule.name.clone(),
                                trigger: ScheduleTrigger::Scheduled,
                                status: ScheduleRunStatus::Running,
                                read: true,
                                scheduled_at: at,
                                started_at: Some(now),
                                utc_offset_seconds: Some(tz.offset_seconds_at(now)),
                                completed_at: None,
                                missed_until: None,
                                missed_count: None,
                                session_id: None,
                                reason,
                                cost: None,
                            };
                            schedule.paused = true;
                            schedule.updated_at = now;
                            schedule.last_checked_at = now;
                            new_runs.push(run.clone());
                            to_launch.push((schedule.clone(), run));
                            dirty = true;
                        } else if schedule.last_checked_at != now {
                            schedule.last_checked_at = now;
                            dirty = true;
                        }
                        continue;
                    }
                    ScheduleSpec::Daily { .. }
                    | ScheduleSpec::Weekly { .. }
                    | ScheduleSpec::Cron { .. } => {}
                }
                if now < schedule.last_checked_at {
                    schedule.last_checked_at = now;
                    dirty = true;
                    continue;
                }
                if let Some((first, last, count)) =
                    tz.missed_window(&schedule.schedule, schedule.last_checked_at, now)
                {
                    new_runs.push(missed_run(schedule, first, last, count, now, &tz));
                    dirty = true;
                }
                if schedule.last_checked_at != now {
                    schedule.last_checked_at = now;
                    dirty = true;
                }
            }
            for run in new_runs {
                guard.push_run(run);
            }
            trim_runs(&mut guard.data.runs);
            let has_data = !guard.data.schedules.is_empty() || !guard.data.runs.is_empty();
            let should_persist = if dirty || (has_data && guard.data.last_tick_at != Some(now)) {
                guard.data.last_tick_at = Some(now);
                guard.last_persisted_tick_ms = Some(now);
                true
            } else {
                false
            };
            (to_launch, should_persist)
        };
        if should_persist {
            self.persist(app).await?;
        }
        for (schedule, run) in to_launch {
            let _ = self.launch_reserved_run(app, schedule, run).await;
        }
        Ok(())
    }

    /// Check all unpaused schedules against the current wall-clock time.
    pub(crate) async fn tick(&self, app: &Arc<App>) {
        self.tick_at(app, self.now_ms()).await;
    }

    /// Evaluate all schedules at an explicit wall-clock timestamp (Unix ms).
    pub(crate) async fn tick_at(&self, app: &Arc<App>, now: i64) {
        if *app.draining.read().await {
            return;
        }
        if self.ensure_loaded(&app.home).await.is_err() {
            return;
        }
        let tz = self.timezone();
        let (to_launch, persist_data) = {
            let mut guard = self.state.lock().await;
            let mut dirty = false;
            let mut new_runs = Vec::new();
            let mut to_launch = Vec::new();
            let active_schedules: Vec<(String, ScheduleRunStatus)> = guard
                .data
                .runs
                .iter()
                .filter(|run| {
                    matches!(
                        run.status,
                        ScheduleRunStatus::Running | ScheduleRunStatus::WaitingApproval
                    )
                })
                .map(|run| (run.schedule_id.clone(), run.status))
                .collect();

            for schedule in &mut guard.data.schedules {
                if schedule.paused {
                    continue;
                }
                match schedule.schedule {
                    ScheduleSpec::Unknown => {
                        schedule.last_checked_at = now;
                        continue;
                    }
                    ScheduleSpec::Once { at } => {
                        if at <= now {
                            if active_schedules.iter().any(|(id, _)| id == &schedule.id) {
                                // Wait for the active run (e.g. manual Run Now or waiting approval)
                                // to finish instead of skipping.
                                if now > schedule.last_checked_at {
                                    schedule.last_checked_at = now;
                                }
                            } else {
                                let late_reason = if now.saturating_sub(at) > FIRE_GRACE_MS {
                                    if schedule.last_checked_at < at {
                                        Some(
                                            "Ran late: server was not running at the scheduled time"
                                                .into(),
                                        )
                                    } else {
                                        Some("Ran late: waited for previous run to finish".into())
                                    }
                                } else {
                                    None
                                };
                                let run = ScheduleRun {
                                    id: new_run_id(),
                                    schedule_id: schedule.id.clone(),
                                    schedule_name: schedule.name.clone(),
                                    trigger: ScheduleTrigger::Scheduled,
                                    status: ScheduleRunStatus::Running,
                                    read: true,
                                    scheduled_at: at,
                                    started_at: Some(now),
                                    utc_offset_seconds: Some(tz.offset_seconds_at(now)),
                                    completed_at: None,
                                    missed_until: None,
                                    missed_count: None,
                                    session_id: None,
                                    reason: late_reason,
                                    cost: None,
                                };
                                schedule.paused = true;
                                schedule.updated_at = now;
                                schedule.last_checked_at = now;
                                new_runs.push(run.clone());
                                to_launch.push((schedule.clone(), run));
                                dirty = true;
                            }
                        } else {
                            if now < schedule.last_checked_at {
                                dirty = true;
                            }
                            schedule.last_checked_at = now;
                        }
                        continue;
                    }
                    ScheduleSpec::Daily { .. }
                    | ScheduleSpec::Weekly { .. }
                    | ScheduleSpec::Cron { .. } => {}
                }
                if now < schedule.last_checked_at {
                    // System clock moved backwards; reset watermark without firing or marking missed.
                    schedule.last_checked_at = now;
                    dirty = true;
                    continue;
                }
                let grace_cutoff = now.saturating_sub(FIRE_GRACE_MS);
                if grace_cutoff > schedule.last_checked_at
                    && let Some((first, last, count)) =
                        tz.missed_window(&schedule.schedule, schedule.last_checked_at, grace_cutoff)
                {
                    new_runs.push(missed_run(schedule, first, last, count, now, &tz));
                    dirty = true;
                }
                let due_start = schedule.last_checked_at.max(grace_cutoff);
                if let Some(due_ms) = tz.next_occurrence_ms(&schedule.schedule, due_start)
                    && due_ms <= now
                {
                    if let Some((_, active_status)) =
                        active_schedules.iter().find(|(id, _)| id == &schedule.id)
                    {
                        let reason = if *active_status == ScheduleRunStatus::WaitingApproval {
                            "Skipped: previous run is still waiting for approval"
                        } else {
                            "Skipped: previous run is still in progress"
                        };
                        new_runs.push(ScheduleRun {
                            id: new_run_id(),
                            schedule_id: schedule.id.clone(),
                            schedule_name: schedule.name.clone(),
                            trigger: ScheduleTrigger::Scheduled,
                            status: ScheduleRunStatus::Skipped,
                            read: true,
                            scheduled_at: due_ms,
                            started_at: None,
                            utc_offset_seconds: Some(tz.offset_seconds_at(due_ms)),
                            completed_at: Some(now),
                            missed_until: None,
                            missed_count: None,
                            session_id: None,
                            reason: Some(reason.into()),
                            cost: None,
                        });
                        dirty = true;
                    } else {
                        let run = ScheduleRun {
                            id: new_run_id(),
                            schedule_id: schedule.id.clone(),
                            schedule_name: schedule.name.clone(),
                            trigger: ScheduleTrigger::Scheduled,
                            status: ScheduleRunStatus::Running,
                            read: true,
                            scheduled_at: due_ms,
                            started_at: Some(now),
                            utc_offset_seconds: Some(tz.offset_seconds_at(now)),
                            completed_at: None,
                            missed_until: None,
                            missed_count: None,
                            session_id: None,
                            reason: None,
                            cost: None,
                        };
                        new_runs.push(run.clone());
                        to_launch.push((schedule.clone(), run));
                        dirty = true;
                    }
                }
                schedule.last_checked_at = now;
            }

            for run in new_runs {
                guard.push_run(run);
            }
            guard.data.last_tick_at = Some(now);
            let has_active = guard.data.schedules.iter().any(|s| !s.paused);
            let should_persist = dirty
                || (has_active
                    && guard
                        .last_persisted_tick_ms
                        .is_none_or(|last| now.saturating_sub(last) >= IDLE_PERSIST_INTERVAL_MS));
            if should_persist {
                guard.last_persisted_tick_ms = Some(now);
            }
            (to_launch, should_persist)
        };

        if persist_data && let Err(error) = self.persist(app).await {
            eprintln!("Warning: could not save schedules: {}", error.0.message);
        }

        for (schedule, run) in to_launch {
            let _ = self.launch_reserved_run(app, schedule, run).await;
        }
    }

    /// Graceful shutdown hook: mark any remaining running/waiting runs as `interrupted`
    /// with their latest cost and persist `last_tick_at`.
    pub(crate) async fn shutdown(&self, app: &Arc<App>) {
        if self.ensure_loaded(&app.home).await.is_err() {
            return;
        }
        let now = self.now_ms();
        let active_sessions: Vec<(String, Option<String>)> = {
            let guard = self.state.lock().await;
            guard
                .data
                .runs
                .iter()
                .filter(|run| {
                    matches!(
                        run.status,
                        ScheduleRunStatus::Running | ScheduleRunStatus::WaitingApproval
                    )
                })
                .map(|run| (run.id.clone(), run.session_id.clone()))
                .collect()
        };
        let mut costs = Vec::new();
        for (run_id, session_id) in active_sessions {
            if let Some(sid) = session_id {
                let cost = if let Some(session) = app.opened_session(&sid).await {
                    session
                        .snapshot()
                        .await
                        .session
                        .token_usage
                        .and_then(|usage| usage.cost)
                } else {
                    session_cost_from_store(app, &sid).await
                };
                if let Some(cost) = cost {
                    costs.push((run_id, cost));
                }
            }
        }
        let should_persist = {
            let mut guard = self.state.lock().await;
            let has_data = !guard.data.schedules.is_empty() || !guard.data.runs.is_empty();
            let mut changes = Vec::new();
            for run in &mut guard.data.runs {
                if matches!(
                    run.status,
                    ScheduleRunStatus::Running | ScheduleRunStatus::WaitingApproval
                ) {
                    run.status = ScheduleRunStatus::Interrupted;
                    run.read = false;
                    run.completed_at = Some(now);
                    run.reason = Some("Interrupted: server stopped".into());
                    changes.push(run_change(run));
                    if let Some((_, cost)) = costs.iter().find(|(id, _)| id == &run.id) {
                        run.cost = Some(cost.clone());
                    }
                }
            }
            trim_runs(&mut guard.data.runs);
            for change in changes {
                guard.notify(change);
            }
            for schedule in &mut guard.data.schedules {
                if !schedule.paused && now >= schedule.last_checked_at {
                    schedule.last_checked_at = now;
                }
            }
            if has_data {
                guard.data.last_tick_at = Some(now);
                guard.last_persisted_tick_ms = Some(now);
            }
            has_data
        };
        if should_persist {
            let _ = self.persist(app).await;
        }
    }

    async fn launch_reserved_run(
        &self,
        app: &Arc<App>,
        schedule: StoredSchedule,
        run: ScheduleRun,
    ) -> Result<ScheduleRun, ApiError> {
        let run_id = run.id.clone();
        #[cfg(test)]
        app.pauses.hit(&schedule.id, "schedule_run_launch").await;
        match start_session_for_schedule(app, &schedule, &run).await {
            Ok((session, session_id, turn_id, opening_seq)) => {
                let updated = {
                    let mut guard = self.state.lock().await;
                    if let Some(entry) = guard.data.runs.iter_mut().find(|r| r.id == run_id) {
                        entry.session_id = Some(session_id.clone());
                    }
                    guard
                        .data
                        .runs
                        .iter()
                        .find(|r| r.id == run_id)
                        .cloned()
                        .unwrap_or(run)
                };
                spawn_run_watcher(
                    Arc::downgrade(app),
                    run_id,
                    session_id,
                    session,
                    turn_id,
                    opening_seq,
                );
                self.persist(app).await?;
                Ok(updated)
            }
            Err(error) => {
                let now = self.now_ms();
                {
                    let mut guard = self.state.lock().await;
                    if let Some(entry) = guard.data.runs.iter_mut().find(|r| r.id == run_id) {
                        entry.status = ScheduleRunStatus::Failed;
                        entry.read = false;
                        entry.completed_at = Some(now);
                        entry.reason = Some(error.0.message.clone());
                        let change = run_change(entry);
                        trim_runs(&mut guard.data.runs);
                        guard.notify(change);
                    }
                }
                let _ = self.persist(app).await;
                Err(error)
            }
        }
    }

    async fn update_run(
        &self,
        app: &Arc<App>,
        run_id: &str,
        update: impl FnOnce(&mut ScheduleRun) -> bool,
    ) {
        let (changed, finished_schedule_id) = {
            let mut guard = self.state.lock().await;
            let Some(entry) = guard.data.runs.iter_mut().find(|r| r.id == run_id) else {
                return;
            };
            let before = entry.status;
            let changed = update(entry);
            let finished = if changed && !is_terminal(before) && is_terminal(entry.status) {
                entry.read = false;
                let schedule_id = entry.schedule_id.clone();
                Some(schedule_id)
            } else {
                None
            };
            if before != entry.status {
                let change = run_change(entry);
                if finished.is_some() {
                    trim_runs(&mut guard.data.runs);
                }
                guard.notify(change);
            }
            (changed, finished)
        };
        if changed {
            let _ = self.persist(app).await;
        }
        if let Some(schedule_id) = finished_schedule_id {
            self.trigger_due_once_for_schedule(app, &schedule_id).await;
        }
    }

    /// If a one-shot schedule was waiting for an active run to finish and is already due,
    /// launch it immediately now that the active run has reached a terminal state.
    async fn trigger_due_once_for_schedule(&self, app: &Arc<App>, schedule_id: &str) {
        if *app.draining.read().await {
            return;
        }
        let now = self.now_ms();
        let tz = self.timezone();
        let launch = {
            let mut guard = self.state.lock().await;
            let still_active = guard.data.runs.iter().any(|run| {
                run.schedule_id == schedule_id
                    && matches!(
                        run.status,
                        ScheduleRunStatus::Running | ScheduleRunStatus::WaitingApproval
                    )
            });
            if still_active {
                return;
            }
            let Some(schedule) = guard
                .data
                .schedules
                .iter_mut()
                .find(|s| s.id == schedule_id)
            else {
                return;
            };
            if schedule.paused {
                return;
            }
            let ScheduleSpec::Once { at } = schedule.schedule else {
                return;
            };
            if at > now {
                return;
            }
            let late_reason = if now.saturating_sub(at) > FIRE_GRACE_MS {
                Some("Ran late: waited for previous run to finish".into())
            } else {
                None
            };
            let run = ScheduleRun {
                id: new_run_id(),
                schedule_id: schedule.id.clone(),
                schedule_name: schedule.name.clone(),
                trigger: ScheduleTrigger::Scheduled,
                status: ScheduleRunStatus::Running,
                read: true,
                scheduled_at: at,
                started_at: Some(now),
                utc_offset_seconds: Some(tz.offset_seconds_at(now)),
                completed_at: None,
                missed_until: None,
                missed_count: None,
                session_id: None,
                reason: late_reason,
                cost: None,
            };
            schedule.paused = true;
            schedule.updated_at = now;
            schedule.last_checked_at = now;
            let cloned = schedule.clone();
            guard.push_run(run.clone());
            guard.data.last_tick_at = Some(now);
            guard.last_persisted_tick_ms = Some(now);
            Some((cloned, run))
        };
        if let Some((schedule, run)) = launch {
            if let Err(error) = self.persist(app).await {
                eprintln!("Warning: could not save schedules: {}", error.0.message);
            }
            let _ = self.launch_reserved_run(app, schedule, run).await;
        }
    }
}

pub(crate) fn start(app: Weak<App>) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(TICK_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Skip immediate tick; startup reconciliation already handled `now`.
        interval.tick().await;
        loop {
            let Some(live) = app.upgrade() else {
                return;
            };
            let stopped = live.stopped.clone();
            tokio::select! {
                _ = stopped.cancelled() => return,
                _ = interval.tick() => {}
            }
            live.schedules.tick(&live).await;
        }
    });
}

async fn start_session_for_schedule(
    app: &Arc<App>,
    schedule: &StoredSchedule,
    run: &ScheduleRun,
) -> Result<(Session, String, String, u64), ApiError> {
    if *app.draining.read().await {
        return Err(ApiError::new(ErrorCode::Conflict, "server is stopping"));
    }
    schedule.validate_run_cwd(&app.home).await?;
    let config = app.configuration().await?;
    let (model, default_effort) = match &schedule.model {
        Some(model) => {
            app.validate_model(model)?;
            let effort = config.options.reasoning(model).default;
            (model.clone(), effort)
        }
        None => app.model_defaults().await.0,
    };
    let reasoning_effort = match schedule.reasoning_effort {
        Some(effort) => {
            let supported = config.options.reasoning(&model);
            if supported.supported.contains(&effort) {
                effort
            } else if schedule.model.is_some() {
                supported.validate(&model, effort)?;
                effort
            } else {
                supported.default
            }
        }
        None => default_effort,
    };

    let session_id = crate::new_id();
    let operation = app.session_locks.lock(&session_id).await;
    let mut runtime = app.runtime(None, &config, false, false);
    let cwd = match schedule.kind {
        ScheduleKind::Code => schedule.cwd.clone(),
        ScheduleKind::Chat => app
            .prepare_session_files(&session_id, SessionKind::Chat, &mut runtime)
            .await?
            .ok_or_else(ApiError::internal)?,
    };
    let settings = SessionSettings {
        tags: Default::default(),
        additional_directories: Vec::new(),
        plan_mode: false,
        pre_plan_approval_policy: None,
        plan_enabled: None,
        sandbox_enabled: None,
        restricted_mode: None,
        cwd,
        name: Some(schedule.name.clone()),
        model,
        reasoning_effort,
        approval_policy: schedule.approval_policy,
    };
    let origin = SessionSchedule {
        schedule_id: schedule.id.clone(),
        schedule_name: schedule.name.clone(),
        run_id: run.id.clone(),
        trigger: run.trigger,
    };
    let (session, created) = Session::create_scheduled(
        app.store.clone(),
        session_id.clone(),
        settings,
        origin,
        runtime,
        config.model.clone(),
        config.options.clone(),
    )
    .await?;
    app.configure_session(&session, config.revision).await?;
    app.register_session(session_id.clone(), session.clone())
        .await?;
    drop(operation);
    drop(config);

    let opening_seq = created.event_seq;
    let input_response = match session
        .input(SessionInputParams {
            from_suggestion: false,
            non_interactive: false,
            approval_policy: None,
            review: None,
            input: vec![UserInput::Text {
                text: schedule.prompt.clone(),
            }],
            mode: InputMode::Queue,
            client_name: "schedule".into(),
        })
        .await
    {
        Ok(response) => response,
        Err(error) => {
            release_unattended_session(app, &session_id, &session).await;
            return Err(error.into());
        }
    };
    let turn_id = match input_response.turn_id {
        Some(turn_id) => turn_id,
        None => {
            release_unattended_session(app, &session_id, &session).await;
            return Err(ApiError::internal());
        }
    };
    Ok((session, session_id, turn_id, opening_seq))
}

fn spawn_run_watcher(
    app: Weak<App>,
    run_id: String,
    session_id: String,
    session: Session,
    target_turn_id: String,
    opening_seq: u64,
) {
    tokio::spawn(async move {
        let mut subscription = match session.subscribe(opening_seq).await {
            Ok(sub) => sub,
            Err(_) => {
                if let Some(live) = app.upgrade() {
                    finalize_run_from_snapshot(
                        &live,
                        &run_id,
                        &session_id,
                        &session,
                        &target_turn_id,
                    )
                    .await;
                }
                return;
            }
        };
        let mut cost_before_completion: Option<UsageCost> = None;
        while let Ok(Some(event)) = subscription.recv().await {
            let Some(live) = app.upgrade() else {
                return;
            };
            match &event.payload {
                EventPayload::SessionStatus { status, .. } => {
                    let mapped = match status {
                        SessionStatus::WaitingApproval => Some(ScheduleRunStatus::WaitingApproval),
                        SessionStatus::Working => Some(ScheduleRunStatus::Running),
                        _ => None,
                    };
                    if let Some(new_status) = mapped {
                        live.schedules
                            .update_run(&live, &run_id, |run| {
                                if is_terminal(run.status) || run.status == new_status {
                                    return false;
                                }
                                run.status = new_status;
                                true
                            })
                            .await;
                    }
                }
                EventPayload::SessionUsage { token_usage }
                | EventPayload::SessionBtwUsage { token_usage } => {
                    if let Some(cost) = &token_usage.cost {
                        cost_before_completion = Some(cost.clone());
                        let cost = cost.clone();
                        live.schedules
                            .update_run(&live, &run_id, |run| {
                                if is_terminal(run.status) {
                                    return false;
                                }
                                run.cost = Some(cost);
                                true
                            })
                            .await;
                    }
                }
                EventPayload::TurnCompleted { turn } if turn.id == target_turn_id => {
                    let suggestion_cost = session.wait_turn_suggestion(&target_turn_id).await;
                    let mut final_cost = cost_before_completion
                        .or_else(|| turn.usage.as_ref().and_then(|u| u.cost.clone()));
                    if let Some(extra) = suggestion_cost {
                        match &mut final_cost {
                            Some(total) => total.add(&extra),
                            None => final_cost = Some(extra),
                        }
                    }
                    let draining = *live.draining.read().await;
                    let now = live.schedules.now_ms();
                    let (final_status, reason) = match turn.status {
                        TurnStatus::Completed => (ScheduleRunStatus::Completed, None),
                        TurnStatus::Failed => (
                            ScheduleRunStatus::Failed,
                            Some(turn.error.as_ref().map_or_else(
                                || "Turn failed".into(),
                                |error| error.message.clone(),
                            )),
                        ),
                        TurnStatus::Interrupted => (
                            ScheduleRunStatus::Interrupted,
                            Some(if draining {
                                "Interrupted: server stopped".into()
                            } else {
                                "Turn was interrupted".into()
                            }),
                        ),
                        _ => (ScheduleRunStatus::Interrupted, Some("Turn ended".into())),
                    };
                    drop(subscription);
                    release_unattended_session(&live, &session_id, &session).await;
                    live.schedules
                        .update_run(&live, &run_id, |run| {
                            if is_terminal(run.status) {
                                return false;
                            }
                            run.status = final_status;
                            run.completed_at = Some(now);
                            if final_cost.is_some() {
                                run.cost = final_cost;
                            }
                            if reason.is_some() {
                                run.reason = reason;
                            }
                            true
                        })
                        .await;
                    return;
                }
                EventPayload::TurnRetracted { turn_id } if *turn_id == target_turn_id => {
                    let now = live.schedules.now_ms();
                    drop(subscription);
                    release_unattended_session(&live, &session_id, &session).await;
                    live.schedules
                        .update_run(&live, &run_id, |run| {
                            if is_terminal(run.status) {
                                return false;
                            }
                            run.status = ScheduleRunStatus::Interrupted;
                            run.completed_at = Some(now);
                            run.reason = Some("Turn was cancelled".into());
                            true
                        })
                        .await;
                    return;
                }
                _ => {}
            }
        }
        drop(subscription);
        if let Some(live) = app.upgrade() {
            finalize_run_from_snapshot(&live, &run_id, &session_id, &session, &target_turn_id)
                .await;
        }
    });
}

async fn finalize_run_from_snapshot(
    app: &Arc<App>,
    run_id: &str,
    session_id: &str,
    session: &Session,
    target_turn_id: &str,
) {
    let _ = session.wait_turn_suggestion(target_turn_id).await;
    let snapshot = session.snapshot().await.session;
    let cost = snapshot.token_usage.and_then(|usage| usage.cost);
    let now = app.schedules.now_ms();
    let (status, reason) = match snapshot.turns.iter().find(|turn| turn.id == target_turn_id) {
        Some(turn) if turn.status == TurnStatus::Completed => (ScheduleRunStatus::Completed, None),
        Some(turn) if turn.status == TurnStatus::Failed => (
            ScheduleRunStatus::Failed,
            Some(
                turn.error
                    .as_ref()
                    .map_or_else(|| "Turn failed".into(), |error| error.message.clone()),
            ),
        ),
        _ => (
            ScheduleRunStatus::Interrupted,
            Some("Interrupted: server stopped".into()),
        ),
    };
    release_unattended_session(app, session_id, session).await;
    app.schedules
        .update_run(app, run_id, |run| {
            if is_terminal(run.status) {
                return false;
            }
            run.status = status;
            run.completed_at = Some(now);
            if cost.is_some() {
                run.cost = cost;
            }
            if reason.is_some() {
                run.reason = reason;
            }
            true
        })
        .await;
}

/// Releases an unattended scheduled session's runtime and writer handles once
/// its run and post-turn work finish, leaving the on-disk session reopenable.
/// Sessions with an attached client or remaining active work stay open.
async fn release_unattended_session(app: &Arc<App>, session_id: &str, session: &Session) {
    if *app.draining.read().await {
        return;
    }
    let _operation = app.session_locks.lock(session_id).await;
    if !app
        .opened_session(session_id)
        .await
        .is_some_and(|current| current.same_instance(session))
    {
        return;
    }
    if app.managed.is_claimed(session_id, session) {
        return;
    }
    match session.close_if_idle().await {
        Ok(true) => {
            let mut sessions = app.sessions.lock().await;
            if sessions
                .get(session_id)
                .is_some_and(|current| current.same_instance(session))
            {
                sessions.remove(session_id);
            }
            drop(sessions);
            app.registry_changed.notify_waiters();
        }
        Ok(false) => {}
        Err(_) => {
            let _ = session.close().await;
            let mut sessions = app.sessions.lock().await;
            if sessions
                .get(session_id)
                .is_some_and(|current| current.same_instance(session))
            {
                sessions.remove(session_id);
            }
            drop(sessions);
            app.registry_changed.notify_waiters();
        }
    }
}

async fn session_cost_from_store(app: &Arc<App>, session_id: &str) -> Option<UsageCost> {
    let store = app.store.clone();
    let prices = app.metadata().2.prices;
    let id = session_id.to_string();
    tokio::task::spawn_blocking(move || {
        let events = store.events_after(&id, 0).ok()?;
        if events.is_empty() {
            return None;
        }
        let ledger = canter_core::usage::Ledger::replay(&events, &prices);
        (!ledger.records.is_empty()).then_some(ledger.report.total.cost)
    })
    .await
    .ok()
    .flatten()
}

fn is_terminal(status: ScheduleRunStatus) -> bool {
    !matches!(
        status,
        ScheduleRunStatus::Running | ScheduleRunStatus::WaitingApproval
    )
}

/// Evicts only finished runs beyond `MAX_STORED_RUNS`; active (`Running` /
/// `WaitingApproval`) runs are always retained until they finish so overlap
/// checks and watcher updates can never lose track of them.
fn trim_runs(runs: &mut Vec<ScheduleRun>) {
    let mut terminal_kept = 0usize;
    runs.retain(|run| {
        if !is_terminal(run.status) {
            return true;
        }
        if terminal_kept < MAX_STORED_RUNS {
            terminal_kept += 1;
            true
        } else {
            false
        }
    });
}

fn missed_run(
    schedule: &StoredSchedule,
    first_ms: i64,
    last_ms: i64,
    count: u32,
    detected_at_ms: i64,
    tz: &ServerTimezone,
) -> ScheduleRun {
    let reason = format_missed_reason(first_ms, last_ms, count, tz);
    ScheduleRun {
        id: new_run_id(),
        schedule_id: schedule.id.clone(),
        schedule_name: schedule.name.clone(),
        trigger: ScheduleTrigger::Scheduled,
        status: ScheduleRunStatus::Missed,
        read: true,
        scheduled_at: first_ms,
        started_at: None,
        utc_offset_seconds: Some(tz.offset_seconds_at(first_ms)),
        completed_at: Some(detected_at_ms),
        missed_until: Some(last_ms),
        missed_count: Some(count),
        session_id: None,
        reason: Some(reason),
        cost: None,
    }
}

fn format_missed_reason(first_ms: i64, last_ms: i64, count: u32, tz: &ServerTimezone) -> String {
    if count <= 1 || first_ms == last_ms {
        format!("Missed scheduled run at {}", tz.format_minute(first_ms))
    } else {
        let count_str = if count >= MAX_MISSED_COUNT_STEPS {
            format!("{count}+")
        } else {
            count.to_string()
        };
        format!(
            "Missed {count_str} scheduled runs between {} and {}",
            tz.format_minute(first_ms),
            tz.format_minute(last_ms)
        )
    }
}

fn cron_parser() -> CronParser {
    CronParser::builder()
        .seconds(Seconds::Disallowed)
        .year(Year::Disallowed)
        .build()
}

pub(crate) fn parse_cron(spec: &ScheduleSpec) -> Result<Cron, ApiError> {
    let expr = spec
        .to_cron_expression()
        .map_err(|error| ApiError::new(ErrorCode::InvalidRequest, &error))?;
    cron_parser().parse(&expr).map_err(|error| {
        ApiError::new(
            ErrorCode::InvalidRequest,
            &format!("Invalid cron expression: {error}"),
        )
    })
}

fn new_schedule_id() -> String {
    static IDS: AtomicU64 = AtomicU64::new(0);
    format!(
        "sched-{}-{}-{}",
        chrono::Utc::now().timestamp_millis(),
        std::process::id(),
        IDS.fetch_add(1, Ordering::Relaxed)
    )
}

fn new_run_id() -> String {
    static IDS: AtomicU64 = AtomicU64::new(0);
    format!(
        "run-{}-{}-{}",
        chrono::Utc::now().timestamp_millis(),
        std::process::id(),
        IDS.fetch_add(1, Ordering::Relaxed)
    )
}

fn derive_name(name: Option<&str>, prompt: &str) -> String {
    if let Some(name) = name {
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            return trimmed.chars().take(120).collect();
        }
    }
    let line = prompt
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("Scheduled task");
    let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let prefix: String = chars.by_ref().take(60).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

async fn validate_schedule_cwd(home: &Path, cwd: &str) -> Result<(), ApiError> {
    let home = home.to_path_buf();
    let cwd = cwd.to_string();
    tokio::task::spawn_blocking(move || validate_schedule_cwd_sync(&home, &cwd))
        .await
        .map_err(|_| ApiError::internal())?
}

fn validate_schedule_cwd_sync(home: &Path, cwd: &str) -> Result<(), ApiError> {
    let path = Path::new(cwd);
    if cwd.trim().is_empty() || !path.is_absolute() {
        return Err(ApiError::new(
            ErrorCode::InvalidRequest,
            &format!("Directory path must be absolute: {cwd}"),
        ));
    }
    let metadata = fs::metadata(path).map_err(|error| {
        let message = if error.kind() == std::io::ErrorKind::NotFound {
            format!("Directory does not exist: {cwd}")
        } else {
            format!("Cannot access directory {cwd}: {error}")
        };
        ApiError::new(ErrorCode::InvalidRequest, &message)
    })?;
    if !metadata.is_dir() {
        return Err(ApiError::new(
            ErrorCode::InvalidRequest,
            &format!("Path is not a directory: {cwd}"),
        ));
    }
    let trust = crate::trust::query(home, path).map_err(|error| {
        ApiError::new(
            ErrorCode::InvalidRequest,
            &format!("Could not check folder trust for {cwd}: {error}"),
        )
    })?;
    if !trust.trusted {
        let message = if let Some(warning) = trust.warning {
            format!("Directory is not trusted ({cwd}): {warning}")
        } else {
            format!(
                "Directory is not trusted: {cwd}. Open it in canter and trust the folder before scheduling tasks in it."
            )
        };
        return Err(ApiError::new(ErrorCode::InvalidRequest, &message));
    }
    Ok(())
}

fn load_file(path: &Path) -> Result<StoredState, String> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| error.to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(StoredState::default()),
        Err(error) => Err(error.to_string()),
    }
}

fn save_file(home: &Path, data: &StoredState) -> Result<(), String> {
    // Serialize first: writing straight to the file costs one system call per JSON token.
    let mut bytes = serde_json::to_vec_pretty(data).map_err(|error| error.to_string())?;
    bytes.push(b'\n');
    let mut file = tempfile::NamedTempFile::new_in(home).map_err(|error| error.to_string())?;
    file.as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))
        .map_err(|error| error.to_string())?;
    file.write_all(&bytes).map_err(|error| error.to_string())?;
    file.as_file()
        .sync_all()
        .map_err(|error| error.to_string())?;
    file.persist(home.join(FILE_NAME))
        .map_err(|error| error.to_string())?;
    Ok(())
}

async fn validate_model_and_effort(
    app: &App,
    model: Option<&str>,
    effort: Option<ReasoningEffort>,
) -> Result<(), ApiError> {
    if effort == Some(ReasoningEffort::Unknown) {
        return Err(ApiError::new(
            ErrorCode::InvalidRequest,
            "unknown reasoning effort",
        ));
    }
    let ((default_model, _), _, options) = app.model_defaults().await;
    let effective_model = if let Some(model) = model {
        app.validate_model(model)?;
        model
    } else {
        default_model.as_str()
    };
    if let Some(effort) = effort {
        options
            .reasoning(effective_model)
            .validate(effective_model, effort)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// HTTP Handlers
// ---------------------------------------------------------------------------

pub(super) async fn list(
    State(app): State<Arc<App>>,
) -> Result<Json<ScheduleListResponse>, ApiError> {
    app.schedules.ensure_loaded(&app.home).await?;
    let now = app.schedules.now_ms();
    let tz = app.schedules.timezone();
    let guard = app.schedules.state.lock().await;
    let data: Vec<Schedule> = guard
        .data
        .schedules
        .iter()
        .map(|s| s.to_public(now, &tz))
        .collect();
    let ref_ms = data
        .iter()
        .filter_map(|s| s.next_run_at)
        .min()
        .unwrap_or(now);
    Ok(Json(ScheduleListResponse {
        timezone: tz.name_at(ref_ms),
        data,
    }))
}

pub(super) async fn read(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
) -> Result<Json<ScheduleResponse>, ApiError> {
    app.schedules.ensure_loaded(&app.home).await?;
    let now = app.schedules.now_ms();
    let tz = app.schedules.timezone();
    let guard = app.schedules.state.lock().await;
    let schedule = guard
        .data
        .schedules
        .iter()
        .find(|s| s.id == id)
        .ok_or_else(|| ApiError::new(ErrorCode::ScheduleNotFound, "schedule not found"))?;
    let public = schedule.to_public(now, &tz);
    let ref_ms = public.next_run_at.unwrap_or(now);
    Ok(Json(ScheduleResponse {
        timezone: tz.name_at(ref_ms),
        schedule: public,
    }))
}

pub(super) async fn create(
    State(app): State<Arc<App>>,
    params: Result<Json<ScheduleCreateParams>, JsonRejection>,
) -> Result<Json<ScheduleResponse>, ApiError> {
    let params = body(params)?;
    app.schedules.ensure_loaded(&app.home).await?;
    if params.prompt.trim().is_empty() {
        return Err(ApiError::new(
            ErrorCode::InvalidRequest,
            "prompt cannot be empty",
        ));
    }
    let spec = params
        .schedule
        .normalize()
        .map_err(|error| ApiError::new(ErrorCode::InvalidRequest, &error))?;
    match spec {
        ScheduleSpec::Once { .. } => {}
        ScheduleSpec::Unknown => {
            return Err(ApiError::new(
                ErrorCode::InvalidRequest,
                "unknown schedule kind",
            ));
        }
        ScheduleSpec::Daily { .. } | ScheduleSpec::Weekly { .. } | ScheduleSpec::Cron { .. } => {
            parse_cron(&spec)?;
        }
    }
    let approval_policy = params.approval_policy.unwrap_or(PermissionMode::AutoReview);
    if approval_policy == PermissionMode::Unknown {
        return Err(ApiError::new(
            ErrorCode::InvalidRequest,
            "unknown permission mode",
        ));
    }
    let model = params
        .model
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty());
    validate_model_and_effort(&app, model.as_deref(), params.reasoning_effort).await?;
    let cwd = match params.kind {
        ScheduleKind::Code => {
            validate_schedule_cwd(&app.home, &params.cwd).await?;
            params.cwd
        }
        ScheduleKind::Chat => String::new(),
    };

    let now = app.schedules.now_ms();
    if let ScheduleSpec::Once { at } = spec
        && at <= now
    {
        return Err(ApiError::new(
            ErrorCode::InvalidRequest,
            "scheduled time is in the past",
        ));
    }
    let tz = app.schedules.timezone();
    let stored = StoredSchedule {
        id: new_schedule_id(),
        name: derive_name(params.name.as_deref(), &params.prompt),
        kind: params.kind,
        cwd,
        prompt: params.prompt,
        schedule: spec,
        model,
        reasoning_effort: params.reasoning_effort,
        approval_policy,
        paused: params.paused,
        created_at: now,
        updated_at: now,
        last_checked_at: now,
    };
    let public = stored.to_public(now, &tz);
    {
        let mut guard = app.schedules.state.lock().await;
        guard.data.schedules.push(stored);
    }
    app.schedules.persist(&app).await?;
    let ref_ms = public.next_run_at.unwrap_or(now);
    Ok(Json(ScheduleResponse {
        timezone: tz.name_at(ref_ms),
        schedule: public,
    }))
}

pub(super) async fn update(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
    params: Result<Json<serde_json::Value>, JsonRejection>,
) -> Result<Json<ScheduleResponse>, ApiError> {
    let patch = body(params)?;
    // Check presence before decoding: unknown fields and explicit null would otherwise be ignored.
    if patch.get("kind").is_some() {
        return Err(ApiError::new(
            ErrorCode::InvalidRequest,
            "schedule kind cannot be changed",
        ));
    }
    let has_cwd = patch.get("cwd").is_some();
    let params: ScheduleUpdateParams =
        serde_json::from_value(patch).map_err(|_| ApiError::invalid())?;
    app.schedules.ensure_loaded(&app.home).await?;

    let existing = {
        let guard = app.schedules.state.lock().await;
        guard
            .data
            .schedules
            .iter()
            .find(|s| s.id == id)
            .cloned()
            .ok_or_else(|| ApiError::new(ErrorCode::ScheduleNotFound, "schedule not found"))?
    };

    if existing.kind == ScheduleKind::Chat && has_cwd {
        return Err(ApiError::new(
            ErrorCode::InvalidRequest,
            "chat schedules have no directory",
        ));
    }
    let mut next = existing.clone();
    if let Some(prompt) = params.prompt {
        if prompt.trim().is_empty() {
            return Err(ApiError::new(
                ErrorCode::InvalidRequest,
                "prompt cannot be empty",
            ));
        }
        next.prompt = prompt;
    }
    if let Some(name) = params.name {
        next.name = derive_name(Some(&name), &next.prompt);
    }
    if let Some(cwd) = params.cwd {
        validate_schedule_cwd(&app.home, &cwd).await?;
        next.cwd = cwd;
    }
    let mut schedule_changed = false;
    let mut submitted_once_at = None;
    if let Some(spec) = params.schedule {
        let normalized = spec
            .normalize()
            .map_err(|error| ApiError::new(ErrorCode::InvalidRequest, &error))?;
        match normalized {
            ScheduleSpec::Once { at } => {
                submitted_once_at = Some(at);
            }
            ScheduleSpec::Unknown => {
                return Err(ApiError::new(
                    ErrorCode::InvalidRequest,
                    "unknown schedule kind",
                ));
            }
            ScheduleSpec::Daily { .. }
            | ScheduleSpec::Weekly { .. }
            | ScheduleSpec::Cron { .. } => {
                parse_cron(&normalized)?;
            }
        }
        if normalized != next.schedule {
            schedule_changed = true;
            next.schedule = normalized;
        }
    }
    if let Some(model) = params.model {
        let trimmed = model.trim();
        next.model = (!trimmed.is_empty()).then(|| trimmed.to_string());
    }
    if params.clear_reasoning_effort {
        next.reasoning_effort = None;
    } else if let Some(effort) = params.reasoning_effort {
        next.reasoning_effort = Some(effort);
    }
    validate_model_and_effort(&app, next.model.as_deref(), next.reasoning_effort).await?;
    if let Some(policy) = params.approval_policy {
        if policy == PermissionMode::Unknown {
            return Err(ApiError::new(
                ErrorCode::InvalidRequest,
                "unknown permission mode",
            ));
        }
        next.approval_policy = policy;
    }

    let now = app.schedules.now_ms();
    if let Some(at) = submitted_once_at
        && at <= now
    {
        return Err(ApiError::new(
            ErrorCode::InvalidRequest,
            "scheduled time is in the past",
        ));
    }
    let mut resumed = false;
    if let Some(paused) = params.paused {
        if existing.paused && !paused {
            if matches!(next.schedule, ScheduleSpec::Once { at } if at <= now) {
                return Err(ApiError::new(
                    ErrorCode::InvalidRequest,
                    "scheduled time has passed; edit the time first",
                ));
            }
            resumed = true;
        }
        next.paused = paused;
    } else if schedule_changed && matches!(next.schedule, ScheduleSpec::Once { .. }) && next.paused
    {
        next.paused = false;
        resumed = true;
    }

    let tz = app.schedules.timezone();
    next.updated_at = now;
    if schedule_changed || resumed {
        next.last_checked_at = now;
    }
    let public = next.to_public(now, &tz);
    {
        let mut guard = app.schedules.state.lock().await;
        let slot = guard
            .data
            .schedules
            .iter_mut()
            .find(|s| s.id == id)
            .ok_or_else(|| ApiError::new(ErrorCode::ScheduleNotFound, "schedule not found"))?;
        *slot = next;
    }
    app.schedules.persist(&app).await?;
    let ref_ms = public.next_run_at.unwrap_or(now);
    Ok(Json(ScheduleResponse {
        timezone: tz.name_at(ref_ms),
        schedule: public,
    }))
}

pub(super) async fn delete(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
) -> Result<Json<ScheduleDeleteResponse>, ApiError> {
    app.schedules.ensure_loaded(&app.home).await?;
    {
        let mut guard = app.schedules.state.lock().await;
        let before = guard.data.schedules.len();
        guard.data.schedules.retain(|s| s.id != id);
        if guard.data.schedules.len() == before {
            return Err(ApiError::new(
                ErrorCode::ScheduleNotFound,
                "schedule not found",
            ));
        }
    }
    app.schedules.persist(&app).await?;
    Ok(Json(ScheduleDeleteResponse { id }))
}

pub(super) async fn pause(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
) -> Result<Json<ScheduleResponse>, ApiError> {
    set_paused(&app, &id, true).await
}

pub(super) async fn resume(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
) -> Result<Json<ScheduleResponse>, ApiError> {
    set_paused(&app, &id, false).await
}

async fn set_paused(
    app: &Arc<App>,
    id: &str,
    paused: bool,
) -> Result<Json<ScheduleResponse>, ApiError> {
    app.schedules.ensure_loaded(&app.home).await?;
    let now = app.schedules.now_ms();
    let tz = app.schedules.timezone();
    let public = {
        let mut guard = app.schedules.state.lock().await;
        let slot = guard
            .data
            .schedules
            .iter_mut()
            .find(|s| s.id == id)
            .ok_or_else(|| ApiError::new(ErrorCode::ScheduleNotFound, "schedule not found"))?;
        if !paused && slot.paused && matches!(slot.schedule, ScheduleSpec::Once { at } if at <= now)
        {
            return Err(ApiError::new(
                ErrorCode::InvalidRequest,
                "scheduled time has passed; edit the time first",
            ));
        }
        if slot.paused != paused {
            slot.paused = paused;
            slot.updated_at = now;
            if !paused {
                slot.last_checked_at = now;
            }
        }
        slot.to_public(now, &tz)
    };
    app.schedules.persist(app).await?;
    let ref_ms = public.next_run_at.unwrap_or(now);
    Ok(Json(ScheduleResponse {
        timezone: tz.name_at(ref_ms),
        schedule: public,
    }))
}

pub(super) async fn run_now(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
) -> Result<Json<ScheduleRunResponse>, ApiError> {
    // Once accepted and reserved as `running`, session creation, initial input,
    // and watcher installation must finish in a server-owned task even if the
    // HTTP request is cancelled (e.g. client disconnect or TCP token revocation).
    tokio::spawn(async move {
        if *app.draining.read().await {
            return Err(ApiError::new(ErrorCode::Conflict, "server is stopping"));
        }
        app.schedules.ensure_loaded(&app.home).await?;
        let schedule = {
            let guard = app.schedules.state.lock().await;
            let schedule = guard
                .data
                .schedules
                .iter()
                .find(|s| s.id == id)
                .cloned()
                .ok_or_else(|| ApiError::new(ErrorCode::ScheduleNotFound, "schedule not found"))?;
            if guard.data.runs.iter().any(|r| {
                r.schedule_id == id
                    && matches!(
                        r.status,
                        ScheduleRunStatus::Running | ScheduleRunStatus::WaitingApproval
                    )
            }) {
                return Err(ApiError::new(
                    ErrorCode::Conflict,
                    "this schedule already has a run in progress",
                ));
            }
            schedule
        };
        // Validate directory trust before reserving a run so an untrusted directory fails cleanly.
        schedule.validate_run_cwd(&app.home).await?;
        let now = app.schedules.now_ms();
        let tz = app.schedules.timezone();
        let run = ScheduleRun {
            id: new_run_id(),
            schedule_id: schedule.id.clone(),
            schedule_name: schedule.name.clone(),
            trigger: ScheduleTrigger::Manual,
            status: ScheduleRunStatus::Running,
            read: true,
            scheduled_at: now,
            started_at: Some(now),
            utc_offset_seconds: Some(tz.offset_seconds_at(now)),
            completed_at: None,
            missed_until: None,
            missed_count: None,
            session_id: None,
            reason: None,
            cost: None,
        };
        {
            let mut guard = app.schedules.state.lock().await;
            // Re-check overlap under lock.
            if guard.data.runs.iter().any(|r| {
                r.schedule_id == id
                    && matches!(
                        r.status,
                        ScheduleRunStatus::Running | ScheduleRunStatus::WaitingApproval
                    )
            }) {
                return Err(ApiError::new(
                    ErrorCode::Conflict,
                    "this schedule already has a run in progress",
                ));
            }
            guard.push_run(run.clone());
        }
        app.schedules.persist(&app).await?;
        let launched = app
            .schedules
            .launch_reserved_run(&app, schedule, run)
            .await?;
        Ok(Json(ScheduleRunResponse { run: launched }))
    })
    .await
    .map_err(|_| ApiError::internal())?
}

pub(super) async fn runs(
    State(app): State<Arc<App>>,
    params: Result<Query<ScheduleRunsParams>, QueryRejection>,
) -> Result<Json<ScheduleRunListResponse>, ApiError> {
    let Query(params) = params.map_err(|_| ApiError::invalid())?;
    list_runs(
        &app,
        params.schedule_id.as_deref(),
        params.limit,
        params.unread,
    )
    .await
}

pub(super) async fn task_runs(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
    params: Result<Query<ScheduleRunsParams>, QueryRejection>,
) -> Result<Json<ScheduleRunListResponse>, ApiError> {
    let Query(params) = params.map_err(|_| ApiError::invalid())?;
    list_runs(&app, Some(&id), params.limit, params.unread).await
}

async fn list_runs(
    app: &Arc<App>,
    schedule_id: Option<&str>,
    limit: Option<usize>,
    unread: bool,
) -> Result<Json<ScheduleRunListResponse>, ApiError> {
    app.schedules.ensure_loaded(&app.home).await?;
    let limit = limit.unwrap_or(DEFAULT_RUNS_LIMIT).min(MAX_STORED_RUNS);
    let now = app.schedules.now_ms();
    let tz = app.schedules.timezone();
    let guard = app.schedules.state.lock().await;
    let runs = guard
        .data
        .runs
        .iter()
        .filter(|run| schedule_id.is_none_or(|id| run.schedule_id == id));
    let counts = inbox_counts(runs.clone());
    let data: Vec<_> = runs
        .filter(|run| !unread || !run.read)
        .take(limit)
        .cloned()
        .map(|mut run| {
            if run.utc_offset_seconds.is_none() {
                let ts = run.started_at.unwrap_or(run.scheduled_at);
                run.utc_offset_seconds = Some(tz.offset_seconds_at(ts));
            }
            run
        })
        .collect();
    let ref_ms = data
        .first()
        .map(|run| run.started_at.unwrap_or(run.scheduled_at))
        .unwrap_or(now);
    Ok(Json(ScheduleRunListResponse {
        counts,
        timezone: tz.name_at(ref_ms),
        data,
    }))
}

fn inbox_counts<'a>(runs: impl Iterator<Item = &'a ScheduleRun>) -> ScheduleInboxCounts {
    let mut counts = ScheduleInboxCounts::default();
    for run in runs {
        counts.unread_count += usize::from(!run.read);
        counts.waiting_approval_count +=
            usize::from(run.status == ScheduleRunStatus::WaitingApproval);
    }
    counts
}

pub(super) async fn read_run(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
) -> Result<Json<ScheduleInboxCounts>, ApiError> {
    mark_read(&app, Some(&id)).await
}

pub(super) async fn read_all_runs(
    State(app): State<Arc<App>>,
) -> Result<Json<ScheduleInboxCounts>, ApiError> {
    mark_read(&app, None).await
}

async fn mark_read(
    app: &Arc<App>,
    id: Option<&str>,
) -> Result<Json<ScheduleInboxCounts>, ApiError> {
    app.schedules.ensure_loaded(&app.home).await?;
    let counts = {
        let mut guard = app.schedules.state.lock().await;
        let change = if let Some(id) = id {
            let run = guard
                .data
                .runs
                .iter_mut()
                .find(|r| r.id == id)
                .ok_or_else(|| {
                    ApiError::new(ErrorCode::ScheduleNotFound, "schedule run not found")
                })?;
            run.read = true;
            run_change(run)
        } else {
            for run in &mut guard.data.runs {
                run.read = true;
            }
            ScheduleEventKind::AllRead
        };
        guard.notify(change)
    };
    app.schedules.persist(app).await?;
    Ok(Json(counts))
}

pub(super) async fn events(
    State(app): State<Arc<App>>,
) -> Result<axum::response::Response, ApiError> {
    use axum::response::{
        IntoResponse, Sse,
        sse::{Event, KeepAlive},
    };
    use std::convert::Infallible;

    app.schedules.ensure_loaded(&app.home).await?;
    let (mut receiver, first) = {
        let guard = app.schedules.state.lock().await;
        (
            guard.inbox.subscribe(),
            ScheduleEvent {
                counts: inbox_counts(guard.data.runs.iter()),
                change: ScheduleEventKind::Snapshot,
            },
        )
    };
    let stream = async_stream::stream! {
        let mut next = first;
        loop {
            yield Ok::<_, Infallible>(Event::default().json_data(next).expect("schedule event"));
            tokio::select! {
                _ = app.stopped.cancelled() => break,
                event = receiver.recv() => match event {
                    Ok(event) => next = event,
                    // Reconnect for a fresh snapshot when a slow client falls behind.
                    Err(_) => break,
                }
            }
        }
    };
    Ok(Sse::new(stream)
        .keep_alive(KeepAlive::default().text("heartbeat"))
        .into_response())
}
