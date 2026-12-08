use super::{file, untracked::BINARY_PROBE};
use crate::http::{ApiError, ApiPath, App};
use axum::{
    Json,
    extract::{Query, State, rejection::QueryRejection},
};
use canter_core::Session;
use canter_protocol::{
    ErrorCode, SessionSettings, WorkspaceSearch, WorkspaceSearchMatch, WorkspaceSearchParams,
};
use regex::{Regex, RegexBuilder};
use std::{
    collections::BTreeMap,
    io::{self, Read},
    path::Path,
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt},
    sync::mpsc,
    time::{Instant, timeout, timeout_at},
};
use tokio_util::sync::CancellationToken;

const MATCH_LIMIT: usize = 500;
const FILE_LIMIT: u64 = 8 * 1024 * 1024;
const WINDOW: usize = 300;
const BEFORE: usize = 100;

pub(in crate::http) async fn search(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
    params: Result<Query<WorkspaceSearchParams>, QueryRejection>,
) -> Result<Json<WorkspaceSearch>, ApiError> {
    let Query(mut params) = params.map_err(|_| ApiError::invalid())?;
    timeout(Duration::from_secs(8), async {
        let session = app.session(&id).await?;
        params.q = params.q.trim().to_owned();
        if params.q.is_empty() {
            return Err(ApiError::new(
                ErrorCode::InvalidRequest,
                "query must not be empty",
            ));
        }
        let (settings, env) = session.workspace_context().await;
        let roots: Vec<_> = std::iter::once(settings.cwd.clone())
            .chain(settings.additional_directories.iter().cloned())
            .collect();
        let deadline = Instant::now() + Duration::from_secs(5);
        let cancel = CancellationToken::new();
        let _guard = cancel.clone().drop_guard();
        let (send, paths) = mpsc::channel(32);
        let walk = async move {
            tokio::select! {
                _ = send.closed() => Ok(false),
                result = timeout_at(deadline, enumerate(&roots, env, &send)) => match result {
                    Ok(result) => result.map(|()| false).map_err(|_| ApiError::internal()),
                    Err(_) => Ok(true),
                }
            }
        };
        let read = async move {
            tokio::task::spawn_blocking(move || {
                collect(session, settings, params, paths, deadline, cancel)
            })
            .await
            .map_err(|_| ApiError::internal())?
        };
        let (walk_timed_out, mut result) = tokio::try_join!(walk, read)?;
        result.incomplete |= walk_timed_out;
        Ok(Json(result))
    })
    .await
    .map_err(|_| ApiError::new(ErrorCode::Internal, "searching workspace timed out"))?
}

async fn enumerate(
    roots: &[String],
    env: BTreeMap<String, String>,
    send: &mpsc::Sender<String>,
) -> io::Result<()> {
    let mut child = tokio::process::Command::new(std::env::current_exe()?)
        .arg(crate::WORKSPACE_SEARCH_WORKER_ARGUMENT)
        .env_clear()
        .envs(env)
        .current_dir(&roots[0])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let mut input = child.stdin.take().unwrap();
    input.write_all(&serde_json::to_vec(roots)?).await?;
    drop(input);
    let mut paths = tokio::io::BufReader::new(child.stdout.take().unwrap()).lines();
    while let Some(path) = paths.next_line().await? {
        if send.send(path).await.is_err() {
            return Ok(());
        }
    }
    if !child.wait().await?.success() {
        return Err(io::Error::other("workspace search worker failed"));
    }
    Ok(())
}

fn collect(
    session: Session,
    settings: SessionSettings,
    params: WorkspaceSearchParams,
    mut paths: mpsc::Receiver<String>,
    deadline: Instant,
    cancel: CancellationToken,
) -> Result<WorkspaceSearch, ApiError> {
    let pattern = RegexBuilder::new(&regex::escape(&params.q))
        .case_insensitive(!params.case_sensitive.unwrap_or(false))
        .build()
        .map_err(|_| ApiError::internal())?;
    let cwd = Path::new(&settings.cwd)
        .canonicalize()
        .map_err(|_| ApiError::internal())?;
    let stopped = || cancel.is_cancelled() || Instant::now() >= deadline;
    let mut result = WorkspaceSearch {
        query: params.q,
        matches: Vec::new(),
        truncated: false,
        incomplete: false,
    };
    'files: while let Some(path) = paths.blocking_recv() {
        if stopped() {
            break;
        }
        let requested = Path::new(&settings.cwd).join(&path);
        let Ok(physical) = file::resolve_inside(&session, &settings, &requested) else {
            continue;
        };
        // Skip a candidate replaced with a link since enumeration. The descriptor
        // walk in open_regular pins the same spelling during the open itself.
        if physical != cwd.join(&path) || stopped() {
            continue;
        }
        let Some(bytes) = read_candidate(&physical, &stopped) else {
            continue;
        };
        for (index, line) in bytes.split(|&b| b == b'\n').enumerate() {
            if stopped() {
                break 'files;
            }
            let line = String::from_utf8_lossy(line.strip_suffix(b"\r").unwrap_or(line));
            if let Some(found) = pattern.find(&line) {
                if result.matches.len() == MATCH_LIMIT {
                    result.truncated = true;
                    break 'files;
                }
                result.matches.push(snippet(
                    &path,
                    index as u32 + 1,
                    &line,
                    found.start(),
                    &pattern,
                ));
            }
        }
    }
    result.incomplete = Instant::now() >= deadline;
    Ok(result)
}

fn read_candidate(path: &Path, stopped: &impl Fn() -> bool) -> Option<Vec<u8>> {
    let file = file::open_regular(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > FILE_LIMIT || stopped() {
        return None;
    }
    let mut file = file.take(meta.len());
    let mut bytes = Vec::new();
    file.by_ref()
        .take(BINARY_PROBE as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.contains(&0) {
        return None;
    }
    while file.limit() > 0 {
        if stopped() {
            return None;
        }
        if file.by_ref().take(64 * 1024).read_to_end(&mut bytes).ok()? == 0 {
            break;
        }
    }
    Some(bytes)
}

fn snippet(
    path: &str,
    number: u32,
    line: &str,
    first: usize,
    pattern: &Regex,
) -> WorkspaceSearchMatch {
    let start = if line.char_indices().nth(WINDOW).is_some() {
        line[..first]
            .char_indices()
            .rev()
            .nth(BEFORE - 1)
            .map_or(0, |(i, _)| i)
    } else {
        0
    };
    let tail = &line[start..];
    let end = tail
        .char_indices()
        .nth(WINDOW)
        .map_or(tail.len(), |(i, _)| i);
    let text = &tail[..end];
    let mut ranges = Vec::new();
    let (mut last, mut offset) = (0, 0);
    for hit in pattern.find_iter(text) {
        let from = offset + text[last..hit.start()].encode_utf16().count() as u32;
        offset = from + hit.as_str().encode_utf16().count() as u32;
        ranges.push([from, offset]);
        last = hit.end();
    }
    WorkspaceSearchMatch {
        path: path.to_owned(),
        line: number,
        text: text.to_owned(),
        ranges,
        clipped_before: start != 0,
        clipped_after: end < tail.len(),
    }
}
