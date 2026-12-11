//! Shared client-side orchestrator for moving a session between two canter servers.
//! Used by both TUI `/move` and CLI `canter move`.

use crate::client::{Client, MoveApiError};
use axum::body::Bytes;
use canter_protocol::{
    BackgroundCommand, MoveReason, SessionMoveActivateParams, SessionMoveCancelParams,
    SessionMoveConfirmParams, SessionMovePrepareParams, SessionMoveReclaimParams, SessionSnapshot,
    WorkConflictChoice, WorkConflictDetail, WorkIncomingChange, WorkLocalChange,
};
use futures_util::StreamExt;
use std::{
    fmt, io,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::mpsc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveStep {
    Connect,
    Check,
    Prepare,
    Transfer,
    Import,
    Confirm,
    Activate,
}

impl fmt::Display for MoveStep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Connect => "connect",
            Self::Check => "check",
            Self::Prepare => "prepare",
            Self::Transfer => "transfer",
            Self::Import => "import",
            Self::Confirm => "confirm",
            Self::Activate => "activate",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MoveProgress {
    Checking,
    StoppingBackground,
    Preparing,
    Transferring { transferred: u64, total: u64 },
    Confirming { target: String },
    Activating { target: String },
}

impl fmt::Display for MoveProgress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Checking => write!(f, "Checking session eligibility…"),
            Self::StoppingBackground => write!(f, "Stopping running background commands…"),
            Self::Preparing => write!(f, "Preparing session bundle…"),
            Self::Transferring { transferred, total } => write!(
                f,
                "Transferring bundle ({} / {})…",
                format_bytes(*transferred),
                format_bytes(*total)
            ),
            Self::Confirming { target } => write!(f, "Confirming move to {target}…"),
            Self::Activating { target } => write!(f, "Activating session on {target}…"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct MoveRequest {
    pub session_id: String,
    pub source_name: String,
    pub target_name: String,
    pub model_override: Option<String>,
    pub existing_clone: Option<String>,
    pub stop_background_commands: bool,
}

#[derive(Debug, Clone)]
pub struct MoveOutcome {
    pub session_id: String,
    pub target_name: String,
    pub move_back: bool,
    pub session: SessionSnapshot,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct MoveFailure {
    pub step: MoveStep,
    pub message: String,
    pub reason: Option<MoveReason>,
    pub available_models: Vec<String>,
    pub background_commands: Vec<BackgroundCommand>,
    pub reclaimed: bool,
}

impl fmt::Display for MoveFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Move failed at {}: {}", self.step, self.message)
    }
}

impl std::error::Error for MoveFailure {}

impl MoveFailure {
    fn from_api(step: MoveStep, error: MoveApiError) -> Self {
        match error {
            MoveApiError::Server {
                message,
                reason,
                available_models,
                background_commands,
                ..
            } => Self {
                step,
                message,
                reason,
                available_models,
                background_commands,
                reclaimed: false,
            },
            other => Self {
                step,
                message: other.to_string(),
                reason: None,
                available_models: Vec::new(),
                background_commands: Vec::new(),
                reclaimed: false,
            },
        }
    }

    fn simple(step: MoveStep, reason: Option<MoveReason>, message: impl Into<String>) -> Self {
        Self {
            step,
            message: message.into(),
            reason,
            available_models: Vec::new(),
            background_commands: Vec::new(),
            reclaimed: false,
        }
    }
}

/// Shell command to resume the moved session on the target server.
pub fn continue_command(session_id: &str, target_name: &str) -> String {
    if target_name == "local" {
        format!("canter --resume {session_id}")
    } else if target_name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        format!("canter --server {target_name} --resume {session_id}")
    } else {
        let quoted = target_name.replace('\'', "'\\''");
        format!("canter --server '{quoted}' --resume {session_id}")
    }
}

fn has_feature(info: &canter_protocol::InfoResponse, feature: &str) -> bool {
    info.features
        .as_ref()
        .is_some_and(|features| features.iter().any(|item| item == feature))
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    if bytes >= 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / MIB)
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// Run the full two-step session move from `source` to `target`, streaming the
/// bundle directly between servers without buffering the whole archive in memory.
pub async fn move_session<F>(
    source: &Client,
    target: &Client,
    request: MoveRequest,
    on_progress: F,
) -> Result<MoveOutcome, MoveFailure>
where
    F: FnMut(MoveProgress) + Send + 'static,
{
    move_session_with_choice(source, target, request, on_progress, |_, _| async { false }).await
}

