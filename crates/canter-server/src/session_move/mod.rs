//! Session move endpoints, staging lifecycle, and move-back replacement.
mod bundle;
mod git;
mod work;

use super::{ApiError, ApiPath, App, agent_sessions};
use axum::{
    Json,
    body::Body,
    extract::{Query, State, rejection::JsonRejection},
    http::{
        HeaderMap, StatusCode,
        header::{CONTENT_LENGTH, CONTENT_TYPE},
    },
    response::{IntoResponse, Response},
};
use canter_core::CoreError;
use canter_protocol::*;
use canter_store::Store;
use futures_util::StreamExt;
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::Mutex,
};

pub(crate) use bundle::MAX_BUNDLE_BYTES;
use bundle::{BundleManifest, MAX_UNCOMPRESSED_BYTES, PackInput, Section, UnpackError};

const DEFAULT_TTL: Duration = Duration::from_secs(600);
const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const SUPPORTED_CAPABILITIES: &[&str] = &["sessionMoveCode", "sessionMoveWork"];
const STREAM_CHUNK_BYTES: usize = 64 * 1024;

pub(crate) struct MoveManager {
    inner: Mutex<MoveState>,
    pub ttl: Duration,
    pub max_bundle_bytes: u64,
    pub stream_idle_timeout: Duration,
    #[cfg(test)]
    pub move_in_resume_checks: std::sync::atomic::AtomicUsize,
}

impl Default for MoveManager {
    fn default() -> Self {
        Self {
            inner: Mutex::new(MoveState::default()),
            ttl: DEFAULT_TTL,
            max_bundle_bytes: MAX_BUNDLE_BYTES,
            stream_idle_timeout: STREAM_IDLE_TIMEOUT,
            #[cfg(test)]
            move_in_resume_checks: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}

#[derive(Default)]
struct MoveState {
    exports: HashMap<String, PreparedExport>,
    moving_sessions: HashMap<String, MovingEntry>,
    confirmed: HashMap<String, ConfirmedExport>,
    imports: HashMap<String, StagedImport>,
    importing_sessions: HashMap<String, String>,
    activated: HashMap<String, ActivatedImport>,
}

struct MovingEntry {
    move_id: String,
    target: Option<String>,
}

struct PreparedExport {
    session_id: String,
    child_ids: Vec<String>,
    bundle_path: PathBuf,
    size_bytes: u64,
    packed_event_seq: u64,
    child_sequences: Vec<(String, u64)>,
    ready: bool,
    expires_at: Instant,
}

#[derive(Clone)]
struct ConfirmedExport {
    session_id: String,
    event_seq: u64,
    target: String,
    tail_events: Vec<Event>,
    recorded_at: Instant,
}

struct StagedImport {
    session_id: String,
    kind: SessionKind,
    model_override: Option<String>,
    sandbox_enabled: Option<bool>,
    child_ids: Vec<String>,
    bundle_path: PathBuf,
    staging_dir: PathBuf,
    activating: bool,
    expires_at: Instant,
}

#[derive(Clone)]
struct ActivatedImport {
    session_id: String,
    warnings: Vec<String>,
    recorded_at: Instant,
}

#[derive(Debug)]
pub(super) struct MoveHttpError {
    status: StatusCode,
    body: SessionMoveError,
}

impl MoveHttpError {
    fn new(
        status: StatusCode,
        code: ErrorCode,
        reason: Option<MoveReason>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            status,
            body: SessionMoveError {
                code,
                message: message.into(),
                reason,
                available_models: Vec::new(),
                background_commands: Vec::new(),
            },
        }
    }

    fn with_models(mut self, models: Vec<String>) -> Self {
        self.body.available_models = models;
        self
    }

    fn with_background_commands(mut self, commands: Vec<BackgroundCommand>) -> Self {
        self.body.background_commands = commands;
        self
    }

    fn internal() -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            ErrorCode::Internal,
            None,
            "server operation failed",
        )
    }
}

impl From<ApiError> for MoveHttpError {
    fn from(error: ApiError) -> Self {
        let status = match error.0.code {
            ErrorCode::InvalidRequest | ErrorCode::InvalidDecision => StatusCode::BAD_REQUEST,
            ErrorCode::SessionNotFound
            | ErrorCode::ScheduleNotFound
            | ErrorCode::RequestNotFound => StatusCode::NOT_FOUND,
            ErrorCode::TurnMismatch
            | ErrorCode::SessionClosed
            | ErrorCode::SessionNotResumed
            | ErrorCode::Conflict => StatusCode::CONFLICT,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        Self::new(status, error.0.code, error.1, error.0.message)
    }
}

impl From<CoreError> for MoveHttpError {
    fn from(error: CoreError) -> Self {
        ApiError::from(error).into()
    }
}

impl IntoResponse for MoveHttpError {
    fn into_response(self) -> Response {
        (self.status, Json(self.body)).into_response()
    }
}

impl MoveManager {
    pub(crate) async fn is_moving(&self, id: &str) -> bool {
        self.inner.lock().await.moving_sessions.contains_key(id)
    }

    pub(crate) async fn overlay_summaries(&self, app: &App, summaries: &mut [SessionSummary]) {
        self.expire_stale(app).await;
        let state = self.inner.lock().await;
        for summary in summaries {
            if matches!(
                summary.move_state.as_ref().map(|m| m.state),
                Some(SessionMoveState::MovedOut)
            ) {
                continue;
            }
            if let Some(entry) = state.moving_sessions.get(&summary.id) {
                summary.move_state = Some(SessionMove {
                    state: SessionMoveState::Moving,
                    target: entry.target.clone(),
                });
            } else if matches!(
                summary.move_state.as_ref().map(|m| m.state),
                Some(SessionMoveState::Moving)
            ) {
                summary.move_state = None;
            }
        }
    }

    pub(crate) async fn overlay_snapshot(&self, app: &App, snapshot: &mut SessionSnapshot) {
        self.expire_stale(app).await;
        let state = self.inner.lock().await;
        if matches!(
            snapshot.move_state.as_ref().map(|m| m.state),
            Some(SessionMoveState::MovedOut)
        ) {
            return;
        }
        if let Some(entry) = state.moving_sessions.get(&snapshot.id) {
            snapshot.move_state = Some(SessionMove {
                state: SessionMoveState::Moving,
                target: entry.target.clone(),
            });
        } else if matches!(
            snapshot.move_state.as_ref().map(|m| m.state),
            Some(SessionMoveState::Moving)
        ) {
            snapshot.move_state = None;
        }
    }

    pub(crate) async fn expire_stale(&self, app: &App) {
        let now = Instant::now();
        let (expired_exports, expired_imports) = {
            let mut state = self.inner.lock().await;
            let expired_export_ids: Vec<String> = state
                .exports
                .iter()
                .filter(|(_, export)| export.expires_at <= now)
                .map(|(id, _)| id.clone())
                .collect();
            let mut expired_exports = Vec::new();
            for move_id in expired_export_ids {
                if let Some(export) = state.exports.remove(&move_id) {
                    remove_moving_ids(
                        &mut state.moving_sessions,
                        &export.session_id,
                        &export.child_ids,
                        &move_id,
                    );
                    expired_exports.push(export);
                }
            }
            let expired_import_ids: Vec<String> = state
                .imports
                .iter()
                .filter(|(_, import)| !import.activating && import.expires_at <= now)
                .map(|(id, _)| id.clone())
                .collect();
            let mut expired_imports = Vec::new();
            for import_id in expired_import_ids {
                if let Some(import) = state.imports.remove(&import_id) {
                    if state
                        .importing_sessions
                        .get(&import.session_id)
                        .is_some_and(|current| current == &import_id)
                    {
                        state.importing_sessions.remove(&import.session_id);
                    }
                    expired_imports.push(import);
                }
            }
            let retain_window = self.ttl.max(Duration::from_secs(60));
            state.confirmed.retain(|_, record| {
                now.saturating_duration_since(record.recorded_at) < retain_window
            });
            state.activated.retain(|_, record| {
                now.saturating_duration_since(record.recorded_at) < retain_window
            });
            (expired_exports, expired_imports)
        };

        for export in expired_exports {
            let _ = tokio::fs::remove_file(&export.bundle_path).await;
            clear_moving_on_open_sessions(app, &export.session_id, &export.child_ids).await;
        }
        for import in expired_imports {
            let _ = tokio::fs::remove_file(&import.bundle_path).await;
            let _ = tokio::fs::remove_dir_all(&import.staging_dir).await;
        }
    }
}

pub(crate) fn cleanup_staging_dir(home: &Path) {
    let dir = staging_root(home);
    if dir.exists() {
        let _ = fs::remove_dir_all(&dir);
    }
}

/// Returns true iff this session was moved into this server and has not been
/// resumed to `Idle` since its latest `SessionMovedIn` event.
pub(crate) fn is_first_resume_after_move_in(store: &Store, id: &str) -> bool {
    let Ok(events) = store.events_after(id, 0) else {
        return false;
    };
    let Some(moved_in_pos) = events
        .iter()
        .rposition(|event| matches!(event.payload, EventPayload::SessionMovedIn { .. }))
    else {
        return false;
    };
    !events[moved_in_pos + 1..].iter().any(|event| {
        matches!(
            event.payload,
            EventPayload::SessionStatus {
                status: SessionStatus::Idle,
                ..
            }
        )
    })
}

pub(crate) fn start_reaper(app: std::sync::Weak<App>) {
    tokio::spawn(async move {
        let interval = app
            .upgrade()
            .map(|a| (a.moves.ttl / 4).clamp(Duration::from_millis(50), Duration::from_secs(5)))
            .unwrap_or(Duration::from_secs(5));
        let mut ticks = tokio::time::interval(interval);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let Some(app) = app.upgrade() else {
                return;
            };
            tokio::select! {
                _ = app.stopped.cancelled() => return,
                _ = ticks.tick() => {},
            }
            app.moves.expire_stale(&app).await;
        }
    });
}

fn staging_root(home: &Path) -> PathBuf {
    home.join("move-staging")
}

fn managed_root(app: &App) -> Result<PathBuf, &'static str> {
    let path = app
        .resolve_environment(None)
        .get("CANTER_MOVED_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(&app.session_environment.home).join("canter-moved"));
    if !path.is_absolute() {
        return Err("CANTER_MOVED_DIR must be an absolute path.");
    }
    Ok(path)
}

fn available_workspace(root: &Path, id: &str) -> Option<PathBuf> {
    (0..1000)
        .map(|n| {
            if n == 0 {
                root.join(id)
            } else {
                root.join(format!("{id}-{n}"))
            }
        })
        .find(|path| fs::symlink_metadata(path).is_err_and(|e| e.kind() == io::ErrorKind::NotFound))
}

fn ensure_staging_root(home: &Path) -> io::Result<PathBuf> {
    let dir = staging_root(home);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    Ok(dir)
}

