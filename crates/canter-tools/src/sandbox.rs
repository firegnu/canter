//! macOS command isolation. Policy shape informed by Codex rust-v0.166.0,
//! codex-rs/sandboxing/src/seatbelt.rs and seatbelt_base_policy.sbpl; no code copied.
//! Also reviewed sandbox-runtime (srt) 0.0.80, dist/sandbox/macos-sandbox-utils.js
//! (generateSandboxProfile, macGetMandatoryDenyEntries, wrapCommandWithSandboxMacOS).
use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
};

#[cfg(target_os = "linux")]
#[path = "sandbox_linux.rs"]
pub(crate) mod linux;

/// Mount targets are held until the command and its background children finish.
#[derive(Default)]
pub(crate) struct Resources {
    #[cfg(target_os = "linux")]
    pub mounts: linux::MountTargets,
}

#[derive(Clone, Default)]
pub(crate) struct Scope {
    pub network: bool,
    pub approval_allowed: bool,
    pub additional_directories: Vec<PathBuf>,
    pub write_paths: Vec<PathBuf>,
}

pub(crate) struct Sandbox {
    memory: Option<std::sync::Arc<crate::memory::Memory>>,
    scratch: std::sync::Arc<crate::ScratchDirectory>,
    cargo: PathBuf,
    npm: PathBuf,
    unreadable: Vec<PathBuf>,
    readonly: Vec<PathBuf>,
    /// The paths above as `/sandbox` lists them: given spellings, no nested entries.
    listed_unreadable: Vec<PathBuf>,
    listed_readonly: Vec<PathBuf>,
}

