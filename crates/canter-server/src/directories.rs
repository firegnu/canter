use super::*;
use std::{
    collections::BinaryHeap,
    fs,
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    path::Path as FsPath,
    time::Instant,
};

const MAX_ENTRIES: usize = 1000;
const CHILD_SCAN_BUDGET: Duration = Duration::from_secs(2);

pub(super) async fn list(
    State(app): State<Arc<App>>,
    params: Result<Query<DirectoryListParams>, QueryRejection>,
) -> Result<Json<DirectoryListResponse>, ApiError> {
    let Query(params) = params.map_err(|_| ApiError::invalid())?;
    let path = expand_path(
        params
            .path
            .as_deref()
            .filter(|p| !p.is_empty())
            .unwrap_or("~"),
        &app.session_environment.home,
    )?;
    blocking("listing directory timed out", move || {
        read_directory(path, params.entries.unwrap_or(true))
    })
    .await
}

pub(super) fn expand_path(path: &str, home: &str) -> Result<String, ApiError> {
    let expanded = match path {
        "~" => home.to_owned(),
        path if path.starts_with("~/") => format!("{}{}", home.trim_end_matches('/'), &path[1..]),
        path if path.starts_with('/') => path.to_owned(),
        _ => {
            return Err(ApiError::new(
                ErrorCode::InvalidRequest,
                "path must be absolute",
            ));
        }
    };
    let trimmed = expanded.trim_end_matches('/');
    Ok(if trimmed.is_empty() { "/" } else { trimmed }.to_owned())
}

async fn blocking<T: Send + 'static>(
    timeout: &'static str,
    operation: impl FnOnce() -> Result<T, ApiError> + Send + 'static,
) -> Result<Json<T>, ApiError> {
    tokio::time::timeout(
        Duration::from_secs(5),
        tokio::task::spawn_blocking(operation),
    )
    .await
    .map_err(|_| ApiError::new(ErrorCode::Internal, timeout))?
    .map_err(|_| ApiError::internal())?
    .map(Json)
}

fn read_directory(path: String, list_entries: bool) -> Result<DirectoryListResponse, ApiError> {
    let mut names = BinaryHeap::new();
    let mut truncated = false;
    if list_entries {
        for entry in fs::read_dir(&path).map_err(read_error)? {
            let entry = entry.map_err(read_error)?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let Ok(Some(symlink)) = directory_symlink(&entry) else {
                continue;
            };
            // Keep only the smallest names even when the directory is very large.
            names.push((name, symlink));
            if names.len() > MAX_ENTRIES {
                names.pop();
                truncated = true;
            }
        }
    } else if !fs::metadata(&path).map_err(read_error)?.is_dir() {
        return Err(ApiError::new(ErrorCode::InvalidRequest, "not a directory"));
    }
    let parent = path.trim_end_matches('/');
    let deadline = Instant::now() + CHILD_SCAN_BUDGET;
    let entries = names
        .into_sorted_vec()
        .into_iter()
        .map(|(name, symlink)| describe(format!("{parent}/{name}"), symlink, deadline))
        .collect();
    Ok(DirectoryListResponse {
        git: directory_git(FsPath::new(&path)),
        path,
        entries,
        truncated,
    })
}

