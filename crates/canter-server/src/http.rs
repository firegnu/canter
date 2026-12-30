use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    convert::Infallible,
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use crate::session_locks::{SessionGuard, SessionLocks};
use axum::{
    Json, Router,
    body::Body,
    extract::{
        DefaultBodyLimit, FromRequestParts, Path, Query, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::{HeaderMap, StatusCode, request::Parts},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use canter_core::{CoreError, CoreOptions, RuntimeContext, Session, Subscription};
use canter_model::Model;
use canter_protocol::*;
use canter_store::Store;
use tokio::sync::{Mutex, Notify, RwLock};
use tokio_util::sync::CancellationToken;

#[cfg(test)]
#[path = "http_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "doctor_tests.rs"]
mod doctor_tests;

#[path = "session_search.rs"]
mod session_search;

#[path = "workspace/mod.rs"]
pub(crate) mod workspace;

#[path = "agent_sessions.rs"]
mod agent_sessions;

#[path = "cleanup.rs"]
pub(crate) mod cleanup;

#[path = "session_files.rs"]
pub(crate) mod session_files;

#[path = "session_images.rs"]
mod session_images;

#[path = "session_move/mod.rs"]
pub(crate) mod session_move;

#[path = "managed.rs"]
mod managed;

#[path = "account.rs"]
pub(crate) mod account;

#[path = "doctor.rs"]
pub(crate) mod doctor;

#[path = "balance.rs"]
mod balance;

#[path = "directories.rs"]
mod directories;

#[path = "schedules.rs"]
pub(crate) mod schedules;

#[cfg(test)]
#[path = "schedules_tests.rs"]
mod schedules_tests;

#[cfg(test)]
#[path = "session_move_tests.rs"]
mod session_move_tests;

pub(crate) struct App {
    pub remote: Option<Arc<crate::remote::Remote>>,
    pub instance: String,
    pub session_environment: crate::session_environment::SessionEnvironment,
    pub reload: Option<Arc<crate::reload::LiveConfig>>,
    pub home: PathBuf,
    pub upload_root: session_files::UploadRoot,
    pub store: Arc<Store>,
    pub model: Arc<dyn Model>,
    pub default_model: String,
    pub models: Vec<String>,
    pub options: CoreOptions,
    pub mcp: canter_core::mcp::Registry,
    pub lsp: Arc<canter_tools::lsp::LspService>,
    pub sessions: Mutex<HashMap<String, Session>>,
    pub session_locks: SessionLocks,
    pub registry_changed: Notify,
    pub managed: managed::Clients,
    pub schedules: schedules::Scheduler,
    pub moves: session_move::MoveManager,
    #[cfg(test)]
    pub pauses: tests::session_management::registry::Pauses,
    pub draining: RwLock<bool>,
    pub stopped: CancellationToken,
}

impl App {
    async fn opened_session(&self, id: &str) -> Option<Session> {
        self.sessions.lock().await.get(id).cloned()
    }

    pub(crate) async fn opened_sessions(&self) -> Vec<Session> {
        self.sessions.lock().await.values().cloned().collect()
    }

    async fn register_session(&self, id: String, session: Session) -> Result<(), ApiError> {
        self.sessions
            .lock()
            .await
            .insert(id.clone(), session.clone());
        if let Some(source) = session.snapshot().await.session.parent {
            if let Some(parent) = self.opened_session(&source.session_id).await {
                parent.attach_agent(&session).await?;
            } else {
                session.restore_agent_policy().await?;
            }
        } else {
            for child in self.opened_sessions().await {
                if child
                    .snapshot()
                    .await
                    .session
                    .parent
                    .as_ref()
                    .is_some_and(|source| source.session_id == id)
                {
                    session.attach_agent(&child).await?;
                }
            }
        }
        self.registry_changed.notify_waiters();
        Ok(())
    }

    pub(crate) async fn begin_drain(&self) -> Vec<Session> {
        self.managed.disarm();
        *self.draining.write().await = true;
        let sessions = self.opened_sessions().await;
        for session in &sessions {
            session.drain().await;
        }
        sessions
    }

    fn metadata(&self) -> (String, Vec<String>, CoreOptions) {
        self.reload.as_ref().map_or_else(
            || {
                (
                    self.default_model.clone(),
                    self.models.clone(),
                    self.options.clone(),
                )
            },
            |reload| reload.metadata(),
        )
    }

    async fn model_defaults(&self) -> ((String, ReasoningEffort), Vec<String>, CoreOptions) {
        let selection = match &self.reload {
            Some(reload) => Some(reload.last_model.lock().await),
            None => None,
        };
        let (configured, models, options) = self.metadata();
        let defaults = match selection {
            Some(selection) => selection.resolve(configured, &models, &options),
            None => {
                let effort = options.reasoning(&configured).default;
                (configured, effort)
            }
        };
        (defaults, models, options)
    }

    async fn configuration(&self) -> Result<canter_core::Configuration, ApiError> {
        if let Some(reload) = &self.reload {
            use canter_core::ConfigurationSource;
            return Ok(reload.snapshot());
        }
        Ok(canter_core::Configuration {
            revision: Some(0),
            options: self.session_options().await?,
            model: self.model.clone(),
            mcp_tools: self.mcp.snapshot(),
            lsp: Some(self.lsp.clone()),
            lease: Arc::new(()),
        })
    }

    async fn configure_session(
        self: &Arc<Self>,
        session: &Session,
        revision: Option<u64>,
    ) -> Result<(), ApiError> {
        session.set_agent_host(Arc::new(agent_sessions::Host(Arc::downgrade(self))));
        if let Some(reload) = &self.reload {
            session.set_configuration_source(reload.clone(), revision);
            if let Some(message) = reload.warning().await {
                session.configuration_warning(message).await?;
            }
        }
        Ok(())
    }

    async fn session_options(&self) -> Result<CoreOptions, ApiError> {
        let home = self.home.clone();
        let enabled =
            tokio::task::spawn_blocking(move || crate::config::Config::session_switches(&home))
                .await
                .map_err(|_| ApiError::internal())?
                .map_err(|error| ApiError::new(ErrorCode::InvalidRequest, &error.to_string()))?;
        let mut options = self.options.clone();
        options.command_rules_path = Some(self.home.join("rules.json"));
        options.agent_roles_directory = Some(self.home.join("agents"));
        if let Some((plan_enabled, mcp_tool_search)) = enabled {
            options.plan_enabled = plan_enabled;
            options.mcp_tool_search = mcp_tool_search;
        }
        Ok(options)
    }

    fn validate_model(&self, model: &str) -> Result<(), ApiError> {
        if self.metadata().1.iter().any(|available| available == model) {
            Ok(())
        } else {
            Err(ApiError::new(
                ErrorCode::InvalidRequest,
                "model is not in the configured model list",
            ))
        }
    }

    fn runtime(
        &self,
        environment: Option<std::collections::BTreeMap<String, String>>,
        config: &canter_core::Configuration,
        restricted_mode: bool,
        sandbox_disabled: bool,
    ) -> RuntimeContext {
        RuntimeContext {
            chat_uploads: None,
            work_skills: None,
            sandbox_override: sandbox_disabled.then_some(false),
            memory_home: Some(self.home.clone()),
            restricted_mode,
            lsp_file_access: Some(crate::trust::file_access(self.home.clone())),
            lsp: config.lsp.clone(),
            environment: self.resolve_environment(environment),
            mcp_tools: config.mcp_tools.clone(),
            protected_paths: vec![self.home.clone(), self.home.join("config.json")],
        }
    }

    async fn prepare_session_files(
        &self,
        id: &str,
        kind: SessionKind,
        runtime: &mut RuntimeContext,
    ) -> Result<Option<String>, ApiError> {
        match kind {
            SessionKind::Chat => {
                let (cwd, uploads) = self
                    .upload_root
                    .chat_paths(id)
                    .await
                    .map_err(|_| ApiError::internal())?;
                runtime.chat_uploads = Some(uploads);
                Ok(Some(cwd))
            }
            SessionKind::Work => {
                runtime.work_skills = Some(
                    self.upload_root
                        .work_skills(id)
                        .await
                        .map_err(|_| ApiError::internal())?,
                );
                Ok(None)
            }
            SessionKind::Code => Ok(None),
        }
    }

    async fn session_trust(
        &self,
        kind: SessionKind,
        cwd: String,
    ) -> Result<FolderTrustResponse, ApiError> {
        if kind == SessionKind::Chat {
            Ok(FolderTrustResponse {
                path: cwd,
                trusted: true,
                warning: None,
            })
        } else {
            folder_trust_operation(self.home.clone(), cwd, false).await
        }
    }

    fn resolve_environment(
        &self,
        environment: Option<BTreeMap<String, String>>,
    ) -> BTreeMap<String, String> {
        self.session_environment.resolve(
            environment,
            self.reload
                .as_ref()
                .map(|reload| reload.session_environment())
                .unwrap_or_default(),
        )
    }

    async fn session(&self, id: &str) -> Result<Session, ApiError> {
        let operation = self.session_locks.lock(id).await;
        self.session_locked(id, operation).await
    }

    async fn session_locked(
        &self,
        id: &str,
        operation: Arc<SessionGuard>,
    ) -> Result<Session, ApiError> {
        if let Some(session) = self.opened_session(id).await {
            return Ok(session);
        }
        let snapshot = self.disk_snapshot(id, operation).await?.session;
        if let Some(move_info) = &snapshot.move_state
            && move_info.state == SessionMoveState::MovedOut
        {
            return Err(ApiError::session_moved(move_info.target.as_deref()));
        }
        if self.moves.is_moving(id).await {
            return Err(ApiError::new(
                ErrorCode::Conflict,
                "This session is currently being moved.",
            ));
        }
        Err(ApiError::new(
            ErrorCode::SessionNotResumed,
            "resume the session first: POST /v1/sessions/{id}/resume",
        ))
    }

    async fn disk_events(
        &self,
        id: &str,
        after: u64,
        operation: Option<Arc<SessionGuard>>,
    ) -> Result<Vec<Event>, ApiError> {
        #[cfg(test)]
        self.pauses.hit(id, "events").await;
        let store = self.store.clone();
        let id = id.to_string();
        #[cfg(test)]
        let pauses = self.pauses.clone();
        tokio::task::spawn_blocking(move || {
            // Keep the exclusion alive even if the HTTP read is cancelled.
            let _operation = operation;
            #[cfg(test)]
            tokio::runtime::Handle::current().block_on(pauses.hit(&id, "disk_io"));
            store.events_after(&id, after)
        })
        .await
        .map_err(|_| ApiError::internal())?
        .map_err(|error| CoreError::from(error).into())
    }

    async fn disk_snapshot(
        &self,
        id: &str,
        operation: Arc<SessionGuard>,
    ) -> Result<SessionReadResponse, ApiError> {
        #[cfg(test)]
        self.pauses.hit(id, "snapshot").await;
        let store = self.store.clone();
        let prices = self.metadata().2.prices;
        let id = id.to_string();
        #[cfg(test)]
        let pauses = self.pauses.clone();
        tokio::task::spawn_blocking(move || {
            let _operation = operation;
            #[cfg(test)]
            tokio::runtime::Handle::current().block_on(pauses.hit(&id, "disk_io"));
            let mut snapshot = SessionSnapshot::empty(&id);
            let events = store.events_after(&id, 0).map_err(CoreError::from)?;
            for event in &events {
                apply_event_mut(&mut snapshot, event).map_err(|_| ApiError::internal())?;
            }
            canter_core::usage::Ledger::replay(&events, &prices).fill_costs(&mut snapshot);
            if snapshot.last_event_seq == 0 {
                return Err(ApiError::new(
                    ErrorCode::SessionNotFound,
                    "session not found",
                ));
            }
            Ok(SessionReadResponse {
                event_seq: snapshot.last_event_seq,
                session: snapshot,
            })
        })
        .await
        .map_err(|_| ApiError::internal())?
    }
}

pub(crate) fn router(app: Arc<App>) -> Router {
    let auth = app.reload.as_ref().map_or_else(
        || {
            crate::model_auth::ModelAuth::new(app.home.clone())
                .expect("model authentication for app without live config")
        },
        |reload| reload.auth.clone(),
    );
    let accounts = account::router(auth, app.stopped.clone());
    router_with_accounts(app, accounts)
}

fn router_with_accounts(app: Arc<App>, accounts: Router) -> Router {
    let image_body_limit = (MAX_INPUT_IMAGE_BYTES as usize).div_ceil(3) * 4 + 2 * 1024 * 1024;
    Router::new()
        .route(routes::INFO, get(info))
        .route(
            routes::DIRECTORIES,
            get(directories::list).post(directories::create),
        )
        .route(routes::DIRECTORY_SEARCH, get(directories::search))
        .route(
            routes::GIT_BRANCHES,
            get(workspace::write::worktrees::branches),
        )
        .route(
            routes::GIT_WORKTREES,
            get(workspace::write::worktrees::list).post(workspace::write::worktrees::create),
        )
        .route(
            routes::GIT_WORKTREE_REMOVE,
            post(workspace::write::worktrees::remove),
        )
        .route(routes::DOCTOR, get(doctor::handle))
        .route(routes::BALANCE, get(balance::handle))
        .route(routes::RUNNING_TURNS, get(running_turns))
        .route(routes::FOLDER_TRUST, get(folder_trust).post(trust_folder))
        .route(routes::MCP, get(mcp))
        .route(routes::COMMAND_RULES, get(command_rules))
        .route(routes::MEMORIES, get(memories))
        .route(routes::MEMORY_DELETE, post(delete_memory))
        .route(routes::COMMAND_RULE_DELETE, post(delete_command_rule))
        .route(routes::FILE_RULE_DELETE, post(delete_file_rule))
        .route(routes::MODELS, get(models))
        .route(routes::USAGE, get(usage))
        .route(routes::SESSION_USAGE, get(session_usage))
        .route(routes::STATS, get(stats_list))
        .route(routes::SESSION_STATS, get(session_stats))
        .route(
            routes::SESSIONS,
            post(create)
                .layer(DefaultBodyLimit::max(image_body_limit))
                .get(list),
        )
        .route(routes::SESSION_SEARCH, get(search_sessions))
        .route(routes::SESSION_FILES, post(session_files::upload))
        .route(routes::WORKSPACE_SUMMARY, get(workspace::summary))
        .route(routes::WORKSPACE_DIFF, get(workspace::diff))
        .route(routes::WORKSPACE_STATUS, get(workspace::status))
        .route(routes::WORKSPACE_REVIEW, get(workspace::review))
        .route(routes::WORKSPACE_ENTRIES, get(workspace::entries))
        .route(routes::WORKSPACE_FILE, get(workspace::file))
        .route(routes::WORKSPACE_SEARCH, get(workspace::search))
        .route(routes::WORKSPACE_STAGE, post(workspace::write::stage))
        .route(routes::WORKSPACE_UNSTAGE, post(workspace::write::unstage))
        .route(routes::WORKSPACE_DISCARD, post(workspace::write::discard))
        .route(routes::WORKSPACE_COMMIT, post(workspace::write::commit))
        .route(routes::WORKSPACE_PUSH, post(workspace::write::push))
        .route(routes::WORKSPACE_UPSTREAM, get(workspace::write::upstream))
        .route(
            routes::MANAGED_CLIENT,
            get(managed::connect).delete(managed::close),
        )
        .route(routes::SESSION, get(read).patch(update).delete(close))
        .route(routes::SESSION_TRASH, post(trash))
        .route(routes::SESSION_FORK, post(fork))
        .route(routes::SESSION_MOVE_CHECK, get(session_move::check))
        .route(routes::SESSION_MOVE_PREPARE, post(session_move::prepare))
        .route(routes::SESSION_MOVE_IMPORT, post(session_move::import))
        .route(
            routes::SESSION_MOVE_IMPORT_CANCEL,
            post(session_move::import_cancel),
        )
        .route(routes::SESSION_MOVE_CONFIRM, post(session_move::confirm))
        .route(routes::SESSION_MOVE_ACTIVATE, post(session_move::activate))
        .route(routes::SESSION_MOVE_CANCEL, post(session_move::cancel))
        .route(routes::SESSION_MOVE_RECLAIM, post(session_move::reclaim))
        .route(routes::SESSION_AGENTS, get(agents))
        .route(routes::SESSION_AGENT_STOP, post(stop_agent))
        .route(routes::GOAL, get(goal).post(set_goal).delete(clear_goal))
        .route(routes::GOAL_PAUSE, post(pause_goal))
        .route(routes::GOAL_RESUME, post(resume_goal))
        .route(routes::SKILLS, get(skills))
        .route(routes::ROLES, get(roles))
        .route(routes::CONTEXT, get(context))
        .route(routes::SANDBOX, get(sandbox).post(set_sandbox))
        .route(routes::BTW, post(btw))
        .route(routes::HANDOFF, post(handoff))
        .route(routes::RESUME, post(resume))
        .route(
            routes::INPUT,
            post(input).layer(DefaultBodyLimit::max(image_body_limit)),
        )
        .route(routes::SHELL_COMMAND, post(shell_command))
        .route(routes::SHELL_BACKGROUND, post(shell_background))
        .route(routes::BACKGROUND_COMMANDS, get(background_commands))
        .route(routes::LANGUAGE_SERVERS, get(language_servers))
        .route(routes::DIAGNOSTICS, get(diagnostics))
        .route(routes::LANGUAGE_SERVER_STOP, post(language_server_stop))
        .route(routes::LANGUAGE_SERVER_RETRY, post(language_server_retry))
        .route(routes::BACKGROUND_OUTPUT, get(background_output))
        .route(routes::BACKGROUND_STOP, post(background_stop))
        .route(routes::BACKGROUND_STOP_ALL, post(background_stop_all))
        .route(routes::INTERRUPT, post(interrupt))
        .route(routes::COMPACT, post(compact))
        .route(routes::REWIND, get(rewind_list).post(rewind))
        .route(routes::REWIND_PREVIEW, post(rewind_preview))
        .route(routes::REQUEST, post(resolve))
        .route(routes::EVENTS, get(events))
        .route(
            routes::SCHEDULES,
            get(schedules::list).post(schedules::create),
        )
        .route(
            routes::SCHEDULE,
            get(schedules::read)
                .patch(schedules::update)
                .delete(schedules::delete),
        )
        .route(routes::SCHEDULE_PAUSE, post(schedules::pause))
        .route(routes::SCHEDULE_RESUME, post(schedules::resume))
        .route(routes::SCHEDULE_RUN, post(schedules::run_now))
        .route(routes::SCHEDULE_TASK_RUNS, get(schedules::task_runs))
        .route(routes::SCHEDULE_EVENTS, get(schedules::events))
        .route(routes::SCHEDULE_RUN_READ, post(schedules::read_run))
        .route(routes::SCHEDULE_RUNS_READ, post(schedules::read_all_runs))
        .route(routes::SCHEDULE_RUNS, get(schedules::runs))
        .fallback(|| async { ApiError::invalid() })
        .method_not_allowed_fallback(|| async { ApiError::invalid() })
        .with_state(app.clone())
        .merge(accounts)
        .layer(tower_http::compression::CompressionLayer::new())
        // Downloads carry the original file bytes and their exact Content-Length.
        .route(
            routes::WORKSPACE_DOWNLOAD,
            get(workspace::download)
                .fallback(|| async { ApiError::invalid() })
                .with_state(app.clone()),
        )
        .route(
            routes::SESSION_IMAGE,
            get(session_images::read)
                .fallback(|| async { ApiError::invalid() })
                .with_state(app.clone()),
        )
        // Move bundles are already gzip-compressed with an exact Content-Length.
        .route(
            routes::SESSION_MOVE_BUNDLE,
            get(session_move::bundle)
                .fallback(|| async { ApiError::invalid() })
                .with_state(app),
        )
}

async fn goal(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
) -> Result<Json<GoalResponse>, ApiError> {
    Ok(Json(app.session(&id).await?.goal().await))
}

async fn set_goal(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
    params: Result<Json<GoalSetParams>, JsonRejection>,
) -> Result<Json<GoalResponse>, ApiError> {
    let draining = app.draining.read().await;
    if *draining {
        return Err(ApiError::new(ErrorCode::Conflict, "server is stopping"));
    }
    Ok(Json(app.session(&id).await?.set_goal(body(params)?).await?))
}

async fn clear_goal(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
) -> Result<Json<GoalResponse>, ApiError> {
    Ok(Json(app.session(&id).await?.control_goal("clear").await?))
}
async fn pause_goal(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
) -> Result<Json<GoalResponse>, ApiError> {
    Ok(Json(app.session(&id).await?.control_goal("pause").await?))
}
async fn resume_goal(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
) -> Result<Json<GoalResponse>, ApiError> {
    let draining = app.draining.read().await;
    if *draining {
        return Err(ApiError::new(ErrorCode::Conflict, "server is stopping"));
    }
    Ok(Json(app.session(&id).await?.control_goal("resume").await?))
}

#[derive(Debug)]
pub(crate) struct ApiError(pub(crate) ErrorResponse, pub(crate) Option<MoveReason>);
impl ApiError {
    pub(crate) fn new(code: ErrorCode, message: &str) -> Self {
        Self(
            ErrorResponse {
                code,
                message: message.into(),
            },
            None,
        )
    }
    pub(crate) fn session_moved(target: Option<&str>) -> Self {
        Self(
            ErrorResponse {
                code: ErrorCode::Conflict,
                message: canter_core::session_move::moved_out_message(target),
            },
            Some(MoveReason::SessionMoved),
        )
    }
    fn invalid() -> Self {
        Self::new(ErrorCode::InvalidRequest, "invalid request")
    }
    fn internal() -> Self {
        Self::new(ErrorCode::Internal, "server operation failed")
    }
}
impl From<CoreError> for ApiError {
    fn from(error: CoreError) -> Self {
        let reason = (error.code == ErrorCode::Conflict
            && error.message.starts_with("This session was moved to "))
        .then_some(MoveReason::SessionMoved);
        Self(
            ErrorResponse {
                code: error.code,
                message: error.message,
            },
            reason,
        )
    }
}
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = match self.0.code {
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
        if let Some(reason) = self.1 {
            (
                status,
                Json(SessionMoveError {
                    code: self.0.code,
                    message: self.0.message,
                    reason: Some(reason),
                    available_models: Vec::new(),
                    background_commands: Vec::new(),
                }),
            )
                .into_response()
        } else {
            (status, Json(self.0)).into_response()
        }
    }
}

fn body<T>(body: Result<Json<T>, JsonRejection>) -> Result<T, ApiError> {
    body.map(|Json(value)| value)
        .map_err(|_| ApiError::invalid())
}

fn image_body<T>(body: Result<Json<T>, JsonRejection>) -> Result<T, ApiError> {
    body.map(|Json(value)| value).map_err(|error| {
        if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
            ApiError::new(ErrorCode::InvalidRequest,
                "image request body exceeds the limit: 8 MiB per image, 64 MiB combined before base64, plus 2 MiB for other fields")
        } else {
            ApiError::invalid()
        }
    })
}

