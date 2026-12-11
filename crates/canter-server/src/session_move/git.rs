//! Git state for Code moves. Only the local, hidden departure record can select
//! an existing worktree for in-place restoration.
use super::*;
use crate::http::workspace::write::{self, process::capture};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::Component};
use tempfile::TempDir;
use tokio::process::Command;

type Result<T> = std::result::Result<T, MoveHttpError>;
type Env = BTreeMap<String, String>;
const SNAPSHOT_REF: &str = "refs/heads/canter-move";
const RECORD: &str = ".move-git.json";

fn unsupported(message: &str) -> MoveHttpError {
    ineligible_to_http_error(MoveReason::GitUnsupported, message.into(), vec![])
}
fn invalid() -> MoveHttpError {
    ineligible_to_http_error(
        MoveReason::InvalidBundle,
        "Invalid Git workspace bundle.".into(),
        vec![],
    )
}
fn changed() -> MoveHttpError {
    ineligible_to_http_error(
        MoveReason::WorkspaceChanged,
        "The original workspace changed. Stay on the source or move into a new worktree.".into(),
        vec![],
    )
}
fn io_error(_: io::Error) -> MoveHttpError {
    MoveHttpError::internal()
}

fn command(cwd: &Path, env: &Env) -> Command {
    let mut cmd = write::command(cwd, env);
    for key in env
        .keys()
        .filter(|k| k.starts_with("GIT_") && k.as_str() != "GIT_CONFIG_NOSYSTEM")
    {
        cmd.env_remove(key);
    }
    cmd.env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "file:https:http:ssh:git")
        .env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes")
        .env("LC_ALL", "C")
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.untrackedCache=false",
            "-c",
            "gc.auto=0",
            "-c",
            "submodule.recurse=false",
            "-c",
            "user.name=canter",
            "-c",
            "user.email=move@localhost",
        ]);
    cmd
}

async fn output(cmd: &mut Command) -> Result<write::process::Output> {
    tokio::time::timeout(Duration::from_secs(120), capture(cmd))
        .await
        .map_err(|_| unsupported("Git operation timed out."))?
        .map_err(|_| unsupported("Could not run Git."))
}
async fn run(cmd: &mut Command) -> Result<String> {
    let result = output(cmd).await?;
    if !result.status.success() {
        // Transport errors may contain credentials. Report only the subcommand's failure.
        return Err(unsupported(
            "Git could not complete the workspace operation.",
        ));
    }
    Ok(result
        .text()
        .map_err(|_| unsupported("Git data exceeded the supported limit."))?
        .trim_end_matches('\n')
        .into())
}
async fn optional(cmd: &mut Command) -> Result<Option<String>> {
    let result = output(cmd).await?;
    Ok(if result.status.success() {
        Some(
            result
                .text()
                .map_err(|_| unsupported("Invalid Git output."))?
                .trim_end_matches('\n')
                .to_owned(),
        )
    } else {
        None
    })
}

fn clean_remote(value: &str) -> Option<String> {
    if value.is_empty()
        || value.chars().any(char::is_control)
        || value.starts_with('-')
        || value.contains("::")
    {
        return None;
    }
    if value.contains("://") {
        let mut url = reqwest::Url::parse(value).ok()?;
        if !matches!(url.scheme(), "https" | "http" | "ssh" | "git" | "file") {
            return None;
        }
        if url.scheme() != "ssh" {
            let _ = url.set_username("");
        }
        let _ = url.set_password(None);
        url.set_query(None);
        url.set_fragment(None);
        return Some(url.into());
    }
    (Path::new(value).is_absolute()
        || value
            .split_once(':')
            .is_some_and(|(host, _)| !host.contains('/')))
    .then(|| value.to_owned())
}

