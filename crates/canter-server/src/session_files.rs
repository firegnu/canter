//! Raw session uploads live outside the daemon's protected state directory.
use super::{ApiError, ApiPath, App};
use axum::{
    Json,
    body::Body,
    extract::{Query, State},
    http::{HeaderMap, StatusCode, Uri, header::CONTENT_LENGTH},
    response::{IntoResponse, Response},
};
use canter_protocol::{ErrorCode, ErrorResponse, SessionFile, SessionFileParams};
use futures_util::StreamExt;
use rustix::fs::{
    AtFlags, Dir, FileType, Mode, OFlags, RenameFlags, mkdirat, openat, renameat_with, statat,
    unlinkat,
};
use std::{
    ffi::OsStr,
    fs::{self, File},
    io,
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::io::AsyncWriteExt;

pub(super) const MAX_BYTES: u64 = 100 * 1024 * 1024;
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub(crate) struct UploadRoot {
    // A daemon-configured base may itself be an OS alias (e.g. /tmp on macOS).
    base: PathBuf,
    relative: PathBuf,
}

impl UploadRoot {
    pub(crate) fn beside(state: &Path) -> Self {
        let mut name = state.file_name().unwrap_or_default().to_os_string();
        name.push("-uploads");
        Self {
            base: state.parent().unwrap_or(Path::new("/")).to_owned(),
            relative: name.into(),
        }
    }

    pub(crate) fn for_state(
        state: &Path,
        resolved_state: &Path,
        home: Option<&Path>,
        xdg: Option<&Path>,
    ) -> Self {
        let Some(home) = home.filter(|home| home.join(".canter") == state) else {
            // A configured path ending in ".." has no final name to suffix.
            return Self::beside(if state.file_name().is_some() {
                state
            } else {
                resolved_state
            });
        };
        if cfg!(target_os = "macos") {
            Self {
                base: home.into(),
                relative: "Library/Application Support/canter/uploads".into(),
            }
        } else if let Some(data) = xdg.filter(|path| path.is_absolute()) {
            Self {
                base: data.into(),
                relative: "canter/uploads".into(),
            }
        } else {
            Self {
                base: home.into(),
                relative: ".local/share/canter/uploads".into(),
            }
        }
    }

    pub(super) fn session_path(&self, id: &str) -> PathBuf {
        self.base.join(&self.relative).join(id)
    }

    pub(super) fn root_path(&self) -> PathBuf {
        self.base.join(&self.relative)
    }

    pub(super) fn sibling(&self, suffix: &str) -> Self {
        let name = self
            .relative
            .file_name()
            .expect("upload root name")
            .as_bytes();
        let prefix = name.strip_suffix(b"uploads").expect("upload root suffix");
        let mut name = OsStr::from_bytes(prefix).to_os_string();
        name.push(suffix);
        Self {
            base: self.base.clone(),
            relative: self.relative.with_file_name(name),
        }
    }

    pub(super) async fn chat_paths(&self, id: &str) -> io::Result<(String, PathBuf)> {
        let root = self.sibling("chats");
        let uploads = self.relative.clone();
        let id = id.to_owned();
        tokio::task::spawn_blocking(move || {
            let parent = root.open(true)?;
            ensure_directory(&parent, OsStr::new(&id))?;
            open_directory(&parent, OsStr::new(&id))?
                .set_permissions(fs::Permissions::from_mode(0o700))?;
            let cwd = root
                .session_path(&id)
                .into_os_string()
                .into_string()
                .map_err(|_| io::Error::other("Chat directory is not UTF-8"))?;
            // Only the configured base may be an OS alias. Never resolve a replacement upload-root symlink as a permitted location.
            Ok((cwd, root.base.canonicalize()?.join(uploads).join(id)))
        })
        .await?
    }

    pub(super) async fn work_skills(&self, id: &str) -> io::Result<PathBuf> {
        let root = self.sibling("work-skills");
        let id = id.to_owned();
        tokio::task::spawn_blocking(move || {
            let parent = root.open(true)?;
            ensure_directory(&parent, id.as_ref())?;
            let session = open_directory(&parent, id.as_ref())?;
            for (name, body) in [
                ("docx", include_str!("../../canter/skills/docx/SKILL.md")),
                ("pptx", include_str!("../../canter/skills/pptx/SKILL.md")),
                ("xlsx", include_str!("../../canter/skills/xlsx/SKILL.md")),
            ] {
                ensure_directory(&session, name.as_ref())?;
                let directory = open_directory(&session, name.as_ref())?;
                install_work_skill(&directory, body)?;
            }
            Ok(root.session_path(&id))
        })
        .await?
    }

    pub(super) fn open(&self, create: bool) -> io::Result<File> {
        if create {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&self.base)?;
        }
        let mut dir = File::open(&self.base)?;
        for component in &self.relative {
            if create {
                ensure_directory(&dir, component)?;
            }
            dir = open_directory(&dir, component)?;
        }
        if create {
            dir.set_permissions(fs::Permissions::from_mode(0o700))?;
        }
        Ok(dir)
    }
}