fn unix_ms_after(duration: Duration) -> i64 {
    SystemTime::now()
        .checked_add(duration)
        .unwrap_or_else(SystemTime::now)
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

fn remove_moving_ids(
    moving: &mut HashMap<String, MovingEntry>,
    session_id: &str,
    child_ids: &[String],
    move_id: &str,
) {
    for id in std::iter::once(session_id).chain(child_ids.iter().map(String::as_str)) {
        if moving.get(id).is_some_and(|entry| entry.move_id == move_id) {
            moving.remove(id);
        }
    }
}

async fn clear_moving_on_open_sessions(app: &App, session_id: &str, child_ids: &[String]) {
    for id in std::iter::once(session_id).chain(child_ids.iter().map(String::as_str)) {
        if let Some(session) = app.opened_session(id).await {
            session.set_moving(false, None).await;
        }
    }
}

fn validate_display_name(value: &str, field: &str) -> Result<String, MoveHttpError> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.len() > 128 || trimmed.chars().any(char::is_control) {
        return Err(MoveHttpError::new(
            StatusCode::BAD_REQUEST,
            ErrorCode::InvalidRequest,
            None,
            format!("{field} must be 1–128 bytes without control characters"),
        ));
    }
    Ok(trimmed.to_owned())
}

enum Eligibility {
    Eligible {
        kind: SessionKind,
        model: String,
        last_event_seq: u64,
        child_ids: Vec<String>,
    },
    Ineligible {
        reason: MoveReason,
        message: String,
        background_commands: Vec<BackgroundCommand>,
    },
}

async fn evaluate_eligibility(
    app: &App,
    id: &str,
    family: &agent_sessions::Family,
) -> Result<Eligibility, MoveHttpError> {
    if app.moves.is_moving(id).await {
        return Ok(Eligibility::Ineligible {
            reason: MoveReason::Busy,
            message: "This session is currently being moved.".into(),
            background_commands: Vec::new(),
        });
    }

    let root_snapshot = if let Some(session) = app.opened_session(id).await {
        let readiness = session.move_readiness().await;
        if readiness.parent.is_some() {
            return Ok(Eligibility::Ineligible {
                reason: MoveReason::SubagentSession,
                message: "Move the parent session instead of a sub-agent.".into(),
                background_commands: Vec::new(),
            });
        }
        if let Some(target) = readiness.moved_out_target {
            return Ok(Eligibility::Ineligible {
                reason: MoveReason::SessionMoved,
                message: canter_core::session_move::moved_out_message(target.as_deref()),
                background_commands: Vec::new(),
            });
        }
        if readiness.moving {
            return Ok(Eligibility::Ineligible {
                reason: MoveReason::Busy,
                message: "This session is currently being moved.".into(),
                background_commands: Vec::new(),
            });
        }
        if readiness.pending_requests {
            return Ok(Eligibility::Ineligible {
                reason: MoveReason::PendingRequest,
                message:
                    "Resolve pending approval or question requests before moving this session."
                        .into(),
                background_commands: Vec::new(),
            });
        }
        if readiness.busy {
            return Ok(Eligibility::Ineligible {
                reason: MoveReason::Busy,
                message: "Wait for the current turn, queued input, or side question to finish before moving this session.".into(),
                background_commands: Vec::new(),
            });
        }
        if !readiness.background_commands.is_empty() {
            return Ok(Eligibility::Ineligible {
                reason: MoveReason::BackgroundCommands,
                message: "Stop running background commands before moving this session.".into(),
                background_commands: readiness.background_commands,
            });
        }
        session.snapshot().await.session
    } else {
        let operation = family.root_operation();
        let snapshot = app.disk_snapshot(id, operation).await?.session;
        if snapshot.parent.is_some() {
            return Ok(Eligibility::Ineligible {
                reason: MoveReason::SubagentSession,
                message: "Move the parent session instead of a sub-agent.".into(),
                background_commands: Vec::new(),
            });
        }
        if let Some(move_info) = &snapshot.move_state
            && move_info.state == SessionMoveState::MovedOut
        {
            return Ok(Eligibility::Ineligible {
                reason: MoveReason::SessionMoved,
                message: canter_core::session_move::moved_out_message(move_info.target.as_deref()),
                background_commands: Vec::new(),
            });
        }
        if snapshot.status == SessionStatus::WaitingApproval
            || !snapshot.pending_requests.is_empty()
            || !snapshot.agent_requests.is_empty()
        {
            return Ok(Eligibility::Ineligible {
                reason: MoveReason::PendingRequest,
                message:
                    "Resolve pending approval or question requests before moving this session."
                        .into(),
                background_commands: Vec::new(),
            });
        }
        if snapshot.status == SessionStatus::Working
            || !snapshot.queued_inputs.is_empty()
            || snapshot
                .turns
                .iter()
                .any(|turn| turn.status == TurnStatus::InProgress)
        {
            return Ok(Eligibility::Ineligible {
                reason: MoveReason::Busy,
                message: "Wait for the current turn to finish before moving this session.".into(),
                background_commands: Vec::new(),
            });
        }
        let running_bg: Vec<_> = snapshot
            .background_commands
            .iter()
            .filter(|cmd| cmd.running)
            .cloned()
            .collect();
        if !running_bg.is_empty() {
            return Ok(Eligibility::Ineligible {
                reason: MoveReason::BackgroundCommands,
                message: "Stop running background commands before moving this session.".into(),
                background_commands: running_bg,
            });
        }
        snapshot
    };

    let all_ids = family.ids();
    let child_ids: Vec<String> = all_ids.into_iter().skip(1).collect();
    let mut child_bg = Vec::new();
    for child_id in &child_ids {
        if let Some(child_session) = app.opened_session(child_id).await {
            let readiness = child_session.move_readiness().await;
            if !readiness.background_commands.is_empty() {
                child_bg.extend(readiness.background_commands);
            }
            if readiness.busy || readiness.pending_requests || readiness.subagent_running {
                return Ok(Eligibility::Ineligible {
                    reason: MoveReason::SubagentsRunning,
                    message: "Wait for running sub-agents to finish before moving this session."
                        .into(),
                    background_commands: Vec::new(),
                });
            }
        } else if let Some(operation) = family.operation_for(child_id) {
            let child_snapshot = app.disk_snapshot(child_id, operation).await?.session;
            if child_snapshot.status == SessionStatus::Working
                || child_snapshot.status == SessionStatus::WaitingApproval
                || !child_snapshot.pending_requests.is_empty()
                || !child_snapshot.queued_inputs.is_empty()
                || child_snapshot
                    .agent
                    .as_ref()
                    .is_some_and(|agent| agent.status == AgentStatus::Running)
            {
                return Ok(Eligibility::Ineligible {
                    reason: MoveReason::SubagentsRunning,
                    message: "Wait for running sub-agents to finish before moving this session."
                        .into(),
                    background_commands: Vec::new(),
                });
            }
        }
    }
    if !child_bg.is_empty() {
        return Ok(Eligibility::Ineligible {
            reason: MoveReason::BackgroundCommands,
            message: "Stop running background commands before moving this session.".into(),
            background_commands: child_bg,
        });
    }

    let kind = root_snapshot.kind();
    if kind == SessionKind::Code
        && let Err(error) = git::check(app, &root_snapshot.settings.cwd).await
    {
        return Ok(Eligibility::Ineligible {
            reason: MoveReason::GitUnsupported,
            message: error.body.message,
            background_commands: Vec::new(),
        });
    }

    Ok(Eligibility::Eligible {
        kind,
        model: root_snapshot.settings.model,
        last_event_seq: root_snapshot.last_event_seq,
        child_ids,
    })
}

pub(super) async fn check(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
) -> Result<Json<SessionMoveCheckResponse>, MoveHttpError> {
    app.moves.expire_stale(&app).await;
    let operation = app.session_locks.lock(&id).await;
    let family = agent_sessions::Family::lock(&app, &id, operation).await?;
    match evaluate_eligibility(&app, &id, &family).await? {
        Eligibility::Eligible { kind, .. } => Ok(Json(SessionMoveCheckResponse {
            required_capability: bundle::capability(kind).map(str::to_owned),
            eligible: true,
            reason: None,
            message: None,
            background_commands: Vec::new(),
        })),
        Eligibility::Ineligible {
            reason,
            message,
            background_commands,
        } => Ok(Json(SessionMoveCheckResponse {
            eligible: false,
            required_capability: None,
            reason: Some(reason),
            message: Some(message),
            background_commands,
        })),
    }
}

fn ineligible_from_readiness(
    readiness: canter_core::session_move::MoveReadiness,
) -> Option<(MoveReason, String, Vec<BackgroundCommand>)> {
    if readiness.parent.is_some() {
        return Some((
            MoveReason::SubagentSession,
            "Move the parent session instead of a sub-agent.".into(),
            Vec::new(),
        ));
    }
    if let Some(target) = readiness.moved_out_target {
        return Some((
            MoveReason::SessionMoved,
            canter_core::session_move::moved_out_message(target.as_deref()),
            Vec::new(),
        ));
    }
    if readiness.moving {
        return Some((
            MoveReason::Busy,
            "This session is currently being moved.".into(),
            Vec::new(),
        ));
    }
    if readiness.pending_requests {
        return Some((
            MoveReason::PendingRequest,
            "Resolve pending approval or question requests before moving this session.".into(),
            Vec::new(),
        ));
    }
    if readiness.busy {
        return Some((
            MoveReason::Busy,
            "Wait for the current turn, queued input, or side question to finish before moving this session.".into(),
            Vec::new(),
        ));
    }
    if !readiness.background_commands.is_empty() {
        return Some((
            MoveReason::BackgroundCommands,
            "Stop running background commands before moving this session.".into(),
            readiness.background_commands,
        ));
    }
    None
}

fn ineligible_to_http_error(
    reason: MoveReason,
    message: String,
    background_commands: Vec<BackgroundCommand>,
) -> MoveHttpError {
    let (status, code) = match reason {
        MoveReason::GitUnsupported
        | MoveReason::InvalidBundle
        | MoveReason::KindNotSupported
        | MoveReason::SubagentSession => (StatusCode::BAD_REQUEST, ErrorCode::InvalidRequest),
        _ => (StatusCode::CONFLICT, ErrorCode::Conflict),
    };
    MoveHttpError::new(status, code, Some(reason), message)
        .with_background_commands(background_commands)
}

async fn check_children_eligibility(
    app: &App,
    family: &agent_sessions::Family,
) -> Result<Result<Vec<String>, (MoveReason, String, Vec<BackgroundCommand>)>, MoveHttpError> {
    let all_ids = family.ids();
    let child_ids: Vec<String> = all_ids.into_iter().skip(1).collect();
    let mut child_bg = Vec::new();
    for child_id in &child_ids {
        if let Some(child_session) = app.opened_session(child_id).await {
            let readiness = child_session.move_readiness().await;
            if !readiness.background_commands.is_empty() {
                child_bg.extend(readiness.background_commands);
            }
            if readiness.busy || readiness.pending_requests || readiness.subagent_running {
                return Ok(Err((
                    MoveReason::SubagentsRunning,
                    "Wait for running sub-agents to finish before moving this session.".into(),
                    Vec::new(),
                )));
            }
        } else if let Some(operation) = family.operation_for(child_id) {
            let child_snapshot = app.disk_snapshot(child_id, operation).await?.session;
            if child_snapshot.status == SessionStatus::Working
                || child_snapshot.status == SessionStatus::WaitingApproval
                || !child_snapshot.pending_requests.is_empty()
                || !child_snapshot.queued_inputs.is_empty()
                || child_snapshot
                    .agent
                    .as_ref()
                    .is_some_and(|agent| agent.status == AgentStatus::Running)
            {
                return Ok(Err((
                    MoveReason::SubagentsRunning,
                    "Wait for running sub-agents to finish before moving this session.".into(),
                    Vec::new(),
                )));
            }
        }
    }
    if !child_bg.is_empty() {
        return Ok(Err((
            MoveReason::BackgroundCommands,
            "Stop running background commands before moving this session.".into(),
            child_bg,
        )));
    }
    Ok(Ok(child_ids))
}

