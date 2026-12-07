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
    push_remote: String,
}

async fn tracking(mut git: Command, branch: &str) -> Result<Option<Tracking>> {
    let refs = capture(git.args([
        "for-each-ref",
        concat!(
            "--format=%(upstream:short)%00%(upstream)%00%(upstream:remotename)",
            "%00%(upstream:remoteref)%00%(push:remotename)"
        ),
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
    let [name, full_ref, remote, destination, push_remote] = fields.as_slice() else {
        return Err(ApiError::internal().into());
    };
    Ok((!full_ref.is_empty()).then(|| Tracking {
        name: name.to_string(),
        full_ref: full_ref.to_string(),
        remote: remote.to_string(),
        destination: destination.to_string(),
        push_remote: push_remote.to_string(),
    }))
}

fn is_url_scheme(scheme: &str) -> bool {
    scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b))
}

fn without_userinfo(url: &str) -> String {
    let (prefix, address) = match url.split_once("::") {
        Some((helper, _)) if is_url_scheme(helper) => url.split_at(helper.len() + 2),
        _ => ("", url),
    };
    if let Some((scheme, rest)) = address.split_once("://")
        && is_url_scheme(scheme)
        && !scheme.eq_ignore_ascii_case("file")
    {
        let authority = rest
            .split_once('/')
            .map_or(rest, |(authority, _)| authority);
        if let Some(at) = authority.rfind('@') {
            return format!("{prefix}{scheme}://{}", &rest[at + 1..]);
        }
    }
    url.to_owned()
}

async fn remote_url(mut git: Command, name: &str) -> Option<String> {
    let output = capture(git.args(["remote", "get-url", "--", name]))
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let url = output.text().ok()?;
    Some(without_userinfo(url.strip_suffix('\n').unwrap_or(url)))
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
        let remotes: Vec<_> = capture(git().arg("remote"))
            .await?
            .check()?
            .text()?
            .lines()
            .map(str::to_owned)
            .collect();
        let mut remote_urls = Vec::with_capacity(remotes.len());
        for name in &remotes {
            remote_urls.push(WorkspaceRemoteUrl {
                name: name.clone(),
                url: remote_url(git(), name).await,
            });
        }
        let mut result = WorkspaceUpstream {
            branch: branch(git()).await?,
            upstream: None,
            ahead: None,
            behind: None,
            remotes,
            remote_urls,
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
        let (remote, set_upstream) = match tracking(repo.git(), &branch).await? {
            Some(upstream) => {
                if upstream.push_remote != upstream.remote || upstream.destination != source {
                    return Err(Error::invalid(
                        "push destination differs from upstream; push from a terminal",
                    ));
                }
                (upstream.remote, false)
            }
            None if params.set_upstream => {
                repo.run(&["remote", "get-url", "--push", "origin"]).await?;
                ("origin".into(), true)
            }
            None => {
                return Err(Error::git(
                    "branch has no upstream",
                    Some(Reason::NoUpstream),
                    None,
                ));
            }
        };
        // Push only the checked, same-name branch, regardless of remote.*.push.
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
        let output = capture(cmd.arg("--").arg(remote).arg(format!("{source}:{source}"))).await?;
        if output.status.success() {
            return Ok(Json(WorkspacePushResponse {
                output: output.output(),
            }));
        }
        let mut reason = None;
        if let Ok(text) = output.text() {
            for rejected in text.lines().filter_map(|line| line.strip_prefix("!\t")) {
                match rejected.split_once('\t') {
                    Some((_, "[rejected] (non-fast-forward)" | "[rejected] (fetch first)")) => {
                        reason = Some(Reason::PushRejected);
                    }
                    _ => {
                        return Err(Error::git(
                            "git command failed",
                            None,
                            Some(output.output()),
                        ));
                    }
                }
            }
        }
        Err(output.failure(reason))
    })
    .await
}
