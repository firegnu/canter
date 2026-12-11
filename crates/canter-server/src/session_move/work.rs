//! Private departure/import baselines and the Work folder section of a move.
use super::{bundle::PackError, *};
use crate::http::workspace::write::WorktreeLock;
use ring::digest::{Context, SHA256, digest};
use rustix::fs::{
    AtFlags, Dir, FileType, Mode, OFlags, RenameFlags, Timespec, Timestamps, UTIME_OMIT, futimens,
    mkdirat, openat, renameat_with, statat,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Read, Write},
    os::unix::fs::MetadataExt,
};
use tempfile::{NamedTempFile, TempDir};

const DEPARTURE: &str = ".move-work-departure.json";
const BASELINE: &str = ".move-work-import.json";
const REVIEW: &str = "work-review.json";
type Tree = BTreeMap<String, Entry>;
type Result<T> = std::result::Result<T, MoveHttpError>;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
enum Entry {
    Directory,
    File {
        size: u64,
        modified: (i64, i64),
        mode: u32,
        hash: String,
    },
}

#[derive(Serialize, Deserialize)]
struct Snapshot {
    id: String,
    files: Tree,
}

#[derive(Serialize, Deserialize)]
struct Departure {
    root: PathBuf,
    device: u64,
    inode: u64,
    snapshot: Snapshot,
}

#[derive(Serialize, Deserialize)]
struct Baseline {
    snapshot: Snapshot,
    pending: BTreeSet<String>,
}

#[derive(Serialize, Deserialize)]
struct Delta {
    since: String,
    paths: BTreeSet<String>,
}

#[derive(Serialize, Deserialize)]
struct Incoming {
    snapshot: Snapshot,
    delta: Option<Delta>,
}

fn changed(message: &str) -> MoveHttpError {
    ineligible_to_http_error(MoveReason::WorkspaceChanged, message.into(), vec![])
}

fn invalid() -> MoveHttpError {
    ineligible_to_http_error(
        MoveReason::InvalidBundle,
        "Invalid Work folder manifest or contents.".into(),
        vec![],
    )
}

fn io_error(_: io::Error) -> MoveHttpError {
    MoveHttpError::internal()
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        write!(s, "{b:02x}").unwrap();
    }
    s
}

fn payload(dir: &Path, path: &str) -> PathBuf {
    dir.join(hex(digest(&SHA256, path.as_bytes()).as_ref()))
}

fn valid_path(path: &str) -> bool {
    path.len() <= 4096
        && !path.contains('\\')
        && !path.chars().any(char::is_control)
        && path.split('/').all(|p| !matches!(p, "" | "." | ".."))
}

fn open_child(parent: &File, name: &str, flags: OFlags) -> io::Result<File> {
    Ok(openat(
        parent,
        name,
        flags | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )?
    .into())
}