pub(super) async fn prepare(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
    params: Result<Option<Json<SessionMovePrepareParams>>, JsonRejection>,
) -> Result<Json<SessionMovePrepareResponse>, MoveHttpError> {
    let params = params
        .map_err(|_| ApiError::invalid())?
        .map(|Json(v)| v)
        .unwrap_or_default();
    let target = params
        .target
        .as_deref()
        .map(|value| validate_display_name(value, "target"))
        .transpose()?;
    if *app.draining.read().await {
        return Err(ApiError::new(ErrorCode::Conflict, "server is stopping").into());
    }
    app.moves.expire_stale(&app).await;

    let operation = app.session_locks.lock(&id).await;
    let family = agent_sessions::Family::lock(&app, &id, operation).await?;

    if app.moves.is_moving(&id).await {
        return Err(MoveHttpError::new(
            StatusCode::CONFLICT,
            ErrorCode::Conflict,
            Some(MoveReason::Busy),
            "This session is currently being moved.",
        ));
    }

    let move_id = uuid::Uuid::new_v4().to_string();
    let bundle_path = {
        let home = app.home.clone();
        let move_id_clone = move_id.clone();
        tokio::task::spawn_blocking(move || {
            ensure_staging_root(&home).map(|dir| dir.join(format!("export-{move_id_clone}.bundle")))
        })
        .await
        .map_err(|_| MoveHttpError::internal())?
        .map_err(|_| MoveHttpError::internal())?
    };

    /// Guarantees an open root session frozen by `try_begin_move` is unfrozen if the
    /// prepare request is dropped or fails before `PreparedExport` is registered.
    struct FreezeGuard {
        session: Option<canter_core::Session>,
    }
    impl FreezeGuard {
        fn disarm(&mut self) {
            self.session = None;
        }
    }
    impl Drop for FreezeGuard {
        fn drop(&mut self) {
            if let Some(session) = self.session.take() {
                tokio::spawn(async move {
                    session.set_moving(false, None).await;
                });
            }
        }
    }
    let mut freeze_guard = FreezeGuard { session: None };

    // For an open root session, check idle readiness and freeze atomically under ONE Core state lock.
    let (kind, model, last_event_seq, child_ids, sandbox_enabled, opened_root) =
        if let Some(root_session) = app.opened_session(&id).await {
            let (readiness, locked_seq, locked_model) =
                match root_session.try_begin_move(target.clone(), false).await {
                    Ok(ok) => ok,
                    Err(readiness) => {
                        // Report a blocking child before the generic root readiness failure.
                        if readiness.kind != SessionKind::Chat
                            && readiness.parent.is_none()
                            && readiness.moved_out_target.is_none()
                            && !readiness.moving
                            && !readiness.pending_requests
                            && !readiness.busy
                            && readiness.background_commands.is_empty()
                            && let Err((reason, message, bg)) =
                                check_children_eligibility(&app, &family).await?
                        {
                            return Err(ineligible_to_http_error(reason, message, bg));
                        }
                        let (reason, message, bg) = ineligible_from_readiness(readiness)
                            .unwrap_or_else(|| {
                                (
                                    MoveReason::Busy,
                                    "Session is not eligible to move.".into(),
                                    Vec::new(),
                                )
                            });
                        return Err(ineligible_to_http_error(reason, message, bg));
                    }
                };
            // Arm rollback guard immediately — zero await points between freeze and guard.
            freeze_guard.session = Some(root_session.clone());
            #[cfg(test)]
            app.pauses.hit(&id, "move_prepare_after_freeze").await;
            let child_ids = match check_children_eligibility(&app, &family).await {
                Ok(Ok(ids)) => ids,
                Ok(Err((reason, message, bg))) => {
                    return Err(ineligible_to_http_error(reason, message, bg));
                }
                Err(error) => {
                    return Err(error);
                }
            };
            let sandbox_scope = root_session.sandbox().await;
            let snap = root_session.snapshot().await.session;
            let sandbox_enabled = sandbox_scope
                .pending_enabled
                .or(snap.settings.sandbox_enabled);
            (
                readiness.kind,
                locked_model,
                locked_seq,
                child_ids,
                sandbox_enabled,
                Some(root_session),
            )
        } else {
            let (kind, model, last_event_seq, child_ids) =
                match evaluate_eligibility(&app, &id, &family).await? {
                    Eligibility::Eligible {
                        kind,
                        model,
                        last_event_seq,
                        child_ids,
                    } => (kind, model, last_event_seq, child_ids),
                    Eligibility::Ineligible {
                        reason,
                        message,
                        background_commands,
                    } => {
                        return Err(ineligible_to_http_error(
                            reason,
                            message,
                            background_commands,
                        ));
                    }
                };
            let snap = app
                .disk_snapshot(&id, family.root_operation())
                .await?
                .session;
            (
                kind,
                model,
                last_event_seq,
                child_ids,
                snap.settings.sandbox_enabled,
                None,
            )
        };

    // Register BOTH moving_sessions and an expirable PreparedExport BEFORE waiting or packing,
    // then hand off cleanup responsibility from FreezeGuard to TTL expiry.
    let ttl = app.moves.ttl;
    let initial_expires = Instant::now() + ttl;
    {
        let mut state = app.moves.inner.lock().await;
        if state.moving_sessions.contains_key(&id) {
            return Err(MoveHttpError::new(
                StatusCode::CONFLICT,
                ErrorCode::Conflict,
                Some(MoveReason::Busy),
                "This session is currently being moved.",
            ));
        }
        for member_id in std::iter::once(&id).chain(child_ids.iter()) {
            state.moving_sessions.insert(
                member_id.clone(),
                MovingEntry {
                    move_id: move_id.clone(),
                    target: target.clone(),
                },
            );
        }
        state.exports.insert(
            move_id.clone(),
            PreparedExport {
                session_id: id.clone(),
                child_ids: child_ids.clone(),
                bundle_path: bundle_path.clone(),
                size_bytes: 0,
                packed_event_seq: last_event_seq,
                child_sequences: vec![],
                ready: false,
                expires_at: initial_expires,
            },
        );
    }
    freeze_guard.disarm();

    // Wait for any already-started background prompt suggestion to finish its usage accounting
    // so its `SessionBtwUsage` event lands inside the packed bundle instead of in `confirm` tail.
    let prep = tokio::time::timeout_at(initial_expires.into(), async {
        if let Some(session) = &opened_root {
            session.wait_pending_suggestion().await;
        }
        let mut sequences = Vec::new();
        for child in &child_ids {
            let seq = if let Some(session) = app.opened_session(child).await {
                session
                    .try_begin_move(target.clone(), true)
                    .await
                    .map_err(|_| {
                        ineligible_to_http_error(
                            MoveReason::SubagentsRunning,
                            "A child session is busy.".into(),
                            vec![],
                        )
                    })?;
                session.wait_pending_suggestion().await;
                session.snapshot().await.event_seq
            } else {
                app.disk_snapshot(
                    child,
                    family
                        .operation_for(child)
                        .ok_or_else(MoveHttpError::internal)?,
                )
                .await?
                .event_seq
            };
            sequences.push((child.clone(), seq));
        }
        let (git_files, work_cwd) = if kind != SessionKind::Chat {
            let cwd = if let Some(session) = &opened_root {
                session.snapshot().await.session.settings.cwd
            } else {
                app.disk_snapshot(&id, family.root_operation())
                    .await?
                    .session
                    .settings
                    .cwd
            };
            if kind == SessionKind::Work {
                (None, Some(PathBuf::from(cwd)))
            } else {
                (
                    Some(git::prepare(&app, &id, &cwd, params.include_git_history).await?),
                    None,
                )
            }
        } else {
            (None, None)
        };
        Ok::<_, MoveHttpError>((sequences, git_files, work_cwd))
    })
    .await
    .unwrap_or_else(|_| {
        Err(ineligible_to_http_error(
            MoveReason::MoveNotFound,
            "Session move preparation expired.".into(),
            vec![],
        ))
    });
    let (child_sequences, git_files, work_cwd) = match prep {
        Ok(value) => value,
        Err(error) => {
            rollback_prepare(&app, &id, &child_ids, &move_id, Some(&bundle_path)).await;
            return Err(error);
        }
    };

    #[cfg(test)]
    app.pauses.hit(&id, "move_prepare_pack").await;

    let manifest = BundleManifest {
        format_version: bundle::BUNDLE_FORMAT_VERSION,
        session_id: id.clone(),
        kind,
        last_event_seq,
        model,
        child_ids: child_ids.clone(),
        required_capabilities: bundle::capability(kind)
            .map(str::to_owned)
            .into_iter()
            .collect(),
        sandbox_enabled,
    };
    let max_bytes = app.moves.max_bundle_bytes;
    let uploads_dir = app.upload_root.session_path(&id);
    let chat_dir =
        (kind == SessionKind::Chat).then(|| app.upload_root.sibling("chats").session_path(&id));
    let child_uploads: Vec<(String, PathBuf)> = child_ids
        .iter()
        .map(|child| (child.clone(), app.upload_root.session_path(child)))
        .collect();
    let child_dirs: Vec<(String, PathBuf)> = match child_ids
        .iter()
        .map(|child| app.store.session_dir(child).map(|dir| (child.clone(), dir)))
        .collect::<Result<_, _>>()
    {
        Ok(dirs) => dirs,
        Err(error) => {
            rollback_prepare(&app, &id, &child_ids, &move_id, Some(&bundle_path)).await;
            return Err(CoreError::from(error).into());
        }
    };

    let dest = bundle_path.clone();
    let pack = move |store: &Store, sid: &str, seq: u64| {
        let mut manifest = manifest;
        manifest.last_event_seq = seq;
        let session_dir = store.session_dir(sid).map_err(CoreError::from)?;
        let input = PackInput {
            manifest: &manifest,
            session_dir: &session_dir,
            child_dirs: &child_dirs,
            uploads_dir: Some(&uploads_dir),
            child_uploads: &child_uploads,
            chat_dir: chat_dir.as_deref(),
            work_cwd: work_cwd.as_deref(),
            git_dir: git_files.as_ref().map(|files| files.path()),
        };
        Ok(bundle::pack_bundle(&dest, &input, max_bytes).map(|(size, record)| (size, seq, record)))
    };
    let packed = if let Some(session) = opened_root {
        session.with_move_pack_lock(pack).await
    } else {
        let store = app.store.clone();
        let sid = id.clone();
        tokio::task::spawn_blocking(move || pack(&store, &sid, last_event_seq))
            .await
            .unwrap_or_else(|_| {
                Err(CoreError {
                    code: ErrorCode::Internal,
                    message: "Failed to pack session bundle".into(),
                })
            })
    };
    let (size_bytes, final_seq, work_record) = match packed
        .map_err(MoveHttpError::from)
        .and_then(|result| result.map_err(|e| e.into_http(max_bytes, kind)))
    {
        Ok(result) => result,
        Err(error) => {
            rollback_prepare(&app, &id, &child_ids, &move_id, Some(&bundle_path)).await;
            return Err(error);
        }
    };

    let expires_at_instant = Instant::now() + ttl;
    let expires_at_ms = unix_ms_after(ttl);
    {
        let mut state = app.moves.inner.lock().await;
        if let Some(export) = state.exports.get_mut(&move_id) {
            if let Some(record) = work_record
                && let Err(error) = work::publish_departure(record)
            {
                drop(state);
                rollback_prepare(&app, &id, &child_ids, &move_id, Some(&bundle_path)).await;
                return Err(error);
            }
            export.size_bytes = size_bytes;
            export.packed_event_seq = final_seq;
            export.child_sequences = child_sequences;
            export.ready = true;
            export.expires_at = expires_at_instant;
        } else {
            // Expired or cancelled while packing; clean up the orphaned bundle file.
            drop(state);
            let _ = tokio::fs::remove_file(&bundle_path).await;
            return Err(MoveHttpError::new(
                StatusCode::CONFLICT,
                ErrorCode::Conflict,
                Some(MoveReason::MoveNotFound),
                "Prepared session move expired or was cancelled while packing.",
            ));
        }
    }

    Ok(Json(SessionMovePrepareResponse {
        move_id,
        size_bytes,
        last_event_seq: final_seq,
        expires_at: expires_at_ms,
    }))
}

