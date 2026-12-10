//! Read-only queries of an open session's server-side workspace.
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceSummary {
    pub branch: Option<String>,
    #[ts(type = "[number, number] | null")]
    pub changed_lines: Option<(u64, u64)>,
    /// Absent unless requested. An incomplete count is explicitly null.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "requested_lines"
    )]
    #[ts(optional, type = "number | null")]
    pub untracked_lines: Option<Option<u64>>,
}

fn requested_lines<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Option<u64>>, D::Error> {
    Option::deserialize(d).map(Some)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
pub struct WorkspaceOutput {
    pub text: String,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceDiff {
    pub root: String,
    pub staged: WorkspaceOutput,
    pub unstaged: WorkspaceOutput,
    pub untracked: WorkspaceOutput,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "WorkspaceOutput")]
    #[ts(optional)]
    pub untracked_diff: Option<WorkspaceOutput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Vec<WorkspaceUntrackedFile>")]
    #[ts(optional)]
    pub untracked_files: Option<Vec<WorkspaceUntrackedFile>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
pub struct WorkspaceUntrackedFile {
    pub path: String,
    #[schemars(schema_with = "Option::<u64>::json_schema")]
    #[ts(type = "number | null")]
    pub lines: Option<u64>,
    pub binary: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum WorkspaceStatus {
    Repository {
        branch: String,
        entries: Vec<(String, String)>,
    },
    Unavailable {
        reason: String,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceReviewParams {
    #[serde(default)]
    pub target: String,
    pub client_name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceFileParams {
    #[serde(default)]
    #[schemars(!default)]
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub start_line: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub end_line: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
pub struct WorkspaceDownloadParams {
    #[serde(default)]
    #[schemars(!default)]
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceFile {
    pub path: String,
    #[schemars(schema_with = "Option::<String>::json_schema")]
    pub text: Option<String>,
    #[ts(type = "number")]
    pub start_line: u64,
    #[schemars(schema_with = "Option::<u64>::json_schema")]
    #[ts(type = "number | null")]
    pub end_line: Option<u64>,
    #[schemars(schema_with = "Option::<u64>::json_schema")]
    #[ts(type = "number | null")]
    pub total_lines: Option<u64>,
    #[ts(type = "number")]
    pub total_bytes: u64,
    pub truncated: bool,
    pub binary: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
pub struct WorkspaceEntry {
    /// Relative to cwd; entries in additional directories use absolute paths.
    /// Directories end in `/`, as in the terminal's existing completion list.
    pub label: String,
    pub dir: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
pub struct WorkspaceEntriesBatch {
    pub entries: Vec<WorkspaceEntry>,
    pub truncated: bool,
    pub done: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceSearchParams {
    pub q: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub case_sensitive: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
pub struct WorkspaceSearch {
    pub query: String,
    pub matches: Vec<WorkspaceSearchMatch>,
    pub truncated: bool,
    pub incomplete: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceSearchMatch {
    pub path: String,
    pub line: u32,
    pub text: String,
    /// Half-open UTF-16 offsets into the returned text.
    pub ranges: Vec<[u32; 2]>,
    pub clipped_before: bool,
    pub clipped_after: bool,
}