// Read fetch URLs from local configuration without running a remote helper.
async fn remotes(cwd: &Path, env: &Env) -> Result<Vec<(String, String)>> {
    let list = optional(command(cwd, env).args([
        "config",
        "--local",
        "--null",
        "--get-regexp",
        r"^remote\..*\.url$",
    ]))
    .await?
    .unwrap_or_default();
    let mut remotes = Vec::new();
    for entry in list.split('\0').filter(|s| !s.is_empty()) {
        let (key, value) = entry
            .split_once('\n')
            .ok_or_else(|| unsupported("Invalid Git remote configuration."))?;
        let name = key.trim_start_matches("remote.").trim_end_matches(".url");
        let url = clean_remote(value)
            .or_else(|| {
                if value.is_empty()
                    || value.contains(':')
                    || value.starts_with('-')
                    || value.chars().any(char::is_control)
                {
                    return None;
                }
                Some(cwd.join(value).canonicalize().ok()?.to_str()?.to_owned())
            })
            .ok_or_else(|| unsupported("Unsupported Git remote URL."))?;
        remotes.push((name.to_owned(), url));
    }
    remotes.sort_by_key(|(name, _)| name != "origin");
    Ok(remotes)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct State {
    root: PathBuf,
    cwd: PathBuf,
    branch: Option<String>,
    head: Option<String>,
    index: String,
    work: String,
    remote: Option<String>,
}

struct Repo {
    root: PathBuf,
    env: Env,
    filters: Vec<String>,
}
impl Repo {
    fn git(&self) -> Command {
        let mut cmd = command(&self.root, &self.env);
        cmd.args(&self.filters);
        cmd
    }
    async fn open(cwd: &Path, env: Env) -> Result<Self> {
        if !cwd.is_dir() {
            return Err(unsupported(
                "The session directory is not a Git repository.",
            ));
        }
        let root = optional(command(cwd, &env).args(["rev-parse", "--show-toplevel"]))
            .await?
            .ok_or_else(|| unsupported("The session directory is not a Git repository."))?;
        let root = PathBuf::from(root);
        let g = || command(&root, &env);
        let gitdir = PathBuf::from(run(g().args(["rev-parse", "--absolute-git-dir"])).await?);
        if gitdir.join("MERGE_HEAD").exists() {
            return Err(unsupported(
                "Repositories with a merge in progress cannot be moved.",
            ));
        }
        if ["rebase-merge", "rebase-apply"]
            .iter()
            .any(|p| gitdir.join(p).exists())
        {
            return Err(unsupported(
                "Repositories with a rebase in progress cannot be moved.",
            ));
        }
        let entries = run(g().args(["ls-files", "--stage", "-z"])).await?;
        if root.join(".gitmodules").exists()
            || !run(g().args(["rev-parse", "--show-superproject-working-tree"]))
                .await?
                .is_empty()
            || entries.split('\0').any(|e| e.starts_with("160000 "))
        {
            return Err(unsupported("Repositories with submodules cannot be moved."));
        }
        let attrs = run(g().args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ]))
        .await?;
        for path in attrs.split('\0').filter(|p| {
            Path::new(p)
                .file_name()
                .is_some_and(|n| n == ".gitattributes")
        }) {
            let has_lfs = |data: &str| {
                data.lines()
                    .filter(|l| !l.trim_start().starts_with('#'))
                    .any(|l| l.split_whitespace().any(|s| s == "filter=lfs"))
            };
            let attr_path = root.join(path);
            let on_disk = match fs::symlink_metadata(&attr_path) {
                Ok(meta) if meta.is_file() => {
                    if meta.len() > 8 * 1024 * 1024 {
                        return Err(unsupported("Git attributes exceeded the supported limit."));
                    }
                    has_lfs(&fs::read_to_string(&attr_path).map_err(io_error)?)
                }
                Ok(_) => false,
                Err(e) if e.kind() == io::ErrorKind::NotFound => false,
                Err(e) => return Err(io_error(e)),
            };
            if on_disk
                || optional(g().args(["show", &format!(":{path}")]))
                    .await?
                    .is_some_and(|data| has_lfs(&data))
            {
                return Err(unsupported("Repositories using Git LFS cannot be moved."));
            }
        }
        let keys = optional(g().args([
            "config",
            "--null",
            "--name-only",
            "--get-regexp",
            r"^filter\..*\.(clean|smudge|process|required)$",
        ]))
        .await?
        .unwrap_or_default();
        let mut filters = Vec::new();
        for key in keys.split('\0').filter(|k| !k.is_empty()) {
            filters.extend([
                "-c".to_owned(),
                format!(
                    "{key}={}",
                    if key.ends_with(".required") {
                        "false"
                    } else {
                        ""
                    }
                ),
            ]);
        }
        Ok(Self { root, env, filters })
    }
}