async fn rollback_prepare(
    app: &App,
    session_id: &str,
    child_ids: &[String],
    move_id: &str,
    bundle_path: Option<&Path>,
) {
    {
        let mut state = app.moves.inner.lock().await;
        state.exports.remove(move_id);
        remove_moving_ids(&mut state.moving_sessions, session_id, child_ids, move_id);
    }
    if let Some(path) = bundle_path {
        let _ = tokio::fs::remove_file(path).await;
    }
    clear_moving_on_open_sessions(app, session_id, child_ids).await;
}

pub(super) async fn bundle(
    State(app): State<Arc<App>>,
    ApiPath((id, move_id)): ApiPath<(String, String)>,
) -> Result<Response, MoveHttpError> {
    app.moves.expire_stale(&app).await;
    let (bundle_path, size_bytes) = {
        let state = app.moves.inner.lock().await;
        let export = state
            .exports
            .get(&move_id)
            .filter(|e| e.session_id == id)
            .ok_or_else(|| {
                MoveHttpError::new(
                    StatusCode::NOT_FOUND,
                    ErrorCode::InvalidRequest,
                    Some(MoveReason::MoveNotFound),
                    "Prepared session move not found or expired.",
                )
            })?;
        if !export.ready {
            return Err(MoveHttpError::new(
                StatusCode::CONFLICT,
                ErrorCode::Conflict,
                Some(MoveReason::Busy),
                "Prepared session bundle is still being packed.",
            ));
        }
        (export.bundle_path.clone(), export.size_bytes)
    };
    let mut file = tokio::fs::File::open(&bundle_path).await.map_err(|_| {
        MoveHttpError::new(
            StatusCode::NOT_FOUND,
            ErrorCode::InvalidRequest,
            Some(MoveReason::MoveNotFound),
            "Prepared session bundle is no longer available.",
        )
    })?;
    let stream = async_stream::stream! {
        let mut buf = vec![0u8; STREAM_CHUNK_BYTES];
        loop {
            match file.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => yield Ok::<_, io::Error>(axum::body::Bytes::copy_from_slice(&buf[..n])),
                Err(error) => {
                    yield Err(error);
                    break;
                }
            }
        }
    };
    Ok((
        [
            (CONTENT_TYPE, "application/octet-stream".to_owned()),
            (CONTENT_LENGTH, size_bytes.to_string()),
        ],
        Body::from_stream(stream),
    )
        .into_response())
}

struct TempCleanup {
    bundle_path: Option<PathBuf>,
    staging_dir: Option<PathBuf>,
}

impl TempCleanup {
    fn disarm(&mut self) {
        self.bundle_path = None;
        self.staging_dir = None;
    }
}

impl Drop for TempCleanup {
    fn drop(&mut self) {
        if let Some(path) = self.bundle_path.take() {
            let _ = fs::remove_file(path);
        }
        if let Some(dir) = self.staging_dir.take() {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

pub(super) async fn import(
    State(app): State<Arc<App>>,
    params: Result<Query<SessionMoveImportParams>, axum::extract::rejection::QueryRejection>,
    headers: HeaderMap,
    body: Body,
) -> Result<Json<SessionMoveImportResponse>, MoveHttpError> {
    let Query(params) = params.map_err(|_| ApiError::invalid())?;
    if *app.draining.read().await {
        return Err(ApiError::new(ErrorCode::Conflict, "server is stopping").into());
    }
    app.moves.expire_stale(&app).await;

    let max_bytes = app.moves.max_bundle_bytes;
    let length = headers
        .get(CONTENT_LENGTH)
        .map(|value| {
            value
                .to_str()
                .ok()
                .and_then(|value| value.parse::<u64>().ok())
                .ok_or(())
        })
        .transpose()
        .map_err(|_| {
            MoveHttpError::new(
                StatusCode::BAD_REQUEST,
                ErrorCode::InvalidRequest,
                None,
                "invalid Content-Length",
            )
        })?;
    if length.is_some_and(|n| n > max_bytes) {
        return Err(MoveHttpError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            ErrorCode::InvalidRequest,
            Some(MoveReason::TooLarge),
            format!("Session bundle exceeds the move limit of {max_bytes} bytes"),
        ));
    }

    let import_id = uuid::Uuid::new_v4().to_string();
    let home = app.home.clone();
    let import_id_clone = import_id.clone();
    let (bundle_path, staging_dir, file) = tokio::task::spawn_blocking(move || -> io::Result<_> {
        let root = ensure_staging_root(&home)?;
        let bundle_path = root.join(format!("import-{import_id_clone}.bundle"));
        let staging_dir = root.join(format!("import-{import_id_clone}"));
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&bundle_path)?;
        Ok((bundle_path, staging_dir, file))
    })
    .await
    .map_err(|_| MoveHttpError::internal())?
    .map_err(|_| MoveHttpError::internal())?;

    let mut cleanup = TempCleanup {
        bundle_path: Some(bundle_path.clone()),
        staging_dir: Some(staging_dir.clone()),
    };

    receive_bundle(body, file, length, max_bytes, app.moves.stream_idle_timeout).await?;

    let unpack_bundle_path = bundle_path.clone();
    let unpack_staging_dir = staging_dir.clone();
    let manifest = tokio::task::spawn_blocking(move || {
        bundle::unpack_bundle(
            &unpack_bundle_path,
            &unpack_staging_dir,
            MAX_UNCOMPRESSED_BYTES,
            SUPPORTED_CAPABILITIES,
        )
    })
    .await
    .map_err(|_| MoveHttpError::internal())?
    .map_err(|error| match error {
        UnpackError::EntryLimit => MoveHttpError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            ErrorCode::InvalidRequest,
            Some(MoveReason::TooLarge),
            "Work bundle exceeds the 10,000 entry limit.",
        ),
        UnpackError::TooLarge => MoveHttpError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            ErrorCode::InvalidRequest,
            Some(MoveReason::TooLarge),
            "Uncompressed session bundle exceeds the server limit.",
        ),
        UnpackError::CapabilityMissing(msg) => MoveHttpError::new(
            StatusCode::BAD_REQUEST,
            ErrorCode::InvalidRequest,
            Some(MoveReason::CapabilityMissing),
            msg,
        ),
        UnpackError::Invalid(msg) => MoveHttpError::new(
            StatusCode::BAD_REQUEST,
            ErrorCode::InvalidRequest,
            Some(MoveReason::InvalidBundle),
            msg,
        ),
        UnpackError::Io => MoveHttpError::internal(),
    })?;

    // Replay and verify the unpacked session & child sessions before accepting.
    let verify_staging = staging_dir.clone();
    let verify_manifest = manifest.clone();
    let available_models = app.metadata().1;
    let child_models = params
        .model
        .as_ref()
        .filter(|m| !m.trim().is_empty())
        .is_none()
        .then(|| available_models.clone());
    let root_snapshot = tokio::task::spawn_blocking(move || {
        verify_unpacked_session(&verify_staging, &verify_manifest, child_models.as_deref())
    })
    .await
    .map_err(|_| MoveHttpError::internal())??;

    // Validate model availability on this target server.
    let effective_model = params
        .model
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .unwrap_or(root_snapshot.settings.model.as_str())
        .to_owned();
    if !available_models.iter().any(|m| m == &effective_model) {
        return Err(MoveHttpError::new(
            StatusCode::BAD_REQUEST,
            ErrorCode::InvalidRequest,
            Some(MoveReason::ModelUnavailable),
            format!("Model '{effective_model}' is not available on this server."),
        )
        .with_models(available_models));
    }

    let session_id = manifest.session_id.clone();
    let _operation = app.session_locks.lock(&session_id).await;
    if app.moves.is_moving(&session_id).await {
        return Err(MoveHttpError::new(
            StatusCode::CONFLICT,
            ErrorCode::Conflict,
            Some(MoveReason::Busy),
            "A session with this ID is currently being moved on the target server.",
        ));
    }
    {
        let state = app.moves.inner.lock().await;
        if state.importing_sessions.contains_key(&session_id) {
            return Err(MoveHttpError::new(
                StatusCode::CONFLICT,
                ErrorCode::Conflict,
                Some(MoveReason::Busy),
                "An import for this session is already in progress on the target server.",
            ));
        }
    }

    let move_back =
        verify_target_slot(&app, &session_id, &manifest.child_ids, &staging_dir).await?;

    let mut work_conflict_details = std::collections::BTreeMap::new();
    let (workspace_path, workspace_action) = if manifest.kind == SessionKind::Code {
        let (path, action) = git::placement(&app, &session_id, &staging_dir, move_back).await?;
        (Some(path), action)
    } else if manifest.kind == SessionKind::Work {
        let app = app.clone();
        let sid = session_id.clone();
        let stage = staging_dir.clone();
        let (path, conflicts) =
            tokio::task::spawn_blocking(move || work::placement(&app, &sid, &stage, move_back))
                .await
                .map_err(|_| MoveHttpError::internal())??;
        let action = if !move_back {
            Some(MoveReason::DirectoryConfirmationRequired)
        } else {
            (!conflicts.is_empty()).then_some(MoveReason::WorkspaceChanged)
        };
        work_conflict_details = conflicts;
        (Some(path), action)
    } else {
        (None, None)
    };

    let ttl = app.moves.ttl;
    let expires_at_instant = Instant::now() + ttl;
    let expires_at_ms = unix_ms_after(ttl);
    let model_override = params
        .model
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(str::to_owned);
    {
        let mut state = app.moves.inner.lock().await;
        if state.importing_sessions.contains_key(&session_id) {
            return Err(MoveHttpError::new(
                StatusCode::CONFLICT,
                ErrorCode::Conflict,
                Some(MoveReason::Busy),
                "An import for this session is already in progress on the target server.",
            ));
        }
        state
            .importing_sessions
            .insert(session_id.clone(), import_id.clone());
        state.imports.insert(
            import_id.clone(),
            StagedImport {
                session_id: session_id.clone(),
                kind: manifest.kind,
                model_override,
                sandbox_enabled: manifest.sandbox_enabled,
                child_ids: manifest.child_ids,
                bundle_path,
                staging_dir,
                activating: false,
                expires_at: expires_at_instant,
            },
        );
    }
    cleanup.disarm();

    Ok(Json(SessionMoveImportResponse {
        import_id,
        session_id,
        kind: manifest.kind,
        model: effective_model,
        move_back,
        workspace_path,
        workspace_action,
        work_conflicts: work_conflict_details.keys().cloned().collect(),
        work_conflict_details,
        expires_at: expires_at_ms,
    }))
}

