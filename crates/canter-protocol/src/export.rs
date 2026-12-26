use crate::*;
use schemars::{JsonSchema, SchemaGenerator};
use std::{fs, path::Path};
use ts_rs::{Config, TS};

/// Regenerate the schema catalog (`#/$defs/<Type>`) and TypeScript declarations.
/// Configuration is explicit so ambient TS_RS_* variables cannot change output.
pub fn export_protocol(directory: &Path) -> Result<(), Box<dyn std::error::Error>> {
    fs::create_dir_all(directory)?;
    let config = Config::new().with_out_dir(directory.join("typescript"));
    let mut schemas = SchemaGenerator::default();
    macro_rules! export {
        ($($ty:ty),+ $(,)?) => {$(export_type::<$ty>(&mut schemas, &config)?;)+};
    }
    export!(
        WorkspaceSummary,
        WorkspaceDiff,
        WorkspaceStatus,
        WorkspaceReviewParams,
        WorkspaceEntriesBatch,
        WorkspaceFileParams,
        WorkspaceFile,
        WorkspaceDownloadParams,
        WorkspaceSearchParams,
        WorkspaceSearch,
        AccountReadParams,
        AccountReadResponse,
        AccountLoginStartParams,
        AccountLoginStartResponse,
        AccountLoginParams,
        AccountLoginCancelResponse,
        AccountLoginCompleted,
        AccountSelectParams,
        AccountBackgroundParams,
        AccountLogoutParams,
        AccountLogoutResponse,
        AgentListResponse,
        FolderTrustParams,
        MemoryListResponse,
        MemoryDeleteParams,
        FolderTrustResponse,
        LanguageServerListResponse,
        DiagnosticListResponse,
        Event,
        GoalSetParams,
        GoalResponse,
        EventPayload,
        ErrorResponse,
        SessionSnapshot,
        SessionSummary,
        SessionPath,
        RequestPath,
        InfoParams,
        InfoResponse,
        SessionFileParams,
        SessionFile,
        DirectoryListParams,
        DirectoryListResponse,
        DirectorySearchParams,
        DirectorySearchResponse,
        DirectoryCreateParams,
        DirectoryCreateResponse,
        RunningTurnsResponse,
        ModelListParams,
        ModelListResponse,
        ModelCatalogStatus,
        UsageResponse,
        BalanceResponse,
        StatsListParams,
        StatsListResponse,
        StatsResponse,
        ContextResponse,
        SessionSandboxResponse,
        SessionSandboxParams,
        McpListResponse,
        CommandRuleListResponse,
        CommandRuleDeleteResponse,
        SkillListParams,
        SkillListResponse,
        AgentRoleListResponse,
        SessionCreateParams,
        SessionCreateResponse,
        SessionListParams,
        SessionListResponse,
        SessionSearchParams,
        SessionSearchResponse,
        SessionReadParams,
        SessionReadResponse,
        SessionResumeParams,
        SessionResumeResponse,
        SessionInputParams,
        SessionInputResponse,
        SessionShellCommandParams,
        SessionShellCommandResponse,
        BackgroundCommandListResponse,
        BackgroundCommandOutput,
        ShellBackgroundParams,
        ShellBackgroundResponse,
        SessionBtwParams,
        SessionHandoffParams,
        BtwEvent,
        SessionInterruptParams,
        SessionInterruptResponse,
        RequestResolveParams,
        SandboxRequest,
        RequestResolveResponse,
        SessionUpdateParams,
        SessionUpdateResponse,
        SessionCompactParams,
        SessionCompactResponse,
        SessionRewindParams,
        SessionRewindResponse,
        RewindListResponse,
        RewindPreviewResponse,
        SessionCloseParams,
        SessionCloseResponse,
        EventsParams,
        EventsResponse,
        WorkspaceStageParams,
        WorkspaceStageResponse,
        WorkspaceDiscardParams,
        WorkspaceDiscardResponse,
        WorkspaceCommitParams,
        WorkspaceCommitResponse,
        WorkspacePushParams,
        WorkspacePushResponse,
        WorkspaceUpstream,
        WorkspaceGitError,
        GitPathParams,
        GitBranchesResponse,
        GitWorktreesResponse,
        GitWorktreeCreateParams,
        GitWorktreeCreateResponse,
        GitWorktreeRemoveParams,
        GitWorktreeRemoveResponse,
        SessionSchedule,
        Schedule,
        ScheduleSpec,
        Weekday,
        ScheduleTrigger,
        ScheduleRunStatus,
        ScheduleRun,
        ScheduleCreateParams,
        ScheduleUpdateParams,
        ScheduleListResponse,
        ScheduleResponse,
        ScheduleDeleteResponse,
        ScheduleRunResponse,
        ScheduleRunsParams,
        ScheduleInboxCounts,
        ScheduleEvent,
        ScheduleEventKind,
        ScheduleRunListResponse,
        SessionMoveState,
        SessionMove,
        MoveReason,
        SessionMoveCheckResponse,
        SessionMovePrepareParams,
        SessionMovePrepareResponse,
        SessionMoveImportParams,
        SessionMoveImportResponse,
        SessionMoveConfirmParams,
        SessionMoveConfirmResponse,
        WorkConflictChoice,
        WorkLocalChange,
        WorkIncomingChange,
        WorkConflictDetail,
        SessionMoveActivateParams,
        SessionMoveActivateResponse,
        SessionMoveCancelParams,
        SessionMoveCancelResponse,
        SessionMoveReclaimParams,
        SessionMoveReclaimResponse,
        SessionMoveError,
    );
    let schema = serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": "Canter protocol type catalog",
        "$defs": schemas.definitions(),
    });
    let mut json = serde_json::to_string_pretty(&schema)?;
    json.push('\n');
    fs::write(directory.join("protocol.schema.json"), json)?;
    fs::write(
        directory.join("typescript/version.ts"),
        format!(
            "// Generated by export_protocol; do not edit.\nexport const PROTOCOL_VERSION = {PROTOCOL_VERSION};\n"
        ),
    )?;
    normalize_whitespace(config.out_dir())?;
    Ok(())
}

fn normalize_whitespace(directory: &Path) -> std::io::Result<()> {
    for entry in fs::read_dir(directory)? {
        let path = entry?.path();
        if path.is_dir() {
            normalize_whitespace(&path)?;
        } else if path.extension().is_some_and(|extension| extension == "ts") {
            let text = fs::read_to_string(&path)?;
            let normalized = text
                .lines()
                .map(str::trim_end)
                .collect::<Vec<_>>()
                .join("\n");
            fs::write(path, normalized + "\n")?;
        }
    }
    Ok(())
}

fn export_type<T: JsonSchema + TS + 'static>(
    schemas: &mut SchemaGenerator,
    config: &Config,
) -> Result<(), Box<dyn std::error::Error>> {
    let _ = schemas.subschema_for::<T>();
    T::export_all(config)?;
    Ok(())
}
