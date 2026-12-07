//! User-initiated Git actions in the open session's worktree.
use crate::ErrorCode;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

#[derive(Debug, Serialize, Deserialize, JsonSchema, TS)]
#[serde(untagged, deny_unknown_fields)]
pub enum WorkspaceStageParams {
    Paths {
        #[schemars(length(min = 1))]
        paths: Vec<String>,
    },
    All {
        #[schemars(extend("const" = true))]
        #[ts(type = "true")]
        all: bool,
    },
}

#[derive(Debug, Serialize, Deserialize, JsonSchema, TS)]
pub struct WorkspaceStageResponse {}

#[derive(Debug, Serialize, Deserialize, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceDiscardParams {
    #[schemars(length(min = 1))]
    pub paths: Vec<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "discard_expect"
    )]
    #[schemars(with = "Vec<String>", inner(length(equal = 2)))]
    #[ts(optional)]
    pub expect: Option<Vec<String>>,
}

// Only omission opts out of the check. An explicit null is an invalid request.
fn discard_expect<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Vec<String>>, D::Error> {
    Vec::deserialize(d).map(Some)
}

#[derive(Debug, Serialize, Deserialize, JsonSchema, TS)]
pub struct WorkspaceDiscardResponse {
    pub trashed: Vec<WorkspaceTrashedPath>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema, TS)]
pub struct WorkspaceTrashedPath {
    pub path: String,
    pub location: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceCommitParams {
    pub message: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema, TS)]
pub struct WorkspaceCommitResponse {
    pub commit: String,
    pub summary: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspacePushParams {
    #[serde(default, skip_serializing_if = "crate::types::is_false")]
    #[ts(optional = nullable)]
    pub set_upstream: bool,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema, TS)]
pub struct WorkspacePushResponse {
    pub output: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceUpstream {
    #[schemars(schema_with = "Option::<String>::json_schema")]
    pub branch: Option<String>,
    #[schemars(schema_with = "Option::<String>::json_schema")]
    pub upstream: Option<String>,
    #[schemars(schema_with = "Option::<u64>::json_schema")]
    #[ts(type = "number | null")]
    pub ahead: Option<u64>,
    #[schemars(schema_with = "Option::<u64>::json_schema")]
    #[ts(type = "number | null")]
    pub behind: Option<u64>,
    pub remotes: Vec<String>,
    #[serde(default)]
    #[schemars(!default)]
    pub remote_urls: Vec<WorkspaceRemoteUrl>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema, TS)]
pub struct WorkspaceRemoteUrl {
    pub name: String,
    #[schemars(schema_with = "Option::<String>::json_schema")]
    pub url: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub enum WorkspaceGitReason {
    Busy,
    Locked,
    PushRejected,
    NoUpstream,
    NothingStaged,
    TimedOut,
    NotGitRepository,
    BranchExists,
    BranchNotFound,
    BranchInUse,
    LocationExists,
    MainWorktree,
    Dirty,
    WorktreeLocked,
    InUse,
    Changed,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema, TS)]
pub struct WorkspaceGitError {
    pub code: ErrorCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub reason: Option<WorkspaceGitReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub output: Option<String>,
}