// Some(false) is a directory, Some(true) a link to a directory.
fn directory_symlink(entry: &fs::DirEntry) -> io::Result<Option<bool>> {
    let kind = entry.file_type()?;
    if kind.is_symlink() {
        return match fs::metadata(entry.path()) {
            Ok(target) => Ok(target.is_dir().then_some(true)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        };
    }
    Ok(kind.is_dir().then_some(false))
}

fn describe(path: String, symlink: bool, deadline: Instant) -> DirectoryEntry {
    let children = fs::read_dir(&path);
    DirectoryEntry {
        name: path.rsplit('/').next().unwrap().to_owned(),
        git: directory_git(FsPath::new(&path)),
        readable: children.is_ok(),
        has_subdirectories: children
            .ok()
            .and_then(|children| has_subdirectories(children, deadline)),
        symlink,
        path,
    }
}

fn has_subdirectories(children: fs::ReadDir, deadline: Instant) -> Option<bool> {
    if Instant::now() >= deadline {
        return None;
    }
    for (index, child) in children.enumerate() {
        if index == MAX_ENTRIES || Instant::now() >= deadline {
            return None;
        }
        let child = child.ok()?;
        if !child.file_name().as_encoded_bytes().starts_with(b".")
            && directory_symlink(&child).ok()?.is_some()
        {
            return Some(true);
        }
    }
    Some(false)
}

// .git pointers and HEAD are small text files. Bound the read even if a file
// grows while it is open, and avoid waiting on special files such as FIFOs.
fn git_text(path: &FsPath) -> Option<String> {
    const LIMIT: u64 = 64 * 1024;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > LIMIT {
        return None;
    }
    let mut text = String::new();
    file.take(LIMIT + 1).read_to_string(&mut text).ok()?;
    (text.len() as u64 <= LIMIT).then_some(text)
}

fn directory_git(path: &FsPath) -> Option<DirectoryGit> {
    let marker = path.join(".git");
    let kind = fs::metadata(&marker).ok()?.file_type();
    let (kind, git_dir) = if kind.is_dir() {
        (DirectoryGitKind::Repository, marker)
    } else if kind.is_file() {
        let text = git_text(&marker)?;
        let target = text.strip_prefix("gitdir: ")?.trim();
        if target.is_empty() || target.contains('\0') {
            return None;
        }
        let git_dir = path.join(target);
        let kind = if git_dir.join("commondir").is_file() {
            DirectoryGitKind::Worktree
        } else {
            DirectoryGitKind::Submodule
        };
        (kind, git_dir)
    } else {
        return None;
    };
    let branch = git_text(&git_dir.join("HEAD"))
        .and_then(|head| workspace::branch_from_head(&head))
        .filter(|branch| !branch.is_empty());
    Some(DirectoryGit { kind, branch })
}

pub(super) async fn search(
    State(app): State<Arc<App>>,
    params: Result<Query<DirectorySearchParams>, QueryRejection>,
) -> Result<Json<DirectorySearchResponse>, ApiError> {
    let Query(params) = params.map_err(|_| ApiError::invalid())?;
    let query = params.q.trim().to_owned();
    if query.is_empty() {
        return Err(ApiError::new(
            ErrorCode::InvalidRequest,
            "query must not be empty",
        ));
    }
    let home = app.session_environment.home.clone();
    blocking("searching directories timed out", move || {
        let mut search = DirectorySearch {
            needle: query.to_lowercase(),
            deadline: Instant::now() + Duration::from_secs(3),
            matches: BTreeMap::new(),
            truncated: false,
        };
        let home = FsPath::new(&home);
        let complete =
            has_git_marker(home) || search.visit(fs::read_dir(home).map_err(read_error)?, 1);
        let deadline = search.deadline.min(Instant::now() + CHILD_SCAN_BUDGET);
        let entries = search
            .matches
            .into_iter()
            .map(|((_, _, path), symlink)| describe(path, symlink, deadline))
            .collect();
        Ok(DirectorySearchResponse {
            query,
            entries,
            truncated: search.truncated,
            incomplete: !complete,
        })
    })
    .await
}

fn has_git_marker(path: &FsPath) -> bool {
    fs::metadata(path.join(".git")).is_ok_and(|m| m.is_dir() || m.is_file())
}

struct DirectorySearch {
    needle: String,
    deadline: Instant,
    // Key order gives repositories first, then shallower depth, then path bytes.
    matches: BTreeMap<(bool, u8, String), bool>,
    truncated: bool,
}

impl DirectorySearch {
    fn visit(&mut self, children: fs::ReadDir, depth: u8) -> bool {
        for entry in children {
            if Instant::now() >= self.deadline {
                return false;
            }
            let Ok(entry) = entry else { continue };
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if name.starts_with('.')
                || matches!(name.as_str(), "node_modules" | "target" | "__pycache__")
                || (depth == 1 && name == "Library")
            {
                continue;
            }
            let Ok(Some(symlink)) = directory_symlink(&entry) else {
                continue;
            };
            let path = entry.path();
            let repository = has_git_marker(&path);
            if name.to_lowercase().contains(&self.needle) {
                self.matches.insert(
                    (!repository, depth, path.to_str().unwrap().to_owned()),
                    symlink,
                );
                if self.matches.len() > 50 {
                    self.matches.pop_last();
                    self.truncated = true;
                }
            }
            if depth < 5
                && !symlink
                && !repository
                && let Ok(children) = fs::read_dir(path)
                && !self.visit(children, depth + 1)
            {
                return false;
            }
        }
        true
    }
}

pub(super) async fn create(
    State(app): State<Arc<App>>,
    params: Result<Json<DirectoryCreateParams>, JsonRejection>,
) -> Result<Json<DirectoryCreateResponse>, ApiError> {
    let path = expand_path(&body(params)?.path, &app.session_environment.home)?;
    if path.split('/').any(|part| matches!(part, "." | "..")) || path.contains('\0') {
        return Err(ApiError::new(
            ErrorCode::InvalidRequest,
            "invalid directory name",
        ));
    }
    blocking("creating directory timed out", move || {
        fs::create_dir(&path).map_err(|error| {
            let message = match error.kind() {
                io::ErrorKind::AlreadyExists => {
                    return ApiError::new(ErrorCode::Conflict, "already exists");
                }
                io::ErrorKind::NotFound => "parent directory not found",
                io::ErrorKind::NotADirectory => "not a directory",
                io::ErrorKind::PermissionDenied => "permission denied",
                _ if error.raw_os_error() == Some(nix::libc::ENAMETOOLONG) => {
                    "invalid directory name"
                }
                _ => return ApiError::internal(),
            };
            ApiError::new(ErrorCode::InvalidRequest, message)
        })?;
        Ok(DirectoryCreateResponse { path })
    })
    .await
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