// Axum's default path rejection is plain text; keep malformed URLs on the JSON error contract too.
struct ApiPath<T>(T);
impl<S, T> FromRequestParts<S> for ApiPath<T>
where
    S: Send + Sync,
    T: serde::de::DeserializeOwned + Send,
{
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        Path::<T>::from_request_parts(parts, state)
            .await
            .map(|Path(value)| Self(value))
            .map_err(|_| ApiError::invalid())
    }
}

async fn info(State(app): State<Arc<App>>) -> Result<Json<InfoResponse>, ApiError> {
    let store = app.store.clone();
    let mut sessions = tokio::task::spawn_blocking(move || store.list())
        .await
        .map_err(|_| ApiError::internal())?
        .map_err(CoreError::from)?;
    app.moves.overlay_summaries(&app, &mut sessions).await;
    Ok(Json(InfoResponse {
        instance: Some(app.instance.clone()),
        home: Some(app.session_environment.home.clone()),
        limits: Some(InfoLimits {
            upload_max_bytes: session_files::MAX_BYTES,
            download_max_bytes: Some(session_files::MAX_BYTES),
            move_bundle_max_bytes: Some(app.moves.max_bundle_bytes),
        }),
        features: Some(vec![
            "sessionMove".into(),
            "sessionMoveCode".into(),
            "sessionMoveWork".into(),
            "schedules".into(),
            "scheduleChat".into(),
            "scheduleOnce".into(),
            "schedulesInbox".into(),
            "autoReview".into(),
            "chatSessions".into(),
            "workSessions".into(),
            "sessionFiles".into(),
            "sessionImages".into(),
            "workspaceQueries".into(),
            "workspaceFile".into(),
            "workspaceDownload".into(),
            "workspaceSearch".into(),
            "workspaceGit".into(),
            "workspaceDiscardExpect".into(),
            "workspaceRemoteUrls".into(),
            "gitWorktrees".into(),
            "directoryListing".into(),
            "directoryDetails".into(),
            "directorySearch".into(),
            "directoryCreate".into(),
            "untrackedDiff".into(),
            "imageData".into(),
            "optionalSessionEnv".into(),
            "sessionSandbox".into(),
            "sessionSandboxSwitch".into(),
            "managedClients".into(),
            "accounts".into(),
            "doctor".into(),
            "balance".into(),
            "subagentSessions".into(),
            "subagentTools".into(),
            "agentRoles".into(),
            "subagentStop".into(),
            "memory".into(),
            "runningTurns".into(),
            "sessionFork".into(),
            "conditionalName".into(),
            "sessionTrash".into(),
            "sessionSearch".into(),
            "folderTrust".into(),
            "nonInteractiveInput".into(),
            "review".into(),
            "addDirectories".into(),
            "tags".into(),
            "stats".into(),
            "goals".into(),
            "lsp".into(),
        ]),
        server_version: crate::VERSION.into(),
        protocol_version: PROTOCOL_VERSION,
        sessions,
    }))
}