fn install_work_skill(directory: &File, body: &str) -> io::Result<()> {
    const NAME: &str = "SKILL.md";
    match statat(directory, NAME, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile => return Ok(()),
        Ok(_) => return Err(io::Error::other("Expected a regular Work skill file")),
        Err(rustix::io::Errno::NOENT) => {}
        Err(error) => return Err(error.into()),
    }
    let staging = format!(".skill-{}", uuid::Uuid::new_v4());
    let mut file = File::from(openat(
        directory,
        staging.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?);
    let mut publish = || -> io::Result<()> {
        std::io::Write::write_all(&mut file, body.as_bytes())?;
        file.sync_all()?;
        renameat_with(
            directory,
            staging.as_str(),
            directory,
            NAME,
            RenameFlags::NOREPLACE,
        )?;
        directory.sync_all()
    };
    publish().inspect_err(|_| {
        let _ = unlinkat(directory, staging.as_str(), AtFlags::empty());
    })
}

fn ensure_directory(parent: &File, name: &OsStr) -> io::Result<()> {
    match mkdirat(parent, name, Mode::RWXU) {
        Ok(()) => parent.sync_all(),
        Err(rustix::io::Errno::EXIST) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn open_directory(parent: &File, name: &OsStr) -> io::Result<File> {
    Ok(openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?
    .into())
}

// Own the new directory until publication, including when a request future is dropped.
struct PendingUpload {
    session: File,
    bucket: String,
    dir: File,
    staged: Option<String>,
}

impl PendingUpload {
    fn start(root: &UploadRoot, id: &str) -> io::Result<(Self, File)> {
        let root = root.open(true)?;
        ensure_directory(&root, id.as_ref())?;
        let session = open_directory(&root, id.as_ref())?;
        session.set_permissions(fs::Permissions::from_mode(0o700))?;
        let bucket = uuid::Uuid::new_v4().to_string();
        mkdirat(&session, bucket.as_str(), Mode::RWXU)?;
        let staged = format!(".upload-{}", uuid::Uuid::new_v4());
        let open_staged = || -> io::Result<(File, File)> {
            let dir = open_directory(&session, bucket.as_ref())?;
            dir.set_permissions(fs::Permissions::from_mode(0o700))?;
            let file = openat(
                &dir,
                staged.as_str(),
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::RUSR | Mode::WUSR,
            )?;
            Ok((dir, file.into()))
        };
        let (dir, file) = open_staged().inspect_err(|_| {
            let _ = unlinkat(&session, bucket.as_str(), AtFlags::REMOVEDIR);
        })?;
        let pending = Self {
            session,
            bucket,
            dir,
            staged: Some(staged),
        };
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        Ok((pending, file))
    }

    fn publish(mut self, name: &str) -> io::Result<()> {
        renameat_with(
            &self.dir,
            self.staged.as_deref().unwrap(),
            &self.dir,
            name,
            RenameFlags::NOREPLACE,
        )?;
        self.staged = Some(name.to_owned());
        self.dir.sync_all()?;
        self.session.sync_all()?;
        self.staged = None;
        Ok(())
    }
}

impl Drop for PendingUpload {
    fn drop(&mut self) {
        if let Some(name) = &self.staged {
            let _ = unlinkat(&self.dir, name.as_str(), AtFlags::empty());
            let _ = unlinkat(&self.session, self.bucket.as_str(), AtFlags::REMOVEDIR);
        }
    }
}

fn invalid(status: StatusCode, message: &str) -> Response {
    (
        status,
        Json(ErrorResponse {
            code: ErrorCode::InvalidRequest,
            message: message.into(),
        }),
    )
        .into_response()
}

fn too_large(limit: u64) -> Response {
    invalid(
        StatusCode::PAYLOAD_TOO_LARGE,
        &format!("file exceeds the upload limit of {limit} bytes"),
    )
}

fn storage_error<T>(_: T) -> Response {
    ApiError::internal().into_response()
}

pub(super) async fn upload(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
) -> Result<Json<SessionFile>, Response> {
    // Query replaces malformed UTF-8. Reject it before using the decoded name.
    percent_encoding::percent_decode_str(uri.query().unwrap_or_default())
        .decode_utf8()
        .map_err(|_| invalid(StatusCode::BAD_REQUEST, "invalid file name"))?;
    let Query(params) = Query::<SessionFileParams>::try_from_uri(&uri)
        .map_err(|_| ApiError::invalid().into_response())?;
    let length = headers
        .get(CONTENT_LENGTH)
        .map(|value| {
            value
                .to_str()
                .ok()
                .and_then(|value| value.parse::<u64>().ok())
                .ok_or(())
        })
        .transpose()
        .map_err(|_| invalid(StatusCode::BAD_REQUEST, "invalid Content-Length"))?;
    store(
        &app,
        &id,
        params.name,
        length,
        body,
        MAX_BYTES,
        IDLE_TIMEOUT,
    )
    .await
}

pub(super) async fn store(
    app: &App,
    id: &str,
    name: String,
    length: Option<u64>,
    body: Body,
    limit: u64,
    idle: Duration,
) -> Result<Json<SessionFile>, Response> {
    if name.is_empty()
        || matches!(name.as_str(), "." | "..")
        || name.len() > 255
        || name.contains('/')
        || name.contains(char::is_control)
    {
        return Err(invalid(StatusCode::BAD_REQUEST, "invalid file name"));
    }
    if length.is_some_and(|n| n > limit) {
        return Err(too_large(limit));
    }
    let operation = app.session_locks.lock(id).await;
    let session = app
        .session_locked(id, operation.clone())
        .await
        .map_err(IntoResponse::into_response)?;
    if app.moves.is_moving(id).await {
        return Err(ApiError::new(
            ErrorCode::Conflict,
            "This session is currently being moved.",
        )
        .into_response());
    }
    let readiness = session.move_readiness().await;
    if let Some(target) = readiness.moved_out_target {
        return Err(ApiError::session_moved(target.as_deref()).into_response());
    }
    if readiness.moving {
        return Err(ApiError::new(
            ErrorCode::Conflict,
            "This session is currently being moved.",
        )
        .into_response());
    }
    let root = app.upload_root.clone();
    let directory = root.base.join(&root.relative).join(id);
    let id = id.to_owned();
    // Serialize directory creation with session deletion, but never hold the session lock
    // while waiting for a client to send bytes.
    let (pending, file) = tokio::task::spawn_blocking(move || {
        let _operation = operation;
        PendingUpload::start(&root, &id)
    })
    .await
    .map_err(storage_error)?
    .map_err(storage_error)?;
    let path = directory
        .join(&pending.bucket)
        .join(&name)
        .into_os_string()
        .into_string()
        .map_err(storage_error)?;
    let size_bytes = receive(body, file, length, limit, idle).await?;
    let saved_name = name.clone();
    tokio::task::spawn_blocking(move || pending.publish(&saved_name))
        .await
        .map_err(storage_error)?
        .map_err(storage_error)?;
    Ok(Json(SessionFile {
        path,
        name,
        size_bytes,
    }))
}

async fn receive(
    body: Body,
    file: File,
    length: Option<u64>,
    limit: u64,
    idle: Duration,
) -> Result<u64, Response> {
    let mut file = tokio::fs::File::from_std(file);
    let mut stream = body
        .into_data_stream()
        .filter(|chunk| std::future::ready(!matches!(chunk, Ok(bytes) if bytes.is_empty())));
    let mut size = 0;
    while let Some(chunk) = tokio::time::timeout(idle, stream.next())
        .await
        .map_err(|_| {
            invalid(
                StatusCode::REQUEST_TIMEOUT,
                "upload timed out waiting for data",
            )
        })?
    {
        let chunk = chunk.map_err(|_| invalid(StatusCode::BAD_REQUEST, "incomplete upload"))?;
        size += chunk.len() as u64;
        if size > limit {
            return Err(too_large(limit));
        }
        file.write_all(&chunk).await.map_err(storage_error)?;
    }
    if length.is_some_and(|n| n != size) {
        return Err(invalid(StatusCode::BAD_REQUEST, "incomplete upload"));
    }
    file.flush().await.map_err(storage_error)?;
    file.sync_all().await.map_err(storage_error)?;
    Ok(size)
}

// Check the live paths after retention has run. Checking sessions before trash also
// preserves an upload while the daemon atomically moves its session into trash.
pub(super) fn cleanup_orphans(app: &App) -> io::Result<()> {
    cleanup_root(app, &app.upload_root)?;
    cleanup_root(app, &app.upload_root.sibling("chats"))?;
    cleanup_root(app, &app.upload_root.sibling("work-skills"))
}

fn cleanup_root(app: &App, storage: &UploadRoot) -> io::Result<()> {
    let root = match storage.open(false) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        result => result?,
    };
    let trash = app.home.join("trash");
    for entry in Dir::read_from(&root)? {
        let entry = entry?;
        let name = entry.file_name();
        let Ok(id) = name.to_str() else { continue };
        let Ok(session) = app.store.session_dir(id) else {
            continue;
        };
        let Some(_operation) = app.session_locks.try_lock(id) else {
            continue;
        };
        let remove_if_orphan = || -> io::Result<()> {
            if missing(&session)? && missing(&trash.join(id))? {
                let kind = statat(&root, name, AtFlags::SYMLINK_NOFOLLOW)?;
                if FileType::from_raw_mode(kind.st_mode) == FileType::Directory {
                    remove_directory(&root, OsStr::new(id))?;
                }
            }
            Ok(())
        };
        if let Err(error) = remove_if_orphan() {
            eprintln!("Warning: could not clean uploads for session {id}: {error}");
        }
    }
    Ok(())
}

fn missing(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error),
    }
}