pub(super) async fn check(app: &App, cwd: &str) -> Result<()> {
    Repo::open(Path::new(cwd), app.resolve_environment(None))
        .await
        .map(|_| ())
}

struct Snapshot {
    temp: TempDir,
    odb: PathBuf,
    state: State,
    remote_name: Option<String>,
}
impl Snapshot {
    async fn take(repo: &Repo, cwd: &Path, staging: &Path) -> Result<Self> {
        let temp = TempDir::new_in(staging).map_err(io_error)?;
        let odb = temp.path().join("repo");
        let format = run(repo.git().args(["rev-parse", "--show-object-format"])).await?;
        run(command(temp.path(), &repo.env)
            .args(["init", "--bare", &format!("--object-format={format}")])
            .arg(&odb))
        .await?;
        let original_objects = run(repo.git().args([
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "objects",
        ]))
        .await?;
        fs::write(
            odb.join("objects/info/alternates"),
            format!("{original_objects}\n"),
        )
        .map_err(io_error)?;
        let original_index =
            run(repo
                .git()
                .args(["rev-parse", "--path-format=absolute", "--git-path", "index"]))
            .await?;
        let index_path = temp.path().join("index");
        if Path::new(&original_index).exists() {
            fs::copy(original_index, &index_path).map_err(io_error)?;
        }
        let snap = || {
            let mut cmd = repo.git();
            cmd.env("GIT_INDEX_FILE", &index_path)
                .env("GIT_OBJECT_DIRECTORY", odb.join("objects"))
                .args(["-c", "core.splitIndex=false"]);
            cmd
        };
        let head = optional(snap().args(["rev-parse", "--verify", "HEAD"])).await?;
        let branch = optional(snap().args(["symbolic-ref", "--quiet", "HEAD"])).await?;
        let index = run(snap().arg("write-tree")).await?;
        // Rebuild the temporary index from its tree so cached stat data and
        // assume-unchanged flags cannot hide modifications to working files.
        if index_path.exists() {
            fs::remove_file(&index_path).map_err(io_error)?;
        }
        run(snap().args(["read-tree", &index])).await?;
        run(snap().args(["add", "-A", "--", "."])).await?;
        if run(snap().args(["ls-files", "--stage", "-z"]))
            .await?
            .split('\0')
            .any(|entry| entry.starts_with("160000 "))
        {
            return Err(unsupported(
                "Repositories with submodules or nested repositories cannot be moved.",
            ));
        }
        let work = run(snap().arg("write-tree")).await?;
        let mut commit = snap();
        commit.args(["commit-tree", &index, "-m", "canter move index"]);
        if let Some(parent) = &head {
            commit.args(["-p", parent]);
        }
        let staged = run(&mut commit).await?;
        let tip = run(snap().args([
            "commit-tree",
            &work,
            "-p",
            &staged,
            "-m",
            "canter move worktree",
        ]))
        .await?;
        run(command(&odb, &repo.env).args(["update-ref", SNAPSHOT_REF, &tip])).await?;
        let (remote_name, remote) = remotes(&repo.root, &repo.env)
            .await?
            .into_iter()
            .next()
            .unzip();
        Ok(Self {
            temp,
            remote_name,
            odb,
            state: State {
                root: repo.root.clone(),
                cwd: cwd.canonicalize().map_err(io_error)?,
                branch,
                head,
                index,
                work,
                remote,
            },
        })
    }

    async fn bundle(&self, repo: &Repo, path: &Path, full: bool) -> Result<()> {
        let mut cmd = command(&self.odb, &repo.env);
        cmd.args(["bundle", "create"]).arg(path).arg(SNAPSHOT_REF);
        if !full
            && let Some(head) = &self.state.head
            && let Some(remote) = &self.remote_name
        {
            let branch = self
                .state
                .branch
                .as_deref()
                .and_then(|b| b.strip_prefix("refs/heads/"))
                .unwrap_or("HEAD");
            if let Some(base) = optional(repo.git().args([
                "merge-base",
                head,
                &format!("refs/remotes/{remote}/{branch}"),
            ]))
            .await?
            {
                cmd.arg(format!("^{base}"));
            }
        }
        run(&mut cmd).await?;
        Ok(())
    }
}

