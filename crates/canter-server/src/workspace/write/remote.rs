use super::*;

async fn branch(mut git: Command) -> Result<Option<String>> {
    let sym = capture(git.args(["symbolic-ref", "--quiet", "HEAD"])).await?;
    if sym.status.code() == Some(1) {
        return Ok(None);
    }
    let sym = sym.check()?;
    Ok(sym
        .text()?
        .trim_end_matches('\n')
        .strip_prefix("refs/heads/")
        .map(str::to_owned))
}

struct Tracking {
    name: String,
    full_ref: String,
    remote: String,
    destination: String,
}

async fn tracking(mut git: Command, branch: &str) -> Result<Option<Tracking>> {
    let refs = capture(git.args([
        "for-each-ref",
        "--format=%(upstream:short)%00%(upstream)%00%(upstream:remotename)%00%(upstream:remoteref)",
        &format!("refs/heads/{branch}"),
    ]))
    .await?
    .check()?;
    let row = refs.text()?.trim_end_matches('\n');
    if row.is_empty() {
        // Unborn branch
        return Ok(None);
    }
    let fields: Vec<_> = row.split('\0').collect();
    let [name, full_ref, remote, destination] = fields.as_slice() else {
        return Err(ApiError::internal().into());
    };
    Ok((!full_ref.is_empty()).then(|| Tracking {
        name: name.to_string(),
        full_ref: full_ref.to_string(),
        remote: remote.to_string(),
        destination: destination.to_string(),
    }))
}

pub(in crate::http) async fn upstream(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
) -> Result<Json<WorkspaceUpstream>> {
    deadline(5, async {
        let (settings, env) = app.session(&id).await?.workspace_context().await;
        let git = || super::super::git::command(&settings.cwd, &env);
        capture(git().args(["rev-parse", "--show-toplevel"]))
            .await?
            .check()?;
        let remotes = capture(git().arg("remote"))
            .await?
            .check()?
            .text()?
            .lines()
            .map(str::to_owned)
            .collect();
        let mut result = WorkspaceUpstream {
            branch: branch(git()).await?,
            upstream: None,
            ahead: None,
            behind: None,
            remotes,
        };
        if let Some(branch) = &result.branch
            && let Some(upstream) = tracking(git(), branch).await?
        {
            result.upstream = Some(upstream.name);
            let exists =
                capture(git().args(["show-ref", "--verify", "--quiet", &upstream.full_ref]))
                    .await?;
            if exists.status.code() != Some(1) {
                exists.check()?;
                let counts = capture(git().args([
                    "rev-list",
                    "--left-right",
                    "--count",
                    &format!("HEAD...{}", upstream.full_ref),
                    "--",
                ]))
                .await?
                .check()?;
                let (ahead, behind) = counts
                    .text()?
                    .trim_end()
                    .split_once('\t')
                    .ok_or_else(ApiError::internal)?;
                result.ahead = Some(ahead.parse().map_err(|_| ApiError::internal())?);
                result.behind = Some(behind.parse().map_err(|_| ApiError::internal())?);
            }
        }
        Ok(Json(result))
    })
    .await
}

pub(in crate::http) async fn push(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
    data: Payload<WorkspacePushParams>,
) -> Result<Json<WorkspacePushResponse>> {
    let params = body(data)?;
    deadline(300, async {
        let repo = Repo::open(&app, &id).await?;
        repo.check_index_lock().await?;
        let branch = branch(repo.git())
            .await?
            .ok_or_else(|| Error::invalid("detached HEAD"))?;
        let source = format!("refs/heads/{branch}");
        let (remote, destination, set_upstream) = match tracking(repo.git(), &branch).await? {
            Some(upstream) => (upstream.remote, upstream.destination, false),
            None if params.set_upstream => {
                repo.run(&["remote", "get-url", "--push", "origin"]).await?;
                ("origin".into(), source.clone(), true)
            }
            None => {
                return Err(Error::git(
                    "branch has no upstream",
                    Some(Reason::NoUpstream),
                    None,
                ));
            }
        };
        // Supplying exactly one unforced refspec avoids push.default,
        // remote.*.push and pushRemote redirecting or adding other branches.
        let mut cmd = repo.git();
        cmd.arg("-c")
            .arg(format!("remote.{remote}.mirror=false"))
            .args([
                "push",
                "--porcelain",
                "--no-force",
                "--no-follow-tags",
                "--recurse-submodules=no",
            ]);
        if set_upstream {
            cmd.arg("--set-upstream");
        }
        let output = capture(
            cmd.arg("--")
                .arg(remote)
                .arg(format!("{source}:{destination}")),
        )
        .await?;
        if !output.status.success() {
            let rejected = output
                .text()
                .is_ok_and(|s| s.lines().any(|line| line.starts_with("!\t")));
            return Err(output.failure(rejected.then_some(Reason::PushRejected)));
        }
        Ok(Json(WorkspacePushResponse {
            output: output.output(),
        }))
    })
    .await
}