async fn folder_trust(
    State(app): State<Arc<App>>,
    params: Result<Query<FolderTrustParams>, QueryRejection>,
) -> Result<Json<FolderTrustResponse>, ApiError> {
    let Query(params) = params.map_err(|_| ApiError::invalid())?;
    folder_trust_operation(app.home.clone(), params.cwd, false)
        .await
        .map(Json)
}

async fn trust_folder(
    State(app): State<Arc<App>>,
    params: Result<Json<FolderTrustParams>, JsonRejection>,
) -> Result<Json<FolderTrustResponse>, ApiError> {
    let params = body(params)?;
    folder_trust_operation(app.home.clone(), params.cwd, true)
        .await
        .map(Json)
}

async fn folder_trust_operation(
    home: PathBuf,
    cwd: String,
    grant: bool,
) -> Result<FolderTrustResponse, ApiError> {
    tokio::task::spawn_blocking(move || {
        if grant {
            crate::trust::grant(&home, std::path::Path::new(&cwd))
        } else {
            crate::trust::query(&home, std::path::Path::new(&cwd))
        }
    })
    .await
    .map_err(|_| ApiError::internal())?
    .map_err(|error| {
        ApiError::new(
            ErrorCode::InvalidRequest,
            &format!("Could not access folder trust: {error}"),
        )
    })
}

