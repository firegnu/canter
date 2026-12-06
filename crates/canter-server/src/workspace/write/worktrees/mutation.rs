use super::*;
use tokio::fs;

impl Repository {
    async fn lock(&self) -> Result<WorktreeLock> {
        let common = inspect(
            self.write(&self.cwd),
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )
        .await?;
        let path = common
            .text()?
            .strip_suffix('\n')
            .ok_or_else(ApiError::internal)?;
        let lock = WorktreeLock::acquire(&fs::canonicalize(path).await?)?;
        validate_layout(Path::new(&self.cwd), &self.env).await?;
        let index = inspect(
            self.write(&self.cwd),
            &["rev-parse", "--path-format=absolute", "--git-path", "index"],
        )
        .await?;
        check_index_path(index.text()?).await?;
        Ok(lock)
    }

    fn write(&self, cwd: &str) -> Command {
        let mut cmd = command(Path::new(cwd), &self.env);
        // The validated selectors describe the original cwd. Let Git select the
        // corresponding index and gitdir again when operating on another worktree.
        for key in SELECTORS {
            cmd.env_remove(key);
        }
        cmd.env("GIT_NO_LAZY_FETCH", "1");
        cmd
    }
}

fn default_location(repository: &str, branch: &str) -> Result<PathBuf> {
    let root = Path::new(repository);
    let name = root
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| Error::invalid("repository has no directory name; supply location"))?;
    Ok(root
        .with_file_name(format!("{name}-worktrees"))
        .join(branch.replace('/', "-")))
}

// Git accepts an existing empty directory. Reserve the final component
// atomically, and relinquish an empty reservation if Git fails or is cancelled.
struct EmptyLocation(PathBuf);
impl Drop for EmptyLocation {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.0);
    }
}

async fn reserve(path: PathBuf) -> Result<EmptyLocation> {
    tokio::task::spawn_blocking(move || {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::create_dir(&path).map_err(|e| {
            if e.kind() == io::ErrorKind::AlreadyExists {
                Error::git(
                    "worktree location already exists",
                    Some(Reason::LocationExists),
                    None,
                )
            } else {
                e.into()
            }
        })?;
        Ok(EmptyLocation(path))
    })
    .await
    .map_err(|_| ApiError::internal())?
}

pub(in crate::http) async fn create(
    State(app): State<Arc<App>>,
    data: Payload<GitWorktreeCreateParams>,
) -> Result<Json<GitWorktreeCreateResponse>> {
    let params = body(data)?;
    let repo = Repository::at(&app, &params.path)?;
    let location = params
        .location
        .as_deref()
        .map(|s| expand_path(s, &app.session_environment.home).map(PathBuf::from))
        .transpose()?;
    if !params.create && params.base.is_some() {
        return Err(Error::invalid("base requires create: true"));
    }
    deadline(300, async {
        let _lock = repo.lock().await?;
        let branch = &params.branch;
        let checked = inspect(
            repo.write(&repo.cwd),
            &["check-ref-format", "--branch", branch],
        )
        .await?;
        if checked.text()?.strip_suffix('\n') != Some(branch) {
            return Err(Error::invalid("expected a literal branch name"));
        }
        let trees = trees(repo.write(&repo.cwd)).await?;
        let exists = capture(repo.write(&repo.cwd).args([
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ]))
        .await?;
        match (params.create, exists.status.code()) {
            (true, Some(0)) => {
                return Err(Error::git(
                    "branch already exists",
                    Some(Reason::BranchExists),
                    None,
                ));
            }
            (false, Some(1)) => {
                return Err(Error::git(
                    "local branch not found",
                    Some(Reason::BranchNotFound),
                    None,
                ));
            }
            (_, Some(0 | 1)) => {}
            _ => return Err(exists.failure(None)),
        }
        if trees
            .worktrees
            .iter()
            .any(|t| t.branch.as_ref() == Some(branch))
        {
            return Err(Error::git(
                "branch is checked out in a worktree",
                Some(Reason::BranchInUse),
                None,
            ));
        }
        let location = match location {
            Some(path) => path,
            None => default_location(&trees.repository, branch)?,
        };
        let mut cmd = repo.write(&repo.cwd);
        cmd.args(["worktree", "add"]);
        let target = if params.create {
            cmd.args(["--no-track", "-b", branch]);
            let base = params.base.as_deref().unwrap_or("HEAD");
            let commit = inspect(
                repo.write(&repo.cwd),
                &[
                    "rev-parse",
                    "--verify",
                    "--end-of-options",
                    &format!("{base}^{{commit}}"),
                ],
            )
            .await?;
            commit.text()?.trim_end_matches('\n').to_owned()
        } else {
            branch.clone()
        };
        let reserved = reserve(location).await?;
        let path = fs::canonicalize(&reserved.0).await?;
        let path = path
            .to_str()
            .ok_or_else(|| Error::invalid("worktree path is not UTF-8"))?;
        capture(cmd.arg("--").arg(path).arg(target))
            .await?
            .check()?;
        Ok(Json(GitWorktreeCreateResponse {
            path: path.into(),
            branch: params.branch,
        }))
    })
    .await
}

