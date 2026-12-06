//! Git endpoints addressed by a server-side path, before a session exists.
use super::*;
use crate::http::directories::expand_path;
use tokio::time::{Instant, timeout_at};
mod mutation;
pub(in crate::http) use mutation::{create, remove};

const STATUS: &[&str] = &[
    "status",
    "--porcelain=v1",
    "-z",
    "--untracked-files=normal",
    "--ignore-submodules=none",
    "--no-renames",
];

struct Repository {
    cwd: String,
    env: BTreeMap<String, String>,
}

async fn read_dirty(path: &str, env: &BTreeMap<String, String>) -> Result<bool> {
    let filters = git::filter_overrides(path, env).await?;
    let mut cmd = git::command(path, env);
    let status = capture(cmd.env("GIT_NO_LAZY_FETCH", "1").args(filters).args(STATUS)).await?;
    Ok(status.check()?.has_stdout())
}

pub(in crate::http) async fn list(
    State(app): State<Arc<App>>,
    query: std::result::Result<Query<GitPathParams>, QueryRejection>,
) -> Result<Json<GitWorktreesResponse>> {
    let repo = Repository::at(&app, &query.map_err(|_| ApiError::invalid())?.path)?;
    let end = Instant::now() + Duration::from_secs(5);
    let mut trees = deadline(5, trees(repo.read())).await?;
    for tree in &mut trees.worktrees {
        let now = Instant::now();
        if now >= end {
            break;
        }
        if !tree.prunable {
            tree.dirty = timeout_at(
                end.min(now + Duration::from_secs(1)),
                read_dirty(&tree.path, &repo.env),
            )
            .await
            .ok()
            .and_then(Result::ok);
        }
    }
    Ok(Json(trees))
}

impl Repository {
    fn at(app: &App, path: &str) -> Result<Self> {
        Ok(Self {
            cwd: expand_path(path, &app.session_environment.home)?,
            env: app.resolve_environment(None),
        })
    }

    fn read(&self) -> Command {
        let mut cmd = git::command(&self.cwd, &self.env);
        cmd.env("GIT_NO_LAZY_FETCH", "1");
        cmd
    }

    async fn symbolic_ref(&self, args: &[&str]) -> Result<Option<String>> {
        let output = capture(self.read().args(["symbolic-ref", "--quiet"]).args(args)).await?;
        if output.status.code() == Some(1) {
            return Ok(None);
        }
        Ok(Some(
            output.check()?.text()?.trim_end_matches('\n').to_owned(),
        ))
    }
}

async fn inspect(mut git: Command, args: &[&str]) -> Result<Output> {
    let output = capture(git.env("LC_ALL", "C").args(args)).await?;
    if !output.status.success() && output.output().starts_with("fatal: not a git repository") {
        return Err(Error::git(
            "not a git repository",
            Some(Reason::NotGitRepository),
            Some(output.output()),
        ));
    }
    output.check()
}

async fn trees(git: Command) -> Result<GitWorktreesResponse> {
    let output = inspect(git, &["worktree", "list", "--porcelain", "-z"]).await?;
    let mut worktrees = Vec::new();
    for record in output.text()?.split("\0\0").filter(|s| !s.is_empty()) {
        let mut fields = record.split('\0');
        let path = fields
            .next()
            .and_then(|f| f.strip_prefix("worktree "))
            .ok_or_else(ApiError::internal)?;
        let mut tree = GitWorktree {
            path: path.into(),
            main: worktrees.is_empty(),
            head: None,
            branch: None,
            locked: false,
            prunable: false,
            dirty: None,
        };
        for field in fields {
            let (key, value) = field.split_once(' ').unwrap_or((field, ""));
            match key {
                "HEAD" if value.bytes().any(|b| b != b'0') => {
                    tree.head = value.get(..7).map(str::to_owned)
                }
                "branch" => tree.branch = value.strip_prefix("refs/heads/").map(str::to_owned),
                "locked" => tree.locked = true,
                "prunable" => tree.prunable = true,
                _ => {}
            }
        }
        worktrees.push(tree);
    }
    Ok(GitWorktreesResponse {
        repository: worktrees
            .first()
            .ok_or_else(ApiError::internal)?
            .path
            .clone(),
        worktrees,
    })
}

pub(in crate::http) async fn branches(
    State(app): State<Arc<App>>,
    query: std::result::Result<Query<GitPathParams>, QueryRejection>,
) -> Result<Json<GitBranchesResponse>> {
    let repo = Repository::at(&app, &query.map_err(|_| ApiError::invalid())?.path)?;
    deadline(5, async {
        let trees = trees(repo.read()).await?;
        let checked_out: HashMap<_, _> = trees
            .worktrees
            .into_iter()
            .filter_map(|t| Some((t.branch?, t.path)))
            .collect();
        let refs = inspect(
            repo.read(),
            &[
                "for-each-ref",
                "--count=1001",
                "--sort=refname",
                "--sort=-committerdate",
                "--format=%(refname:lstrip=2)%00%(upstream:short)",
                "refs/heads/",
            ],
        )
        .await?;
        let mut rows = refs.text()?.lines();
        let mut branches = Vec::new();
        for row in rows.by_ref().take(1000) {
            let (name, upstream) = row.split_once('\0').ok_or_else(ApiError::internal)?;
            branches.push(GitBranch {
                name: name.into(),
                upstream: (!upstream.is_empty()).then(|| upstream.into()),
                worktree: checked_out.get(name).cloned(),
            });
        }
        Ok(Json(GitBranchesResponse {
            repository: trees.repository,
            current: repo
                .symbolic_ref(&["HEAD"])
                .await?
                .and_then(|name| name.strip_prefix("refs/heads/").map(str::to_owned)),
            base: repo
                .symbolic_ref(&["--short", "refs/remotes/origin/HEAD"])
                .await?,
            branches,
            truncated: rows.next().is_some(),
        }))
    })
    .await
}