impl Sandbox {
    pub fn new(
        environment: &BTreeMap<String, String>,
        protected: &[PathBuf],
        scratch: std::sync::Arc<crate::ScratchDirectory>,
        memory: Option<std::sync::Arc<crate::memory::Memory>>,
    ) -> io::Result<Self> {
        if !cfg!(any(target_os = "macos", target_os = "linux")) {
            return Err(io::Error::other("Sandbox requires macOS or Linux"));
        }
        let home = environment
            .get("HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .ok_or_else(|| io::Error::other("sandbox requires an absolute session HOME"))?;
        let mut unreadable = protected.to_vec();
        for name in [".ssh", ".aws", ".gnupg", ".canter"] {
            unreadable.push(home.join(name));
        }
        if let Some(state) = environment.get("CANTER_HOME") {
            let state = PathBuf::from(state);
            if !state.is_absolute() {
                return Err(io::Error::other("sandbox requires an absolute CANTER_HOME"));
            }
            unreadable.push(state);
        }
        let mut listed_unreadable: Vec<PathBuf> = Vec::new();
        for path in unreadable[protected.len()..].iter().chain(protected) {
            if !listed_unreadable
                .iter()
                .any(|listed| path.starts_with(listed))
            {
                listed_unreadable.retain(|listed| !listed.starts_with(path));
                listed_unreadable.push(path.clone());
            }
        }
        let unreadable = crate::executor::prepare_protected_paths(unreadable)?;
        #[cfg(target_os = "linux")]
        listed_unreadable.extend(linux::socket_roots(environment)?);
        let readonly =
            crate::executor::prepare_protected_paths(vec![home.join(".cargo"), home.join(".npm")])?;
        let mut protected = unreadable.clone();
        protected.extend(readonly.iter().cloned());
        let cache = crate::executor::resolve_target(
            &home.join(if cfg!(target_os = "linux") {
                ".cache/canter"
            } else {
                "Library/Caches/canter"
            }),
            &protected,
        )?;
        let cargo = cache.join("cargo");
        let npm = cache.join("npm");
        for path in [&cargo, &npm] {
            crate::executor::resolve_target(path, &protected)?;
            std::fs::create_dir_all(path)?;
        }
        if let Some(path) = scratch.resolved_path() {
            crate::executor::resolve_target(&path, &protected)?;
        }
        Ok(Self {
            memory,
            scratch,
            cargo: cargo.canonicalize()?,
            npm: npm.canonicalize()?,
            unreadable,
            readonly,
            listed_unreadable,
            listed_readonly: vec![home.join(".cargo"), home.join(".npm")],
        })
    }

    /// For `/sandbox`: the private temporary directory and caches every command
    /// may write, then the read-only and the unreadable paths.
    pub(crate) fn listing(&self) -> (Vec<PathBuf>, &[PathBuf], &[PathBuf]) {
        let mut writable: Vec<PathBuf> = self.scratch.path().into_iter().collect();
        if let Some(roots) = self.memory_roots() {
            writable.extend(roots.layers().map(|(_, path)| path.clone()));
        }
        writable.extend([self.cargo.clone(), self.npm.clone()]);
        (writable, &self.listed_readonly, &self.listed_unreadable)
    }

    pub(crate) fn unreadable_paths(&self) -> &[PathBuf] {
        &self.unreadable
    }

    pub(crate) fn memory_roots(&self) -> Option<crate::memory::MemoryRoots> {
        self.memory
            .as_ref()
            .and_then(|memory| memory.roots().ok().flatten())
    }

    pub(crate) fn readonly_paths(&self) -> &[PathBuf] {
        &self.readonly
    }

    pub fn check_request(
        &self,
        cwd: &Path,
        scope: &Scope,
        request: &canter_protocol::SandboxRequest,
    ) -> io::Result<()> {
        for path in &request.write_paths {
            let path = Path::new(path);
            if !path.is_absolute() || crate::executor::resolve_target(path, &[])? != path {
                return Err(io::Error::other(
                    "sandbox request path changed since preparation",
                ));
            }
            if cfg!(target_os = "linux") && !path.try_exists()? {
                return Err(io::Error::other(
                    "Linux sandbox write requests only support existing paths. Request an existing parent directory instead.",
                ));
            }
            for protected in self.unreadable.iter().chain(&self.readonly) {
                let protected = crate::executor::prepare_protected_paths(vec![protected.clone()])?;
                if protected
                    .iter()
                    .any(|protected| overlaps_private(path, protected))
                {
                    return Err(io::Error::other(format!(
                        "Blocked: sandbox request includes protected path {}",
                        path.display()
                    )));
                }
            }
            let protected = git_protected_roots(
                std::iter::once(cwd)
                    .chain(scope.additional_directories.iter().map(PathBuf::as_path))
                    .chain(std::iter::once(
                        if cfg!(target_os = "linux") && path.is_file() {
                            path.parent().unwrap_or(path)
                        } else {
                            path
                        },
                    )),
            )?;
            if protected
                .iter()
                .any(|protected| within_private(path, protected))
                || is_git_protected(path)
            {
                return Err(io::Error::other(format!(
                    "Blocked: sandbox request cannot unlock Git configuration or hooks: {}",
                    path.display()
                )));
            }
        }
        Ok(())
    }

    pub fn command(
        &self,
        cwd: &Path,
        environment: &BTreeMap<String, String>,
        scope: &Scope,
        resources: &mut Resources,
    ) -> io::Result<tokio::process::Command> {
        let _ = &resources;
        let temporary = self.scratch.resolved_path();
        if let Some(path) = &temporary {
            if path.canonicalize()? != *path {
                return Err(io::Error::other("session scratch directory changed"));
            }
        } else if self.scratch.warning().is_none() {
            return Err(io::Error::other("sandbox session has closed"));
        }
        let mut project_roots = vec![cwd.canonicalize()?];
        for directory in &scope.additional_directories {
            project_roots.push(directory.canonicalize()?);
        }
        if cfg!(target_os = "linux") {
            #[cfg(target_os = "linux")]
            return linux::command(self, cwd, environment, scope, resources);
        }
        let mut git_directories = Vec::new();
        for root in
            std::iter::once(cwd).chain(scope.additional_directories.iter().map(PathBuf::as_path))
        {
            git_directories.extend(git_metadata(root)?);
        }
        git_directories.sort();
        git_directories.dedup();
        let mut parameters = Parameters::default();
        let memory = self.memory_roots();
        let mut profile = String::from(
            "(version 1)\n(deny default)\n(deny file-link)\n\
         (allow process-exec process-fork)\n\
         (allow signal (target same-sandbox))\n\
         (allow process-info* (target same-sandbox))\n\
         (allow sysctl-read)\n\
         (allow mach-lookup (global-name \"com.apple.system.opendirectoryd.libinfo\"))\n\
         (allow file-read*)\n\
         (allow system-socket (socket-domain AF_UNIX))\n\
         (allow file-write-data (literal \"/dev/null\") (literal \"/dev/stdout\")\n\
           (literal \"/dev/stderr\") (regex #\"^/dev/fd/[0-9]+$\"))\n",
        );
        for path in project_roots
            .iter()
            .chain(temporary.iter())
            .chain([&self.cargo, &self.npm])
        {
            let parameter = parameters.path(path)?;
            profile.push_str(&format!("(allow file-write* (subpath {parameter}))\n"));
            profile.push_str(&format!(
                "(allow network-bind (local unix-socket (subpath {parameter})))\n"
            ));
            profile.push_str(&format!(
                "(allow network-outbound (remote unix-socket (subpath {parameter})))\n"
            ));
        }
        for path in &scope.write_paths {
            profile.push_str(&format!(
                "(allow file-write* (subpath {}))\n",
                parameters.path(path)?
            ));
        }
        if let Some(memory) = &memory {
            for path in [&memory.global, &memory.project] {
                profile.push_str(&format!(
                    "(allow file-read* file-write* (subpath {}))\n",
                    parameters.path(path)?
                ));
                protect_ancestors(&mut profile, &mut parameters, path)?;
            }
        }
        let protected_names = ["config", "config.worktree", "hooks", "commondir", "gitdir"]
            .map(case_insensitive_name)
            .join("|");
        for directory in &git_directories {
            profile.push_str(&format!(
                "(allow file-write* (subpath {}))\n",
                parameters.path(directory)?
            ));
        }
        let mut protected_git_directories = git_directories.clone();
        for path in &scope.write_paths {
            if let Some(existing) = path.ancestors().find(|ancestor| ancestor.exists()) {
                protected_git_directories.extend(git_metadata(existing)?);
            }
        }
        protected_git_directories.sort();
        protected_git_directories.dedup();
        for directory in &protected_git_directories {
            for path in git_protected_paths(directory)? {
                // Include real targets when metadata uses links.
                for path in crate::executor::prepare_protected_paths(vec![path])? {
                    profile.push_str(&format!(
                        "(deny file-write* (subpath {}) {})\n",
                        parameters.path(&path)?,
                        parameters.case_insensitive_subpath(&path)?
                    ));
                    protect_ancestors(&mut profile, &mut parameters, &path)?;
                }
            }
            let parameter = parameters.path(directory)?;
            for (container, depth) in [("worktrees", "[^/]+"), ("modules", ".+")] {
                profile.push_str(&format!(
                    "(deny file-write* (require-all (subpath {parameter}) (regex #\"/{}/{depth}/({protected_names})(/|$)\")))\n",
                    case_insensitive_name(container)
                ));
                protect_ancestors(&mut profile, &mut parameters, &directory.join(container))?;
            }
        }
        // Protect new project repositories, without blocking dependency checkouts
        // in the private temporary directory or disposable download caches.
        let dot_git = case_insensitive_name(".git");
        let mut exclusions = String::new();
        for directory in temporary.iter().chain([&self.cargo, &self.npm]) {
            exclusions.push_str(&format!(
                " (require-not (subpath {}))",
                parameters.path(directory)?
            ));
        }
        for root in project_roots.iter().chain(&scope.write_paths) {
            let parameter = parameters.path(root)?;
            profile.push_str(&format!(
                "(deny file-write* (require-all (subpath {parameter}) (regex #\"(^|/){dot_git}/({protected_names})(/|$)\"){exclusions}))\n\
                 (deny file-write-data file-write-unlink (require-all (subpath {parameter}) (regex #\"(^|/){dot_git}$\"){exclusions}))\n"
            ));
        }
        if scope.network {
            profile.push_str(
                r#"
(allow network-outbound (remote ip "*:*"))
(allow network-outbound (remote unix-socket (path-literal "/private/var/run/mDNSResponder")))
(allow network-inbound network-bind (local ip "*:*"))
(allow system-socket (require-all (socket-domain AF_SYSTEM) (socket-protocol 2)))
(allow mach-lookup
  (global-name "com.apple.bsd.dirhelper")
  (global-name "com.apple.dnssd.service")
  (global-name "com.apple.system.opendirectoryd.membership")
  (global-name "com.apple.SecurityServer")
  (global-name "com.apple.securityd.xpc")
  (global-name "com.apple.networkd")
  (global-name "com.apple.ocspd")
  (global-name "com.apple.trustd.agent")
  (global-name "com.apple.SystemConfiguration.DNSConfiguration")
  (global-name "com.apple.SystemConfiguration.configd"))
"#,
            );
        }
        for path in &self.unreadable {
            let parameter = parameters.path(path)?;
            let insensitive = parameters.case_insensitive_subpath(path)?;
            if let Some(memory) = memory.as_ref().filter(|memory| path == &memory.home) {
                let global = parameters.path(&memory.global)?;
                let project = parameters.path(&memory.project)?;
                profile.push_str(&format!("(deny file-read* file-write* (require-all (require-any (subpath {parameter}) {insensitive}) (require-not (subpath {global})) (require-not (subpath {project}))))\n"));
            } else {
                profile.push_str(&format!(
                    "(deny file-read* file-write* (subpath {parameter}) {insensitive})\n"
                ));
            }
            profile.push_str(&format!(
                "(deny network-outbound (remote unix-socket (subpath {parameter})) (remote unix-socket {insensitive}))\n"
            ));
            profile.push_str(&format!(
                "(deny network-bind (local unix-socket (subpath {parameter})) (local unix-socket {insensitive}))\n"
            ));
            protect_ancestors(&mut profile, &mut parameters, path)?;
        }
        for path in &self.readonly {
            profile.push_str(&format!(
                "(deny file-write* (subpath {}))\n",
                parameters.path(path)?
            ));
            protect_ancestors(&mut profile, &mut parameters, path)?;
        }
        // These macOS operations mutate files even through read-only descriptors.
        // See Codex seatbelt.rs, F_MAKECOMPRESSED and F_TRANSFEREXTENTS.
        profile.push_str("(deny system-fcntl (fcntl-command 80 110))\n");
        let mut command = tokio::process::Command::new("/usr/bin/sandbox-exec");
        command.args(["-p", &profile]);
        for (value, key) in &parameters.0 {
            let mut parameter = std::ffi::OsString::from(format!("{key}="));
            parameter.push(value);
            command.arg("-D").arg(parameter);
        }
        command
            .args(["--", "/bin/sh"])
            .env_clear()
            .envs(environment)
            .env("CARGO_HOME", &self.cargo)
            .env("npm_config_cache", &self.npm)
            .env_remove("NPM_CONFIG_CACHE");
        Ok(command)
    }
}

pub(crate) fn within_private(path: &Path, protected: &Path) -> bool {
    if path.starts_with(protected) {
        return true;
    }
    match (protected.parent(), protected.file_name()) {
        (Some(parent), Some(name)) => path
            .strip_prefix(parent)
            .ok()
            .and_then(|suffix| suffix.components().next())
            .is_some_and(|component| component.as_os_str().eq_ignore_ascii_case(name)),
        _ => false,
    }
}

fn overlaps_private(path: &Path, protected: &Path) -> bool {
    within_private(path, protected) || protected.starts_with(path)
}

pub(crate) fn is_git_protected(path: &Path) -> bool {
    let mut in_git = false;
    for component in path.components() {
        let name = component.as_os_str();
        if name.eq_ignore_ascii_case(".git") {
            in_git = true;
        } else if in_git
            && ["config", "config.worktree", "hooks", "gitdir", "commondir"]
                .iter()
                .any(|protected| name.eq_ignore_ascii_case(protected))
        {
            return true;
        }
    }
    false
}

pub(crate) fn git_protected_roots<'a>(
    roots: impl Iterator<Item = &'a Path>,
) -> io::Result<Vec<PathBuf>> {
    let mut protected = Vec::new();
    for root in roots {
        let existing = root
            .ancestors()
            .find(|ancestor| ancestor.exists())
            .ok_or_else(|| io::Error::other("sandbox path has no existing ancestor"))?;
        for directory in git_metadata(existing)? {
            protected.extend(git_protected_paths(&directory)?);
        }
    }
    crate::executor::prepare_protected_paths(protected)
}