fn remove_directory(parent: &File, name: &OsStr) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let directory = open_directory(parent, name)?;
    for entry in Dir::read_from(&directory)? {
        let entry = entry?;
        let child = entry.file_name();
        if matches!(child.to_bytes(), b"." | b"..") {
            continue;
        }
        let stat = statat(&directory, child, AtFlags::SYMLINK_NOFOLLOW)?;
        if FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
            remove_directory(&directory, OsStr::from_bytes(child.to_bytes()))?;
        } else {
            unlinkat(&directory, child, AtFlags::empty())?;
        }
    }
    Ok(unlinkat(parent, name, AtFlags::REMOVEDIR)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_root_follows_the_process_home_and_custom_state_directory() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let state = home.join(".canter");
        let data = temp.path().join("data");
        for xdg in [None, Some(Path::new("relative")), Some(data.as_path())] {
            let root = UploadRoot::for_state(&state, &state, Some(&home), xdg);
            let expected = if cfg!(target_os = "macos") {
                home.join("Library/Application Support/canter/uploads")
            } else if xdg == Some(data.as_path()) {
                data.join("canter/uploads")
            } else {
                home.join(".local/share/canter/uploads")
            };
            root.open(true).unwrap();
            assert_eq!(root.base.join(root.relative), expected);
            assert!(expected.is_dir());
        }
        let custom = temp.path().join("custom/");
        let root = UploadRoot::for_state(&custom, &custom, Some(&home), Some(&data));
        root.open(true).unwrap();
        assert!(temp.path().join("custom-uploads").is_dir());
    }
}