async fn command_rules(
    State(app): State<Arc<App>>,
) -> Result<Json<CommandRuleListResponse>, ApiError> {
    let path = app.home.join("rules.json");
    let data = tokio::task::spawn_blocking({
        let path = path.clone();
        move || canter_tools::rules::list(&path)
    })
    .await
    .map_err(|_| ApiError::internal())?
    .map_err(|error| command_rules_error(&path, error))?;
    Ok(Json(data))
}

async fn memories(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
) -> Result<Json<MemoryListResponse>, ApiError> {
    Ok(Json(app.session(&id).await?.memories().await?))
}

async fn delete_memory(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
    params: Result<Json<MemoryDeleteParams>, JsonRejection>,
) -> Result<StatusCode, ApiError> {
    app.session(&id).await?.delete_memory(body(params)?).await?;
    Ok(StatusCode::NO_CONTENT)
}

fn command_rules_error(path: &std::path::Path, error: std::io::Error) -> ApiError {
    ApiError::new(
        ErrorCode::Internal,
        &format!(
            "Could not read or update rules at {}: {error}",
            path.display()
        ),
    )
}

async fn delete_command_rule(
    State(app): State<Arc<App>>,
    params: Result<Json<CommandRule>, JsonRejection>,
) -> Result<Json<CommandRuleDeleteResponse>, ApiError> {
    let rule = body(params)?;
    let path = app.home.join("rules.json");
    let removed = tokio::task::spawn_blocking({
        let path = path.clone();
        move || canter_tools::rules::delete(&path, &rule)
    })
    .await
    .map_err(|_| ApiError::internal())?
    .map_err(|error| command_rules_error(&path, error))?;
    Ok(Json(CommandRuleDeleteResponse {
        removed,
        message: match removed {
            0 => "The command rule no longer exists.".into(),
            1 => "Deleted 1 command rule.".into(),
            count => format!("Deleted {count} matching command rules."),
        },
    }))
}

async fn delete_file_rule(
    State(app): State<Arc<App>>,
    params: Result<Json<FileRule>, JsonRejection>,
) -> Result<Json<CommandRuleDeleteResponse>, ApiError> {
    let rule = body(params)?;
    let path = app.home.join("rules.json");
    let removed = tokio::task::spawn_blocking({
        let path = path.clone();
        move || canter_tools::rules::delete_file(&path, &rule)
    })
    .await
    .map_err(|_| ApiError::internal())?
    .map_err(|error| command_rules_error(&path, error))?;
    Ok(Json(CommandRuleDeleteResponse {
        removed,
        message: match removed {
            0 => "The file rule no longer exists.".into(),
            1 => "Deleted 1 file rule.".into(),
            count => format!("Deleted {count} matching file rules."),
        },
    }))
}

async fn models(State(app): State<Arc<App>>) -> Json<ModelListResponse> {
    if let Some(reload) = &app.reload
        && let Ok(auth) = reload.auth.get().await
    {
        reload.auth.catalog().refresh_stale(auth);
    }
    let ((default_model, _), models, options) = app.model_defaults().await;
    let catalogs = app.reload.as_ref().and_then(|reload| {
        let provider = reload.catalog_provider()?;
        reload.auth.catalog().status(&provider)
    });
    Json(ModelListResponse {
        data: models
            .iter()
            .map(|model| {
                let details = app
                    .reload
                    .as_ref()
                    .and_then(|reload| reload.auth.catalog().details(model));
                let configured = app
                    .reload
                    .as_ref()
                    .is_none_or(|reload| reload.configured_model(model));
                let missing = if configured {
                    Vec::new()
                } else {
                    details
                        .as_ref()
                        .map(|(_, missing)| missing.clone())
                        .unwrap_or_default()
                };
                canter_protocol::Model {
                    id: model.clone(),
                    model: model.clone(),
                    display_name: details
                        .as_ref()
                        .map(|(name, _)| name.clone())
                        .unwrap_or_else(|| model.clone()),
                    is_default: model == &default_model,
                    provider: options
                        .model_limits
                        .contains_key(model)
                        .then(|| model.split_once('/').expect("qualified model").0.to_owned()),
                    context_window: Some(options.limits(model).context_window),
                    supported_reasoning_efforts: Some(options.reasoning(model).supported),
                    default_reasoning_effort: Some(options.reasoning(model).default),
                    input_modalities: Some(if options.image_models.contains(model) {
                        vec!["text".into(), "image".into()]
                    } else {
                        vec!["text".into()]
                    }),
                    verified: Some(missing.is_empty()),
                    missing_capabilities: (!missing.is_empty()).then_some(missing),
                    from_catalog: Some(details.is_some()),
                }
            })
            .collect(),
        next_cursor: None,
        catalogs: catalogs.map(|status| vec![status]),
    })
}

async fn list(state: State<Arc<App>>) -> Result<Json<SessionListResponse>, ApiError> {
    Ok(Json(SessionListResponse {
        data: info(state).await?.0.sessions,
    }))
}

async fn search_sessions(
    State(app): State<Arc<App>>,
    params: Result<Query<SessionSearchParams>, QueryRejection>,
) -> Result<Json<SessionSearchResponse>, ApiError> {
    let Query(params) = params.map_err(|_| ApiError::invalid())?;
    let cancelled = CancellationToken::new();
    let _cancel_on_drop = cancelled.clone().drop_guard();
    let store = app.store.clone();
    let data =
        tokio::task::spawn_blocking(move || session_search::search(&store, &params, &cancelled))
            .await
            .map_err(|_| ApiError::internal())?
            .map_err(CoreError::from)?;
    Ok(Json(SessionSearchResponse { data }))
}

async fn agents(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
) -> Result<Json<AgentListResponse>, ApiError> {
    let operation = app.session_locks.lock(&id).await;
    if app.opened_session(&id).await.is_none() {
        app.disk_snapshot(&id, operation.clone()).await?;
    }
    let store = app.store.clone();
    let children = tokio::task::spawn_blocking(move || store.list_all())
        .await
        .map_err(|_| ApiError::internal())?
        .map_err(CoreError::from)?;
    let mut data = Vec::new();
    #[cfg(test)]
    app.pauses.hit(&id, "agents.listed").await;
    for child in children.into_iter().filter(|child| {
        child
            .parent
            .as_ref()
            .is_some_and(|parent| parent.session_id == id)
    }) {
        let snapshot = match read(State(app.clone()), ApiPath(child.id)).await {
            Ok(response) => response.0.session,
            Err(error) if error.0.code == ErrorCode::SessionNotFound => continue,
            Err(error) => return Err(error),
        };
        if let Some(agent) = AgentSummary::from_snapshot(&snapshot) {
            data.push(agent);
        }
    }
    Ok(Json(AgentListResponse { data }))
}

/// P2-179: stop a running sub-agent without waking the parent.
async fn stop_agent(
    State(app): State<Arc<App>>,
    ApiPath((id, agent_id)): ApiPath<(String, String)>,
) -> Result<Json<AgentSummary>, ApiError> {
    Ok(Json(app.stop_agent(&id, &agent_id).await?))
}

