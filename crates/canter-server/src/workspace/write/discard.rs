use super::*;
use std::{collections::BTreeSet, fs::File};

pub(in crate::http) async fn discard(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
    data: Payload<WorkspaceDiscardParams>,
) -> Result<Json<WorkspaceDiscardResponse>> {
    let params = body(data)?;
    if let Some(expect) = &params.expect {
        if expect.len() != params.paths.len() {
            return Err(Error::invalid("expect and paths must have the same length"));
        }
        if expect.iter().any(|xy| xy.chars().count() != 2) {
            return Err(Error::invalid(
                "each expected status must be two characters",
            ));
        }
    }
    deadline(60, async {
        let repo = Repo::open(&app, &id).await?;
        repo.check_index_lock().await?;
        let paths = repo.paths(params.paths).await?;
        if let Some(expect) = params.expect {
            check_expected(&repo, &paths, &expect).await?;
        }
        let changes = Changes::collect(&repo, paths).await?;
        let bucket = app.home.join("workspace-trash").join(format!(
            "{}-{}",
            chrono::Utc::now().timestamp_millis(),
            uuid::Uuid::new_v4()
        ));
        match changes.apply(&repo, &bucket).await {
            Err(mut error) if tokio::fs::try_exists(&bucket).await.unwrap_or(false) => {
                let message = match &mut error {
                    Error::Api(error) => &mut error.0.message,
                    Error::Git(error) => &mut error.message,
                };
                message.push_str(&format!(" (recovery directory: {})", bucket.display()));
                Err(error)
            }
            result => result.map(Json),
        }
    })
    .await
}

async fn check_expected(repo: &Repo, paths: &[PathBuf], expect: &[String]) -> Result<()> {
    let root = repo.root.to_string_lossy();
    let filters = git::filter_overrides(&root, &repo.env).await?;
    let output = capture(
        git::command(&root, &repo.env)
            .args(filters)
            .args([
                "--literal-pathspecs",
                "status",
                "--porcelain=v1",
                "-z",
                "--untracked-files=all",
                "--no-renames",
                "--",
            ])
            .args(paths),
    )
    .await?
    .check()?;
    // A staged deletion and an untracked replacement can share a path.
    let mut statuses = BTreeMap::new();
    for entry in output.text()?.split_terminator('\0') {
        let xy = entry.get(..2).ok_or_else(ApiError::internal)?;
        let path = entry.get(3..).ok_or_else(ApiError::internal)?;
        statuses
            .entry(Path::new(path))
            .or_insert_with(Vec::new)
            .push(xy);
    }
    for (path, expected) in paths.iter().zip(expect) {
        let current = match statuses.get(path.as_path()) {
            Some(states) if states.contains(&expected.as_str()) => continue,
            Some(states) => format!("{states:?}"),
            None => "clean (no status entry)".to_owned(),
        };
        return Err(Error::git(
            &format!("worktree path {path:?} now has status {current}"),
            Some(Reason::Changed),
            None,
        ));
    }
    Ok(())
}

#[derive(Default)]
struct Changes {
    added: Vec<PathBuf>,
    index_only: BTreeSet<PathBuf>,
    restore: Vec<PathBuf>,
    trash: BTreeSet<PathBuf>,
}