// Match both ASCII cases, escaping punctuation in configured directory names.
fn case_insensitive_name(name: &str) -> String {
    name.chars()
        .map(|character| match character {
            'a'..='z' | 'A'..='Z' => format!(
                "[{}{}]",
                character.to_ascii_lowercase(),
                character.to_ascii_uppercase()
            ),
            '.' | '+' | '*' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '^' | '$' | '|' | '\\' => {
                format!("\\{character}")
            }
            _ => character.to_string(),
        })
        .collect()
}

fn git_protected_paths(directory: &Path) -> io::Result<Vec<PathBuf>> {
    let mut directories = vec![directory.to_path_buf()];
    match std::fs::read_dir(directory.join("worktrees")) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry?;
                if entry.file_type()?.is_dir() {
                    directories.push(entry.path());
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let mut pending: Vec<_> = directories
        .iter()
        .map(|path| path.join("modules"))
        .collect();
    let mut protected: Vec<_> = directories
        .into_iter()
        .flat_map(|directory| {
            ["config", "config.worktree", "hooks", "commondir", "gitdir"]
                .map(|name| directory.join(name))
        })
        .collect();
    while let Some(container) = pending.pop() {
        let entries = match std::fs::read_dir(&container) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let path = entry.path();
            if path.join("HEAD").try_exists()? {
                // A submodule's object database is not another name container.
                // Recurse only through its own worktrees/modules metadata.
                protected.extend(git_protected_paths(&path)?);
            } else {
                pending.push(path);
            }
        }
    }
    Ok(protected)
}