async fn running_turns(State(app): State<Arc<App>>) -> Json<RunningTurnsResponse> {
    let mut data = Vec::new();
    for session in app.opened_sessions().await {
        if let Some(work) = session.running_work().await {
            data.push(work);
        }
    }
    data.sort_by(|a, b| a.id.cmp(&b.id));
    Json(RunningTurnsResponse { data })
}

async fn ledger(app: &App, id: &str) -> Result<canter_core::usage::Ledger, ApiError> {
    let operation = app.session_locks.lock(id).await;
    let (mut events, through) = if let Some(session) = app.opened_session(id).await {
        drop(operation);
        let through = session.snapshot().await.event_seq;
        (app.disk_events(id, 0, None).await?, Some(through))
    } else {
        // An unopened session must stay unopened until the disk read completes.
        let events = app.disk_events(id, 0, Some(operation)).await?;
        (events, None)
    };
    if let Some(through) = through {
        events.retain(|event| event.seq <= through);
    }
    if events.is_empty() {
        return Err(ApiError::new(
            ErrorCode::SessionNotFound,
            "session not found",
        ));
    }
    Ok(canter_core::usage::Ledger::replay(
        &events,
        &app.metadata().2.prices,
    ))
}

async fn session_usage(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
) -> Result<Json<UsageResponse>, ApiError> {
    Ok(Json(ledger(&app, &id).await?.report))
}

async fn stats_list(
    State(app): State<Arc<App>>,
    params: Result<Query<StatsListParams>, QueryRejection>,
) -> Result<Json<StatsListResponse>, ApiError> {
    let Query(params) = params.map_err(|_| ApiError::invalid())?;
    let store = app.store.clone();
    let report = tokio::task::spawn_blocking(move || canter_core::stats::list(&store, params.all))
        .await
        .map_err(|_| ApiError::internal())?
        .map_err(CoreError::from)?;
    Ok(Json(report))
}

async fn session_stats(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
) -> Result<Json<StatsResponse>, ApiError> {
    let store = app.store.clone();
    let prices = app.metadata().2.prices;
    let report =
        tokio::task::spawn_blocking(move || canter_core::stats::report(&store, &id, &prices))
            .await
            .map_err(|_| ApiError::internal())?
            .map_err(CoreError::from)?;
    Ok(Json(report))
}

fn add_ledger(
    ledger: canter_core::usage::Ledger,
    rows: &mut BTreeMap<(String, String), UsageRow>,
    report: &mut UsageResponse,
) -> Result<(), ApiError> {
    for (timestamp, record) in ledger.records {
        let date = chrono::DateTime::from_timestamp_millis(timestamp)
            .ok_or_else(ApiError::internal)?
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d")
            .to_string();
        let model = record.model.clone().unwrap_or_default();
        let row = rows
            .entry((date.clone(), model.clone()))
            .or_insert_with(|| UsageRow {
                date: Some(date),
                model: Some(model),
                ..UsageRow::default()
            });
        row.add(&record);
        report.total.add(&record);
    }
    Ok(())
}

async fn trash_ledgers(app: &App) -> Result<Vec<(String, canter_core::usage::Ledger)>, ApiError> {
    let home = app.home.clone();
    let prices = app.metadata().2.prices;
    tokio::task::spawn_blocking(move || -> Result<_, canter_store::StoreError> {
        let root = home.join("trash");
        if !root.exists() {
            return Ok(Vec::new());
        }
        let store = Store::new(root)?;
        let mut ledgers = Vec::new();
        for session in store.list_all()? {
            let events = match store.events_after(&session.id, 0) {
                Ok(events) => events,
                Err(canter_store::StoreError::Io(error))
                    if error.kind() == std::io::ErrorKind::NotFound =>
                {
                    continue;
                }
                Err(error) => return Err(error),
            };
            if !events.is_empty() {
                ledgers.push((
                    session.id,
                    canter_core::usage::Ledger::replay(&events, &prices),
                ));
            }
        }
        Ok(ledgers)
    })
    .await
    .map_err(|_| ApiError::internal())?
    .map_err(CoreError::from)
    .map_err(ApiError::from)
}

async fn usage(State(app): State<Arc<App>>) -> Result<Json<UsageResponse>, ApiError> {
    let store = app.store.clone();
    let sessions = tokio::task::spawn_blocking(move || store.list_all())
        .await
        .map_err(|_| ApiError::internal())?
        .map_err(CoreError::from)?;
    let mut live = std::collections::HashSet::new();
    let mut rows = BTreeMap::<(String, String), UsageRow>::new();
    let mut report = UsageResponse::default();
    for session in sessions {
        let session_ledger = match ledger(&app, &session.id).await {
            Ok(ledger) => ledger,
            Err(error) if error.0.code == ErrorCode::SessionNotFound => continue,
            Err(error) => return Err(error),
        };
        live.insert(session.id);
        add_ledger(session_ledger, &mut rows, &mut report)?;
    }
    for (id, ledger) in trash_ledgers(&app).await? {
        if live.insert(id) {
            add_ledger(ledger, &mut rows, &mut report)?;
        }
    }
    let home = app.home.clone();
    let archived = tokio::task::spawn_blocking(move || cleanup::archived_rows(&home, &live))
        .await
        .map_err(|_| ApiError::internal())?
        .map_err(|_| ApiError::internal())?;
    for record in archived {
        let date = record.date.clone().unwrap_or_default();
        let model = record.model.clone().unwrap_or_default();
        let row = rows
            .entry((date.clone(), model.clone()))
            .or_insert_with(|| UsageRow {
                date: Some(date),
                model: Some(model),
                ..UsageRow::default()
            });
        row.add(&record);
        report.total.add(&record);
    }
    report.data = rows.into_values().collect();
    Ok(Json(report))
}

async fn context(
    State(app): State<Arc<App>>,
    ApiPath(SessionPath { id }): ApiPath<SessionPath>,
) -> Result<Json<ContextResponse>, ApiError> {
    Ok(Json(app.session(&id).await?.context().await))
}

async fn sandbox(
    State(app): State<Arc<App>>,
    ApiPath(SessionPath { id }): ApiPath<SessionPath>,
) -> Result<Json<SessionSandboxResponse>, ApiError> {
    Ok(Json(app.session(&id).await?.sandbox().await))
}

async fn set_sandbox(
    State(app): State<Arc<App>>,
    ApiPath(SessionPath { id }): ApiPath<SessionPath>,
    params: Result<Json<SessionSandboxParams>, JsonRejection>,
) -> Result<Json<SessionUpdateResponse>, ApiError> {
    let params = body(params)?;
    Ok(Json(app.session(&id).await?.set_sandbox(params).await?))
}

async fn skills(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
) -> Result<Json<SkillListResponse>, ApiError> {
    Ok(Json(app.session(&id).await?.skills().await))
}

async fn roles(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
) -> Result<Json<AgentRoleListResponse>, ApiError> {
    Ok(Json(app.session(&id).await?.roles().await?))
}

async fn btw(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
    params: Result<Json<SessionBtwParams>, JsonRejection>,
) -> Result<Response, ApiError> {
    let params = body(params)?;
    let draining = app.draining.read().await;
    if *draining {
        return Err(ApiError::new(ErrorCode::Conflict, "server is stopping"));
    }
    let answer = app.session(&id).await?.btw(params.question).await?;
    Ok(private_answer(answer))
}

async fn handoff(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
    params: Result<Json<SessionHandoffParams>, JsonRejection>,
) -> Result<Response, ApiError> {
    let params = body(params)?;
    let draining = app.draining.read().await;
    if *draining {
        return Err(ApiError::new(ErrorCode::Conflict, "server is stopping"));
    }
    let answer = app.session(&id).await?.handoff(params.direction).await?;
    Ok(private_answer(answer))
}

fn private_answer(mut answer: canter_core::BtwStream) -> Response {
    let stream = async_stream::stream! {
        let mut heartbeat = tokio::time::interval(Duration::from_secs(15));
        loop {
            tokio::select! {
                event = answer.recv() => match event {
                    Some(event) => {
                        let terminal = matches!(event, BtwEvent::Completed | BtwEvent::Cancelled | BtwEvent::Error { .. });
                        yield Ok::<_, Infallible>(format!("data: {}\n\n", serde_json::to_string(&event).expect("btw event")));
                        if terminal { break; }
                    }
                    None => break,
                },
                _ = heartbeat.tick() => yield Ok(": heartbeat\n\n".to_owned()),
            }
        }
    };
    (
        [
            ("content-type", "text/event-stream"),
            ("cache-control", "no-cache"),
        ],
        Body::from_stream(stream),
    )
        .into_response()
}

async fn read(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
) -> Result<Json<SessionReadResponse>, ApiError> {
    let operation = app.session_locks.lock(&id).await;
    let mut response = if let Some(session) = app.opened_session(&id).await {
        drop(operation);
        session.snapshot().await
    } else {
        app.disk_snapshot(&id, operation).await?
    };
    app.moves
        .overlay_snapshot(&app, &mut response.session)
        .await;
    Ok(Json(response))
}