impl Changes {
    async fn collect(repo: &Repo, mut paths: Vec<PathBuf>) -> Result<Self> {
        // A pathspec limited to just one half of a rename looks like an add or
        // delete. Discover the pair before limiting status to the selection.
        let renamed = repo
            .run(&[
                "diff",
                "--cached",
                "--no-ext-diff",
                "--no-textconv",
                "-M",
                "--diff-filter=R",
                "--name-status",
                "-z",
            ])
            .await?;
        let mut fields = renamed.text()?.split_terminator('\0');
        let mut destinations = BTreeSet::new();
        while fields.next().is_some() {
            let old = Path::new(fields.next().ok_or_else(ApiError::internal)?);
            let new = Path::new(fields.next().ok_or_else(ApiError::internal)?);
            if paths
                .iter()
                .any(|p| p == Path::new(".") || old.starts_with(p) || new.starts_with(p))
            {
                destinations.insert(new.to_owned());
                paths.extend([old.to_owned(), new.to_owned()]);
            }
        }
        let output = capture(
            repo.git()
                .args([
                    "status",
                    "--porcelain=v1",
                    "-z",
                    "--no-renames",
                    "--untracked-files=normal",
                    "--",
                ])
                .args(paths),
        )
        .await?
        .check()?;
        let mut plan = Changes::default();
        for entry in output.text()?.split_terminator('\0') {
            let xy = entry.get(..2).ok_or_else(ApiError::internal)?;
            let path = PathBuf::from(
                entry
                    .get(3..)
                    .ok_or_else(ApiError::internal)?
                    .trim_end_matches('/'),
            );
            if xy.contains('U') || matches!(xy, "DD" | "AA") {
                return Err(Error::invalid("unmerged path"));
            }
            if xy == "??" {
                plan.trash.insert(path);
            } else if (xy.starts_with('A') || xy == " A") && !destinations.contains(&path) {
                if xy == "AD" && !tokio::fs::try_exists(repo.root.join(&path)).await? {
                    plan.index_only.insert(path.clone());
                }
                plan.trash.insert(path.clone());
                plan.added.push(path);
            } else {
                if destinations.contains(&path) {
                    match tokio::fs::symlink_metadata(repo.root.join(&path)).await {
                        Ok(_) => {
                            plan.trash.insert(path.clone());
                        }
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {
                            if xy == "AD" {
                                plan.index_only.insert(path.clone());
                                plan.trash.insert(path.clone());
                            }
                        }
                        Err(error) => return Err(error.into()),
                    }
                }
                plan.restore.push(path);
            }
        }

        let session = repo.session.clone();
        let root = repo.root.clone();
        let cancel = CancellationToken::new();
        let _guard = cancel.clone().drop_guard();
        tokio::task::spawn_blocking(move || {
            for path in plan.restore.iter().chain(&plan.added) {
                checked_path(&session, &root, &root.join(path))?;
            }
            // A collapsed ?? directory can contain protected entries (including
            // ignored files). Check its contents before moving even the first item.
            let mut pending: Vec<_> = plan
                .trash
                .difference(&plan.index_only)
                .map(|p| root.join(p))
                .collect();
            while let Some(path) = pending.pop() {
                if cancel.is_cancelled() {
                    return Err(ApiError::internal().into());
                }
                checked_path(&session, &root, &path)?;
                if path.symlink_metadata()?.is_dir() {
                    for child in path.read_dir()? {
                        pending.push(child?.path());
                    }
                }
            }
            Ok(plan)
        })
        .await
        .map_err(|_| ApiError::internal())?
    }

    async fn apply(self, repo: &Repo, bucket: &Path) -> Result<WorkspaceDiscardResponse> {
        if !self.index_only.is_empty() {
            // AD: the user deleted the working copy after staging a new file.
            // Save the remaining index copy before removing its entry.
            tokio::fs::DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(bucket)
                .await?;
            capture(
                repo.git()
                    .arg("checkout-index")
                    .arg(format!("--prefix={}/", bucket.display()))
                    .arg("--")
                    .args(&self.index_only),
            )
            .await?
            .check()?;
        }
        if !self.added.is_empty() {
            capture(
                repo.git()
                    .args(["rm", "--cached", "-f", "--"])
                    .args(&self.added),
            )
            .await?
            .check()?;
        }
        let mut trashed = Vec::new();
        if !self.trash.is_empty() {
            let home = match repo.env.get("HOME") {
                Some(home) => tokio::fs::canonicalize(home).await.ok(),
                None => None,
            };
            for path in self.trash {
                let location = bucket.join(&path);
                if !self.index_only.contains(&path) {
                    tokio::fs::DirBuilder::new()
                        .recursive(true)
                        .mode(0o700)
                        .create(location.parent().unwrap())
                        .await?;
                    move_to_trash(repo, &path, &location).await?;
                }
                let path = super::super::display_path(
                    &repo.root.join(path),
                    &repo.cwd.to_string_lossy(),
                    home.as_deref().and_then(Path::to_str),
                );
                trashed.push(WorkspaceTrashedPath {
                    path,
                    location: location.to_string_lossy().into_owned(),
                });
            }
        }
        if !self.restore.is_empty() {
            capture(
                repo.git()
                    .args([
                        "restore",
                        "--source=HEAD",
                        "--staged",
                        "--worktree",
                        "--no-recurse-submodules",
                        "--",
                    ])
                    .args(self.restore),
            )
            .await?
            .check()?;
        }
        Ok(WorkspaceDiscardResponse { trashed })
    }
}

async fn move_to_trash(repo: &Repo, path: &Path, location: &Path) -> Result<()> {
    // Pin the source parent without following links. mv handles EXDEV by
    // copying the file/tree (including symlinks) before unlinking the source.
    let parent = repo
        .root
        .join(path.parent().ok_or_else(ApiError::internal)?);
    let dir = super::super::untracked::directories(
        File::open("/")?,
        parent.strip_prefix("/").map_err(|_| ApiError::internal())?,
    )?;
    let name = path.file_name().ok_or_else(ApiError::internal)?;
    let mut mv = Command::new("/bin/mv");
    mv.env_clear().arg(Path::new(".").join(name)).arg(location);
    unsafe {
        mv.pre_exec(move || nix::unistd::fchdir(&dir).map_err(io::Error::from));
    }
    capture(&mut mv).await?.check()?;
    Ok(())
}
