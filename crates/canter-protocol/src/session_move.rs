//! Moving a session between two canter servers via a client-relayed bundle.
use crate::{BackgroundCommand, ErrorCode, Event, SessionKind, SessionSnapshot};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// Live or durable outbound move status on a session snapshot or summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub enum SessionMoveState {
    Moving,
    MovedOut,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct SessionMove {
    pub state: SessionMoveState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub target: Option<String>,
}

/// Machine-readable reason codes for session move prechecks, errors, and read-only refusals.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub enum MoveReason {
    Busy,
    PendingRequest,
    BackgroundCommands,
    SubagentsRunning,
    KindNotSupported,
    GitUnsupported,
    GitBaseMissing,
    WorkspaceChanged,
    DirectoryConfirmationRequired,
    TooLarge,
    ModelUnavailable,
    CapabilityMissing,
    SessionMoved,
    SessionExists,
    HistoryDiverged,
    SubagentSession,
    InvalidBundle,
    MoveNotFound,
    #[serde(other)]
    Unknown,
}

/// GET /v1/sessions/{id}/move/check. Cheap readiness check without packing the bundle.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct SessionMoveCheckResponse {
    pub eligible: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub required_capability: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub reason: Option<MoveReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional = nullable)]
    pub background_commands: Vec<BackgroundCommand>,
}

/// POST /v1/sessions/{id}/move/prepare.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct SessionMovePrepareParams {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[ts(optional = nullable)]
    pub include_git_history: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub target: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct SessionMovePrepareResponse {
    pub move_id: String,
    #[ts(type = "number")]
    pub size_bytes: u64,
    #[ts(type = "number")]
    pub last_event_seq: u64,
    /// Unix time in milliseconds when this prepared bundle expires if unconfirmed.
    #[ts(type = "number")]
    pub expires_at: i64,
}

/// Query parameters for POST /v1/sessions/move/import.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct SessionMoveImportParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub model: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub enum WorkLocalChange {
    Added,
    Modified,
    Deleted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub enum WorkIncomingChange {
    Unchanged,
    /// The source has a new or modified entry.
    Modified,
    Deleted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct WorkConflictDetail {
    pub local: WorkLocalChange,
    pub incoming: WorkIncomingChange,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct SessionMoveImportResponse {
    pub import_id: String,
    pub session_id: String,
    pub kind: SessionKind,
    pub model: String,
    pub move_back: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional = nullable)]
    pub work_conflicts: Vec<String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    #[ts(optional = nullable)]
    pub work_conflict_details: std::collections::BTreeMap<String, WorkConflictDetail>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub workspace_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub workspace_action: Option<MoveReason>,
    /// Unix time in milliseconds when this staged import expires if not activated.
    #[ts(type = "number")]
    pub expires_at: i64,
}

/// POST /v1/sessions/{id}/move/confirm.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct SessionMoveConfirmParams {
    pub move_id: String,
    pub target: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct SessionMoveConfirmResponse {
    #[ts(type = "number")]
    pub event_seq: u64,
    pub target: String,
    /// Events committed on the source after the packed bundle (e.g. `session.movedOut` and `closed`),
    /// forwarded to target activation so move-back preserves already-emitted event sequence numbers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional = nullable)]
    pub tail_events: Vec<Event>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub enum WorkConflictChoice {
    KeepLocal,
    UseIncoming,
}

/// POST /v1/sessions/{id}/move/activate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct SessionMoveActivateParams {
    pub import_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub accepted_directory: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub existing_clone: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[ts(optional = nullable)]
    pub new_worktree: bool,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    #[ts(optional = nullable)]
    pub work_choices: std::collections::BTreeMap<String, WorkConflictChoice>,
    pub from: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub to: Option<String>,
    /// Required source confirmation tail events returned by `confirm`, appended verbatim before `session.movedIn`.
    pub tail_events: Vec<Event>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct SessionMoveActivateResponse {
    pub session: SessionSnapshot,
    #[ts(type = "number")]
    pub event_seq: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional = nullable)]
    pub warnings: Vec<String>,
}

/// POST /v1/sessions/{id}/move/cancel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct SessionMoveCancelParams {
    pub move_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
pub struct SessionMoveCancelResponse {}

/// POST /v1/sessions/{id}/move/reclaim.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct SessionMoveReclaimParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub move_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct SessionMoveReclaimResponse {
    #[ts(type = "number")]
    pub event_seq: u64,
}

/// Structured error body for session move endpoints and moved-out session refusals.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct SessionMoveError {
    pub code: ErrorCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub reason: Option<MoveReason>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional = nullable)]
    pub available_models: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional = nullable)]
    pub background_commands: Vec<BackgroundCommand>,
}