// A session can outlive a deleted cwd. Its closest existing parent still
// identifies the worktree, including when the session was opened via a symlink.
async fn session_in_tree(app: &App, root: &Path) -> Result<bool> {
    for session in app.opened_sessions().await {
        let (settings, _) = session.workspace_context().await;
        for dir in std::iter::once(settings.cwd).chain(settings.additional_directories) {
            for ancestor in Path::new(&dir).ancestors() {
                match fs::canonicalize(ancestor).await {
                    Ok(path) if path.starts_with(root) => return Ok(true),
                    Ok(_) => break,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(e.into()),
                }
            }
        }
    }
    Ok(false)
}

pub(in crate::http) async fn remove(
    State(app): State<Arc<App>>,
    data: Payload<GitWorktreeRemoveParams>,
) -> Result<Json<GitWorktreeRemoveResponse>> {
    let params = body(data)?;
    let repo = Repository::at(&app, &params.path)?;
    deadline(60, async {
        let _lock = repo.lock().await?;
        let root = fs::canonicalize(&repo.cwd).await?;
        let trees = trees(repo.write(&repo.cwd)).await?;
        let tree = trees
            .worktrees
            .into_iter()
            .find(|t| Path::new(&t.path) == root)
            .ok_or_else(|| Error::invalid("path must be a worktree root"))?;
        if tree.main {
            return Err(Error::git(
                "cannot remove the main worktree",
                Some(Reason::MainWorktree),
                None,
            ));
        }
        if tree.locked {
            return Err(Error::git(
                "worktree is locked",
                Some(Reason::WorktreeLocked),
                None,
            ));
        }
        let status = capture(repo.write(&tree.path).args(STATUS))
            .await?
            .check()?;
        if status.has_stdout() {
            return Err(Error::git(
                "worktree has uncommitted changes",
                Some(Reason::Dirty),
                None,
            ));
        }
        if session_in_tree(&app, &root).await? {
            return Err(Error::git(
                "an open session uses the worktree",
                Some(Reason::InUse),
                None,
            ));
        }
        capture(
            repo.write(&trees.repository)
                .args(["worktree", "remove", "--", &tree.path]),
        )
        .await?
        .check()?;
        let mut result = GitWorktreeRemoveResponse {
            path: tree.path,
            branch: tree.branch,
            branch_deleted: false,
            branch_output: None,
        };
        if params.delete_branch
            && let Some(branch) = &result.branch
        {
            let output = capture(
                repo.write(&trees.repository)
                    .args(["branch", "-d", "--", branch]),
            )
            .await?;
            result.branch_deleted = output.status.success();
            if !result.branch_deleted {
                result.branch_output = Some(output.output());
            }
        }
        Ok(Json(result))
    })
    .await
}