async fn receive_bundle(
    body: Body,
    file: File,
    length: Option<u64>,
    limit: u64,
    idle: Duration,
) -> Result<u64, MoveHttpError> {
    let mut file = tokio::fs::File::from_std(file);
    let mut stream = body
        .into_data_stream()
        .filter(|chunk| std::future::ready(!matches!(chunk, Ok(bytes) if bytes.is_empty())));
    let mut size = 0u64;
    while let Some(chunk) = tokio::time::timeout(idle, stream.next())
        .await
        .map_err(|_| {
            MoveHttpError::new(
                StatusCode::REQUEST_TIMEOUT,
                ErrorCode::InvalidRequest,
                None,
                "bundle upload timed out waiting for data",
            )
        })?
    {
        let chunk = chunk.map_err(|_| {
            MoveHttpError::new(
                StatusCode::BAD_REQUEST,
                ErrorCode::InvalidRequest,
                Some(MoveReason::InvalidBundle),
                "incomplete bundle upload",
            )
        })?;
        size = size.saturating_add(chunk.len() as u64);
        if size > limit {
            return Err(MoveHttpError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                ErrorCode::InvalidRequest,
                Some(MoveReason::TooLarge),
                format!("Session bundle exceeds the move limit of {limit} bytes"),
            ));
        }
        file.write_all(&chunk)
            .await
            .map_err(|_| MoveHttpError::internal())?;
    }
    if length.is_some_and(|n| n != size) {
        return Err(MoveHttpError::new(
            StatusCode::BAD_REQUEST,
            ErrorCode::InvalidRequest,
            Some(MoveReason::InvalidBundle),
            "incomplete bundle upload",
        ));
    }
    file.flush().await.map_err(|_| MoveHttpError::internal())?;
    file.sync_all()
        .await
        .map_err(|_| MoveHttpError::internal())?;
    Ok(size)
}

fn read_events_file(
    path: &Path,
    expected_session_id: &str,
) -> Result<(Vec<Event>, SessionSnapshot), MoveHttpError> {
    let file = File::open(path).map_err(|_| {
        MoveHttpError::new(
            StatusCode::BAD_REQUEST,
            ErrorCode::InvalidRequest,
            Some(MoveReason::InvalidBundle),
            "Bundle is missing events.jsonl",
        )
    })?;
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut events = Vec::new();
    let mut snapshot = SessionSnapshot::empty(expected_session_id);
    loop {
        line.clear();
        let n = reader
            .read_until(b'\n', &mut line)
            .map_err(|_| MoveHttpError::internal())?;
        if n == 0 {
            break;
        }
        if line.last() != Some(&b'\n') {
            return Err(MoveHttpError::new(
                StatusCode::BAD_REQUEST,
                ErrorCode::InvalidRequest,
                Some(MoveReason::InvalidBundle),
                "Bundle contains an unterminated event record",
            ));
        }
        let event: Event = serde_json::from_slice(&line).map_err(|_| {
            MoveHttpError::new(
                StatusCode::BAD_REQUEST,
                ErrorCode::InvalidRequest,
                Some(MoveReason::InvalidBundle),
                "Bundle contains invalid event JSON",
            )
        })?;
        apply_event_mut(&mut snapshot, &event).map_err(|_| {
            MoveHttpError::new(
                StatusCode::BAD_REQUEST,
                ErrorCode::InvalidRequest,
                Some(MoveReason::InvalidBundle),
                "Bundle event history failed replay validation",
            )
        })?;
        events.push(event);
    }
    if events.is_empty() {
        return Err(MoveHttpError::new(
            StatusCode::BAD_REQUEST,
            ErrorCode::InvalidRequest,
            Some(MoveReason::InvalidBundle),
            "Bundle contains no session events",
        ));
    }
    Ok((events, snapshot))
}

fn verify_unpacked_session(
    staging_dir: &Path,
    manifest: &BundleManifest,
    child_models: Option<&[String]>,
) -> Result<SessionSnapshot, MoveHttpError> {
    let session_dir = staging_dir.join(Section::Session.subdir());
    let (_, root_snapshot) =
        read_events_file(&session_dir.join("events.jsonl"), &manifest.session_id)?;
    if root_snapshot.last_event_seq != manifest.last_event_seq {
        return Err(MoveHttpError::new(
            StatusCode::BAD_REQUEST,
            ErrorCode::InvalidRequest,
            Some(MoveReason::InvalidBundle),
            "Bundle manifest sequence does not match session events",
        ));
    }
    if root_snapshot.kind() != manifest.kind {
        return Err(MoveHttpError::new(
            StatusCode::BAD_REQUEST,
            ErrorCode::InvalidRequest,
            Some(MoveReason::InvalidBundle),
            "Bundle manifest session kind does not match session events",
        ));
    }
    if root_snapshot.settings.model != manifest.model {
        return Err(MoveHttpError::new(
            StatusCode::BAD_REQUEST,
            ErrorCode::InvalidRequest,
            Some(MoveReason::InvalidBundle),
            "Bundle manifest model does not match session events",
        ));
    }
    if matches!(
        root_snapshot.move_state.as_ref().map(|m| m.state),
        Some(SessionMoveState::MovedOut)
    ) {
        return Err(MoveHttpError::new(
            StatusCode::BAD_REQUEST,
            ErrorCode::InvalidRequest,
            Some(MoveReason::InvalidBundle),
            "Bundle session is already marked moved out",
        ));
    }
    let valid_parents: HashSet<&str> = std::iter::once(manifest.session_id.as_str())
        .chain(manifest.child_ids.iter().map(String::as_str))
        .collect();
    for child_id in &manifest.child_ids {
        let child_events = staging_dir
            .join(Section::ChildSession.subdir())
            .join(child_id)
            .join("events.jsonl");
        let (_, child_snapshot) = read_events_file(&child_events, child_id)?;
        if let Some(models) = child_models
            && !models.contains(&child_snapshot.settings.model)
        {
            return Err(MoveHttpError::new(
                StatusCode::BAD_REQUEST,
                ErrorCode::InvalidRequest,
                Some(MoveReason::ModelUnavailable),
                format!(
                    "Child session model '{}' is not available on this server.",
                    child_snapshot.settings.model
                ),
            )
            .with_models(models.to_vec()));
        }
        let parent_ok = child_snapshot
            .parent
            .as_ref()
            .is_some_and(|p| valid_parents.contains(p.session_id.as_str()));
        if !parent_ok {
            return Err(MoveHttpError::new(
                StatusCode::BAD_REQUEST,
                ErrorCode::InvalidRequest,
                Some(MoveReason::InvalidBundle),
                "Child session in bundle does not belong to the root session",
            ));
        }
    }
    Ok(root_snapshot)
}