async fn resume(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
    headers: HeaderMap,
    params: Result<Json<SessionResumeParams>, JsonRejection>,
) -> Result<Json<SessionResumeResponse>, ApiError> {
    let params = body(params)?;
    let owner = app.managed.owner(&headers)?;
    tokio::spawn(async move {
        let draining = app.draining.read().await;
        if *draining {
            return Err(ApiError::new(ErrorCode::Conflict, "server is stopping"));
        }
        // Opening settings and the returned snapshot belong to this resume.
        // Keep deletion from closing/moving its session halfway through.
        let operation = app.session_locks.lock(&id).await;
        if app.moves.is_moving(&id).await {
            return Err(ApiError::new(
                ErrorCode::Conflict,
                "This session is currently being moved.",
            ));
        }
        if let Some(session) = app.opened_session(&id).await {
            let snapshot = session.snapshot().await.session;
            #[cfg(test)]
            app.pauses.hit(&id, "trust").await;
            let trust = app
                .session_trust(snapshot.kind(), snapshot.settings.cwd)
                .await?;
            session
                .set_folder_trust(trust.trusted && !params.restricted_mode)
                .await?;
            session
                .set_sandbox_disabled(params.sandbox_disabled, app.metadata().2.sandbox)
                .await?;
            let response = session.resume_snapshot().await?;
            if let Some(warning) = trust.warning {
                session.opening_warning(warning).await?;
            }
            managed::claim(&app, owner.as_ref(), &id, &session).await?;
            return Ok(Json(SessionResumeResponse {
                session: response.session,
                event_seq: response.event_seq,
            }));
        }
        drop(operation);
        let config = app.configuration().await?;
        let operation = app.session_locks.lock(&id).await;
        let response = if let Some(session) = app.opened_session(&id).await {
            let snapshot = session.snapshot().await.session;
            #[cfg(test)]
            app.pauses.hit(&id, "trust").await;
            let trust = app
                .session_trust(snapshot.kind(), snapshot.settings.cwd)
                .await?;
            session
                .set_folder_trust(trust.trusted && !params.restricted_mode)
                .await?;
            session
                .set_sandbox_disabled(params.sandbox_disabled, app.metadata().2.sandbox)
                .await?;
            let response = session.resume_snapshot().await?;
            if let Some(warning) = trust.warning {
                session.opening_warning(warning).await?;
            }
            managed::claim(&app, owner.as_ref(), &id, &session).await?;
            response
        } else {
            let snapshot = app.disk_snapshot(&id, operation.clone()).await?.session;
            if let Some(move_info) = &snapshot.move_state
                && move_info.state == SessionMoveState::MovedOut
            {
                return Err(ApiError::session_moved(move_info.target.as_deref()));
            }
            if app.moves.is_moving(&id).await {
                return Err(ApiError::new(
                    ErrorCode::Conflict,
                    "This session is currently being moved.",
                ));
            }
            let kind = snapshot.kind();
            let moved_sandbox = if !params.sandbox_disabled && snapshot.moved_from.is_some() {
                let store = app.store.clone();
                let sid = id.clone();
                #[cfg(test)]
                app.moves
                    .move_in_resume_checks
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let first_after_move = tokio::task::spawn_blocking(move || {
                    session_move::is_first_resume_after_move_in(&store, &sid)
                })
                .await
                .map_err(|_| ApiError::internal())?;
                first_after_move
                    .then_some(snapshot.settings.sandbox_enabled)
                    .flatten()
            } else {
                None
            };
            #[cfg(test)]
            app.pauses.hit(&id, "trust").await;
            let trust = app.session_trust(kind, snapshot.settings.cwd).await?;
            #[cfg(test)]
            app.pauses.hit(&id, "open").await;
            let mut runtime = app.runtime(
                params.env,
                &config,
                !trust.trusted || params.restricted_mode,
                params.sandbox_disabled,
            );
            if let Some(enabled) = moved_sandbox {
                runtime.sandbox_override = Some(enabled);
            }
            app.prepare_session_files(&id, kind, &mut runtime).await?;
            let (session, reasoning_warning) = Session::open_for_resume(
                app.store.clone(),
                id.clone(),
                runtime,
                config.model.clone(),
                config.options.clone(),
            )
            .await?;
            #[cfg(test)]
            app.pauses.hit(&id, "configure").await;
            app.configure_session(&session, config.revision).await?;
            if moved_sandbox.is_none() {
                session
                    .set_sandbox_disabled(params.sandbox_disabled, config.options.sandbox)
                    .await?;
            }
            let response = session.snapshot().await;
            if let Some(message) = reasoning_warning {
                session.opening_warning(message).await?;
            }
            if let Some(warning) = trust.warning {
                session.opening_warning(warning).await?;
            }
            app.register_session(id.clone(), session.clone()).await?;
            managed::claim(&app, owner.as_ref(), &id, &session).await?;
            response
        };
        Ok(Json(SessionResumeResponse {
            session: response.session,
            event_seq: response.event_seq,
        }))
    })
    .await
    .map_err(|_| ApiError::internal())?
}

async fn fork(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
    headers: HeaderMap,
    params: Result<Json<SessionResumeParams>, JsonRejection>,
) -> Result<Json<SessionCreateResponse>, ApiError> {
    let params = body(params)?;
    let owner = app.managed.owner(&headers)?;
    tokio::spawn(async move {
        let draining = app.draining.read().await;
        if *draining {
            return Err(ApiError::new(ErrorCode::Conflict, "server is stopping"));
        }
        let operation = app.session_locks.lock(&id).await;
        let mut snapshot = if let Some(session) = app.opened_session(&id).await {
            session.fork_snapshot().await?
        } else {
            let store = app.store.clone();
            let operation = operation.clone();
            tokio::task::spawn_blocking(move || {
                let _operation = operation;
                canter_core::ForkSnapshot::read(&store, &id)
            })
            .await
            .map_err(|_| ApiError::internal())??
        };
        drop(operation);
        let config = app.configuration().await?;
        let trust = app
            .session_trust(snapshot.kind, snapshot.settings.cwd.clone())
            .await?;
        let restricted = params.restricted_mode
            || !trust.trusted
            || snapshot.settings.restricted_mode == Some(true);
        let id = crate::new_id();
        let _operation = app.session_locks.lock(&id).await;
        let mut runtime = app.runtime(params.env, &config, restricted, params.sandbox_disabled);
        if let Some(cwd) = app
            .prepare_session_files(&id, snapshot.kind, &mut runtime)
            .await?
        {
            snapshot.settings.cwd = cwd;
        }
        let (session, response) = snapshot
            .create(
                app.store.clone(),
                id.clone(),
                runtime,
                config.model.clone(),
                config.options.clone(),
            )
            .await?;
        app.configure_session(&session, config.revision).await?;
        if let Some(warning) = trust.warning {
            session.opening_warning(warning).await?;
        }
        app.register_session(id.clone(), session.clone()).await?;
        managed::claim(&app, owner.as_ref(), &id, &session).await?;
        Ok(Json(response))
    })
    .await
    .map_err(|_| ApiError::internal())?
}

