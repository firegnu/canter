use super::*;
use std::{collections::BinaryHeap, fs, io};

const MAX_ENTRIES: usize = 1000;

pub(super) async fn list(
    State(app): State<Arc<App>>,
    params: Result<Query<DirectoryListParams>, QueryRejection>,
) -> Result<Json<DirectoryListResponse>, ApiError> {
    let Query(params) = params.map_err(|_| ApiError::invalid())?;
    let home = &app.session_environment.home;
    let expanded = match params.path.as_deref().unwrap_or("") {
        "" | "~" => home.clone(),
        path if path.starts_with("~/") => format!("{}{}", home.trim_end_matches('/'), &path[1..]),
        path if path.starts_with('/') => path.to_owned(),
        _ => {
            return Err(ApiError::new(
                ErrorCode::InvalidRequest,
                "path must be absolute",
            ));
        }
    };
    tokio::time::timeout(
        Duration::from_secs(5),
        tokio::task::spawn_blocking(move || {
            let path = expanded.trim_end_matches('/');
            read_directory(if path.is_empty() { "/" } else { path })
        }),
    )
    .await
    .map_err(|_| ApiError::new(ErrorCode::Internal, "listing directory timed out"))?
    .map_err(|_| ApiError::internal())?
    .map(Json)
}

fn read_directory(path: &str) -> Result<DirectoryListResponse, ApiError> {
    let mut names = BinaryHeap::new();
    let mut truncated = false;
    for entry in fs::read_dir(path).map_err(read_error)? {
        let entry = entry.map_err(read_error)?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !entry
            .file_type()
            .is_ok_and(|kind| kind.is_dir() || (kind.is_symlink() && entry.path().is_dir()))
        {
            continue;
        }
        // Keep only the smallest names even when the directory is very large.
        names.push(name);
        if names.len() > MAX_ENTRIES {
            names.pop();
            truncated = true;
        }
    }
    let parent = path.trim_end_matches('/');
    let entries = names
        .into_sorted_vec()
        .into_iter()
        .map(|name| DirectoryEntry {
            path: format!("{parent}/{name}"),
            name,
        })
        .collect();
    Ok(DirectoryListResponse {
        path: path.to_owned(),
        entries,
        truncated,
    })
}

fn read_error(error: io::Error) -> ApiError {
    let message = match error.kind() {
        io::ErrorKind::NotFound => "directory not found",
        io::ErrorKind::NotADirectory => "not a directory",
        io::ErrorKind::PermissionDenied => "permission denied",
        _ => return ApiError::internal(),
    };
    ApiError::new(ErrorCode::InvalidRequest, message)
}
