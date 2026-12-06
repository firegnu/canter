//! Path-based Git queries and worktree management before opening a session.
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

#[derive(Debug, Serialize, Deserialize, JsonSchema, TS)]
pub struct GitPathParams {
    pub path: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema, TS)]
pub struct GitBranchesResponse {
    pub repository: String,
    #[schemars(schema_with = "Option::<String>::json_schema")]
    pub current: Option<String>,
    #[schemars(schema_with = "Option::<String>::json_schema")]
    pub base: Option<String>,
    pub branches: Vec<GitBranch>,
    pub truncated: bool,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema, TS)]
pub struct GitBranch {
    pub name: String,
    #[schemars(schema_with = "Option::<String>::json_schema")]
    pub upstream: Option<String>,
    #[schemars(schema_with = "Option::<String>::json_schema")]
    pub worktree: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema, TS)]
pub struct GitWorktreesResponse {
    pub repository: String,
    pub worktrees: Vec<GitWorktree>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema, TS)]
pub struct GitWorktree {
    pub path: String,
    #[schemars(schema_with = "Option::<String>::json_schema")]
    pub branch: Option<String>,
    #[schemars(schema_with = "Option::<String>::json_schema")]
    pub head: Option<String>,
    pub main: bool,
    pub locked: bool,
    pub prunable: bool,
    #[schemars(schema_with = "Option::<bool>::json_schema")]
    pub dirty: Option<bool>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
pub struct GitWorktreeCreateParams {
    pub path: String,
    pub branch: String,
    #[serde(default = "create_branch")]
    #[ts(optional = nullable)]
    pub create: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub base: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub location: Option<String>,
}

fn create_branch() -> bool {
    true
}

#[derive(Debug, Serialize, Deserialize, JsonSchema, TS)]
pub struct GitWorktreeCreateResponse {
    pub path: String,
    pub branch: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitWorktreeRemoveParams {
    pub path: String,
    #[serde(default)]
    #[ts(optional = nullable)]
    pub delete_branch: bool,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct GitWorktreeRemoveResponse {
    pub path: String,
    #[schemars(schema_with = "Option::<String>::json_schema")]
    pub branch: Option<String>,
    pub branch_deleted: bool,
    #[schemars(schema_with = "Option::<String>::json_schema")]
    pub branch_output: Option<String>,
}