async fn verify_target_slot(
    app: &App,
    session_id: &str,
    child_ids: &[String],
    staging_dir: &Path,
) -> Result<bool, MoveHttpError> {
    // Reject if the root or any child session ID currently lives in target's trash,
    // so we never overwrite or collide with trashed sessions and their retained uploads/chat dirs.
    let trash_root = app.home.join("trash");
    for (idx, member_id) in std::iter::once(session_id)
        .chain(child_ids.iter().map(String::as_str))
        .enumerate()
    {
        match fs::symlink_metadata(trash_root.join(member_id)) {
            Ok(_) => {
                let message = if idx == 0 {
                    "A session with this ID is in the target server's trash; permanently remove it before moving this session here."
                } else {
                    "A child session with this ID is in the target server's trash; permanently remove it before moving this session here."
                };
                return Err(MoveHttpError::new(
                    StatusCode::CONFLICT,
                    ErrorCode::Conflict,
                    Some(MoveReason::SessionExists),
                    message,
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Err(MoveHttpError::internal()),
        }
    }

    let session_dir = app.store.session_dir(session_id).map_err(CoreError::from)?;
    if !session_dir.exists() {
        for child_id in child_ids {
            let child_dir = app.store.session_dir(child_id).map_err(CoreError::from)?;
            if child_dir.exists() {
                return Err(MoveHttpError::new(
                    StatusCode::CONFLICT,
                    ErrorCode::Conflict,
                    Some(MoveReason::SessionExists),
                    "A child session with the same ID already exists on the target server.",
                ));
            }
        }
        return Ok(false);
    }

    if app.opened_session(session_id).await.is_some() {
        return Err(MoveHttpError::new(
            StatusCode::CONFLICT,
            ErrorCode::Conflict,
            Some(MoveReason::SessionExists),
            "A session with this ID is currently open on the target server.",
        ));
    }

    let store = app.store.clone();
    let sid = session_id.to_owned();
    let children = child_ids.to_vec();
    let staging = staging_dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        verify_move_back_dir(&store, &sid, &staging.join(Section::Session.subdir()), true)?;
        for child_id in &children {
            let existing = store.session_dir(child_id).map_err(CoreError::from)?;
            if existing.exists() {
                verify_move_back_dir(
                    &store,
                    child_id,
                    &staging.join(Section::ChildSession.subdir()).join(child_id),
                    false,
                )?;
            }
        }
        Ok::<_, MoveHttpError>(true)
    })
    .await
    .map_err(|_| MoveHttpError::internal())?
}

fn verify_move_back_dir(
    store: &Store,
    id: &str,
    incoming_dir: &Path,
    require_moved_out: bool,
) -> Result<(), MoveHttpError> {
    let existing_events = store.events_after(id, 0).map_err(CoreError::from)?;
    let mut existing_snapshot = SessionSnapshot::empty(id);
    for event in &existing_events {
        apply_event_mut(&mut existing_snapshot, event).map_err(|_| MoveHttpError::internal())?;
    }
    let is_moved_out = matches!(
        existing_snapshot.move_state.as_ref().map(|m| m.state),
        Some(SessionMoveState::MovedOut)
    );
    if !is_moved_out {
        if require_moved_out {
            return Err(MoveHttpError::new(
                StatusCode::CONFLICT,
                ErrorCode::Conflict,
                Some(MoveReason::SessionExists),
                "A session with this ID already exists on the target server and was not moved out.",
            ));
        }
        return Err(MoveHttpError::new(
            StatusCode::CONFLICT,
            ErrorCode::Conflict,
            Some(MoveReason::SessionExists),
            "An existing child session on the target server was not moved out.",
        ));
    }

    let (incoming_events, _) = read_events_file(&incoming_dir.join("events.jsonl"), id)?;
    if incoming_events.len() < existing_events.len()
        || incoming_events[..existing_events.len()] != existing_events[..]
    {
        return Err(MoveHttpError::new(
            StatusCode::CONFLICT,
            ErrorCode::Conflict,
            Some(MoveReason::HistoryDiverged),
            "The incoming session history does not match the frozen copy on this server.",
        ));
    }

    // Also verify committed model-history.jsonl prefix matches if present on both sides.
    let existing_history_path = store
        .session_dir(id)
        .map_err(CoreError::from)?
        .join("model-history.jsonl");
    if existing_history_path.is_file() {
        let existing_bytes =
            committed_jsonl_bytes(&existing_history_path).map_err(|_| MoveHttpError::internal())?;
        if !existing_bytes.is_empty() {
            let incoming_history_path = incoming_dir.join("model-history.jsonl");
            let incoming_bytes = fs::read(&incoming_history_path).unwrap_or_default();
            if !incoming_bytes.starts_with(&existing_bytes) {
                return Err(MoveHttpError::new(
                    StatusCode::CONFLICT,
                    ErrorCode::Conflict,
                    Some(MoveReason::HistoryDiverged),
                    "The incoming model history does not match the frozen copy on this server.",
                ));
            }
        }
    }

    Ok(())
}

fn committed_jsonl_bytes(path: &Path) -> io::Result<Vec<u8>> {
    let bytes = fs::read(path)?;
    match bytes.iter().rposition(|b| *b == b'\n') {
        Some(idx) => Ok(bytes[..=idx].to_vec()),
        None => Ok(Vec::new()),
    }
}

pub(super) async fn confirm(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
    params: Result<Json<SessionMoveConfirmParams>, JsonRejection>,
) -> Result<Json<SessionMoveConfirmResponse>, MoveHttpError> {
    let params = params.map_err(|_| ApiError::invalid())?.0;
    let target = validate_display_name(&params.target, "target")?;
    app.moves.expire_stale(&app).await;

    // A disconnected client must not leave children confirmed while the parent
    // remains writable. Hold the family locks through registration of the tail.
    tokio::spawn(confirm_family(app, id, params.move_id, target))
        .await
        .map_err(|_| MoveHttpError::internal())?
}

async fn confirm_family(
    app: Arc<App>,
    id: String,
    move_id: String,
    target: String,
) -> Result<Json<SessionMoveConfirmResponse>, MoveHttpError> {
    let operation = app.session_locks.lock(&id).await;
    // Idempotent retry if confirm already succeeded for this move_id.
    {
        let state = app.moves.inner.lock().await;
        if let Some(confirmed) = state.confirmed.get(&move_id)
            && confirmed.session_id == id
        {
            return Ok(Json(SessionMoveConfirmResponse {
                event_seq: confirmed.event_seq,
                target: confirmed.target.clone(),
                tail_events: confirmed.tail_events.clone(),
            }));
        }
    }

    let family = agent_sessions::Family::lock(&app, &id, operation).await?;

    let (child_ids, bundle_path, packed_event_seq, child_sequences) = {
        let state = app.moves.inner.lock().await;
        let export = state
            .exports
            .get(&move_id)
            .filter(|e| e.session_id == id)
            .ok_or_else(|| {
                MoveHttpError::new(
                    StatusCode::NOT_FOUND,
                    ErrorCode::InvalidRequest,
                    Some(MoveReason::MoveNotFound),
                    "Prepared session move not found or expired.",
                )
            })?;
        if !export.ready {
            return Err(MoveHttpError::new(
                StatusCode::CONFLICT,
                ErrorCode::Conflict,
                Some(MoveReason::Busy),
                "Prepared session bundle is still being packed.",
            ));
        }
        (
            export.child_ids.clone(),
            export.bundle_path.clone(),
            export.packed_event_seq,
            export.child_sequences.clone(),
        )
    };

    // Confirm children first, then root.
    for child_id in child_ids.iter().rev() {
        mark_moved_out(&app, child_id, target.clone()).await?;
    }
    let event_seq = mark_moved_out(&app, &id, target.clone()).await?;
    let store = app.store.clone();
    let sid_tail = id.clone();
    let tail_events = tokio::task::spawn_blocking(move || {
        let mut events = store.events_after(&sid_tail, packed_event_seq)?;
        for (child, seq) in child_sequences {
            events.extend(store.events_after(&child, seq)?);
        }
        Ok::<_, canter_store::StoreError>(events)
    })
    .await
    .map_err(|_| MoveHttpError::internal())?
    .map_err(CoreError::from)?;

    {
        let mut state = app.moves.inner.lock().await;
        state.exports.remove(&move_id);
        remove_moving_ids(&mut state.moving_sessions, &id, &child_ids, &move_id);
        state.confirmed.insert(
            move_id,
            ConfirmedExport {
                session_id: id,
                event_seq,
                target: target.clone(),
                tail_events: tail_events.clone(),
                recorded_at: Instant::now(),
            },
        );
    }
    drop(family);
    let _ = tokio::fs::remove_file(&bundle_path).await;
    app.registry_changed.notify_waiters();

    Ok(Json(SessionMoveConfirmResponse {
        event_seq,
        target,
        tail_events,
    }))
}

async fn mark_moved_out(app: &App, id: &str, target: String) -> Result<u64, MoveHttpError> {
    if let Some(session) = app.opened_session(id).await {
        let seq = session.close_for_move_out(target).await?;
        let mut sessions = app.sessions.lock().await;
        if sessions
            .get(id)
            .is_some_and(|current| current.same_instance(&session))
        {
            sessions.remove(id);
        }
        Ok(seq)
    } else {
        let store = app.store.clone();
        let sid = id.to_owned();
        tokio::task::spawn_blocking(move || -> Result<u64, CoreError> {
            let mut writer = store.open(&sid)?;
            if !matches!(
                writer.snapshot().move_state.as_ref().map(|m| m.state),
                Some(SessionMoveState::MovedOut)
            ) {
                writer.append(EventPayload::SessionMovedOut { target }, now_ms())?;
            }
            if writer.snapshot().status != SessionStatus::Closed {
                writer.append(
                    EventPayload::SessionStatus {
                        status: SessionStatus::Closed,
                        close_reason: Some(SessionCloseReason::ClientRequest),
                    },
                    now_ms(),
                )?;
            }
            Ok(writer.snapshot().last_event_seq)
        })
        .await
        .map_err(|_| MoveHttpError::internal())?
        .map_err(Into::into)
    }
}

pub(super) async fn activate(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
    params: Result<Json<SessionMoveActivateParams>, JsonRejection>,
) -> Result<Json<SessionMoveActivateResponse>, MoveHttpError> {
    let params = params.map_err(|_| ApiError::invalid())?.0;
    let from = validate_display_name(&params.from, "from")?;
    let to = params
        .to
        .as_deref()
        .map(|value| validate_display_name(value, "to"))
        .transpose()?;
    if *app.draining.read().await {
        return Err(ApiError::new(ErrorCode::Conflict, "server is stopping").into());
    }
    app.moves.expire_stale(&app).await;

    // Idempotent retry if activate already succeeded for this import_id.
    let already_activated = {
        let state = app.moves.inner.lock().await;
        state
            .activated
            .get(&params.import_id)
            .filter(|record| record.session_id == id)
            .cloned()
    };
    if let Some(record) = already_activated {
        let operation = app.session_locks.lock(&id).await;
        let read = if let Some(session) = app.opened_session(&id).await {
            session.snapshot().await
        } else {
            app.disk_snapshot(&id, operation).await?
        };
        return Ok(Json(SessionMoveActivateResponse {
            session: read.session,
            event_seq: read.event_seq,
            warnings: record.warnings,
        }));
    }

    if params.tail_events.is_empty()
        || !params
            .tail_events
            .iter()
            .any(|event| matches!(event.payload, EventPayload::SessionMovedOut { .. }))
    {
        return Err(MoveHttpError::new(
            StatusCode::BAD_REQUEST,
            ErrorCode::InvalidRequest,
            Some(MoveReason::InvalidBundle),
            "Activation requires the source confirmation tailEvents including session.movedOut.",
        ));
    }

    // Run activation in a task independent of the HTTP request so that if the caller
    // disconnects mid-install, the task keeps owning `activating` and the session locks
    // until installation either commits & registers `activated`, or fails & rolls back.
    let import_id = params.import_id.clone();
    let mut params = params;
    let tail_events = std::mem::take(&mut params.tail_events);
    let task = tokio::spawn(async move {
        let staged_info = {
            let mut state = app.moves.inner.lock().await;
            let import = state
                .imports
                .get_mut(&import_id)
                .filter(|i| i.session_id == id)
                .ok_or_else(|| {
                    MoveHttpError::new(
                        StatusCode::NOT_FOUND,
                        ErrorCode::InvalidRequest,
                        Some(MoveReason::MoveNotFound),
                        "Staged session import not found or expired.",
                    )
                })?;
            if import.activating {
                return Err(MoveHttpError::new(
                    StatusCode::CONFLICT,
                    ErrorCode::Conflict,
                    Some(MoveReason::Busy),
                    "This session import is already being activated.",
                ));
            }
            import.activating = true;
            (
                import.kind,
                import.model_override.clone(),
                import.sandbox_enabled,
                import.child_ids.clone(),
                import.bundle_path.clone(),
                import.staging_dir.clone(),
            )
        };
        let (kind, model_override, sandbox_enabled, child_ids, bundle_path, staging_dir) =
            staged_info;

        let install_result: Result<(SessionSnapshot, u64, Vec<String>), MoveHttpError> = async {
            // Lock root and children in deterministic order (held for the entire install).
            let _root_op = app.session_locks.lock(&id).await;
            let mut _child_ops = Vec::with_capacity(child_ids.len());
            for child_id in &child_ids {
                _child_ops.push(app.session_locks.lock(child_id).await);
            }

            // Re-verify target slot right before atomic install.
            let move_back = verify_target_slot(&app, &id, &child_ids, &staging_dir).await?;

            let workspace = if kind == SessionKind::Code {
                Some(git::install(&app, &id, &staging_dir, move_back, &params).await?)
            } else {
                None
            };
            // Ensure upload root and chat root directories exist on this server.
            let (new_cwd, uploads_dir_str) = match kind {
                SessionKind::Chat => {
                    let (cwd, uploads_canonical) = app
                        .upload_root
                        .chat_paths(&id)
                        .await
                        .map_err(|_| MoveHttpError::internal())?;
                    (cwd, uploads_canonical.into_os_string().into_string().ok())
                }
                SessionKind::Code => (workspace.as_ref().unwrap().cwd.clone(), None),
                SessionKind::Work => (String::new(), None),
            };

            let store = app.store.clone();
            let upload_root = app.upload_root.clone();
            let sid = id.clone();
            let children_clone = child_ids.clone();
            let staging_clone = staging_dir.clone();
            let from_clone = from.clone();
            let to_clone = to.clone();
            let prices = app.metadata().2.prices;

            let work_app = app.clone();
            let installed = tokio::task::spawn_blocking(move || {
                let work = if kind == SessionKind::Work {
                    Some(work::install(
                        &work_app,
                        &sid,
                        &staging_clone,
                        move_back,
                        &params,
                    )?)
                } else {
                    None
                };
                let cwd = work
                    .as_ref()
                    .map_or(new_cwd.as_str(), |workspace| workspace.cwd.as_str());
                let result = install_staged_import(
                    &store,
                    &upload_root,
                    &sid,
                    kind,
                    &children_clone,
                    &staging_clone,
                    cwd,
                    uploads_dir_str.as_deref(),
                    model_override.as_deref(),
                    sandbox_enabled,
                    &tail_events,
                    &prices,
                    &from_clone,
                    to_clone.as_deref(),
                );
                if let Some(work) = work {
                    work.finish(result.is_ok())?;
                }
                result
            })
            .await
            .map_err(|_| MoveHttpError::internal())
            .and_then(|result| result);
            let (snapshot, warnings) = match installed {
                Ok(ok) => ok,
                Err(error) => {
                    if let Some(workspace) = workspace {
                        workspace.rollback(&staging_dir).await?;
                    }
                    return Err(error);
                }
            };

            let event_seq = snapshot.last_event_seq;

            #[cfg(test)]
            app.pauses.hit(&id, "move_activate_install").await;

            // Clean up staging now that activation succeeded (still holding session locks).
            {
                let mut state = app.moves.inner.lock().await;
                state.imports.remove(&import_id);
                if state
                    .importing_sessions
                    .get(&id)
                    .is_some_and(|current| current == &import_id)
                {
                    state.importing_sessions.remove(&id);
                }
                state.activated.insert(
                    import_id.clone(),
                    ActivatedImport {
                        session_id: id.clone(),
                        warnings: warnings.clone(),
                        recorded_at: Instant::now(),
                    },
                );
            }
            let _ = tokio::fs::remove_file(&bundle_path).await;
            let _ = tokio::fs::remove_dir_all(&staging_dir).await;
            app.registry_changed.notify_waiters();

            Ok((snapshot, event_seq, warnings))
        }
        .await;

        match install_result {
            Ok((snapshot, event_seq, warnings)) => Ok(Json(SessionMoveActivateResponse {
                session: snapshot,
                event_seq,
                warnings,
            })),
            Err(error) => {
                // Install failed and rolled back; allow retry or cancellation again.
                let mut state = app.moves.inner.lock().await;
                if let Some(import) = state.imports.get_mut(&import_id) {
                    import.activating = false;
                }
                Err(error)
            }
        }
    });

    task.await.map_err(|_| MoveHttpError::internal())?
}

#[allow(clippy::too_many_arguments)]
fn install_staged_import(
    store: &Store,
    upload_root: &crate::http::session_files::UploadRoot,
    session_id: &str,
    kind: SessionKind,
    child_ids: &[String],
    staging_dir: &Path,
    new_cwd: &str,
    uploads_dir_str: Option<&str>,
    model_override: Option<&str>,
    sandbox_enabled: Option<bool>,
    tail_events: &[Event],
    prices: &canter_core::usage::PriceBook,
    from: &str,
    to: Option<&str>,
) -> Result<(SessionSnapshot, Vec<String>), MoveHttpError> {
    let run_id = uuid::Uuid::new_v4().to_string();
    let mut temp_dirs: Vec<PathBuf> = Vec::new();
    let mut backups: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut installed: Vec<PathBuf> = Vec::new();

    let result = (|| -> Result<(SessionSnapshot, Vec<String>), MoveHttpError> {
        let mut swap_ops: Vec<(PathBuf, PathBuf)> = Vec::new();

        // 1. Prepare root session dir in the same parent directory as final destination.
        let dest_root = store.session_dir(session_id).map_err(CoreError::from)?;
        let sessions_parent = dest_root
            .parent()
            .ok_or_else(MoveHttpError::internal)?
            .to_path_buf();
        let staged_root = sessions_parent.join(format!(".activating-{session_id}-{run_id}"));
        copy_dir_recursive(&staging_dir.join(Section::Session.subdir()), &staged_root)
            .map_err(|_| MoveHttpError::internal())?;
        temp_dirs.push(staged_root.clone());
        swap_ops.push((staged_root, dest_root));

        // 2. Prepare child session dirs.
        for child_id in child_ids {
            let dest_child = store.session_dir(child_id).map_err(CoreError::from)?;
            let staged_child = sessions_parent.join(format!(".activating-{child_id}-{run_id}"));
            copy_dir_recursive(
                &staging_dir
                    .join(Section::ChildSession.subdir())
                    .join(child_id),
                &staged_child,
            )
            .map_err(|_| MoveHttpError::internal())?;
            temp_dirs.push(staged_child.clone());
            swap_ops.push((staged_child, dest_child));
        }

        // 3. Prepare uploads dir if present in bundle.
        let staged_uploads_src = staging_dir.join(Section::Uploads.subdir());
        if staged_uploads_src.is_dir() {
            upload_root
                .open(true)
                .map_err(|_| MoveHttpError::internal())?;
            let uploads_parent = upload_root.root_path();
            let dest_uploads = upload_root.session_path(session_id);
            let tmp_uploads = uploads_parent.join(format!(".activating-{session_id}-{run_id}"));
            copy_dir_recursive(&staged_uploads_src, &tmp_uploads)
                .map_err(|_| MoveHttpError::internal())?;
            temp_dirs.push(tmp_uploads.clone());
            swap_ops.push((tmp_uploads, dest_uploads));
        }

        // 4. Prepare child uploads dirs if present in bundle.
        for child_id in child_ids {
            let src = staging_dir
                .join(Section::ChildUploads.subdir())
                .join(child_id);
            if src.is_dir() {
                upload_root
                    .open(true)
                    .map_err(|_| MoveHttpError::internal())?;
                let uploads_parent = upload_root.root_path();
                let dest = upload_root.session_path(child_id);
                let tmp = uploads_parent.join(format!(".activating-{child_id}-{run_id}"));
                copy_dir_recursive(&src, &tmp).map_err(|_| MoveHttpError::internal())?;
                temp_dirs.push(tmp.clone());
                swap_ops.push((tmp, dest));
            }
        }

        // 5. Prepare chat dir for Chat sessions.
        if kind == SessionKind::Chat {
            let chats_root = upload_root.sibling("chats");
            chats_root
                .open(true)
                .map_err(|_| MoveHttpError::internal())?;
            let chats_parent = chats_root.root_path();
            let dest_chat = chats_root.session_path(session_id);
            let tmp_chat = chats_parent.join(format!(".activating-{session_id}-{run_id}"));
            let src_chat = staging_dir.join(Section::ChatDir.subdir());
            if src_chat.is_dir() {
                copy_dir_recursive(&src_chat, &tmp_chat).map_err(|_| MoveHttpError::internal())?;
            } else {
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(&tmp_chat)
                    .map_err(|_| MoveHttpError::internal())?;
            }
            temp_dirs.push(tmp_chat.clone());
            swap_ops.push((tmp_chat, dest_chat));
        }

        // 6. Back up any existing destinations, then move staged directories into place.
        for (idx, (src, dst)) in swap_ops.into_iter().enumerate() {
            if dst.exists() {
                let parent = dst.parent().ok_or_else(MoveHttpError::internal)?;
                let backup = parent.join(format!(".move-backup-{run_id}-{idx}"));
                fs::rename(&dst, &backup).map_err(|_| MoveHttpError::internal())?;
                backups.push((backup, dst.clone()));
            }
            fs::rename(&src, &dst).map_err(|_| MoveHttpError::internal())?;
            installed.push(dst);
        }

        // Every member resumes at the cursor its source clients last observed.
        let mut tails: HashMap<&str, Vec<&Event>> = HashMap::new();
        let children: HashSet<_> = child_ids.iter().map(String::as_str).collect();
        for event in tail_events {
            let member = event.session_id.as_str();
            let invalid_update = matches!(&event.payload, EventPayload::AgentUpdated { agent }
                if !children.contains(agent.id.as_str()) || agent.status != AgentStatus::Closed);
            if (member != session_id && !children.contains(member)) || invalid_update {
                return Err(ineligible_to_http_error(
                    MoveReason::InvalidBundle,
                    "Invalid session family in confirmation tail events.".into(),
                    vec![],
                ));
            }
            tails.entry(member).or_default().push(event);
        }
        let mut root = None;
        let mut warnings = Vec::new();
        for member in std::iter::once(session_id).chain(child_ids.iter().map(String::as_str)) {
            let tail = tails.remove(member).unwrap_or_default();
            let (snapshot, member_warnings) = activate_member(
                store,
                member,
                kind,
                new_cwd,
                uploads_dir_str,
                model_override,
                if member == session_id {
                    sandbox_enabled
                } else {
                    None
                },
                &tail,
                from,
                to,
            )?;
            if member == session_id {
                root = Some(snapshot);
            }
            warnings.extend(member_warnings);
        }
        let mut snapshot = root.ok_or_else(MoveHttpError::internal)?;
        let events = store.events_after(session_id, 0).map_err(CoreError::from)?;
        canter_core::usage::Ledger::replay(&events, prices).fill_costs(&mut snapshot);
        Ok((snapshot, warnings))
    })();

    match result {
        Ok(ok) => {
            for (backup, _) in backups {
                let _ = fs::remove_dir_all(backup);
            }
            Ok(ok)
        }
        Err(error) => {
            for path in installed.into_iter().rev() {
                let _ = fs::remove_dir_all(path);
            }
            for (backup, original) in backups.into_iter().rev() {
                let _ = fs::rename(backup, original);
            }
            for tmp in temp_dirs {
                let _ = fs::remove_dir_all(tmp);
            }
            Err(error)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn activate_member(
    store: &Store,
    session_id: &str,
    kind: SessionKind,
    new_cwd: &str,
    uploads_dir_str: Option<&str>,
    model_override: Option<&str>,
    sandbox_enabled: Option<bool>,
    tail_events: &[&Event],
    from: &str,
    to: Option<&str>,
) -> Result<(SessionSnapshot, Vec<String>), MoveHttpError> {
    let mut writer = store.open(session_id).map_err(CoreError::from)?;
    if tail_events.is_empty()
        || !tail_events
            .iter()
            .any(|event| matches!(event.payload, EventPayload::SessionMovedOut { .. }))
    {
        return Err(MoveHttpError::new(
            StatusCode::BAD_REQUEST,
            ErrorCode::InvalidRequest,
            Some(MoveReason::InvalidBundle),
            "Activation requires the source confirmation tailEvents including session.movedOut.",
        ));
    }
    let mut events = Vec::new();
    for (expected_seq, event) in
        (writer.snapshot().last_event_seq + 1..).zip(tail_events.iter().copied())
    {
        let valid_payload = matches!(
            event.payload,
            EventPayload::SessionMovedOut { .. }
                | EventPayload::SessionStatus {
                    status: SessionStatus::Closed,
                    ..
                }
        );
        let valid_payload = valid_payload
            || (kind == SessionKind::Code
                && matches!(event.payload, EventPayload::AgentUpdated { .. }));
        if event.session_id != session_id || event.seq != expected_seq || !valid_payload {
            return Err(MoveHttpError::new(
                StatusCode::BAD_REQUEST,
                ErrorCode::InvalidRequest,
                Some(MoveReason::InvalidBundle),
                "Invalid source confirmation tail events.",
            ));
        }
        events.push((event.payload.clone(), event.timestamp));
    }
    let tail_closed = tail_events.iter().copied().any(|event| {
        matches!(
            event.payload,
            EventPayload::SessionStatus {
                status: SessionStatus::Closed,
                ..
            }
        )
    });
    if writer.snapshot().status != SessionStatus::Closed && !tail_closed {
        return Err(MoveHttpError::new(
            StatusCode::BAD_REQUEST,
            ErrorCode::InvalidRequest,
            Some(MoveReason::InvalidBundle),
            "Incomplete source confirmation tailEvents: missing closed status event.",
        ));
    }
    let ts = now_ms();
    let mut settings = writer.snapshot().settings.clone();
    let mut settings_changed = false;
    if settings.cwd != new_cwd {
        settings.cwd = new_cwd.to_owned();
        settings_changed = true;
    }
    if let Some(override_model) = model_override
        && settings.model != override_model
    {
        settings.model = override_model.to_owned();
        settings_changed = true;
    }
    if let Some(desired_sandbox) = sandbox_enabled
        && settings.sandbox_enabled != Some(desired_sandbox)
    {
        settings.sandbox_enabled = Some(desired_sandbox);
        settings_changed = true;
    }
    let mut warnings = Vec::new();
    let cleared_additional = !settings.additional_directories.is_empty();
    if cleared_additional {
        let cleared = settings.additional_directories.join(", ");
        settings.additional_directories.clear();
        settings_changed = true;
        warnings.push(format!(
                "Cleared additional directories from the previous machine: {cleared}. Re-add them on this machine if needed."
            ));
    }

    events.push((
        EventPayload::SessionMovedIn {
            from: from.to_owned(),
        },
        ts,
    ));
    if settings_changed {
        events.push((EventPayload::SessionUpdated { settings }, ts));
    }
    for warning in &warnings {
        events.push((
            EventPayload::Warning {
                message: warning.clone(),
            },
            ts,
        ));
    }
    if !tail_closed && writer.snapshot().status != SessionStatus::Closed {
        events.push((
            EventPayload::SessionStatus {
                status: SessionStatus::Closed,
                close_reason: Some(SessionCloseReason::ClientRequest),
            },
            ts,
        ));
    }
    writer.append_batch(events).map_err(CoreError::from)?;
    canter_core::session_move::record_activation_history(
        &mut writer,
        kind,
        from,
        to,
        new_cwd,
        uploads_dir_str,
        cleared_additional,
    )?;
    Ok((writer.snapshot().clone(), warnings))
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dst)?;
    fs::set_permissions(dst, fs::Permissions::from_mode(0o700))?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&src_path)?;
        if meta.file_type().is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else if meta.file_type().is_file() {
            let mut src_file = File::open(&src_path)?;
            let mut dst_file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&dst_path)?;
            io::copy(&mut src_file, &mut dst_file)?;
            dst_file.sync_all()?;
        }
    }
    File::open(dst)?.sync_all()?;
    Ok(())
}