async fn create(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    params: Result<Json<SessionCreateParams>, JsonRejection>,
) -> Result<Json<SessionCreateResponse>, ApiError> {
    let params = match params {
        Err(error)
            if error
                .body_text()
                .contains("session kind code, chat or work") =>
        {
            return Err(ApiError::new(
                ErrorCode::InvalidRequest,
                "Expected session kind code or chat with approvalPolicy, or work; code and work require cwd",
            ));
        }
        result => image_body(result)?,
    };
    let owner = app.managed.owner(&headers)?;
    // Registry insertion belongs to the accepted command, even if its HTTP caller disconnects.
    tokio::spawn(async move {
        let draining = app.draining.read().await;
        if *draining {
            return Err(ApiError::new(ErrorCode::Conflict, "server is stopping"));
        }
        if params.input.as_ref().is_some_and(|input| {
            input.is_empty()
                || input
                    .iter()
                    .any(|value| matches!(value, UserInput::Unknown))
        }) {
            return Err(ApiError::invalid());
        }
        let config = app.configuration().await?;
        let id = crate::new_id();
        let operation = app.session_locks.lock(&id).await;
        let (kind, cwd, approval_policy) = match params.workspace {
            CreateWorkspace::Chat {
                approval_policy, ..
            } => (SessionKind::Chat, String::new(), approval_policy),
            CreateWorkspace::Work {
                cwd,
                approval_policy,
                ..
            } => (
                SessionKind::Work,
                cwd,
                approval_policy.unwrap_or(SessionKind::Work.default_approval()),
            ),
            CreateWorkspace::Code {
                cwd,
                approval_policy,
                ..
            } => (SessionKind::Code, cwd, approval_policy),
        };
        if kind != SessionKind::Chat && !std::path::Path::new(&cwd).is_dir() {
            return Err(ApiError::new(
                ErrorCode::InvalidRequest,
                &format!("Directory does not exist: {cwd}"),
            ));
        }
        let trust = app.session_trust(kind, cwd.clone()).await?;
        let mut runtime = app.runtime(
            params.env,
            &config,
            !trust.trusted || params.restricted_mode,
            params.sandbox_disabled,
        );
        let cwd = app
            .prepare_session_files(&id, kind, &mut runtime)
            .await?
            .unwrap_or(cwd);
        let (model, default_effort) = if params.model.is_empty() {
            app.model_defaults().await.0
        } else {
            let effort = config.options.reasoning(&params.model).default;
            (params.model, effort)
        };
        let reasoning_effort = params.reasoning_effort.unwrap_or(default_effort);
        let settings = SessionSettings {
            tags: params.tags,
            additional_directories: params.additional_directories,
            plan_mode: false,
            pre_plan_approval_policy: None,
            plan_enabled: None,
            sandbox_enabled: None,
            restricted_mode: None,
            cwd,
            name: params.name,
            model,
            approval_policy,
            reasoning_effort,
        };
        app.validate_model(&settings.model)?;
        #[cfg(test)]
        app.pauses.hit(&id, "create").await;
        let (session, mut response) = Session::create(
            app.store.clone(),
            id.clone(),
            settings,
            runtime,
            config.model.clone(),
            config.options.clone(),
        )
        .await?;
        #[cfg(test)]
        app.pauses.hit(&id, "configure").await;
        app.configure_session(&session, config.revision).await?;
        app.register_session(id.clone(), session.clone()).await?;
        managed::claim(&app, owner.as_ref(), &id, &session).await?;
        drop(operation);
        drop(config);
        if let Some(input) = params.input {
            session
                .input(SessionInputParams {
                    from_suggestion: false,
                    non_interactive: false,
                    approval_policy: None,
                    review: None,
                    input,
                    mode: InputMode::Queue,
                    client_name: params.client_name,
                })
                .await?;
            let snapshot = session.snapshot().await;
            response = SessionCreateResponse {
                session: snapshot.session,
                event_seq: snapshot.event_seq,
            };
        }
        // Append after the returned cursor so the opening client sees the warning.
        if let Some(warning) = trust.warning {
            session.opening_warning(warning).await?;
        }
        Ok(Json(response))
    })
    .await
    .map_err(|_| ApiError::internal())?
}

async fn input(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
    params: Result<Json<SessionInputParams>, JsonRejection>,
) -> Result<Json<SessionInputResponse>, ApiError> {
    let params = image_body(params)?;
    let draining = app.draining.read().await;
    if *draining {
        return Err(ApiError::new(ErrorCode::Conflict, "server is stopping"));
    }
    Ok(Json(app.session(&id).await?.input(params).await?))
}

async fn shell_command(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
    params: Result<Json<SessionShellCommandParams>, JsonRejection>,
) -> Result<Json<SessionShellCommandResponse>, ApiError> {
    let params = body(params)?;
    let draining = app.draining.read().await;
    if *draining {
        return Err(ApiError::new(ErrorCode::Conflict, "server is stopping"));
    }
    Ok(Json(app.session(&id).await?.shell_command(params).await?))
}

async fn shell_background(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
    params: Result<Json<ShellBackgroundParams>, JsonRejection>,
) -> Result<Json<ShellBackgroundResponse>, ApiError> {
    Ok(Json(
        app.session(&id)
            .await?
            .shell_background(body(params)?)
            .await?,
    ))
}
async fn background_commands(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
) -> Result<Json<BackgroundCommandListResponse>, ApiError> {
    Ok(Json(app.session(&id).await?.background_commands().await?))
}
async fn language_servers(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
) -> Result<Json<LanguageServerListResponse>, ApiError> {
    Ok(Json(app.session(&id).await?.language_servers().await?))
}
async fn diagnostics(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
) -> Result<Json<DiagnosticListResponse>, ApiError> {
    Ok(Json(app.session(&id).await?.diagnostics().await))
}
async fn language_server_stop(
    State(app): State<Arc<App>>,
    ApiPath((id, server_id)): ApiPath<(String, String)>,
) -> Result<Json<LanguageServerListResponse>, ApiError> {
    Ok(Json(
        app.session(&id)
            .await?
            .stop_language_server(server_id)
            .await?,
    ))
}
async fn language_server_retry(
    State(app): State<Arc<App>>,
    ApiPath((id, server_id)): ApiPath<(String, String)>,
) -> Result<Json<LanguageServerListResponse>, ApiError> {
    Ok(Json(
        app.session(&id)
            .await?
            .retry_language_server(server_id)
            .await?,
    ))
}
async fn background_output(
    State(app): State<Arc<App>>,
    ApiPath((id, command_id)): ApiPath<(String, u64)>,
) -> Result<Json<BackgroundCommandOutput>, ApiError> {
    Ok(Json(
        app.session(&id)
            .await?
            .background_output(command_id)
            .await?,
    ))
}
async fn background_stop(
    State(app): State<Arc<App>>,
    ApiPath((id, command_id)): ApiPath<(String, u64)>,
) -> Result<Json<BackgroundCommandListResponse>, ApiError> {
    Ok(Json(
        app.session(&id)
            .await?
            .stop_background(Some(command_id))
            .await?,
    ))
}
async fn background_stop_all(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
) -> Result<Json<BackgroundCommandListResponse>, ApiError> {
    Ok(Json(app.session(&id).await?.stop_background(None).await?))
}

async fn resolve(
    State(app): State<Arc<App>>,
    ApiPath((id, rid)): ApiPath<(String, String)>,
    params: Result<Json<RequestResolveParams>, JsonRejection>,
) -> Result<Json<RequestResolveResponse>, ApiError> {
    let params = body(params)?;
    Ok(Json(app.session(&id).await?.resolve(&rid, params).await?))
}

async fn interrupt(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
    params: Result<Json<SessionInterruptParams>, JsonRejection>,
) -> Result<Json<SessionInterruptResponse>, ApiError> {
    Ok(Json(
        app.session(&id).await?.interrupt(body(params)?).await?,
    ))
}

async fn compact(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
    params: Result<Option<Json<SessionCompactParams>>, JsonRejection>,
) -> Result<Json<SessionCompactResponse>, ApiError> {
    params.map_err(|_| ApiError::invalid())?;
    let draining = app.draining.read().await;
    if *draining {
        return Err(ApiError::new(ErrorCode::Conflict, "server is stopping"));
    }
    Ok(Json(app.session(&id).await?.compact().await?))
}

async fn update(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
    params: Result<Json<SessionUpdateParams>, JsonRejection>,
) -> Result<Json<SessionUpdateResponse>, ApiError> {
    let params = body(params)?;
    // Persist an accepted choice even if its HTTP caller disconnects during the update.
    tokio::spawn(async move {
        let draining = app.draining.read().await;
        if *draining {
            return Err(ApiError::new(ErrorCode::Conflict, "server is stopping"));
        }
        let session = app.session(&id).await?;
        let changes_selection = params.model.is_some() || params.reasoning_effort.is_some();
        let mut selection = match &app.reload {
            Some(reload) if changes_selection => Some(reload.last_model.lock().await),
            _ => None,
        };
        if let Some(model) = &params.model {
            app.validate_model(model)?;
        }
        let before = if params.remember_selection && selection.is_some() {
            Some(session.snapshot().await.session)
        } else {
            None
        };
        let response = session.update(params).await?;
        if let (Some(selection), Some(before)) = (&mut selection, before)
            && before.parent.is_none()
        {
            let after = session.snapshot().await.session.settings;
            if (before.settings.model, before.settings.reasoning_effort)
                != (after.model.clone(), after.reasoning_effort)
            {
                selection
                    .remember(&app.home, app.metadata().0, &after)
                    .await;
            }
        }
        Ok(Json(response))
    })
    .await
    .map_err(|_| ApiError::internal())?
}

async fn close(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
    params: Result<Option<Json<SessionCloseParams>>, JsonRejection>,
) -> Result<Json<SessionCloseResponse>, ApiError> {
    params.map_err(|_| ApiError::invalid())?;
    tokio::spawn(async move {
        let session = app.session(&id).await?;
        app.close_session(id, session).await.map(Json)
    })
    .await
    .map_err(|_| ApiError::internal())?
}

