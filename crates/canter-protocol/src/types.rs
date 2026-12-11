use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub enum PermissionMode {
    AlwaysAsk,
    AskForExecution,
    AutoReview,
    AllowAll,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    Starting,
    Idle,
    Working,
    WaitingApproval,
    Error,
    Closed,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub enum SessionCloseReason {
    ClientRequest,
    ServerShutdown,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    None,
    Low,
    Medium,
    #[default]
    High,
    Xhigh,
    Max,
    #[serde(other)]
    Unknown,
}

impl ReasoningEffort {
    pub const LEGACY: [Self; 4] = [Self::None, Self::Low, Self::High, Self::Max];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
            Self::Unknown => "unknown",
        }
    }
}

/// Immutable session kind. Older records and unfamiliar display values use code.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "lowercase")]
pub enum SessionKind {
    Chat,
    Work,
    #[default]
    #[serde(other)]
    Code,
}

impl SessionKind {
    pub fn default_approval(self) -> PermissionMode {
        match self {
            Self::Work => PermissionMode::AutoReview,
            Self::Code | Self::Chat => PermissionMode::AlwaysAsk,
        }
    }
}

/// Public settings. Environment variables never belong here.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct SessionSettings {
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    #[ts(optional = nullable)]
    pub tags: std::collections::BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional = nullable)]
    pub additional_directories: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    #[ts(optional = nullable)]
    pub plan_mode: bool,
    /// Permission mode to restore when the user leaves planning without a selection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub pre_plan_approval_policy: Option<PermissionMode>,
    /// Effective tool switch, frozen when the server opens this session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub plan_enabled: Option<bool>,
    /// Whether this session's model commands run in the sandbox, as the server
    /// opened it; absent from servers that do not report it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub sandbox_enabled: Option<bool>,
    /// Effective folder restriction, determined by the server on open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub restricted_mode: Option<bool>,
    #[serde(default)]
    pub cwd: String,
    pub name: Option<String>,
    pub model: String,
    #[serde(default)]
    #[ts(optional = nullable)]
    pub reasoning_effort: ReasoningEffort,
    pub approval_policy: PermissionMode,
}

pub(crate) fn is_false(value: &bool) -> bool {
    !value
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct SessionSnapshot {
    /// Older servers omit this field. New snapshots always include the session kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub kind: Option<SessionKind>,
    /// Live-only next-turn sandbox state; never restored from stored events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub sandbox_pending: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub parent: Option<SessionParent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub schedule: Option<crate::SessionSchedule>,
    #[serde(rename = "move", default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub move_state: Option<crate::SessionMove>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub moved_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub agent: Option<AgentState>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional = nullable)]
    pub language_servers: Vec<crate::LanguageServer>,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub goal: Option<SessionGoal>,
    pub settings: SessionSettings,
    pub status: SessionStatus,
    /// Why the session is closed; absent for open sessions and legacy data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub close_reason: Option<SessionCloseReason>,
    /// Unix time in milliseconds; zero until the first event is applied.
    #[ts(type = "number")]
    pub created_at: i64,
    #[ts(type = "number")]
    pub updated_at: i64,
    pub turns: Vec<Turn>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional = nullable)]
    pub background_commands: Vec<BackgroundCommand>,
    pub pending_requests: Vec<PendingRequest>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional = nullable)]
    pub agent_requests: Vec<AgentRequest>,
    /// User feedback from declined approvals, keyed by tool item ID.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    #[ts(optional = nullable)]
    pub approval_feedback: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub queued_inputs: Vec<QueuedInput>,
    pub token_usage: Option<TokenUsage>,
    pub error: Option<ErrorInfo>,
    #[ts(type = "number")]
    pub last_event_seq: u64,
}

impl SessionSnapshot {
    pub fn kind(&self) -> SessionKind {
        self.kind.unwrap_or_default()
    }

