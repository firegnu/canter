//! Explicit client Git actions using the session or server-default environment.
use super::*;
use canter_protocol::WorkspaceGitReason as Reason;
use process::{Output, capture};
use std::{
    collections::HashSet,
    ffi::OsStr,
    io,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex as StdMutex},
};
use tokio::process::Command;

pub(in crate::http) mod process;
mod remote;
pub(in crate::http) mod worktrees;
pub(in crate::http) use remote::{push, upstream};
mod discard;
pub(in crate::http) use discard::discard;

type Result<T> = std::result::Result<T, Error>;

pub(in crate::http) enum Error {
    Api(ApiError),
    Git(WorkspaceGitError),
}

impl Error {
    fn invalid(message: &str) -> Self {
        Self::Api(ApiError::new(ErrorCode::InvalidRequest, message))
    }

    fn git(message: &str, reason: Option<Reason>, output: Option<String>) -> Self {
        let code = match reason {
            Some(
                Reason::Busy
                | Reason::Locked
                | Reason::PushRejected
                | Reason::BranchExists
                | Reason::BranchInUse
                | Reason::LocationExists
                | Reason::MainWorktree
                | Reason::Dirty
                | Reason::WorktreeLocked
                | Reason::InUse
                | Reason::Changed,
            ) => ErrorCode::Conflict,
            Some(Reason::TimedOut) => ErrorCode::Internal,
            _ => ErrorCode::InvalidRequest,
        };
        Self::Git(WorkspaceGitError {
            code,
            message: message.into(),
            reason,
            output,
        })
    }
}

impl From<ApiError> for Error {
    fn from(error: ApiError) -> Self {
        Self::Api(error)
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::invalid(&error.to_string())
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        match self {
            Self::Api(error) => error.into_response(),
            Self::Git(error) => {
                let status = match error.code {
                    ErrorCode::Conflict => StatusCode::CONFLICT,
                    ErrorCode::Internal => StatusCode::INTERNAL_SERVER_ERROR,
                    _ => StatusCode::BAD_REQUEST,
                };
                (status, Json(error)).into_response()
            }
        }
    }
}

async fn deadline<T>(secs: u64, action: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(Duration::from_secs(secs), action)
        .await
        .map_err(|_| Error::git("git operation timed out", Some(Reason::TimedOut), None))?
}

// Session writes key on the physical worktree, worktree management on the
// physical common dir. Removing the key is synchronous on drop.
static WRITING: LazyLock<StdMutex<HashSet<PathBuf>>> = LazyLock::new(Default::default);

pub(in crate::http) struct WorktreeLock(PathBuf);
impl WorktreeLock {
    pub(in crate::http) fn acquire(root: &Path) -> Result<Self> {
        if !WRITING.lock().unwrap().insert(root.into()) {
            return Err(Error::git("worktree is busy", Some(Reason::Busy), None));
        }
        Ok(Self(root.into()))
    }
}
impl Drop for WorktreeLock {
    fn drop(&mut self) {
        WRITING.lock().unwrap().remove(&self.0);
    }
}

struct Repo {
    session: Session,
    cwd: PathBuf,
    root: PathBuf,
    env: BTreeMap<String, String>,
    _lock: WorktreeLock,
}

pub(in crate::http) fn command(cwd: &Path, env: &BTreeMap<String, String>) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(cwd)
        .env_clear()
        .envs(env)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "/usr/bin/false")
        .env("SSH_ASKPASS_REQUIRE", "never")
        .env("SSH_ASKPASS", "/usr/bin/false")
        .env("GCM_INTERACTIVE", "never")
        .args([
            "--no-pager",
            "--literal-pathspecs",
            "-c",
            "credential.interactive=false",
            "-c",
            "core.filesRefLockTimeout=0",
            "-c",
            "core.packedRefsTimeout=0",
        ]);
    cmd
}

const SELECTORS: [&str; 5] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
];