impl App {
    async fn close_session(
        &self,
        id: String,
        session: Session,
    ) -> Result<SessionCloseResponse, ApiError> {
        let response = session.close().await;
        if response.is_err() {
            // A final journal append can fail before Core releases its writer; a second close releases it.
            let _ = session.close().await;
        }
        #[cfg(test)]
        self.pauses.hit(&id, "close_remove").await;
        let _operation = self.session_locks.lock(&id).await;
        let mut sessions = self.sessions.lock().await;
        if sessions
            .get(&id)
            .is_some_and(|current| current.same_instance(&session))
        {
            sessions.remove(&id);
        }
        self.registry_changed.notify_waiters();
        Ok(response?)
    }
}

async fn trash(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
) -> Result<StatusCode, ApiError> {
    // Finish the accepted command even if the HTTP caller disconnects.
    tokio::spawn(async move {
        let draining = app.draining.read().await;
        if *draining {
            return Err(ApiError::new(ErrorCode::Conflict, "server is stopping"));
        }
        let operation = app.session_locks.lock(&id).await;
        if app.moves.is_moving(&id).await {
            return Err(ApiError::new(
                ErrorCode::Conflict,
                "Cannot delete this session while it is being moved.",
            ));
        }
        let family = agent_sessions::Family::lock(&app, &id, operation.clone()).await?;
        if family.len() > 1 {
            family.trash(&app).await?;
            return Ok(StatusCode::NO_CONTENT);
        }
        let source = app.store.session_dir(&id).map_err(CoreError::from)?;
        let session = app.opened_session(&id).await;
        if session.is_none() {
            app.disk_snapshot(&id, operation.clone()).await?;
        }
        let trash = app.home.join("trash");
        let target = trash.join(&id);
        #[cfg(test)]
        app.pauses.hit(&id, "trash_prepare").await;
        let target = tokio::task::spawn_blocking(move || -> Result<PathBuf, ApiError> {
            use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
            match std::fs::symlink_metadata(&target) {
                Ok(_) => return Err(ApiError::new(ErrorCode::Conflict, "The trash destination already exists; move or remove it manually before deleting this session.")),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {},
                Err(_) => return Err(ApiError::internal()),
            }
            std::fs::DirBuilder::new().mode(0o700).recursive(true).create(&trash)
                .map_err(|_| ApiError::internal())?;
            std::fs::set_permissions(&trash, std::fs::Permissions::from_mode(0o700))
                .map_err(|_| ApiError::internal())?;
            Ok(target)
        }).await.map_err(|_| ApiError::internal())??;
        if let Some(session) = session {
            #[cfg(test)]
            app.pauses.hit(&id, "trash_close").await;
            session.close_for_trash().await?;
        }
        app.sessions.lock().await.remove(&id);
        #[cfg(test)]
        app.pauses.hit(&id, "trash_move").await;
        tokio::task::spawn_blocking(move || -> Result<(), CoreError> {
            std::fs::rename(source, target).map_err(|error| canter_store::StoreError::from(error).into())
        }).await.map_err(|_| ApiError::internal())??;
        app.registry_changed.notify_waiters();
        Ok(StatusCode::NO_CONTENT)
    }).await.map_err(|_| ApiError::internal())?
}

struct EventReader {
    app: Arc<App>,
    id: String,
    cursor: u64,
    pending: VecDeque<Event>,
    subscription: Option<Subscription>,
    _client: Option<canter_core::ClientConnection>,
    observe: bool,
}

impl EventReader {
    async fn new(app: Arc<App>, id: String, cursor: u64, observe: bool) -> Result<Self, ApiError> {
        let operation = app.session_locks.lock(&id).await;
        let (pending, subscription, client) = if let Some(session) = app.opened_session(&id).await {
            // Attach under the per-session lock, so trash cannot move a session
            // between catch-up and registering this external client.
            #[cfg(test)]
            app.pauses.hit(&id, "subscribe").await;
            let subscription = session.subscribe(cursor).await?;
            (
                VecDeque::new(),
                Some(subscription),
                if observe {
                    None
                } else {
                    session.attach_client().await
                },
            )
        } else {
            let events = app.disk_events(&id, 0, Some(operation.clone())).await?;
            let last = events
                .last()
                .ok_or_else(|| ApiError::new(ErrorCode::SessionNotFound, "session not found"))?
                .seq;
            if cursor > last {
                return Err(ApiError::invalid());
            }
            (
                events
                    .into_iter()
                    .filter(|event| event.seq > cursor)
                    .collect(),
                None,
                None,
            )
        };
        drop(operation);
        Ok(Self {
            app,
            id,
            cursor,
            pending,
            subscription,
            _client: client,
            observe,
        })
    }

    async fn recv(&mut self) -> Result<Option<Event>, ApiError> {
        loop {
            if let Some(event) = self.pending.pop_front() {
                self.cursor = event.seq;
                return Ok(Some(event));
            }
            if let Some(subscription) = self.subscription.as_mut() {
                return subscription.recv().await.map_err(Into::into);
            }
            let changed = self.app.registry_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            // Resume cannot start this session's writer mid-read.
            let operation = self.app.session_locks.lock(&self.id).await;
            if let Some(session) = self.app.opened_session(&self.id).await {
                #[cfg(test)]
                self.app.pauses.hit(&self.id, "subscribe").await;
                self.subscription = Some(session.subscribe(self.cursor).await?);
                if !self.observe {
                    self._client = session.attach_client().await;
                }
                drop(operation);
            } else {
                self.pending = self
                    .app
                    .disk_events(&self.id, self.cursor, Some(operation.clone()))
                    .await?
                    .into();
                drop(operation);
            }
            if self.subscription.is_none() && self.pending.is_empty() {
                changed.await;
            }
        }
    }
}

async fn events(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    params: Result<Query<EventsParams>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(params) = params.map_err(|_| ApiError::invalid())?;
    let last = headers
        .get("last-event-id")
        .map(|value| value.to_str())
        .transpose()
        .map_err(|_| ApiError::invalid())?;
    let after = resume_after(params.after, last).map_err(|error| ApiError(error, None))?;
    let mut subscription =
        EventReader::new(app.clone(), params.session, after, params.observe).await?;
    let stream = async_stream::stream! {
        let mut heartbeat = tokio::time::interval(Duration::from_secs(15));
        heartbeat.tick().await;
        loop {
            // Keep one receive alive across heartbeats, including its disk catch-up or registry wait.
            let next = subscription.recv();
            tokio::pin!(next);
            loop {
                tokio::select! {
                    biased;
                    _ = app.stopped.cancelled() => return,
                    event = &mut next => {
                        match event {
                            Ok(Some(event)) => match sse_frame(&event) {
                                Ok(frame) => yield Ok::<_, Infallible>(frame),
                                Err(_) => return,
                            },
                            _ => return,
                        }
                        break;
                    }
                    _ = heartbeat.tick() => yield Ok(": heartbeat\n\n".to_string()),
                }
            }
        }
    };
    Ok((
        [
            ("content-type", "text/event-stream"),
            ("cache-control", "no-cache"),
        ],
        Body::from_stream(stream),
    )
        .into_response())
}

async fn mcp(State(app): State<Arc<App>>) -> Json<McpListResponse> {
    Json(McpListResponse {
        data: if let Some(reload) = &app.reload {
            reload.mcp_status()
        } else {
            app.mcp.status()
        },
    })
}

async fn rewind_list(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
) -> Result<Json<RewindListResponse>, ApiError> {
    Ok(Json(app.session(&id).await?.rewind_list().await?))
}

async fn rewind_preview(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
    params: Result<Json<SessionRewindParams>, JsonRejection>,
) -> Result<Json<RewindPreviewResponse>, ApiError> {
    Ok(Json(
        app.session(&id)
            .await?
            .rewind_preview(body(params)?)
            .await?,
    ))
}

async fn rewind(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
    params: Result<Json<SessionRewindParams>, JsonRejection>,
) -> Result<Json<SessionRewindResponse>, ApiError> {
    let params = body(params)?;
    tokio::spawn(async move {
        let draining = app.draining.read().await;
        if *draining {
            return Err(ApiError::new(ErrorCode::Conflict, "server is stopping"));
        }
        let operation = app.session_locks.lock(&id).await;
        if app.opened_session(&id).await.is_none() {
            let snapshot = app.disk_snapshot(&id, operation.clone()).await?.session;
            if let Some(move_info) = &snapshot.move_state
                && move_info.state == SessionMoveState::MovedOut
            {
                return Err(ApiError::session_moved(move_info.target.as_deref()));
            }
        }
        let family = agent_sessions::Family::lock(&app, &id, operation).await?;
        Ok(Json(family.rewind(&app, params).await?))
    })
    .await
    .map_err(|_| ApiError::internal())?
}