pub(super) async fn prepare(app: &App, id: &str, cwd: &str, full: bool) -> Result<TempDir> {
    let staging = staging_root(&app.home);
    let repo = Repo::open(Path::new(cwd), app.resolve_environment(None)).await?;
    let snapshot = Snapshot::take(&repo, Path::new(cwd), &staging).await?;
    let files = TempDir::new_in(staging).map_err(io_error)?;
    snapshot
        .bundle(&repo, &files.path().join("workspace.bundle"), full)
        .await?;
    let data = serde_json::to_vec(&snapshot.state).map_err(|_| MoveHttpError::internal())?;
    fs::write(files.path().join("state.json"), &data).map_err(io_error)?;
    // Hidden files cannot arrive in the session section of an imported archive.
    let dir = app.store.session_dir(id).map_err(CoreError::from)?;
    let mut record = tempfile::NamedTempFile::new_in(&dir).map_err(io_error)?;
    std::io::Write::write_all(&mut record, &data).map_err(io_error)?;
    record.as_file().sync_all().map_err(io_error)?;
    record
        .persist(dir.join(RECORD))
        .map_err(|_| MoveHttpError::internal())?;
    Ok(files)
}

fn oid(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn incoming(staging: &Path) -> Result<State> {
    let file = File::open(staging.join("git/state.json")).map_err(|_| invalid())?;
    if file.metadata().map_err(io_error)?.len() > 64 * 1024 {
        return Err(invalid());
    }
    let state: State = serde_json::from_reader(file).map_err(|_| invalid())?;
    if !oid(&state.index)
        || !oid(&state.work)
        || state.head.as_ref().is_some_and(|s| !oid(s))
        || state
            .remote
            .as_ref()
            .is_some_and(|url| clean_remote(url).as_ref() != Some(url))
        || !state.root.is_absolute()
        || !state
            .cwd
            .strip_prefix(&state.root)
            .is_ok_and(|rel| rel.components().all(|c| matches!(c, Component::Normal(_))))
    {
        return Err(invalid());
    }
    Ok(state)
}

fn record(app: &App, id: &str) -> Result<State> {
    let dir = app.store.session_dir(id).map_err(CoreError::from)?;
    serde_json::from_slice(&fs::read(dir.join(RECORD)).map_err(|_| changed())?)
        .map_err(|_| changed())
}

fn managed(app: &App) -> Result<PathBuf> {
    let path = app
        .resolve_environment(None)
        .get("CANTER_MOVED_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(&app.session_environment.home).join("canter-moved"));
    if !path.is_absolute() {
        return Err(unsupported("CANTER_MOVED_DIR must be an absolute path."));
    }
    Ok(path)
}

fn destination(app: &App, id: &str) -> Result<PathBuf> {
    let base = managed(app)?;
    let mut path = base.join(id);
    for n in 1.. {
        if fs::symlink_metadata(&path).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
            return Ok(path);
        }
        if n == 1000 {
            break;
        }
        path = base.join(format!("{id}-{n}"));
    }
    Err(unsupported(
        "Could not allocate a new managed worktree directory.",
    ))
}

async fn matches_record(app: &App, old: &State) -> Result<Snapshot> {
    let repo = Repo::open(&old.cwd, app.resolve_environment(None))
        .await
        .map_err(|_| changed())?;
    let now = Snapshot::take(&repo, &old.cwd, &staging_root(&app.home))
        .await
        .map_err(|_| changed())?;
    if now.state != *old {
        return Err(changed());
    }
    Ok(now)
}

pub(super) async fn placement(
    app: &App,
    id: &str,
    staging: &Path,
    back: bool,
) -> Result<(String, Option<MoveReason>)> {
    let new = incoming(staging)?;
    if back {
        if let Ok(old) = record(app, id)
            && let Ok(snapshot) = matches_record(app, &old).await
        {
            let scratch = Repo {
                root: snapshot.odb.clone(),
                env: app.resolve_environment(None),
                filters: vec![],
            };
            unpack(&scratch, staging, &new).await?;
            // Use A's worktree and ignore rules with the snapshot index and imported objects.
            let git = || {
                let mut cmd = command(&old.root, &scratch.env);
                cmd.env("GIT_INDEX_FILE", snapshot.temp.path().join("index"))
                    .env("GIT_OBJECT_DIRECTORY", snapshot.odb.join("objects"));
                cmd
            };
            if fast_forward(&scratch, &old, &new).await?
                && !ignored_obstruction(&old.root, &old.work, &new.work, git).await?
            {
                return Ok((old.root.display().to_string(), None));
            }
        }
        return Ok((
            destination(app, id)?.display().to_string(),
            Some(MoveReason::WorkspaceChanged),
        ));
    }
    let path = destination(app, id)?;
    let accepted = known_clone(app, new.remote.as_deref(), true)
        .await?
        .is_some();
    Ok((
        path.display().to_string(),
        (!accepted).then_some(MoveReason::DirectoryConfirmationRequired),
    ))
}

async fn fast_forward(repo: &Repo, old: &State, new: &State) -> Result<bool> {
    match (&old.head, &new.head) {
        (None, _) => Ok(true),
        (Some(_), None) => Ok(false),
        (Some(a), Some(b)) => Ok(
            output(repo.git().args(["merge-base", "--is-ancestor", a, b]))
                .await?
                .status
                .success(),
        ),
    }
}

async fn unpack(repo: &Repo, staging: &Path, state: &State) -> Result<String> {
    let unpacked = output(
        repo.git()
            .args(["bundle", "unbundle"])
            .arg(staging.join("git/workspace.bundle")),
    )
    .await?;
    if !unpacked.status.success() {
        if unpacked
            .output()
            .contains("lacks these prerequisite commits")
        {
            return Err(ineligible_to_http_error(
                MoveReason::GitBaseMissing,
                "The target clone lacks the bundle base. Retry with full Git history.".into(),
                vec![],
            ));
        }
        return Err(invalid());
    }
    let refs = unpacked
        .text()
        .map_err(|_| invalid())?
        .trim_end_matches('\n');
    let (tip, name) = refs.split_once(' ').ok_or_else(invalid)?;
    if !oid(tip) || name != SNAPSHOT_REF {
        return Err(invalid());
    }
    let ancestry = run(repo
        .git()
        .args(["rev-list", "--parents", "--max-count=2", tip]))
    .await?;
    let mut rows = ancestry.lines();
    let parents: Vec<_> = rows.next().unwrap_or_default().split_whitespace().collect();
    let index_parents: Vec<_> = rows.next().unwrap_or_default().split_whitespace().collect();
    if parents.len() != 2
        || index_parents.first() != parents.get(1)
        || index_parents[1..] != state.head.as_deref().into_iter().collect::<Vec<_>>()
        || run(repo.git().args(["rev-parse", &format!("{tip}^{{tree}}")])).await? != state.work
        || run(repo.git().args(["rev-parse", &format!("{tip}^1^{{tree}}")])).await? != state.index
    {
        return Err(invalid());
    }
    Ok(tip.to_owned())
}

async fn ignored_obstruction(
    root: &Path,
    before: &str,
    after: &str,
    git: impl Fn() -> Command,
) -> Result<bool> {
    let changed = run(git().args([
        "diff-tree",
        "-r",
        "-z",
        "--no-renames",
        "--name-only",
        "--diff-filter=AT",
        before,
        after,
    ]))
    .await?;
    let mut candidates = Vec::new();
    for target in changed.split_terminator('\0').map(Path::new) {
        let mut path = PathBuf::new();
        for part in target {
            path.push(part);
            match fs::symlink_metadata(root.join(&path)) {
                // A checkout can replace a file in the way, or the entire destination directory.
                Ok(meta) if !meta.is_dir() || path == target => {
                    candidates.push(path);
                    break;
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => break,
                Err(e) => return Err(io_error(e)),
            }
        }
    }
    if candidates.is_empty() {
        return Ok(false);
    }
    // ls-files pathspecs are case-sensitive by default even when the worktree is not.
    let ignore_case = run(git().args([
        "config",
        "--bool",
        "--default",
        "false",
        "--get",
        "core.ignoreCase",
    ]))
    .await?;
    let literal = if ignore_case == "true" {
        ":(literal,icase)"
    } else {
        ":(literal)"
    };
    candidates.sort_unstable();
    candidates.dedup();
    // Bound argument size even when many long paths collide with existing entries.
    for paths in candidates.chunks(32) {
        let ignored = output(
            git()
                .args([
                    "--no-literal-pathspecs", // Each path below explicitly selects literal matching.
                    "ls-files",
                    "-z",
                    "--others",
                    "--ignored",
                    "--exclude-standard",
                    "--",
                ])
                .args(paths.iter().map(|p| format!("{literal}{}", p.display()))),
        )
        .await?;
        if !ignored.status.success() {
            return Err(unsupported("Git could not check ignored workspace files."));
        }
        if ignored.has_stdout() {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn replace_files(repo: &Repo, staging: &Path, before: &str, after: &str) -> Result<()> {
    if before == after {
        return Ok(());
    }
    let scratch = TempDir::new_in(staging).map_err(io_error)?;
    let tmp = || {
        let mut cmd = repo.git();
        cmd.env("GIT_INDEX_FILE", scratch.path().join("index"));
        cmd
    };
    run(tmp().args(["read-tree", before])).await?;
    run(tmp().args(["update-index", "--refresh"])).await?;
    // Git's two-tree checkout may silently overwrite ignored files.
    if ignored_obstruction(&repo.root, before, after, tmp).await? {
        return Err(changed());
    }
    run(tmp().args(["read-tree", "-u", "-m", before, after])).await?;
    Ok(())
}

async fn set_head(repo: &Repo, head: Option<&str>, previous: Option<&str>) -> Result<()> {
    if head == previous {
        return Ok(());
    }
    let mut cmd = repo.git();
    cmd.arg("update-ref");
    if let Some(head) = head {
        cmd.args(["HEAD", head]);
    } else {
        cmd.args(["-d", "HEAD"]);
    }
    cmd.arg(previous.unwrap_or(""));
    run(&mut cmd).await?;
    Ok(())
}

/// Reserve Git's real index while checking its contents and replacing the files.
/// A concurrent add or checkout uses this same lock. Git commands we run against
/// an index during this transaction use a private copy.
struct IndexLock {
    path: PathBuf,
    file: Option<File>,
}

impl Drop for IndexLock {
    fn drop(&mut self) {
        if self.file.is_some() {
            let _ = fs::remove_file(&self.path);
        }
    }
}

async fn apply(repo: &Repo, staging: &Path, old: &State, new: &State) -> Result<()> {
    let index =
        run(repo
            .git()
            .args(["rev-parse", "--path-format=absolute", "--git-path", "index"]))
        .await?;
    let path = PathBuf::from(format!("{index}.lock"));
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .map_err(|e| {
            if e.kind() == io::ErrorKind::AlreadyExists {
                changed()
            } else {
                io_error(e)
            }
        })?;
    let mut lock = IndexLock {
        path,
        file: Some(file),
    };
    let temp = TempDir::new_in(staging).map_err(io_error)?;
    let private = temp.path().join("index");
    if Path::new(&index).exists() {
        fs::copy(&index, &private).map_err(io_error)?;
    }
    let temp_git = || {
        let mut cmd = repo.git();
        cmd.env("GIT_INDEX_FILE", &private);
        cmd
    };
    if run(temp_git().arg("write-tree")).await? != old.index
        || optional(repo.git().args(["symbolic-ref", "--quiet", "HEAD"])).await? != old.branch
        || optional(repo.git().args(["rev-parse", "--verify", "HEAD"])).await? != old.head
    {
        return Err(changed());
    }
    run(temp_git().args(["read-tree", &new.index])).await?;
    io::copy(
        &mut File::open(&private).map_err(io_error)?,
        lock.file.as_mut().unwrap(),
    )
    .map_err(io_error)?;
    lock.file.as_ref().unwrap().sync_all().map_err(io_error)?;
    replace_files(repo, staging, &old.work, &new.work)
        .await
        .map_err(|_| changed())?;
    if let Err(error) = set_head(repo, new.head.as_deref(), old.head.as_deref()).await {
        replace_files(repo, staging, &new.work, &old.work).await?;
        return Err(error);
    }
    if let Err(error) = fs::rename(&lock.path, &index) {
        set_head(repo, old.head.as_deref(), new.head.as_deref()).await?;
        replace_files(repo, staging, &new.work, &old.work).await?;
        return Err(io_error(error));
    }
    lock.file.take();
    Ok(())
}

async fn known_clone(
    app: &App,
    remote: Option<&str>,
    previously_accepted: bool,
) -> Result<Option<Repo>> {
    let Some(remote) = remote else {
        return Ok(None);
    };
    let env = app.resolve_environment(None);
    let store = app.store.clone();
    let sessions = tokio::task::spawn_blocking(move || store.list())
        .await
        .map_err(|_| MoveHttpError::internal())?
        .map_err(CoreError::from)?;
    let managed_root = managed(app)?.canonicalize().ok();
    let mut seen = HashSet::new();
    for session in sessions {
        if previously_accepted
            && (session.moved_from.is_none()
                || !managed_root
                    .as_ref()
                    .is_some_and(|root| Path::new(&session.cwd).starts_with(root)))
        {
            continue;
        }
        if session.kind != SessionKind::Code || !seen.insert(session.cwd.clone()) {
            continue;
        }
        let p = Path::new(&session.cwd);
        if !p.is_dir() {
            continue;
        }
        let Ok(urls) = remotes(p, &env).await else {
            continue;
        };
        if urls.iter().any(|(_, url)| url == remote) {
            // The user's clone is only used for objects and worktree registration.
            let root = run(command(p, &env).args(["rev-parse", "--show-toplevel"])).await?;
            return Ok(Some(Repo {
                root: root.into(),
                env,
                filters: Vec::new(),
            }));
        }
    }
    Ok(None)
}

pub(super) struct Installed {
    pub cwd: String,
    repo: Repo,
    prior: Option<State>,
    incoming: State,
    owner: Option<PathBuf>,
    _lock: Option<write::WorktreeLock>,
}

impl Installed {
    pub async fn rollback(self, staging: &Path) -> Result<()> {
        if let Some(old) = self.prior {
            apply(&self.repo, staging, &self.incoming, &old).await
        } else {
            remove_new(&self.repo.root, self.owner.as_deref(), &self.repo.env).await
        }
    }
}

async fn remove_new(path: &Path, owner: Option<&Path>, env: &Env) -> Result<()> {
    if let Some(owner) = owner {
        run(command(owner, env)
            .args(["worktree", "remove", "--force", "--"])
            .arg(path))
        .await?;
    } else {
        fs::remove_dir_all(path).map_err(io_error)?;
    }
    Ok(())
}

pub(super) async fn install(
    app: &App,
    id: &str,
    staging: &Path,
    back: bool,
    params: &SessionMoveActivateParams,
) -> Result<Installed> {
    let mut new = incoming(staging)?;
    let env = app.resolve_environment(None);
    let rel = new.cwd.strip_prefix(&new.root).map_err(|_| invalid())?;
    if back && !params.new_worktree {
        let old = record(app, id)?;
        let lock = write::WorktreeLock::acquire(&old.root).map_err(|_| changed())?;
        let before = matches_record(app, &old).await?;
        let repo = Repo::open(&old.root, env).await?;
        unpack(&repo, staging, &new).await?;
        if !fast_forward(&repo, &old, &new).await? {
            return Err(changed());
        }
        let backup = format!("refs/canter/move-backup/{}", uuid::Uuid::new_v4());
        run(repo
            .git()
            .args([
                "fetch",
                "--no-tags",
                "--no-write-fetch-head",
                "--no-recurse-submodules",
                "--",
            ])
            .arg(&before.odb)
            .arg(format!("{SNAPSHOT_REF}:{backup}")))
        .await?;
        // The original worktree keeps its own branch when its HEAD advances.
        new.branch = old.branch.clone();
        apply(&repo, staging, &old, &new).await?;
        return Ok(Installed {
            cwd: old.cwd.display().to_string(),
            repo,
            prior: Some(old),
            incoming: new,
            owner: None,
            _lock: Some(lock),
        });
    }
    let path = destination(app, id)?;
    let accepted = match params.accepted_directory.as_deref() {
        Some(value) => Path::new(value) == path,
        None if !back => known_clone(app, new.remote.as_deref(), true)
            .await?
            .is_some(),
        None => false,
    };
    if !accepted {
        return Err(ineligible_to_http_error(
            MoveReason::DirectoryConfirmationRequired,
            format!("Confirm the target directory {}.", path.display()),
            vec![],
        ));
    }
    let parent = path.parent().ok_or_else(invalid)?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)
        .map_err(io_error)?;
    // Reserve this directory exclusively before running clone/worktree add.
    fs::create_dir(&path).map_err(io_error)?;
    let mut owner = None;
    let result = async {
        let local = if let Some(path) = &params.existing_clone {
            let path = crate::http::directories::expand_path(path, &app.session_environment.home)?;
            let repo = Repo::open(Path::new(&path), env.clone()).await?;
            let urls = remotes(&repo.root, &env).await?;
            if !urls.iter().any(|(_, url)| Some(url) == new.remote.as_ref()) {
                return Err(unsupported("The selected clone has a different remote."));
            }
            Some(repo)
        } else if back {
            if let Ok(old) = record(app, id)
                && old.root.is_dir()
            {
                Some(Repo {
                    root: old.root,
                    env: env.clone(),
                    filters: vec![],
                })
            } else {
                known_clone(app, new.remote.as_deref(), false).await?
            }
        } else {
            known_clone(app, new.remote.as_deref(), false).await?
        };
        if let Some(existing) = local {
            let tip = unpack(&existing, staging, &new).await?;
            run(existing
                .git()
                .args(["worktree", "add", "--no-checkout", "--detach", "--"])
                .arg(&path)
                .arg(&tip))
            .await?;
            owner = Some(existing.root);
        } else {
            if let Some(remote) = &new.remote {
                run(command(parent, &env)
                    .args(["clone", "--no-local", "--no-checkout", "--", remote])
                    .arg(&path))
                .await?;
            } else {
                let format = if new.index.len() == 64 {
                    "sha256"
                } else {
                    "sha1"
                };
                run(command(parent, &env)
                    .args(["init", &format!("--object-format={format}")])
                    .arg(&path))
                .await?;
            }
        }
        let repo = Repo::open(&path, env.clone()).await?;
        if owner.is_none() {
            unpack(&repo, staging, &new).await?;
        }
        if let Some(head) = &new.head {
            // The managed checkout has independent HEAD even when borrowing a user's clone.
            run(repo.git().args(["update-ref", "--no-deref", "HEAD", head])).await?;
        } else {
            let branch = format!("refs/heads/canter-move-{}", uuid::Uuid::new_v4());
            run(repo.git().args(["symbolic-ref", "HEAD", &branch])).await?;
        }
        run(repo.git().args(["read-tree", "--reset", "-u", &new.work])).await?;
        run(repo.git().args(["read-tree", &new.index])).await?;
        // Git does not store empty directories, including an empty session cwd.
        let mut cwd = repo.root.clone();
        for part in rel.components() {
            cwd.push(part);
            match fs::symlink_metadata(&cwd) {
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => return Err(invalid()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    fs::create_dir(&cwd).map_err(io_error)?
                }
                Err(e) => return Err(io_error(e)),
            }
        }
        Ok((repo, cwd))
    }
    .await;
    match result {
        Ok((repo, cwd)) => Ok(Installed {
            cwd: cwd.display().to_string(),
            repo,
            prior: None,
            incoming: new,
            owner,
            _lock: None,
        }),
        Err(error) => {
            remove_new(&path, owner.as_deref(), &env).await?;
            Err(error)
        }
    }
}