pub async fn move_session_with_choice<F, C, R>(
    source: &Client,
    target: &Client,
    request: MoveRequest,
    on_progress: F,
    mut choose: C,
) -> Result<MoveOutcome, MoveFailure>
where
    F: FnMut(MoveProgress) + Send + 'static,
    C: FnMut(String, bool) -> R,
    R: Future<Output = bool>,
{
    move_session_with_prompt(source, target, request, on_progress, move |path, prompt| {
        let answer = (!matches!(prompt, MovePrompt::WorkConflict(_)))
            .then(|| choose(path, prompt == MovePrompt::NewWorktree));
        async move {
            match answer {
                Some(answer) => Some(answer.await),
                None => None,
            }
        }
    })
    .await
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MovePrompt {
    Directory,
    NewWorktree,
    WorkConflict(WorkConflictPrompt),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct WorkConflictPrompt {
    pub title: &'static str,
    pub keep: &'static str,
    pub apply: &'static str,
}

impl WorkConflictPrompt {
    fn new(detail: Option<&WorkConflictDetail>) -> Self {
        use WorkIncomingChange as Source;
        use WorkLocalChange as Target;
        let Some(detail) = detail else {
            return Self {
                title: "Target changed · Source changes unknown",
                keep: "Keep the target state",
                apply: "Match the source (may overwrite or delete this path)",
            };
        };
        let (title, apply) = match (detail.local, detail.incoming) {
            (Target::Added, Source::Unchanged) => {
                ("Added on the target only", "Delete the target-only path")
            }
            (Target::Modified, Source::Unchanged) => (
                "Changed on the target only",
                "Discard target edits and restore the pre-move version",
            ),
            (Target::Deleted, Source::Unchanged) => {
                ("Deleted on the target only", "Restore the pre-move version")
            }
            (Target::Added, Source::Modified) => (
                "Added on the target · Source copy changed",
                "Replace with the source copy",
            ),
            (Target::Modified, Source::Modified) => (
                "Modified on both machines",
                "Replace with the changed source version",
            ),
            (Target::Deleted, Source::Modified) => (
                "Deleted on the target · Source copy changed",
                "Restore the changed source version",
            ),
            (Target::Added, Source::Deleted) => (
                "Added on the target · Deleted on the source",
                "Delete the target addition",
            ),
            (Target::Modified, Source::Deleted) => (
                "Modified on the target · Deleted on the source",
                "Delete the modified target path",
            ),
            (Target::Deleted, Source::Deleted) => {
                ("Deleted on both machines", "Apply the source deletion")
            }
        };
        let keep = if detail.local == Target::Deleted {
            "Keep the path deleted"
        } else {
            "Keep the target version"
        };
        Self { title, keep, apply }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveDecision {
    Cancel,
    Keep,
    Apply,
    KeepRemaining,
}

impl From<Option<bool>> for MoveDecision {
    fn from(answer: Option<bool>) -> Self {
        match answer {
            Some(true) => Self::Apply,
            Some(false) => Self::Keep,
            None => Self::Cancel,
        }
    }
}

pub async fn move_session_with_prompt<F, C, R>(
    source: &Client,
    target: &Client,
    request: MoveRequest,
    on_progress: F,
    mut choose: C,
) -> Result<MoveOutcome, MoveFailure>
where
    F: FnMut(MoveProgress) + Send + 'static,
    C: FnMut(String, MovePrompt) -> R,
    R: Future,
    R::Output: Into<MoveDecision>,
{
    let progress = Arc::new(Mutex::new(on_progress));
    let mut include_git_history = false;
    let mut retried_workspace = false;
    loop {
        let result = move_once(
            source,
            target,
            request.clone(),
            include_git_history,
            progress.clone(),
            &mut choose,
        )
        .await;
        match &result {
            // A change after import needs a fresh placement choice. Never restart a confirmed
            // move unless its target was cancelled and its source successfully reclaimed.
            Err(e)
                if e.reclaimed
                    && e.reason == Some(MoveReason::WorkspaceChanged)
                    && !retried_workspace =>
            {
                retried_workspace = true
            }
            Err(e)
                if (e.step == MoveStep::Import || e.reclaimed)
                    && e.reason == Some(MoveReason::GitBaseMissing)
                    && !include_git_history =>
            {
                include_git_history = true
            }
            _ => return result,
        }
    }
}

async fn move_once<F, C, R>(
    source: &Client,
    target: &Client,
    request: MoveRequest,
    include_git_history: bool,
    progress: Arc<Mutex<F>>,
    choose: &mut C,
) -> Result<MoveOutcome, MoveFailure>
where
    F: FnMut(MoveProgress) + Send + 'static,
    C: FnMut(String, MovePrompt) -> R,
    R: Future,
    R::Output: Into<MoveDecision>,
{
    let report = |event: MoveProgress| {
        if let Ok(mut cb) = progress.lock() {
            cb(event);
        }
    };

    report(MoveProgress::Checking);

    // 1. Verify both servers support `sessionMove` and are distinct instances.
    let source_info = source.info().await.map_err(|error| {
        MoveFailure::simple(
            MoveStep::Check,
            None,
            format!(
                "Cannot query source server '{}': {error}",
                request.source_name
            ),
        )
    })?;
    if !has_feature(&source_info, "sessionMove") {
        return Err(MoveFailure::simple(
            MoveStep::Check,
            Some(MoveReason::CapabilityMissing),
            source.upgrade_hint(
                "Source server does not support session moving; run canter serve --replace and retry.",
            ),
        ));
    }
    let target_info = target.info().await.map_err(|error| {
        MoveFailure::simple(
            MoveStep::Check,
            None,
            format!(
                "Cannot query target server '{}': {error}",
                request.target_name
            ),
        )
    })?;
    if !has_feature(&target_info, "sessionMove") {
        return Err(MoveFailure::simple(
            MoveStep::Check,
            Some(MoveReason::CapabilityMissing),
            target.upgrade_hint(
                "Target server does not support session moving; run canter serve --replace and retry.",
            ),
        ));
    }
    if source_info.instance.is_some() && source_info.instance == target_info.instance {
        return Err(MoveFailure::simple(
            MoveStep::Check,
            None,
            "Source and target are the same server.",
        ));
    }

    // 2. Precheck on source.
    let mut check = source
        .move_check(&request.session_id)
        .await
        .map_err(|error| MoveFailure::from_api(MoveStep::Check, error))?;
    if !check.eligible
        && check.reason == Some(MoveReason::BackgroundCommands)
        && request.stop_background_commands
    {
        report(MoveProgress::StoppingBackground);
        source
            .background_stop(&request.session_id, None)
            .await
            .map_err(|error| {
                MoveFailure::simple(
                    MoveStep::Check,
                    Some(MoveReason::BackgroundCommands),
                    format!("Could not stop background commands: {error}"),
                )
            })?;
        check = source
            .move_check(&request.session_id)
            .await
            .map_err(|error| MoveFailure::from_api(MoveStep::Check, error))?;
    }
    if !check.eligible {
        return Err(MoveFailure {
            step: MoveStep::Check,
            message: check
                .message
                .unwrap_or_else(|| "Session is not eligible to move.".into()),
            reason: check.reason,
            available_models: Vec::new(),
            background_commands: check.background_commands,
            reclaimed: false,
        });
    }

    if let Some(cap) = &check.required_capability
        && (!has_feature(&source_info, cap) || !has_feature(&target_info, cap))
    {
        return Err(MoveFailure::simple(
            MoveStep::Check,
            Some(MoveReason::CapabilityMissing),
            format!("Both servers must support {cap}."),
        ));
    }

    // 3. Prepare on source (packs bundle, enters `moving` state).
    report(MoveProgress::Preparing);
    let prepared = source
        .move_prepare(
            &request.session_id,
            &SessionMovePrepareParams {
                include_git_history,
                target: Some(request.target_name.clone()),
            },
        )
        .await
        .map_err(|error| MoveFailure::from_api(MoveStep::Prepare, error))?;

    if let Some(target_limit) = target_info
        .limits
        .as_ref()
        .and_then(|limits| limits.move_bundle_max_bytes)
        && prepared.size_bytes > target_limit
    {
        let _ = source
            .move_cancel(
                &request.session_id,
                &SessionMoveCancelParams {
                    move_id: prepared.move_id,
                },
            )
            .await;
        return Err(MoveFailure::simple(
            MoveStep::Prepare,
            Some(MoveReason::TooLarge),
            format!(
                "Session bundle ({}) exceeds target server limit ({}).",
                format_bytes(prepared.size_bytes),
                format_bytes(target_limit)
            ),
        ));
    }

    // 4. Stream download from source directly into streaming upload to target.
    report(MoveProgress::Transferring {
        transferred: 0,
        total: prepared.size_bytes,
    });
    let download_response = match source
        .move_bundle_stream(&request.session_id, &prepared.move_id)
        .await
    {
        Ok(response) => response,
        Err(error) => {
            let _ = source
                .move_cancel(
                    &request.session_id,
                    &SessionMoveCancelParams {
                        move_id: prepared.move_id,
                    },
                )
                .await;
            return Err(MoveFailure::from_api(MoveStep::Transfer, error));
        }
    };

    let (tx, rx) = mpsc::channel::<Result<Bytes, io::Error>>(8);
    let total = prepared.size_bytes;
    let progress_for_stream = progress.clone();
    let pump = tokio::spawn(async move {
        let mut bytes_stream = download_response.bytes_stream();
        let mut transferred = 0u64;
        while let Some(chunk) = bytes_stream.next().await {
            match chunk {
                Ok(bytes) => {
                    transferred = transferred.saturating_add(bytes.len() as u64);
                    if let Ok(mut cb) = progress_for_stream.lock() {
                        cb(MoveProgress::Transferring { transferred, total });
                    }
                    if tx.send(Ok(bytes)).await.is_err() {
                        return Ok(());
                    }
                }
                Err(error) => {
                    let message = error.to_string();
                    let _ = tx.send(Err(io::Error::other(message.clone()))).await;
                    return Err(message);
                }
            }
        }
        Ok(())
    });

    let upload_stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    let body = reqwest::Body::wrap_stream(upload_stream);
    let import_result = target
        .move_import_stream(request.model_override.as_deref(), prepared.size_bytes, body)
        .await;
    let pump_result = pump.await;

    let imported = match import_result {
        Ok(imported) => {
            if let Ok(Err(download_error)) = pump_result {
                let _ = target
                    .move_import_cancel(&imported.import_id, Some(&request.session_id))
                    .await;
                let _ = source
                    .move_cancel(
                        &request.session_id,
                        &SessionMoveCancelParams {
                            move_id: prepared.move_id,
                        },
                    )
                    .await;
                return Err(MoveFailure::simple(
                    MoveStep::Transfer,
                    None,
                    format!("Bundle download failed: {download_error}"),
                ));
            }
            imported
        }
        Err(error) => {
            let _ = source
                .move_cancel(
                    &request.session_id,
                    &SessionMoveCancelParams {
                        move_id: prepared.move_id,
                    },
                )
                .await;
            if let Ok(Err(download_error)) = pump_result {
                return Err(MoveFailure::simple(
                    MoveStep::Transfer,
                    None,
                    format!("Bundle download failed: {download_error}"),
                ));
            }
            return Err(MoveFailure::from_api(MoveStep::Import, error));
        }
    };

    let new_worktree = imported.kind == canter_protocol::SessionKind::Code
        && imported.workspace_action == Some(MoveReason::WorkspaceChanged);
    let mut work_choices = std::collections::BTreeMap::new();
    let mut accepted_directory = None;
    if let Some(reason) = imported.workspace_action {
        let path = imported.workspace_path.clone().unwrap_or_default();
        let allowed = tokio::time::timeout(Duration::from_secs(600), async {
            if reason == MoveReason::WorkspaceChanged
                && imported.kind == canter_protocol::SessionKind::Work
            {
                if imported.work_conflicts.is_empty() {
                    return false;
                }
                for (index, path) in imported.work_conflicts.iter().enumerate() {
                    let prompt = WorkConflictPrompt::new(imported.work_conflict_details.get(path));
                    let choice = match choose(path.clone(), MovePrompt::WorkConflict(prompt))
                        .await
                        .into()
                    {
                        MoveDecision::Apply => WorkConflictChoice::UseIncoming,
                        MoveDecision::Keep => WorkConflictChoice::KeepLocal,
                        MoveDecision::Cancel => return false,
                        MoveDecision::KeepRemaining => {
                            for remaining in &imported.work_conflicts[index..] {
                                work_choices
                                    .insert(remaining.clone(), WorkConflictChoice::KeepLocal);
                            }
                            break;
                        }
                    };
                    work_choices.insert(path.clone(), choice);
                }
                return true;
            }
            let prompt = if new_worktree {
                MovePrompt::NewWorktree
            } else if reason == MoveReason::DirectoryConfirmationRequired {
                MovePrompt::Directory
            } else {
                return false;
            };
            if path.is_empty() || choose(path.clone(), prompt).await.into() != MoveDecision::Apply {
                return false;
            }
            accepted_directory = Some(path);
            true
        })
        .await
        .unwrap_or(false);
        if !allowed {
            let cancel = target
                .move_import_cancel(&imported.import_id, Some(&request.session_id))
                .await;
            let thaw = source
                .move_cancel(
                    &request.session_id,
                    &SessionMoveCancelParams {
                        move_id: prepared.move_id,
                    },
                )
                .await;
            cancel.map_err(|e| MoveFailure::from_api(MoveStep::Import, e))?;
            thaw.map_err(|e| MoveFailure::from_api(MoveStep::Prepare, e))?;
            return Err(MoveFailure::simple(
                MoveStep::Import,
                Some(reason),
                "Move cancelled. Continue on the source server.",
            ));
        }
    }

    // 5. Confirm on source (session becomes read-only `movedOut`).
    report(MoveProgress::Confirming {
        target: request.target_name.clone(),
    });
    let confirm_params = SessionMoveConfirmParams {
        move_id: prepared.move_id.clone(),
        target: request.target_name.clone(),
    };
    let tail_events = match source
        .move_confirm(&request.session_id, &confirm_params)
        .await
    {
        Ok(confirmed) => confirmed.tail_events,
        Err(error) => {
            // Confirm response may have been lost after A already committed `movedOut`.
            // Inspect A's snapshot before deciding whether to activate B or cancel B's import.
            match source.read_session(&request.session_id).await {
                Ok(read)
                    if matches!(
                        read.session.move_state.as_ref().map(|m| m.state),
                        Some(canter_protocol::SessionMoveState::MovedOut)
                    ) =>
                {
                    // Already confirmed on A: try idempotent confirm once to recover tail events,
                    // then continue straight to activation on B without cancelling B's import.
                    source
                        .move_confirm(&request.session_id, &confirm_params)
                        .await
                        .map(|confirmed| confirmed.tail_events)
                        .map_err(|e| MoveFailure::from_api(MoveStep::Confirm, e))?
                }
                Ok(_) => {
                    // Verified not moved out on A: safe to cancel B's staged import and unfreeze A.
                    let _ = target
                        .move_import_cancel(&imported.import_id, Some(&request.session_id))
                        .await;
                    let _ = source
                        .move_cancel(
                            &request.session_id,
                            &SessionMoveCancelParams {
                                move_id: prepared.move_id,
                            },
                        )
                        .await;
                    return Err(MoveFailure::from_api(MoveStep::Confirm, error));
                }
                Err(_) => {
                    // Could not verify A's state: do not delete B's staged import.
                    return Err(MoveFailure::from_api(MoveStep::Confirm, error));
                }
            }
        }
    };

    // 6. Activate on target (with one retry on transient failure; reclaim source ONLY if
    // target explicitly confirms its staged import was cancelled).
    report(MoveProgress::Activating {
        target: request.target_name.clone(),
    });
    let activate_params = SessionMoveActivateParams {
        import_id: imported.import_id.clone(),
        accepted_directory,
        new_worktree,
        work_choices,
        existing_clone: request.existing_clone,
        from: request.source_name.clone(),
        to: Some(request.target_name.clone()),
        tail_events,
    };
    let activate_result = match target
        .move_activate(&request.session_id, &activate_params)
        .await
    {
        Ok(ok) => Ok(ok),
        Err(error) if error.is_retryable() => {
            tokio::time::sleep(Duration::from_millis(200)).await;
            target
                .move_activate(&request.session_id, &activate_params)
                .await
        }
        Err(error) => Err(error),
    };

    let activated = match activate_result {
        Ok(activated) => activated,
        Err(error) => {
            let mut failure = MoveFailure::from_api(MoveStep::Activate, error);
            match target
                .move_import_cancel(&imported.import_id, Some(&request.session_id))
                .await
            {
                Ok(_) => match source
                    .move_reclaim(
                        &request.session_id,
                        &SessionMoveReclaimParams {
                            move_id: Some(prepared.move_id),
                        },
                    )
                    .await
                {
                    Ok(_) => {
                        failure.reclaimed = true;
                        failure
                            .message
                            .push_str(" The source session was reclaimed and remains available.");
                    }
                    Err(reclaim_error) => {
                        failure.message.push_str(&format!(
                            " Also failed to reclaim the source session: {reclaim_error}"
                        ));
                    }
                },
                Err(cancel_error) => {
                    failure.message.push_str(&format!(
                        " Target import could not be cancelled ({cancel_error}); source session kept read-only."
                    ));
                }
            }
            return Err(failure);
        }
    };

    Ok(MoveOutcome {
        session_id: request.session_id,
        target_name: request.target_name,
        move_back: imported.move_back,
        session: activated.session,
        warnings: activated.warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Json, Router,
        http::StatusCode,
        response::IntoResponse,
        routing::{get, post},
    };
    use canter_protocol::{
        ErrorCode, Event, EventPayload, InfoLimits, InfoResponse, SessionKind, SessionMove,
        SessionMoveActivateParams, SessionMoveActivateResponse, SessionMoveCheckResponse,
        SessionMoveConfirmResponse, SessionMoveError, SessionMoveImportResponse,
        SessionMovePrepareResponse, SessionMoveReclaimResponse, SessionMoveState,
        SessionReadResponse,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    async fn spawn_fake(
        router: Router,
    ) -> (tempfile::TempDir, Client, tokio::task::JoinHandle<()>) {
        let dir = tempfile::Builder::new()
            .prefix("canter-move-client-")
            .tempdir_in("/tmp")
            .unwrap();
        let sock = dir.path().join("s.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        let client = Client::new(&sock).unwrap();
        (dir, client, handle)
    }

    fn info_for(instance: &str) -> InfoResponse {
        InfoResponse {
            instance: Some(instance.into()),
            home: Some("/tmp".into()),
            limits: Some(InfoLimits {
                upload_max_bytes: 1024,
                download_max_bytes: Some(1024),
                move_bundle_max_bytes: Some(1024 * 1024),
            }),
            features: Some(vec!["sessionMove".into()]),
            server_version: "test".into(),
            protocol_version: 1,
            sessions: Vec::new(),
        }
    }

    fn moved_out_tail(session_id: &str, target: &str) -> Vec<Event> {
        vec![Event {
            seq: 6,
            session_id: session_id.into(),
            timestamp: 1,
            payload: EventPayload::SessionMovedOut {
                target: target.into(),
            },
        }]
    }

    fn fake_target_activate(
        params: SessionMoveActivateParams,
        calls: &AtomicUsize,
    ) -> axum::response::Response {
        calls.fetch_add(1, Ordering::SeqCst);
        if params.tail_events.is_empty()
            || !params
                .tail_events
                .iter()
                .any(|event| matches!(event.payload, EventPayload::SessionMovedOut { .. }))
        {
            return (
                StatusCode::BAD_REQUEST,
                Json(SessionMoveError {
                    code: ErrorCode::InvalidRequest,
                    message:
                        "Activation requires the source confirmation tailEvents including session.movedOut."
                            .into(),
                    reason: Some(MoveReason::InvalidBundle),
                    available_models: Vec::new(),
                    background_commands: Vec::new(),
                }),
            )
                .into_response();
        }
        let mut snap = SessionSnapshot::empty("s1");
        snap.moved_from = Some(params.from);
        Json(SessionMoveActivateResponse {
            session: snap,
            event_seq: 7,
            warnings: Vec::new(),
        })
        .into_response()
    }

    #[tokio::test]
    async fn rework_1_client_does_not_reclaim_source_when_target_import_cancel_fails() {
        let reclaim_calls = Arc::new(AtomicUsize::new(0));
        let reclaim_calls_srv = reclaim_calls.clone();

        let source_router = Router::new()
            .route("/v1/info", get(|| async { Json(info_for("src-1")) }))
            .route(
                "/v1/sessions/s1/move/check",
                get(|| async {
                    Json(SessionMoveCheckResponse {
                        required_capability: None,
                        eligible: true,
                        reason: None,
                        message: None,
                        background_commands: Vec::new(),
                    })
                }),
            )
            .route(
                "/v1/sessions/s1/move/prepare",
                post(|| async {
                    Json(SessionMovePrepareResponse {
                        move_id: "m1".into(),
                        size_bytes: 4,
                        last_event_seq: 5,
                        expires_at: 9_999_999_999_999,
                    })
                }),
            )
            .route(
                "/v1/sessions/s1/move/bundle/m1",
                get(|| async { ([("content-type", "application/octet-stream")], "data") }),
            )
            .route(
                "/v1/sessions/s1/move/confirm",
                post(|| async {
                    Json(SessionMoveConfirmResponse {
                        event_seq: 6,
                        target: "5090".into(),
                        tail_events: moved_out_tail("s1", "5090"),
                    })
                }),
            )
            .route(
                "/v1/sessions/s1/move/reclaim",
                post(move || {
                    let reclaim_calls = reclaim_calls_srv.clone();
                    async move {
                        reclaim_calls.fetch_add(1, Ordering::SeqCst);
                        Json(SessionMoveReclaimResponse { event_seq: 7 })
                    }
                }),
            );

        // Target fails activate (e.g. response lost after activation) AND rejects import cancel
        // with 409 Conflict because the import is already active on target!
        let target_router = Router::new()
            .route("/v1/info", get(|| async { Json(info_for("dst-1")) }))
            .route(
                "/v1/sessions/move/import",
                post(|| async {
                    Json(SessionMoveImportResponse {
                        workspace_action: None,
                        workspace_path: None,
                        import_id: "imp1".into(),
                        session_id: "s1".into(),
                        kind: SessionKind::Chat,
                        model: "m".into(),
                        work_conflicts: vec![],
                        work_conflict_details: Default::default(),
                        move_back: false,
                        expires_at: 9_999_999_999_999,
                    })
                }),
            )
            .route(
                "/v1/sessions/s1/move/activate",
                post(|| async {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(SessionMoveError {
                            code: ErrorCode::Internal,
                            message: "response dropped".into(),
                            reason: None,
                            available_models: Vec::new(),
                            background_commands: Vec::new(),
                        }),
                    )
                }),
            )
            .route(
                "/v1/sessions/move/import/imp1/cancel",
                post(|| async {
                    (
                        StatusCode::CONFLICT,
                        Json(SessionMoveError {
                            code: ErrorCode::Conflict,
                            message: "This session import has already been activated.".into(),
                            reason: Some(MoveReason::SessionExists),
                            available_models: Vec::new(),
                            background_commands: Vec::new(),
                        }),
                    )
                }),
            );

        let (_d1, source, h1) = spawn_fake(source_router).await;
        let (_d2, target, h2) = spawn_fake(target_router).await;

        let err = move_session(
            &source,
            &target,
            MoveRequest {
                session_id: "s1".into(),
                source_name: "local".into(),
                target_name: "5090".into(),
                existing_clone: None,
                model_override: None,
                stop_background_commands: false,
            },
            |_| {},
        )
        .await
        .expect_err("move must fail when activate fails");

        assert_eq!(err.step, MoveStep::Activate);
        assert!(!err.reclaimed, "must not reclaim when B cancel failed");
        assert_eq!(
            reclaim_calls.load(Ordering::SeqCst),
            0,
            "source reclaim must never be called unless target import cancel succeeded"
        );

        h1.abort();
        h2.abort();
    }

    #[tokio::test]
    async fn rework_2_client_checks_source_snapshot_on_confirm_error_and_activates_if_moved_out() {
        let import_cancel_calls = Arc::new(AtomicUsize::new(0));
        let import_cancel_srv = import_cancel_calls.clone();
        let activate_calls = Arc::new(AtomicUsize::new(0));
        let activate_srv = activate_calls.clone();
        let confirm_calls = Arc::new(AtomicUsize::new(0));
        let confirm_srv = confirm_calls.clone();

        // Source fails the first confirm HTTP response, but GET /v1/sessions/s1 shows movedOut
        // committed, and the idempotent retry returns the confirmation tailEvents.
        let source_router = Router::new()
            .route("/v1/info", get(|| async { Json(info_for("src-2")) }))
            .route(
                "/v1/sessions/s1/move/check",
                get(|| async {
                    Json(SessionMoveCheckResponse {
                        required_capability: None,
                        eligible: true,
                        reason: None,
                        message: None,
                        background_commands: Vec::new(),
                    })
                }),
            )
            .route(
                "/v1/sessions/s1/move/prepare",
                post(|| async {
                    Json(SessionMovePrepareResponse {
                        move_id: "m2".into(),
                        size_bytes: 4,
                        last_event_seq: 5,
                        expires_at: 9_999_999_999_999,
                    })
                }),
            )
            .route(
                "/v1/sessions/s1/move/bundle/m2",
                get(|| async { ([("content-type", "application/octet-stream")], "data") }),
            )
            .route(
                "/v1/sessions/s1/move/confirm",
                post(move || {
                    let calls = confirm_srv.clone();
                    async move {
                        if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                            (
                                StatusCode::INTERNAL_SERVER_ERROR,
                                Json(SessionMoveError {
                                    code: ErrorCode::Internal,
                                    message: "confirm response lost".into(),
                                    reason: None,
                                    available_models: Vec::new(),
                                    background_commands: Vec::new(),
                                }),
                            )
                                .into_response()
                        } else {
                            Json(SessionMoveConfirmResponse {
                                event_seq: 6,
                                target: "5090".into(),
                                tail_events: moved_out_tail("s1", "5090"),
                            })
                            .into_response()
                        }
                    }
                }),
            )
            .route(
                "/v1/sessions/s1",
                get(|| async {
                    let mut snap = SessionSnapshot::empty("s1");
                    snap.move_state = Some(SessionMove {
                        state: SessionMoveState::MovedOut,
                        target: Some("5090".into()),
                    });
                    Json(SessionReadResponse {
                        session: snap,
                        event_seq: 6,
                    })
                }),
            );

        let target_router = Router::new()
            .route("/v1/info", get(|| async { Json(info_for("dst-2")) }))
            .route(
                "/v1/sessions/move/import",
                post(|| async {
                    Json(SessionMoveImportResponse {
                        workspace_action: None,
                        workspace_path: None,
                        import_id: "imp2".into(),
                        session_id: "s1".into(),
                        kind: SessionKind::Chat,
                        model: "m".into(),
                        work_conflicts: vec![],
                        work_conflict_details: Default::default(),
                        move_back: false,
                        expires_at: 9_999_999_999_999,
                    })
                }),
            )
            .route(
                "/v1/sessions/move/import/imp2/cancel",
                post(move || {
                    let calls = import_cancel_srv.clone();
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Json(canter_protocol::SessionMoveCancelResponse {})
                    }
                }),
            )
            .route(
                "/v1/sessions/s1/move/activate",
                post(move |Json(params): Json<SessionMoveActivateParams>| {
                    let calls = activate_srv.clone();
                    async move { fake_target_activate(params, &calls) }
                }),
            );

        let (_d1, source, h1) = spawn_fake(source_router).await;
        let (_d2, target, h2) = spawn_fake(target_router).await;

        let outcome = move_session(
            &source,
            &target,
            MoveRequest {
                session_id: "s1".into(),
                source_name: "local".into(),
                target_name: "5090".into(),
                existing_clone: None,
                model_override: None,
                stop_background_commands: false,
            },
            |_| {},
        )
        .await
        .expect("must proceed to activate when source snapshot confirms movedOut");

        assert_eq!(outcome.session_id, "s1");
        assert_eq!(confirm_calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            import_cancel_calls.load(Ordering::SeqCst),
            0,
            "must NOT cancel target staged import when source already committed movedOut"
        );
        assert_eq!(activate_calls.load(Ordering::SeqCst), 1);

        // Verify the fake target rejects missing/empty tailEvents with 400 invalidBundle,
        // matching the real server.
        let err = target
            .move_activate(
                "s1",
                &SessionMoveActivateParams {
                    accepted_directory: None,
                    new_worktree: false,
                    work_choices: Default::default(),
                    existing_clone: None,
                    import_id: "imp2".into(),
                    from: "local".into(),
                    to: Some("5090".into()),
                    tail_events: Vec::new(),
                },
            )
            .await
            .expect_err("fake target must reject empty tailEvents with 400");
        match err {
            crate::client::MoveApiError::Server { status, reason, .. } => {
                assert_eq!(status, StatusCode::BAD_REQUEST);
                assert_eq!(reason, Some(MoveReason::InvalidBundle));
            }
            other => panic!("expected 400 InvalidBundle from fake target, got {other:?}"),
        }

        h1.abort();
        h2.abort();
    }
}