fn open_root(path: &Path) -> io::Result<File> {
    Ok(rustix::fs::open(
        path,
        OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?
    .into())
}

fn hash_copy(reader: &mut File, mut out: impl Write, size: u64) -> io::Result<String> {
    let mut hasher = Context::new(&SHA256);
    let mut buf = [0u8; 32 * 1024];
    let mut left = size;
    while left != 0 {
        let count = left.min(buf.len() as u64) as usize;
        reader.read_exact(&mut buf[..count])?;
        hasher.update(&buf[..count]);
        out.write_all(&buf[..count])?;
        left -= count as u64;
    }
    if reader.read(&mut buf[..1])? != 0 {
        return Err(io::Error::other("file grew while reading"));
    }
    Ok(hex(hasher.finish().as_ref()))
}

fn read_entry(file: &mut File, meta: &fs::Metadata, out: impl Write) -> io::Result<Entry> {
    let size = meta.len();
    let hash = hash_copy(file, out, size)?;
    let end = file.metadata()?;
    if (meta.ctime(), meta.ctime_nsec()) != (end.ctime(), end.ctime_nsec()) {
        return Err(io::Error::other("file changed while reading"));
    }
    Ok(Entry::File {
        size,
        modified: (meta.mtime(), meta.mtime_nsec()),
        mode: meta.mode() & 0o777,
        hash,
    })
}

fn unreadable(path: &str) -> PackError {
    PackError::Work(format!(
        "Cannot read Work folder entry {path:?}. Symbolic links and special files cannot be moved."
    ))
}

// Count the whole folder against the space left by the session sections before
// copying any payloads. Directory file descriptors do not accumulate in wide trees.
fn inventory(
    root: &File,
    max_entries: Option<usize>,
) -> std::result::Result<Vec<(String, FileType)>, PackError> {
    let mut items = Vec::new();
    let mut bytes = 0u64;
    let mut stack = vec![String::new()];
    while let Some(prefix) = stack.pop() {
        let directory = directory_at(root, &prefix).map_err(|_| unreadable(&prefix))?;
        for entry in Dir::read_from(&directory).map_err(|_| unreadable(&prefix))? {
            let entry = entry.map_err(|_| unreadable(&prefix))?;
            let name = entry
                .file_name()
                .to_str()
                .map_err(|_| unreadable(&format!("{prefix}/<non-UTF-8 name>")))?;
            if matches!(name, "." | "..") {
                continue;
            }
            let path = if prefix.is_empty() {
                name.into()
            } else {
                format!("{prefix}/{name}")
            };
            if !valid_path(&path) {
                return Err(unreadable(&path));
            }
            if max_entries.is_some_and(|max| items.len() >= max) {
                return Err(PackError::Entries);
            }
            let stat = statat(&directory, name, AtFlags::SYMLINK_NOFOLLOW)
                .map_err(|_| unreadable(&path))?;
            let kind = FileType::from_raw_mode(stat.st_mode);
            match kind {
                FileType::Directory => stack.push(path.clone()),
                FileType::RegularFile => {
                    bytes = bytes.saturating_add(stat.st_size as u64);
                    if max_entries.is_some() && bytes > MAX_UNCOMPRESSED_BYTES {
                        return Err(PackError::Uncompressed);
                    }
                }
                _ => return Err(unreadable(&path)),
            }
            items.push((path, kind));
        }
    }
    Ok(items)
}

fn scan(root: &File, capture: Option<(&Path, usize)>) -> std::result::Result<Tree, PackError> {
    let items = inventory(root, capture.map(|(_, max)| max))?;
    let mut files = Tree::new();
    let mut bytes = 0u64;
    for (path, kind) in items {
        let mut out = capture
            .map(|(dir, _)| File::create(payload(dir, &path)))
            .transpose()?;
        let entry = if kind == FileType::Directory {
            Entry::Directory
        } else {
            let (dir, name) = parent_at(root, &path).map_err(|_| unreadable(&path))?;
            let mut child =
                open_child(&dir, name, OFlags::RDONLY).map_err(|_| unreadable(&path))?;
            let meta = child.metadata().map_err(|_| unreadable(&path))?;
            if !meta.is_file() {
                return Err(unreadable(&path));
            }
            bytes = bytes.saturating_add(meta.len());
            if capture.is_some() && bytes > MAX_UNCOMPRESSED_BYTES {
                return Err(PackError::Uncompressed);
            }
            match out.as_mut() {
                Some(file) => read_entry(&mut child, &meta, file),
                None => read_entry(&mut child, &meta, io::sink()),
            }
            .map_err(|_| unreadable(&path))?
        };
        files.insert(path, entry);
    }
    Ok(files)
}

fn differences(a: &Tree, b: &Tree) -> BTreeSet<String> {
    a.keys()
        .chain(b.keys())
        .filter(|p| a.get(*p) != b.get(*p))
        .cloned()
        .collect()
}

fn read_json<T: DeserializeOwned>(path: &Path) -> io::Result<T> {
    let file = File::open(path)?;
    Ok(serde_json::from_reader(BufReader::new(file))?)
}

fn write_record(file: &mut NamedTempFile, value: &impl Serialize) -> io::Result<()> {
    let mut writer = io::BufWriter::new(file.as_file_mut());
    serde_json::to_writer(&mut writer, value)?;
    writer.flush()?;
    writer.get_ref().sync_all()
}

fn write_json(path: &Path, value: &impl Serialize) -> io::Result<()> {
    let mut file = NamedTempFile::new_in(path.parent().unwrap())?;
    write_record(&mut file, value)?;
    file.persist(path)?;
    File::open(path.parent().unwrap())?.sync_all()
}

pub(super) fn prepare(
    cwd: &Path,
    session: &Path,
    staging: &Path,
    max_entries: usize,
) -> std::result::Result<(TempDir, NamedTempFile), PackError> {
    let root =
        open_root(cwd).map_err(|_| PackError::Work(format!("Cannot open Work folder {cwd:?}.")))?;
    let path = cwd.canonicalize()?;
    let _lock = WorktreeLock::acquire(&path)
        .map_err(|_| PackError::Work("The Work folder is busy.".into()))?;
    if staging.canonicalize()?.starts_with(&path) {
        return Err(PackError::Work(
            "The Work folder contains the server move staging directory.".into(),
        ));
    }
    let temp = TempDir::new_in(staging)?;
    let snapshot = Snapshot {
        id: uuid::Uuid::new_v4().to_string(),
        files: scan(&root, Some((temp.path(), max_entries)))?,
    };
    let delta = match read_json::<Baseline>(&session.join(BASELINE)) {
        Ok(base) => {
            let mut paths = differences(&base.snapshot.files, &snapshot.files);
            paths.extend(base.pending);
            Some(Delta {
                since: base.snapshot.id,
                paths,
            })
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    let incoming = Incoming { snapshot, delta };
    write_json(&temp.path().join("state.json"), &incoming)?;
    let meta = root.metadata()?;
    let departure = Departure {
        root: path,
        device: meta.dev(),
        inode: meta.ino(),
        snapshot: incoming.snapshot,
    };
    let mut record = NamedTempFile::new_in(session)?;
    write_record(&mut record, &departure)?;
    Ok((temp, record))
}

pub(super) fn publish_departure(record: NamedTempFile) -> Result<()> {
    let parent = record.path().parent().unwrap().to_owned();
    record
        .persist(parent.join(DEPARTURE))
        .map_err(|_| MoveHttpError::internal())?;
    File::open(parent)
        .and_then(|f| f.sync_all())
        .map_err(io_error)
}

fn incoming(stage: &Path) -> Result<Incoming> {
    let dir = stage.join(Section::Work.subdir());
    let manifest = dir.join("state.json");
    // Current paths plus at most one deletion and one addition per entry in the delta.
    // JSON escaping can double a path's size; allow room for each file's metadata.
    let max_state_bytes = bundle::MAX_ENTRIES as u64 * (3 * 2 * 4096 + 1024);
    if fs::metadata(&manifest).map_err(|_| invalid())?.len() > max_state_bytes {
        return Err(invalid());
    }
    let data: Incoming = read_json(&manifest).map_err(|_| invalid())?;
    let files = &data.snapshot.files;
    if files.len() > bundle::MAX_ENTRIES
        || uuid::Uuid::parse_str(&data.snapshot.id).is_err()
        || data.delta.as_ref().is_some_and(|d| {
            d.paths.len() > bundle::MAX_ENTRIES * 2 || !d.paths.iter().all(|p| valid_path(p))
        })
    {
        return Err(invalid());
    }
    for (path, entry) in files {
        if !valid_path(path)
            || path
                .rsplit_once('/')
                .is_some_and(|(parent, _)| files.get(parent) != Some(&Entry::Directory))
        {
            return Err(invalid());
        }
        let mut file = File::open(payload(&dir, path)).map_err(|_| invalid())?;
        let len = file.metadata().map_err(io_error)?.len();
        let valid = match entry {
            Entry::Directory => len == 0,
            Entry::File {
                size,
                hash,
                mode,
                modified,
            } => {
                *size == len
                    && *mode <= 0o777
                    && (0..1_000_000_000).contains(&modified.1)
                    && hash_copy(&mut file, io::sink(), len).map_err(|_| invalid())? == *hash
            }
        };
        if !valid {
            return Err(invalid());
        }
    }
    Ok(data)
}

fn local(app: &App, id: &str) -> Result<(Departure, File, Tree, WorktreeLock)> {
    let session = app.store.session_dir(id).map_err(CoreError::from)?;
    let old: Departure = read_json(&session.join(DEPARTURE))
        .map_err(|_| changed("The local Work departure record is unavailable."))?;
    let lock = WorktreeLock::acquire(&old.root).map_err(|_| changed("The Work folder is busy."))?;
    let root =
        open_root(&old.root).map_err(|_| changed("The original Work directory is unavailable."))?;
    let meta = root.metadata().map_err(io_error)?;
    if (meta.dev(), meta.ino()) != (old.device, old.inode) {
        return Err(changed("The original Work directory was replaced."));
    }
    let now = scan(&root, None)
        .map_err(|e| e.into_http(app.moves.max_bundle_bytes, SessionKind::Work))?;
    Ok((old, root, now, lock))
}

fn destination(app: &App, id: &str) -> Result<PathBuf> {
    managed_root(app)
        .and_then(|root| {
            available_workspace(&root, id).ok_or("Could not allocate a new managed Work folder.")
        })
        .map_err(|message| {
            MoveHttpError::new(
                StatusCode::BAD_REQUEST,
                ErrorCode::InvalidRequest,
                None,
                message,
            )
        })
}

pub(super) fn placement(
    app: &App,
    id: &str,
    stage: &Path,
    back: bool,
) -> Result<(String, BTreeMap<String, WorkConflictDetail>)> {
    let data = incoming(stage)?;
    if !back {
        return Ok((destination(app, id)?.display().to_string(), BTreeMap::new()));
    }
    let (old, _, now, _lock) = local(app, id)?;
    let incoming_changes = data.changed_paths(&old.snapshot);
    let mut details = BTreeMap::new();
    for path in differences(&old.snapshot.files, &now) {
        let local = if !now.contains_key(&path) {
            WorkLocalChange::Deleted
        } else if old.snapshot.files.contains_key(&path) {
            WorkLocalChange::Modified
        } else {
            WorkLocalChange::Added
        };
        let incoming = if !incoming_changes.contains(&path) {
            WorkIncomingChange::Unchanged
        } else if data.snapshot.files.contains_key(&path) {
            WorkIncomingChange::Modified
        } else {
            WorkIncomingChange::Deleted
        };
        details.insert(path, WorkConflictDetail { local, incoming });
    }
    write_json(&stage.join(REVIEW), &now).map_err(io_error)?;
    Ok((old.root.display().to_string(), details))
}

impl Incoming {
    fn changed_paths(&self, old: &Snapshot) -> BTreeSet<String> {
        match &self.delta {
            Some(delta) if delta.since == old.id => delta.paths.clone(),
            _ => differences(&old.files, &self.snapshot.files),
        }
    }
}

fn desired_tree(
    old: &Snapshot,
    current: &Tree,
    data: &Incoming,
    choices: &BTreeMap<String, WorkConflictChoice>,
) -> Result<Tree> {
    let incoming = &data.snapshot.files;
    let changed_paths = data.changed_paths(old);
    let mut result = current.clone();
    for path in changed_paths.iter().chain(choices.keys()) {
        if choices.get(path) == Some(&WorkConflictChoice::KeepLocal) {
            continue;
        }
        if let Some(entry) = incoming.get(path) {
            result.insert(path.clone(), entry.clone());
        } else {
            result.remove(path);
        }
    }
    // Fill missing directories for retained children, but never replace a file
    // or undo an explicit deletion to make the choices fit.
    let paths: Vec<_> = result.keys().cloned().collect();
    for path in paths {
        let mut p = path.as_str();
        while let Some((parent, _)) = p.rsplit_once('/') {
            match result.get(parent) {
                Some(Entry::Directory) => {}
                None if !choices.contains_key(parent) => {
                    result.insert(parent.to_owned(), Entry::Directory);
                }
                _ => {
                    return Err(MoveHttpError::new(
                        StatusCode::CONFLICT,
                        ErrorCode::InvalidDecision,
                        None,
                        format!(
                            "{path:?} needs {parent:?} to be a directory. The current choices leave it absent or as a file. Retry the move with compatible choices for these paths."
                        ),
                    ));
                }
            }
            p = parent;
        }
    }
    Ok(result)
}

fn directory_at(root: &File, path: &str) -> io::Result<File> {
    let mut dir = root.try_clone()?;
    for name in path.split('/').filter(|s| !s.is_empty()) {
        dir = open_child(&dir, name, OFlags::DIRECTORY)?;
    }
    Ok(dir)
}

fn parent_at<'a>(root: &File, path: &'a str) -> io::Result<(File, &'a str)> {
    let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
    Ok((directory_at(root, parent)?, name))
}

fn saved_entry_matches(dir: &File, name: &str, expected: &Entry) -> bool {
    let Ok(mut file) = open_child(dir, name, OFlags::RDONLY) else {
        return false;
    };
    let Ok(meta) = file.metadata() else {
        return false;
    };
    match expected {
        Entry::Directory if meta.is_dir() => Dir::read_from(&file).is_ok_and(|mut entries| {
            entries.all(|e| e.is_ok_and(|e| matches!(e.file_name().to_bytes(), b"." | b"..")))
        }),
        Entry::File { size, .. } if meta.is_file() && *size == meta.len() => {
            read_entry(&mut file, &meta, io::sink()).is_ok_and(|now| &now == expected)
        }
        _ => false,
    }
}

// Only changed entries are moved. The backup is on the same filesystem; a
// failed session install can restore names in reverse order without copying.
pub(super) struct Installed {
    pub cwd: String,
    root: File,
    fresh: bool,
    backup: TempDir,
    backup_dir: File,
    _lock: Option<WorktreeLock>,
    removed: Vec<(String, String)>,
    added: Vec<(String, Entry)>,
}

impl Installed {
    fn apply(&mut self, stage: &Path, current: &Tree, desired: &mut Tree) -> Result<()> {
        let paths = differences(current, desired);
        for path in paths.iter().rev() {
            let Some(before) = current.get(path) else {
                continue;
            };
            let (parent, name) = parent_at(&self.root, path)
                .map_err(|_| changed("A Work directory changed during activation."))?;
            let backup = self.removed.len().to_string();
            renameat_with(
                &parent,
                name,
                &self.backup_dir,
                backup.as_str(),
                RenameFlags::NOREPLACE,
            )
            .map_err(|_| changed("A Work entry changed during activation."))?;
            self.removed.push((path.clone(), backup.clone()));
            // Verify the exact inode removed, including files created between
            // preflight and rename. Never discard a newly nonempty directory.
            if !saved_entry_matches(&self.backup_dir, &backup, before) {
                return Err(changed("A Work entry changed after the conflict review."));
            }
        }
        for path in paths {
            let Some(entry) = desired.get_mut(&path) else {
                continue;
            };
            let (parent, name) = parent_at(&self.root, &path)
                .map_err(|_| changed("A Work directory changed during activation."))?;
            match entry {
                Entry::Directory => mkdirat(&parent, name, Mode::RWXU)
                    .map_err(|_| changed("The target Work directory entry is occupied."))?,
                Entry::File { modified, mode, .. } => {
                    let mut file = File::from(
                        openat(
                            &self.backup_dir,
                            "pending",
                            OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::CLOEXEC,
                            Mode::RUSR | Mode::WUSR,
                        )
                        .map_err(|_| MoveHttpError::internal())?,
                    );
                    let mut src = File::open(payload(&stage.join(Section::Work.subdir()), &path))
                        .map_err(io_error)?;
                    io::copy(&mut src, &mut file).map_err(io_error)?;
                    file.set_permissions(fs::Permissions::from_mode(*mode))
                        .map_err(io_error)?;
                    let (tv_sec, tv_nsec) = *modified;
                    let times = Timestamps {
                        last_access: Timespec {
                            tv_sec: 0,
                            tv_nsec: UTIME_OMIT,
                        },
                        last_modification: Timespec { tv_sec, tv_nsec },
                    };
                    futimens(&file, &times).map_err(|_| invalid())?;
                    let actual = file.metadata().map_err(io_error)?;
                    *modified = (actual.mtime(), actual.mtime_nsec());
                    file.sync_all().map_err(io_error)?;
                    renameat_with(
                        &self.backup_dir,
                        "pending",
                        &parent,
                        name,
                        RenameFlags::NOREPLACE,
                    )
                    .map_err(|_| {
                        changed("A file appeared at a target Work path. Review the paths again.")
                    })?;
                }
            }
            self.added.push((path, entry.clone()));
        }
        Ok(())
    }

    fn rollback(&self) -> io::Result<()> {
        for (n, (path, entry)) in self.added.iter().enumerate().rev() {
            let (parent, name) = parent_at(&self.root, path)?;
            let saved = format!("undo-{n}");
            renameat_with(
                &parent,
                name,
                &self.backup_dir,
                saved.as_str(),
                RenameFlags::NOREPLACE,
            )?;
            if !saved_entry_matches(&self.backup_dir, &saved, entry) {
                renameat_with(
                    &self.backup_dir,
                    saved.as_str(),
                    parent,
                    name,
                    RenameFlags::NOREPLACE,
                )?;
                return Err(io::Error::other("Work entry changed during rollback"));
            }
        }
        for (path, backup) in self.removed.iter().rev() {
            let (parent, name) = parent_at(&self.root, path)?;
            renameat_with(
                &self.backup_dir,
                backup.as_str(),
                parent,
                name,
                RenameFlags::NOREPLACE,
            )?;
        }
        Ok(())
    }

    pub(super) fn finish(self, success: bool) -> Result<()> {
        if !success && self.rollback().is_err() {
            let _ = write_json(
                &self.backup.path().join("original-paths.json"),
                &self.removed,
            );
            let recovery = self.backup.keep();
            return Err(changed(&format!(
                "Work rollback could not restore every entry. Original entries remain in {}.",
                recovery.display()
            )));
        }
        drop(self.backup);
        if !success && self.fresh {
            fs::remove_dir(self.cwd).map_err(io_error)?;
        }
        Ok(())
    }
}

pub(super) fn install(
    app: &App,
    id: &str,
    stage: &Path,
    back: bool,
    params: &SessionMoveActivateParams,
) -> Result<Installed> {
    let data = incoming(stage)?;
    let (cwd, root, current, mut desired, lock) = if back {
        let (old, root, now, lock) = local(app, id)?;
        let reviewed: Tree = read_json(&stage.join(REVIEW)).map_err(io_error)?;
        if now != reviewed
            || differences(&old.snapshot.files, &now)
                != params.work_choices.keys().cloned().collect()
        {
            return Err(changed(
                "The Work folder changed or some conflicts need a choice. Review the paths again.",
            ));
        }
        let desired = desired_tree(&old.snapshot, &now, &data, &params.work_choices)?;
        (old.root, root, now, desired, Some(lock))
    } else {
        let path = destination(app, id)?;
        if params.accepted_directory.as_deref().map(Path::new) != Some(&path) {
            return Err(ineligible_to_http_error(
                MoveReason::DirectoryConfirmationRequired,
                "Confirm the target Work directory.".into(),
                vec![],
            ));
        }
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path.parent().unwrap())
            .map_err(io_error)?;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .map_err(|_| changed("The target Work directory is occupied."))?;
        let root = open_root(&path).map_err(io_error)?;
        (path, root, Tree::new(), data.snapshot.files.clone(), None)
    };
    let backup = match tempfile::Builder::new()
        .prefix(".canter-move-")
        .tempdir_in(&cwd)
    {
        Ok(dir) => dir,
        Err(e) => {
            if !back {
                let _ = fs::remove_dir(&cwd);
            }
            return Err(io_error(e));
        }
    };
    let backup_dir = open_root(backup.path()).map_err(io_error)?;
    let mut installed = Installed {
        cwd: cwd.display().to_string(),
        root,
        fresh: !back,
        backup,
        backup_dir,
        _lock: lock,
        removed: vec![],
        added: vec![],
    };
    // Carry retained local versions on the next trip. Filesystem timestamp
    // rounding during installation belongs to the import baseline.
    let pending = if params
        .work_choices
        .values()
        .any(|choice| *choice == WorkConflictChoice::KeepLocal)
    {
        differences(&desired, &data.snapshot.files)
    } else {
        BTreeSet::new()
    };
    let result = installed
        .apply(stage, &current, &mut desired)
        .and_then(|_| {
            let baseline = Baseline {
                snapshot: Snapshot {
                    id: data.snapshot.id,
                    files: desired,
                },
                pending,
            };
            write_json(
                &stage.join(Section::Session.subdir()).join(BASELINE),
                &baseline,
            )
            .map_err(io_error)
        });
    if let Err(err) = result {
        installed.finish(false)?;
        return Err(err);
    }
    Ok(installed)
}