    /// Empty replay state. The first durable event supplies public settings.
    pub fn empty(id: impl Into<String>) -> Self {
        Self {
            kind: Some(SessionKind::Code),
            sandbox_pending: None,
            parent: None,
            schedule: None,
            move_state: None,
            moved_from: None,
            agent: None,
            language_servers: Vec::new(),
            id: id.into(),
            goal: None,
            settings: SessionSettings {
                tags: Default::default(),
                additional_directories: Vec::new(),
                plan_mode: false,
                pre_plan_approval_policy: None,
                plan_enabled: None,
                sandbox_enabled: None,
                restricted_mode: None,
                cwd: String::new(),
                name: None,
                model: String::new(),
                reasoning_effort: ReasoningEffort::default(),
                approval_policy: PermissionMode::AlwaysAsk,
            },
            status: SessionStatus::Starting,
            close_reason: None,
            created_at: 0,
            updated_at: 0,
            turns: Vec::new(),
            background_commands: Vec::new(),
            pending_requests: Vec::new(),
            agent_requests: Vec::new(),
            approval_feedback: Default::default(),
            queued_inputs: Vec::new(),
            token_usage: None,
            error: None,
            last_event_seq: 0,
        }
    }

    pub fn summary(&self) -> SessionSummary {
        SessionSummary {
            kind: self.kind(),
            parent: self.parent.clone(),
            schedule: self.schedule.clone(),
            move_state: self.move_state.clone(),
            moved_from: self.moved_from.clone(),
            agent_status: self.agent.as_ref().map(|agent| agent.status),
            id: self.id.clone(),
            cwd: self.settings.cwd.clone(),
            name: self.settings.name.clone(),
            status: self.status,
            updated_at: self.updated_at,
            last_event_seq: self.last_event_seq,
        }
    }

    pub fn requests(&self) -> impl Iterator<Item = &PendingRequest> {
        self.pending_requests.iter().chain(
            self.agent_requests
                .iter()
                .map(|forwarded| &forwarded.request),
        )
    }

    pub fn request_session(&self, request_id: &str) -> &str {
        self.agent_requests
            .iter()
            .find(|forwarded| forwarded.request.id == request_id)
            .map_or(self.id.as_str(), |forwarded| forwarded.agent_id.as_str())
    }