pub(crate) fn git_metadata(root: &Path) -> io::Result<Vec<PathBuf>> {
    let root = root.canonicalize()?;
    for ancestor in root.ancestors() {
        let dot_git = ancestor.join(".git");
        let metadata = match std::fs::metadata(&dot_git) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let directory = if metadata.is_dir() {
            dot_git.canonicalize()?
        } else {
            let pointer = std::fs::read_to_string(&dot_git)?;
            let target = pointer
                .trim()
                .strip_prefix("gitdir: ")
                .ok_or_else(|| io::Error::other("invalid .git pointer"))?;
            ancestor.join(target).canonicalize()?
        };
        let mut directories = vec![directory.clone()];
        match std::fs::read_to_string(directory.join("commondir")) {
            Ok(common) => directories.push(directory.join(common.trim()).canonicalize()?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        return Ok(directories);
    }
    Ok(Vec::new())
}

fn protect_ancestors(
    profile: &mut String,
    parameters: &mut Parameters,
    path: &Path,
) -> io::Result<()> {
    for ancestor in path.ancestors() {
        profile.push_str(&format!(
            "(deny file-write-unlink (literal {}))\n",
            parameters.path(ancestor)?
        ));
    }
    Ok(())
}

#[derive(Default)]
struct Parameters(BTreeMap<String, String>);

impl Parameters {
    fn path(&mut self, path: &Path) -> io::Result<String> {
        let text = path
            .to_str()
            .ok_or_else(|| io::Error::other("sandbox path is not UTF-8"))?;
        if !path.is_absolute() || text.len() >= 1024 {
            return Err(io::Error::other(
                "sandbox path must be absolute and shorter than 1024 bytes",
            ));
        }
        // Paths are separate argv values, never interpolated into SBPL literals
        // that can exceed Seatbelt's 1025-byte limit.
        Ok(self.value(text))
    }

    fn value(&mut self, value: &str) -> String {
        let next = format!("VALUE_{}", self.0.len());
        let key = self.0.entry(value.into()).or_insert(next);
        format!("(param \"{key}\")")
    }

    fn case_insensitive_subpath(&mut self, path: &Path) -> io::Result<String> {
        let Some(parent) = path.parent() else {
            return Ok(format!("(subpath {})", self.path(path)?));
        };
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| io::Error::other("sandbox path has no UTF-8 filename"))?;
        let separator = if parent == Path::new("/") { "" } else { "/" };
        let suffix = self.value(&format!("{separator}{}(/|$)", case_insensitive_name(name)));
        // Anchor at the actual parent so only its direct child name is folded.
        // Both pieces use argv parameters, including names with punctuation.
        let parent = self.path(parent)?;
        Ok(format!(
            "(regex (string-append \"^\" (regex-quote {parent}) {suffix}))"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_protected_paths_include_nested_submodule_metadata() {
        let temporary = tempfile::tempdir_in("/tmp").unwrap();
        let git = temporary.path().join(".git");
        let child = git.join("modules/nested/child");
        let grandchild = child.join("modules/deeper/grandchild");
        let worktree = child.join("worktrees/linked");
        let worktree_child = worktree.join("modules/linked-child");
        let directories = [&git, &child, &grandchild, &worktree, &worktree_child];
        for directory in directories {
            std::fs::create_dir_all(directory).unwrap();
            std::fs::write(directory.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        }
        let protected = git_protected_paths(&git).unwrap();
        for directory in directories {
            for name in ["config", "config.worktree", "hooks", "commondir", "gitdir"] {
                let path = directory.join(name);
                assert!(
                    protected.contains(&path),
                    "{} was not protected",
                    path.display()
                );
            }
        }
    }
}
