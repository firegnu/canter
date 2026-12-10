use super::{git, untracked};
use crate::http::{ApiError, ApiPath, App};
use axum::{
    Json,
    extract::{Query, State, rejection::QueryRejection},
};
use canter_core::Session;
use canter_protocol::{ErrorCode, SessionSettings, WorkspaceFile, WorkspaceFileParams};
use rustix::fs::{AtFlags, FileType, Mode, OFlags, openat, statat};
use std::{
    fs::File,
    io::{self, Read},
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio_util::sync::CancellationToken;

const TEXT_LIMIT: usize = 1024 * 1024;
const COUNT_LIMIT: u64 = 64 * 1024 * 1024;

pub(in crate::http) async fn file(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
    params: Result<Query<WorkspaceFileParams>, QueryRejection>,
) -> Result<Json<WorkspaceFile>, ApiError> {
    let Query(params) = params.map_err(|_| invalid("invalid line range"))?;
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    tokio::time::timeout(Duration::from_secs(5), async move {
        let session = app.session(&id).await?;
        if params.path.is_empty() {
            return Err(invalid("path is required"));
        }
        let (settings, _) = session.workspace_context().await;
        tokio::task::spawn_blocking(move || read_file(&session, &settings, params, &cancel))
            .await
            .map_err(|_| ApiError::internal())?
            .map(Json)
    })
    .await
    .map_err(|_| ApiError::new(ErrorCode::Internal, "reading file timed out"))?
}

fn invalid(message: &'static str) -> ApiError {
    ApiError::new(ErrorCode::InvalidRequest, message)
}

pub(super) fn read_error(error: io::Error) -> ApiError {
    match error.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => invalid("file not found"),
        io::ErrorKind::PermissionDenied if error.raw_os_error().is_none() => {
            invalid("protected path")
        }
        io::ErrorKind::PermissionDenied => invalid("permission denied"),
        _ => ApiError::internal(),
    }
}

pub(super) fn resolve_inside(
    session: &Session,
    settings: &SessionSettings,
    requested: &Path,
) -> Result<PathBuf, ApiError> {
    let physical = session
        .resolve_workspace_file(requested)
        .map_err(read_error)?;
    let inside = std::iter::once(&settings.cwd)
        .chain(&settings.additional_directories)
        .filter_map(|root| Path::new(root).canonicalize().ok())
        .any(|root| physical.starts_with(&root) && root.is_dir());
    if !inside {
        return Err(invalid("outside the workspace"));
    }
    // The shared tool resolver permits missing tails for writes. Require the
    // original spelling (including any component before `..`) to exist for reads.
    if requested.canonicalize().map_err(read_error)? != physical {
        return Err(ApiError::internal());
    }
    Ok(physical)
}

pub(super) fn open_workspace_file(
    session: &Session,
    settings: &SessionSettings,
    path: &str,
) -> Result<(PathBuf, File, u64), ApiError> {
    let requested = Path::new(&settings.cwd).join(path);
    let physical = resolve_inside(session, settings, &requested)?;
    let file = open_regular(&physical)?;
    let meta = file.metadata().map_err(read_error)?;
    if !meta.is_file() {
        return Err(invalid("not a file"));
    }
    Ok((requested, file, meta.len()))
}

fn read_file(
    session: &Session,
    settings: &SessionSettings,
    params: WorkspaceFileParams,
    cancel: &CancellationToken,
) -> Result<WorkspaceFile, ApiError> {
    let (requested, file, size) = open_workspace_file(session, settings, &params.path)?;
    let mut display = PathBuf::new();
    for component in requested.components() {
        match component {
            Component::ParentDir => {
                display.pop();
            }
            Component::CurDir => {}
            part => display.push(part),
        }
    }
    let mut file = file.take(size);
    let mut probe = Vec::new();
    file.by_ref()
        .take(untracked::BINARY_PROBE as u64)
        .read_to_end(&mut probe)
        .map_err(read_error)?;
    let binary = probe.contains(&0);
    let mut result = WorkspaceFile {
        path: display.to_string_lossy().into_owned(),
        text: None,
        start_line: 1,
        end_line: None,
        total_bytes: size,
        total_lines: None,
        truncated: false,
        binary,
    };
    if !binary {
        result.start_line = params.start_line.unwrap_or(1);
        let end = params.end_line.unwrap_or(u64::MAX);
        if result.start_line == 0 || end < result.start_line {
            return Err(invalid("invalid line range"));
        }
        read_text(probe.as_slice().chain(file), &mut result, end, cancel)?;
    }
    Ok(result)
}

pub(super) fn open_regular(path: &Path) -> Result<File, ApiError> {
    // Pin the checked physical path component by component, as for untracked diffs.
    let name = path.file_name().ok_or_else(|| invalid("not a file"))?;
    let parent = path
        .parent()
        .and_then(|p| p.strip_prefix("/").ok())
        .ok_or_else(ApiError::internal)?;
    let dir =
        untracked::directories(File::open("/").map_err(read_error)?, parent).map_err(read_error)?;
    let stat = statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW).map_err(|e| read_error(e.into()))?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(invalid("not a file"));
    }
    openat(
        &dir,
        name,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY,
        Mode::empty(),
    )
    .map(File::from)
    .map_err(|e| read_error(e.into()))
}

fn read_text(
    mut input: impl Read,
    result: &mut WorkspaceFile,
    end: u64,
    cancel: &CancellationToken,
) -> Result<(), ApiError> {
    let count = result.total_bytes <= COUNT_LIMIT;
    let mut text = String::new();
    let mut line = Vec::new();
    let mut number = 1;
    let mut unterminated = false;
    let mut buf = [0; 32 * 1024];
    while count || (!result.truncated && number <= end) {
        if cancel.is_cancelled() {
            return Err(ApiError::internal());
        }
        let n = input.read(&mut buf).map_err(read_error)?;
        if n == 0 {
            break;
        }
        let bytes = &buf[..n];
        unterminated = !bytes.ends_with(b"\n");
        if result.truncated || number > end {
            number += untracked::newlines(bytes);
            continue;
        }
        for part in bytes.split_inclusive(|&b| b == b'\n') {
            let newline = part.ends_with(b"\n");
            if !result.truncated && (result.start_line..=end).contains(&number) {
                let remaining = TEXT_LIMIT - text.len();
                // One extra byte distinguishes an exact fit from a clipped line.
                let keep = part.len().min(remaining + 1 - line.len());
                line.extend_from_slice(&part[..keep]);
                if newline || line.len() > remaining {
                    append_line(&line, number, &mut text, result);
                    line.clear();
                }
            }
            number += u64::from(newline);
        }
    }
    if !line.is_empty() {
        append_line(&line, number, &mut text, result);
    }
    if count {
        result.total_lines = Some(number - 1 + u64::from(unterminated));
    }
    result.text = Some(text);
    Ok(())
}

fn append_line(line: &[u8], number: u64, text: &mut String, result: &mut WorkspaceFile) {
    let line = String::from_utf8_lossy(line);
    if line.len() <= TEXT_LIMIT - text.len() {
        text.push_str(&line);
    } else {
        result.truncated = true;
        if !text.is_empty() {
            return;
        }
        text.push_str(git::prefix(&line, TEXT_LIMIT));
    }
    result.end_line = Some(number);
}