pub(super) async fn cancel(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
    params: Result<Json<SessionMoveCancelParams>, JsonRejection>,
) -> Result<Json<SessionMoveCancelResponse>, MoveHttpError> {
    let params = params.map_err(|_| ApiError::invalid())?.0;
    app.moves.expire_stale(&app).await;

    let already_confirmed = {
        let state = app.moves.inner.lock().await;
        state
            .confirmed
            .get(&params.move_id)
            .filter(|c| c.session_id == id)
            .cloned()
    };
    if let Some(confirmed) = already_confirmed {
        return Err(MoveHttpError::new(
            StatusCode::CONFLICT,
            ErrorCode::Conflict,
            Some(MoveReason::SessionMoved),
            canter_core::session_move::moved_out_message(Some(&confirmed.target)),
        ));
    }

    let removed = {
        let mut state = app.moves.inner.lock().await;
        if state
            .exports
            .get(&params.move_id)
            .is_some_and(|e| e.session_id == id)
        {
            let export = state.exports.remove(&params.move_id).unwrap();
            remove_moving_ids(
                &mut state.moving_sessions,
                &export.session_id,
                &export.child_ids,
                &params.move_id,
            );
            Some(export)
        } else {
            None
        }
    };
    if let Some(export) = removed {
        let _ = tokio::fs::remove_file(&export.bundle_path).await;
        clear_moving_on_open_sessions(&app, &export.session_id, &export.child_ids).await;
    }
    Ok(Json(SessionMoveCancelResponse {}))
}