async fn validate_layout(root: &Path, env: &BTreeMap<String, String>) -> Result<()> {
    if SELECTORS.iter().any(|key| env.contains_key(*key)) {
        let layout = [
            "rev-parse",
            "--path-format=absolute",
            "--show-toplevel",
            "--absolute-git-dir",
            "--git-common-dir",
            "--git-path",
            "index",
            "--git-path",
            "objects",
        ];
        let mut expected = command(root, env);
        for key in SELECTORS {
            expected.env_remove(key);
        }
        let expected = capture(expected.args(layout)).await?.check()?;
        let selected = capture(command(root, env).args(layout)).await?.check()?;
        if selected.text()? != expected.text()? {
            return Err(Error::invalid("outside the repository"));
        }
    }
    Ok(())
}

impl Repo {
    async fn open(app: &App, id: &str) -> Result<Self> {
        let session = app.session(id).await?;
        let (settings, env) = session.workspace_context().await;
        let cwd = tokio::fs::canonicalize(settings.cwd).await?;
        let mut discover = command(&cwd, &env);
        // Only the repository discovered from cwd may be modified, even if a
        // calling shell exported Git's plumbing variables for a different repo.
        for key in SELECTORS {
            discover.env_remove(key);
        }
        let root = capture(discover.args(["rev-parse", "--show-toplevel"]))
            .await?
            .check()?;
        let root = root.text()?;
        let root = PathBuf::from(root.strip_suffix('\n').unwrap_or(root));
        if !cwd.starts_with(&root) {
            return Err(Error::invalid("outside the repository"));
        }
        let lock = WorktreeLock::acquire(&root)?;
        validate_layout(&root, &env).await?;
        Ok(Self {
            session,
            cwd,
            root,
            env,
            _lock: lock,
        })
    }

    fn git(&self) -> Command {
        command(&self.root, &self.env)
    }

    async fn run(&self, args: &[&str]) -> Result<Output> {
        capture(self.git().args(args)).await?.check()
    }

    // add / restore --staged acquire this lock themselves. Discarding a ??
    // path or inspecting push/commit state could otherwise ignore a live writer.
    async fn check_index_lock(&self) -> Result<()> {
        let index = self
            .run(&["rev-parse", "--path-format=absolute", "--git-path", "index"])
            .await?;
        check_index_path(index.text()?).await
    }

    async fn paths(&self, inputs: Vec<String>) -> Result<Vec<PathBuf>> {
        if inputs.is_empty() {
            return Err(Error::invalid("paths must not be empty"));
        }
        let session = self.session.clone();
        let cwd = self.cwd.clone();
        let root = self.root.clone();
        let home = self.env.get("HOME").cloned();
        tokio::task::spawn_blocking(move || {
            inputs
                .into_iter()
                .map(|input| {
                    if input.is_empty() {
                        return Err(Error::invalid("path is required"));
                    }
                    let path = if let Some(rest) = input.strip_prefix("~/") {
                        Path::new(
                            home.as_deref()
                                .ok_or_else(|| Error::invalid("session HOME is unavailable"))?,
                        )
                        .join(rest)
                    } else {
                        cwd.join(input)
                    };
                    checked_path(&session, &root, &path)
                })
                .collect()
        })
        .await
        .map_err(|_| ApiError::internal())?
    }
}

async fn check_index_path(index: &str) -> Result<()> {
    let lock = format!("{}.lock", index.strip_suffix('\n').unwrap_or(index));
    if tokio::fs::try_exists(&lock).await? {
        return Err(Error::git(
            "git index is locked",
            Some(Reason::Locked),
            None,
        ));
    }
    Ok(())
}