    /// The latest successful replacement, including an explicitly empty plan.
    /// Deriving it from retained turns also handles conversation rewinds.
    pub fn current_plan(&self) -> Option<&[PlanStep]> {
        self.turns
            .iter()
            .rev()
            .flat_map(|turn| turn.items.iter().rev())
            .find_map(|item| match item {
                Item::Plan {
                    plan,
                    status: ItemStatus::Completed,
                    ..
                } => Some(plan.as_slice()),
                _ => None,
            })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct SessionGoal {
    pub id: String,
    pub objective: String,
    pub status: GoalStatus,
    pub budget_usd: f64,
    pub cost: UsageCost,
    #[ts(type = "number")]
    pub created_at: i64,
    #[ts(type = "number")]
    pub updated_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub enum GoalStatus {
    Active,
    Paused,
    Complete,
    Blocked,
    BudgetLimited,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct SessionSummary {
    #[serde(default)]
    pub kind: SessionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub agent_status: Option<AgentStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub parent: Option<SessionParent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub schedule: Option<crate::SessionSchedule>,
    #[serde(rename = "move", default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub move_state: Option<crate::SessionMove>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub moved_from: Option<String>,
    pub id: String,
    #[serde(default)]
    pub cwd: String,
    pub name: Option<String>,
    pub status: SessionStatus,
    #[ts(type = "number")]
    pub updated_at: i64,
    #[ts(type = "number")]
    pub last_event_seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct SessionParent {
    #[serde(default)]
    pub agent_type: AgentType,
    pub session_id: String,
    pub turn_id: String,
    pub task: String,
    /// P2-255: how deep `spawn_agent` asked the child to look; absent for
    /// children spawned before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub depth: Option<AgentDepth>,
}

/// P2-255: `spawn_agent`'s `depth`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub enum AgentDepth {
    Quick,
    Medium,
    Thorough,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(from = "String", into = "String")]
#[schemars(with = "String")]
#[ts(as = "String")]
pub enum AgentType {
    Explorer,
    #[default]
    General,
    Unknown,
    Custom(String),
}

impl AgentType {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Explorer => "explorer",
            Self::General => "general",
            Self::Unknown => "unknown",
            Self::Custom(name) => name,
        }
    }
}

impl From<String> for AgentType {
    fn from(name: String) -> Self {
        match name.as_str() {
            "explorer" => Self::Explorer,
            "general" => Self::General,
            "unknown" => Self::Unknown,
            _ => Self::Custom(name),
        }
    }
}

impl From<AgentType> for String {
    fn from(kind: AgentType) -> Self {
        kind.as_str().to_owned()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct AgentRole {
    pub name: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub effort: Option<ReasoningEffort>,
    pub read_only: bool,
    pub built_in: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct AgentRoleListResponse {
    pub data: Vec<AgentRole>,
    pub directory: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub enum AgentStatus {
    Running,
    Completed,
    Failed,
    Closed,
    Interrupted,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct AgentState {
    pub status: AgentStatus,
    pub result: Option<String>,
    /// P2-179: the user stopped the latest agent turn (`agent.stopped`);
    /// cleared when another agent turn starts.
    #[serde(default, skip_serializing_if = "is_false")]
    #[ts(optional = nullable)]
    pub stopped_by_user: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct AgentSummary {
    pub id: String,
    pub task: String,
    pub status: AgentStatus,
    pub result: Option<String>,
    #[ts(type = "number")]
    pub created_at: i64,
    #[ts(type = "number")]
    pub updated_at: i64,
    /// P2-179 fields; absent from older servers.
    #[serde(default)]
    #[ts(optional = nullable)]
    pub name: String,
    #[serde(default)]
    #[ts(optional = nullable)]
    pub agent_type: AgentType,
    #[serde(default, skip_serializing_if = "is_false")]
    #[ts(optional = nullable)]
    pub stopped_by_user: bool,
    /// Unix ms when the latest agent turn started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub started_at: Option<i64>,
    /// How long the latest agent turn took; absent while it runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub duration_ms: Option<u64>,
    /// P2-255: the child's `SessionParent.depth`; absent from older
    /// servers and for children spawned before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub depth: Option<AgentDepth>,
}

impl AgentSummary {
    /// A child session's list entry; `None` for a session without a parent.
    pub fn from_snapshot(snapshot: &SessionSnapshot) -> Option<Self> {
        let (parent, agent) = (snapshot.parent.as_ref()?, snapshot.agent.as_ref()?);
        let turn = snapshot
            .turns
            .iter()
            .rev()
            .find(|turn| is_agent_turn(&turn.client_name));
        Some(Self {
            id: snapshot.id.clone(),
            task: parent.task.clone(),
            status: agent.status,
            result: agent.result.clone(),
            created_at: snapshot.created_at,
            updated_at: snapshot.updated_at,
            name: snapshot
                .settings
                .name
                .clone()
                .unwrap_or_else(|| snapshot.id.clone()),
            agent_type: parent.agent_type.clone(),
            stopped_by_user: agent.stopped_by_user,
            started_at: turn
                .and_then(|turn| turn.started_at)
                .map(|seconds| seconds.saturating_mul(1000)),
            duration_ms: turn
                .filter(|turn| turn.status != TurnStatus::InProgress)
                .and_then(|turn| turn.duration_ms),
            depth: parent.depth,
        })
    }
}

/// Turns that make up a sub-agent's work, as opposed to compaction, `!`
/// commands and rewinds.
pub fn is_agent_turn(client_name: &str) -> bool {
    !matches!(client_name, "rewind" | "compact" | "userShell")
}

/// P2-179: a sub-agent named on a `collabAgentToolCall` card or a
/// `backgroundEvent` that delivered its result, as last known.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct CollabAgent {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub agent_type: AgentType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub status: Option<AgentStatus>,
    /// The final reply as given to the model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub result: Option<String>,
}

/// The four sub-agent tools; names follow Codex's `CollabAgentTool`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub enum CollabAgentTool {
    SpawnAgent,
    Wait,
    SendInput,
    CloseAgent,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct AgentListResponse {
    pub data: Vec<AgentSummary>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub enum TurnStatus {
    InProgress,
    Completed,
    Interrupted,
    Failed,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct Turn {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub review: Option<String>,
    pub id: String,
    pub items: Vec<Item>,
    pub status: TurnStatus,
    pub error: Option<ErrorInfo>,
    pub input: Vec<UserInput>,
    pub client_name: String,
    pub usage: Option<TokenUsage>,
    /// Unix seconds of `turn.started`. The reducer fills the three times from
    /// event timestamps; absent means unknown (old data).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub started_at: Option<i64>,
    /// Unix seconds of `turn.completed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub completed_at: Option<i64>,
    /// Time worked so far: up to the latest event while the turn runs, the
    /// whole turn once it has ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub duration_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct QueuedInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub review: Option<String>,
    pub id: String,
    pub input: Vec<UserInput>,
    pub client_name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum UserInput {
    Skill {
        name: String,
    },
    Text {
        text: String,
    },
    /// Input only: a base64 data URL; HTTP image fetching is not supported.
    Image {
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        name: Option<String>,
    },
    /// On input, a path on the server machine. In events, a session copy filename.
    LocalImage {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        name: Option<String>,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub enum ItemStatus {
    Interrupted,
    Blocked,
    InProgress,
    Completed,
    Failed,
    Declined,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub enum PlanStepStatus {
    Pending,
    InProgress,
    Completed,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct PlanStep {
    pub step: String,
    pub status: PlanStepStatus,
}

/// A search result shared by all search providers. Dates are RFC 3339 when known.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct WebSearchResult {
    pub title: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub date: Option<String>,
    pub summary: String,
}

/// One syntax-structure match; line and column are one-based.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct AstGrepMatch {
    pub path: String,
    pub line: u32,
    pub column: u32,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Item {
    WorkspaceChanges {
        id: String,
        created: Vec<String>,
        modified: Vec<String>,
        deleted: Vec<String>,
        complete: bool,
    },
    HookContext {
        id: String,
        event: String,
        #[ts(type = "number")]
        char_count: u64,
    },
    Diagnostics {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        source_item_id: Option<String>,
        status: crate::DiagnosticStatus,
        files: Vec<crate::DiagnosticFile>,
        total_count: u32,
        shown_count: u32,
        omitted_count: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        resolved_count: Option<u32>,
        /// Errors and warnings in `totalCount`; missing in items saved before P2-135.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        error_count: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        warning_count: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        delivery: Option<crate::DiagnosticDelivery>,
    },
    ModelRetry {
        id: String,
        error: ErrorInfo,
        will_retry: bool,
        attempt: u32,
        max_retries: u32,
        delay_seconds: f64,
    },
    BackgroundEvent {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional, type = "number")]
        command_id: Option<u64>,
        text: String,
        /// P2-179: the sub-agent whose result this delivered, with its status.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        agent: Option<CollabAgent>,
    },
    /// P2-179: one call of a sub-agent tool, after Codex `collabAgentToolCall`.
    CollabAgentToolCall {
        id: String,
        tool: CollabAgentTool,
        status: ItemStatus,
        /// spawn_agent's task or send_input's message.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        prompt: Option<String>,
        /// The agents named or started, in the call's order, as last known.
        agents: Vec<CollabAgent>,
        /// Why the call failed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        error: Option<String>,
        /// Unix ms when the call started and how long it took once done.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional, type = "number")]
        started_at: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional, type = "number")]
        duration_ms: Option<u64>,
    },
    BackgroundCommandAction {
        id: String,
        #[ts(type = "number")]
        command_id: u64,
        action: String,
        result: String,
        status: ItemStatus,
    },
    PlanProposal {
        id: String,
        plan: String,
        answer: Option<PlanAnswer>,
        status: ItemStatus,
    },
    Plan {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        explanation: Option<String>,
        plan: Vec<PlanStep>,
        status: ItemStatus,
    },
    UserMessage {
        id: String,
        content: Vec<UserInput>,
    },
    AgentMessage {
        id: String,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        status: Option<ItemStatus>,
    },
    Reasoning {
        id: String,
        summary: Vec<String>,
        content: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        status: Option<ItemStatus>,
        /// Thinking time from `item.started` up to its latest delta, filled by
        /// the reducer; absent means unknown. Not in Codex.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional, type = "number")]
        duration_ms: Option<u64>,
    },
    /// Structural code search; `matches` is the current page, `totalMatches` all found.
    AstGrep {
        id: String,
        pattern: String,
        matches: Vec<AstGrepMatch>,
        #[ts(type = "number")]
        total_matches: u64,
        status: ItemStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        error: Option<String>,
    },
    /// Provider-independent search results; only search is supported, so there is no action.
    WebSearch {
        id: String,
        query: String,
        results: Vec<WebSearchResult>,
        status: ItemStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        error: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        auto_review: Option<AutoReview>,
    },
    WebFetch {
        id: String,
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        resolved_url: Option<String>,
        result: String,
        status: ItemStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        auto_review: Option<AutoReview>,
    },
    McpToolSearch {
        id: String,
        query: String,
        tools: Vec<String>,
        status: ItemStatus,
    },
    McpToolCall {
        id: String,
        server: String,
        tool: String,
        arguments: serde_json::Value,
        result: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[ts(optional = nullable)]
        content_items: Vec<ToolContentItem>,
        status: ItemStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        auto_review: Option<AutoReview>,
    },
    CommandExecution {
        id: String,
        #[serde(default, skip_serializing_if = "ExecCommandSource::is_agent")]
        #[ts(optional = nullable)]
        source: ExecCommandSource,
        command: String,
        cwd: String,
        status: ItemStatus,
        aggregated_output: String,
        exit_code: Option<i32>,
        #[ts(type = "number | null")]
        duration_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        auto_review: Option<AutoReview>,
    },
    FileChange {
        id: String,
        changes: Vec<FileUpdateChange>,
        status: ItemStatus,
    },
    FileRead {
        id: String,
        path: String,
        start_line: u32,
        content: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[ts(optional = nullable)]
        content_items: Vec<ToolContentItem>,
        status: ItemStatus,
    },
    ContextCompaction {
        id: String,
        summary: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional, type = "number")]
        before_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional, type = "number")]
        after_tokens: Option<u64>,
        /// Current transcript chunk, starting at 2; absent for a single chunk.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        part: Option<u32>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[ts(optional = nullable)]
        restored_files: Vec<RestoredFile>,
    },
    UserInput {
        id: String,
        question: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        answer: Option<UserInputAnswer>,
        status: ItemStatus,
    },
    #[serde(other)]
    Unknown,
}

/// Recorded on a tool item when `autoReview` approved it without prompting the user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct AutoReview {
    pub reason: String,
}

/// A file automatically restored after compaction; absent lines means reference only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct RestoredFile {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub lines: Option<u32>,
}

/// Tool attachments refer to durable copies in the owning session directory.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ToolContentItem {
    #[serde(rename_all = "camelCase")]
    LocalImage {
        path: String,
        name: String,
        mime_type: String,
        #[ts(type = "number")]
        size_bytes: u64,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub enum ExecCommandSource {
    #[default]
    Agent,
    UserShell,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct BackgroundCommand {
    #[ts(type = "number")]
    pub id: u64,
    pub item_id: String,
    pub command: String,
    #[ts(type = "number")]
    pub started_at: i64,
    #[ts(type = "number | null")]
    pub completed_at: Option<i64>,
    pub running: bool,
    pub exit_code: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct BackgroundCommandOutput {
    pub command: BackgroundCommand,
    pub output: String,
    #[ts(type = "number")]
    pub skipped_bytes: u64,
}

impl ExecCommandSource {
    fn is_agent(&self) -> bool {
        *self == Self::Agent
    }
}

impl Item {
    pub fn retry_message(&self) -> Option<String> {
        match self {
            Self::ModelRetry {
                error,
                attempt,
                max_retries,
                delay_seconds,
                ..
            } => Some(model_retry_message(
                &error.message,
                *attempt,
                *max_retries,
                *delay_seconds,
            )),
            _ => None,
        }
    }
    pub fn hook_context_message(&self) -> Option<String> {
        let Self::HookContext {
            event, char_count, ..
        } = self
        else {
            return None;
        };
        let count = if *char_count >= 1000 {
            format!("{:.1}k", *char_count as f64 / 1000.0)
        } else {
            char_count.to_string()
        };
        Some(format!("{event} hook added context ({count} chars)"))
    }

    pub fn auto_review(&self) -> Option<&AutoReview> {
        match self {
            Self::CommandExecution { auto_review, .. }
            | Self::McpToolCall { auto_review, .. }
            | Self::WebFetch { auto_review, .. }
            | Self::WebSearch { auto_review, .. } => auto_review.as_ref(),
            _ => None,
        }
    }

    pub fn set_auto_review(&mut self, review: Option<AutoReview>) {
        match self {
            Self::CommandExecution { auto_review, .. }
            | Self::McpToolCall { auto_review, .. }
            | Self::WebFetch { auto_review, .. }
            | Self::WebSearch { auto_review, .. } => *auto_review = review,
            _ => {}
        }
    }

    pub fn id(&self) -> Option<&str> {
        match self {
            Self::WorkspaceChanges { id, .. } | Self::HookContext { id, .. } => Some(id),
            Self::Diagnostics { id, .. } => Some(id),
            Self::ModelRetry { id, .. } => Some(id),
            Self::BackgroundCommandAction { id, .. }
            | Self::BackgroundEvent { id, .. }
            | Self::CollabAgentToolCall { id, .. } => Some(id),
            Self::UserMessage { id, .. }
            | Self::Plan { id, .. }
            | Self::PlanProposal { id, .. }
            | Self::AgentMessage { id, .. }
            | Self::Reasoning { id, .. }
            | Self::McpToolCall { id, .. }
            | Self::McpToolSearch { id, .. }
            | Self::WebFetch { id, .. }
            | Self::WebSearch { id, .. }
            | Self::AstGrep { id, .. }
            | Self::CommandExecution { id, .. }
            | Self::FileChange { id, .. }
            | Self::FileRead { id, .. }
            | Self::UserInput { id, .. }
            | Self::ContextCompaction { id, .. } => Some(id),
            Self::Unknown => None,
        }
    }
}

/// A retry on its way: `Server error (HTTP 500) · retrying in 4s (4/10)`,
/// the delay rounded up to whole seconds.
pub fn model_retry_message(
    reason: &str,
    attempt: u32,
    max_retries: u32,
    delay_seconds: f64,
) -> String {
    let mut chars = reason.chars();
    let reason: String = chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default();
    let seconds = delay_seconds.max(0.0).ceil() as u64;
    format!("{reason} · retrying in {seconds}s ({attempt}/{max_retries})")
}

/// Retries that are over: `Retried 4 times after server error (HTTP 500)`.
pub fn model_retry_summary(reason: &str, retries: u32) -> String {
    match retries {
        1 => format!("Retried once after {reason}"),
        retries => format!("Retried {retries} times after {reason}"),
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct FileUpdateChange {
    pub path: String,
    pub kind: PatchChangeKind,
    pub diff: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum PatchChangeKind {
    Add,
    Delete,
    Update {
        move_path: Option<String>,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub enum ApprovalDecision {
    Accept,
    AcceptForSession,
    AcceptWithExecpolicyAmendment,
    Decline,
    DeclineWithFeedback,
    Cancel,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct PendingRequest {
    pub id: String,
    pub turn_id: String,
    #[ts(type = "number")]
    pub created_at: i64,
    pub kind: RequestKind,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct AgentRequest {
    pub agent_id: String,
    pub agent_name: String,
    pub request: PendingRequest,
    pub cwd: String,
    pub item: Option<Item>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum RequestKind {
    PlanApproval(PlanApprovalRequest),
    Approval(ApprovalRequest),
    SandboxApproval(ApprovalRequest),
    UserInput(UserInputRequest),
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub enum PlanDecision {
    Implement,
    ClearContext,
    KeepPlanning,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct PlanAnswer {
    pub decision: PlanDecision,
    pub approval_policy: PermissionMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub feedback: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct PlanApprovalRequest {
    pub item_id: String,
    pub plan: String,
    pub approval_policy: PermissionMode,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalRequest {
    pub item_id: String,
    pub tool: String,
    /// Full tool arguments, including a command or the proposed file changes.
    pub arguments: serde_json::Value,
    pub available_decisions: Vec<ApprovalDecision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub proposed_execpolicy_amendment: Option<Vec<Vec<String>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub session_prefixes: Option<Vec<Vec<String>>>,
    /// Why `autoReview` escalated this call to the user, when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub review_reason: Option<String>,
}

/// Extra scope for one model command; it never disables the sandbox.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SandboxRequest {
    #[serde(default)]
    pub network: bool,
    #[serde(default)]
    pub write_paths: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct UserInputRequest {
    pub item_id: String,
    pub question: String,
    pub options: Vec<UserInputOption>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
pub struct UserInputOption {
    pub label: String,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum UserInputAnswer {
    Option {
        label: String,
    },
    Text {
        text: String,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ApprovalResolution {
    Plan {
        answer: PlanAnswer,
    },
    Answered {
        decision: ApprovalDecision,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        feedback: Option<String>,
    },
    UserInput {
        answer: UserInputAnswer,
    },
    Cancelled,
    TimedOut,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct TokenUsage {
    /// Absent in old events; costUsd is null for unpriced or ChatGPT plan requests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub request: Option<RequestCharge>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub cost: Option<UsageCost>,
    pub total: TokenUsageBreakdown,
    pub last: TokenUsageBreakdown,
    /// Current context occupancy, distinct from cumulative billed input tokens.
    #[ts(type = "number")]
    pub context_tokens: u64,
    #[ts(type = "number | null")]
    pub model_context_window: Option<u64>,
    /// The context occupancy past which the server compacts automatically.
    /// Absent in old events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub auto_compact_tokens: Option<u64>,
}

impl TokenUsage {
    /// A usage update that records no model request: after an idle model
    /// change it only brings the new window and compaction line (P2-201).
    /// Usage, cost and stats leave it out.
    pub fn records_no_request(&self) -> bool {
        self.request.is_none() && self.last == TokenUsageBreakdown::default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub enum BillingKind {
    TokenMetered,
    ChatgptPlan,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct RequestCharge {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub request_id: Option<String>,
    pub model: String,
    #[ts(type = "number")]
    pub started_at: i64,
    pub cost_usd: Option<f64>,
    /// Absent in old records, which retain their costUsd semantics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub billing_kind: Option<BillingKind>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct UsageCost {
    pub usd: f64,
    pub unknown: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    #[ts(optional = nullable)]
    pub chatgpt_plan: bool,
}

impl UsageCost {
    pub fn add(&mut self, other: &Self) {
        self.usd += other.usd;
        self.unknown |= other.unknown;
        self.chatgpt_plan |= other.chatgpt_plan;
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct UsageRow {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub model: Option<String>,
    #[ts(type = "number")]
    pub cached_input_tokens: u64,
    #[ts(type = "number")]
    pub uncached_input_tokens: u64,
    #[ts(type = "number")]
    pub output_tokens: u64,
    pub cost: UsageCost,
}

impl UsageRow {
    pub fn add(&mut self, other: &Self) {
        self.cached_input_tokens = self
            .cached_input_tokens
            .saturating_add(other.cached_input_tokens);
        self.uncached_input_tokens = self
            .uncached_input_tokens
            .saturating_add(other.uncached_input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.cost.add(&other.cost);
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct UsageResponse {
    pub data: Vec<UsageRow>,
    pub total: UsageRow,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub last_turn_cost: Option<UsageCost>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct TokenUsageBreakdown {
    #[ts(type = "number")]
    pub input_tokens: u64,
    #[ts(type = "number")]
    pub cached_input_tokens: u64,
    #[ts(type = "number")]
    pub output_tokens: u64,
    #[ts(type = "number")]
    pub reasoning_output_tokens: u64,
    #[ts(type = "number")]
    pub total_tokens: u64,
}

impl TokenUsageBreakdown {
    pub fn add(&mut self, other: &Self) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.cached_input_tokens = self
            .cached_input_tokens
            .saturating_add(other.cached_input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.reasoning_output_tokens = self
            .reasoning_output_tokens
            .saturating_add(other.reasoning_output_tokens);
        self.total_tokens = self.total_tokens.saturating_add(other.total_tokens);
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct ErrorInfo {
    pub message: String,
    pub additional_details: Option<String>,
}

/// GET /v1/sessions/{id}/sandbox: what this session's model commands may touch
/// now, worked out on each request. Only `enabled` is meaningful when false.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct SessionSandboxResponse {
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub pending_enabled: Option<bool>,
    /// cwd, added directories, the session's private temporary directory and caches.
    #[serde(default)]
    pub writable: Vec<String>,
    /// Readable but never writable, besides Git config and hooks.
    #[serde(default)]
    pub read_only: Vec<String>,
    /// Neither readable nor writable.
    #[serde(default)]
    pub no_access: Vec<String>,
    /// Whether commands reach the network without a one-command approval,
    /// under the current permission mode.
    #[serde(default)]
    pub network: bool,
}

/// Read-only estimate of the currently loaded context, using the compaction heuristic.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct ContextResponse {
    pub prefix: Vec<ContextSection>,
    pub skill_count: usize,
    pub tool_count: usize,
    #[ts(type = "number")]
    pub tool_tokens: u64,
    #[ts(type = "number | null")]
    pub compaction_tokens: Option<u64>,
    pub messages: ContextMessages,
    #[ts(type = "number")]
    pub estimated_tokens: u64,
    #[ts(type = "number")]
    pub free_tokens: u64,
    #[ts(type = "number")]
    pub model_context_window: u64,
    #[ts(type = "number | null")]
    pub context_tokens: Option<u64>,
    /// The context occupancy past which the server compacts automatically.
    /// Absent from older servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub auto_compact_tokens: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct ContextSection {
    pub kind: ContextSectionKind,
    pub path: Option<String>,
    #[ts(type = "number")]
    pub tokens: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub enum ContextSectionKind {
    System,
    ModelFamily,
    GlobalInstructions,
    ProjectInstructions,
    Skills,
    Environment,
    Memory,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct ContextMessages {
    pub count: usize,
    #[ts(type = "number")]
    pub tokens: u64,
    #[ts(type = "number")]
    pub user: u64,
    #[ts(type = "number")]
    pub assistant: u64,
    #[ts(type = "number")]
    pub tool_results: u64,
    #[ts(type = "number")]
    pub images: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct McpToolInfo {
    pub name: String,
    pub tool: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct McpServerStatus {
    pub name: String,
    pub connected: bool,
    pub error: Option<String>,
    pub tools: Vec<McpToolInfo>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct McpListResponse {
    pub data: Vec<McpServerStatus>,
}
