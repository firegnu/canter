//! Shared client-side orchestrator for moving a session between two canter servers.
//! Used by both TUI `/move` and CLI `canter move`.

use crate::client::{Client, MoveApiError};
use axum::body::Bytes;
use canter_protocol::{
    BackgroundCommand, MoveReason, SessionMoveActivateParams, SessionMoveCancelParams,
    SessionMoveConfirmParams, SessionMovePrepareParams, SessionMoveReclaimParams, SessionSnapshot,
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
    let progress = Arc::new(Mutex::new(on_progress));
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

    // 3. Prepare on source (packs bundle, enters `moving` state).
    report(MoveProgress::Preparing);
    let prepared = source
        .move_prepare(
            &request.session_id,
            &SessionMovePrepareParams {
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
                let _ = target.move_import_cancel(&imported.import_id).await;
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

    // 5. Confirm on source (session becomes read-only `movedOut`).
    report(MoveProgress::Confirming {
        target: request.target_name.clone(),
    });
    if let Err(error) = source
        .move_confirm(
            &request.session_id,
            &SessionMoveConfirmParams {
                move_id: prepared.move_id.clone(),
                target: request.target_name.clone(),
            },
        )
        .await
    {
        let _ = target.move_import_cancel(&imported.import_id).await;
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

    // 6. Activate on target (with one retry on transient failure; reclaim source if still failing).
    report(MoveProgress::Activating {
        target: request.target_name.clone(),
    });
    let activate_params = SessionMoveActivateParams {
        import_id: imported.import_id.clone(),
        from: request.source_name.clone(),
        to: Some(request.target_name.clone()),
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
            let _ = target.move_import_cancel(&imported.import_id).await;
            let mut failure = MoveFailure::from_api(MoveStep::Activate, error);
            match source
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