// Validate the final symlink target but pass its name to Git: staging a link
// stages the link itself. Resolve parent symlinks and missing (deleted) tails.
fn checked_path(session: &Session, root: &Path, path: &Path) -> Result<PathBuf> {
    let resolve = |path: &Path| {
        session.resolve_workspace_file(path).map_err(|e| {
            if e.kind() == io::ErrorKind::PermissionDenied {
                Error::invalid("protected path")
            } else {
                e.into()
            }
        })
    };
    let target = resolve(path)?;
    if !target.starts_with(root) {
        return Err(Error::invalid("outside the repository"));
    }
    let name = match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => resolve(parent)?.join(name),
        _ => target,
    };
    let relative = name
        .strip_prefix(root)
        .map_err(|_| Error::invalid("outside the repository"))?;
    if relative
        .components()
        .any(|p| p.as_os_str().eq_ignore_ascii_case(OsStr::new(".git")))
    {
        return Err(Error::invalid("protected path"));
    }
    Ok(if relative.as_os_str().is_empty() {
        ".".into()
    } else {
        relative.into()
    })
}

type Payload<T> = std::result::Result<Json<T>, JsonRejection>;

pub(in crate::http) async fn stage(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
    data: Payload<WorkspaceStageParams>,
) -> Result<Json<WorkspaceStageResponse>> {
    change_index(&app, &id, body(data)?, true).await
}

pub(in crate::http) async fn unstage(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
    data: Payload<WorkspaceStageParams>,
) -> Result<Json<WorkspaceStageResponse>> {
    change_index(&app, &id, body(data)?, false).await
}

async fn change_index(
    app: &App,
    id: &str,
    selection: WorkspaceStageParams,
    stage: bool,
) -> Result<Json<WorkspaceStageResponse>> {
    deadline(60, async {
        let repo = Repo::open(app, id).await?;
        let paths = match selection {
            WorkspaceStageParams::All { all: true } => vec![PathBuf::from(".")],
            WorkspaceStageParams::Paths { paths } => repo.paths(paths).await?,
            _ => return Err(Error::invalid("expected paths or all: true")),
        };
        let mut cmd = repo.git();
        if stage {
            cmd.args(["add", "-A"]);
        } else {
            let head = capture(
                repo.git()
                    .args(["rev-parse", "--verify", "--quiet", "HEAD"]),
            )
            .await?;
            match head.status.code() {
                Some(0) => cmd.args(["restore", "--staged"]),
                Some(1) => cmd.args(["rm", "--cached", "--ignore-unmatch", "-rf"]),
                _ => return Err(head.failure(None)),
            };
        }
        capture(cmd.arg("--").args(paths)).await?.check()?;
        Ok(Json(WorkspaceStageResponse {}))
    })
    .await
}

pub(in crate::http) async fn commit(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
    data: Payload<WorkspaceCommitParams>,
) -> Result<Json<WorkspaceCommitResponse>> {
    let params = body(data)?;
    deadline(300, async {
        let repo = Repo::open(&app, &id).await?;
        repo.check_index_lock().await?;
        if params.message.trim().is_empty() {
            return Err(Error::invalid("commit message is empty"));
        }
        let diff = capture(repo.git().args([
            "diff",
            "--cached",
            "--quiet",
            "--no-ext-diff",
            "--ignore-submodules=none",
            "--",
        ]))
        .await?;
        match diff.status.code() {
            Some(0) => {
                return Err(Error::git(
                    "nothing staged for commit",
                    Some(Reason::NothingStaged),
                    None,
                ));
            }
            Some(1) => {}
            _ => return Err(diff.failure(None)),
        }
        repo.run(&["commit", "-m", &params.message]).await?;
        // Read the actual commit message after commit-msg (which may edit it).
        let head = repo
            .run(&[
                "log",
                "-1",
                "--no-show-signature",
                "--format=%H%x00%B",
                "HEAD",
                "--",
            ])
            .await?;
        let (commit, body) = head
            .text()?
            .split_once('\0')
            .ok_or_else(ApiError::internal)?;
        Ok(Json(WorkspaceCommitResponse {
            commit: commit.into(),
            summary: body.lines().next().unwrap_or_default().into(),
        }))
    })
    .await
}