#[derive(serde::Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(super) struct ImportCancelQuery {
    #[serde(default)]
    session_id: Option<String>,
}

pub(super) async fn import_cancel(
    State(app): State<Arc<App>>,
    ApiPath(import_id): ApiPath<String>,
    query: Result<Query<ImportCancelQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<Json<SessionMoveCancelResponse>, MoveHttpError> {
    let query = query.map(|Query(q)| q).unwrap_or_default();
    app.moves.expire_stale(&app).await;
    let outcome = {
        let mut state = app.moves.inner.lock().await;
        if state
            .imports
            .get(&import_id)
            .is_some_and(|import| import.activating)
        {
            Err((
                MoveReason::Busy,
                "This session import is currently being activated and cannot be cancelled.",
            ))
        } else if let Some(import) = state.imports.remove(&import_id) {
            if state
                .importing_sessions
                .get(&import.session_id)
                .is_some_and(|current| current == &import_id)
            {
                state.importing_sessions.remove(&import.session_id);
            }
            Ok(import)
        } else if state.activated.contains_key(&import_id) {
            Err((
                MoveReason::SessionExists,
                "This session import has already been activated and cannot be cancelled.",
            ))
        } else {
            Err((
                MoveReason::MoveNotFound,
                "Staged session import not found or already finalized.",
            ))
        }
    };
    match outcome {
        Ok(import) => {
            let _ = tokio::fs::remove_file(&import.bundle_path).await;
            let _ = tokio::fs::remove_dir_all(&import.staging_dir).await;
            Ok(Json(SessionMoveCancelResponse {}))
        }
        Err((mut reason, mut message)) => {
            // Check on-disk session state when sessionId is supplied (survives restarts).
            if reason == MoveReason::MoveNotFound
                && let Some(sid) = query.session_id.as_deref()
            {
                let store = app.store.clone();
                let sid_owned = sid.to_owned();
                let active_on_disk = tokio::task::spawn_blocking(move || {
                    let Ok(dir) = store.session_dir(&sid_owned) else {
                        return false;
                    };
                    if !dir.exists() {
                        return false;
                    }
                    let Ok(events) = store.events_after(&sid_owned, 0) else {
                        return true;
                    };
                    let mut snap = SessionSnapshot::empty(&sid_owned);
                    for ev in &events {
                        let _ = apply_event_mut(&mut snap, ev);
                    }
                    !matches!(
                        snap.move_state.as_ref().map(|m| m.state),
                        Some(SessionMoveState::MovedOut)
                    )
                })
                .await
                .unwrap_or(false);
                if active_on_disk {
                    reason = MoveReason::SessionExists;
                    message = "This session is already active on the target server and cannot be cancelled.";
                }
            }
            Err(MoveHttpError::new(
                StatusCode::CONFLICT,
                ErrorCode::Conflict,
                Some(reason),
                message,
            ))
        }
    }
}

pub(super) async fn reclaim(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
    params: Result<Option<Json<SessionMoveReclaimParams>>, JsonRejection>,
) -> Result<Json<SessionMoveReclaimResponse>, MoveHttpError> {
    let params = params
        .map_err(|_| ApiError::invalid())?
        .map(|Json(v)| v)
        .unwrap_or_default();
    if *app.draining.read().await {
        return Err(ApiError::new(ErrorCode::Conflict, "server is stopping").into());
    }
    app.moves.expire_stale(&app).await;

    let operation = app.session_locks.lock(&id).await;
    let family = agent_sessions::Family::lock(&app, &id, operation).await?;
    if app.opened_session(&id).await.is_some() {
        return Err(MoveHttpError::new(
            StatusCode::CONFLICT,
            ErrorCode::Conflict,
            None,
            "Session is open and not moved out.",
        ));
    }
    let snapshot = app
        .disk_snapshot(&id, family.root_operation())
        .await?
        .session;
    if !matches!(
        snapshot.move_state.as_ref().map(|m| m.state),
        Some(SessionMoveState::MovedOut)
    ) {
        return Err(MoveHttpError::new(
            StatusCode::CONFLICT,
            ErrorCode::Conflict,
            None,
            "Session is not moved out.",
        ));
    }

    if let Some(requested_move_id) = &params.move_id {
        let state = app.moves.inner.lock().await;
        let matches_known = state
            .confirmed
            .iter()
            .filter(|(_, c)| c.session_id == id)
            .collect::<Vec<_>>();
        if !matches_known.is_empty()
            && !matches_known
                .iter()
                .any(|(mid, _)| *mid == requested_move_id)
        {
            return Err(MoveHttpError::new(
                StatusCode::CONFLICT,
                ErrorCode::Conflict,
                Some(MoveReason::MoveNotFound),
                "moveId does not match the last confirmed move for this session.",
            ));
        }
    }

    let child_ids: Vec<String> = family.ids().into_iter().skip(1).collect();
    let store = app.store.clone();
    let sid = id.clone();
    let event_seq = tokio::task::spawn_blocking(move || -> Result<u64, CoreError> {
        let ts = now_ms();
        for child_id in child_ids.iter().rev() {
            if let Ok(mut writer) = store.open(child_id)
                && matches!(
                    writer.snapshot().move_state.as_ref().map(|m| m.state),
                    Some(SessionMoveState::MovedOut)
                )
            {
                writer.append(EventPayload::SessionMoveReclaimed, ts)?;
            }
        }
        let mut writer = store.open(&sid)?;
        writer.append(EventPayload::SessionMoveReclaimed, ts)?;
        Ok(writer.snapshot().last_event_seq)
    })
    .await
    .map_err(|_| MoveHttpError::internal())??;

    {
        let mut state = app.moves.inner.lock().await;
        state.confirmed.retain(|_, c| c.session_id != id);
    }
    app.registry_changed.notify_waiters();

    Ok(Json(SessionMoveReclaimResponse { event_seq }))
}
