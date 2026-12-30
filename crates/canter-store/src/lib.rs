//! Synchronous, Unix session storage. Callers choose an isolated root directory.
//! Keep a `SessionWriter` alive for the duration of a writable session.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use canter_protocol::{
    Event, EventPayload, Item, ModelRequestTelemetry, ReduceError, SessionKind, SessionSettings,
    SessionSnapshot, SessionSummary, apply_event_mut, validate_event,
};
use serde::{Serialize, de::DeserializeOwned};

pub const PREPARED_IMAGE_PREFIX: &str = "image-1568-";

#[cfg(test)]
mod read_tests;

#[cfg(test)]
thread_local! {
    static READ_BYTES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("invalid session id (use 1–128 ASCII letters, digits, hyphens or underscores)")]
    InvalidId,
    #[error("session is already open for writing")]
    Locked,
    #[error("storage I/O failed: {0}")]
    Io(#[from] io::Error),
    #[error("invalid stored JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid event history: {0}")]
    Replay(#[from] ReduceError),
    #[error("an earlier write failed; close and reopen the session before writing again")]
    WriteFailed,
}

pub struct Store {
    root: PathBuf,
    summaries: Mutex<HashMap<String, CachedSummary>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    device: u64,
    inode: u64,
    len: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl FileStamp {
    fn read(file: &File) -> io::Result<Self> {
        let metadata = file.metadata()?;
        Ok(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            len: metadata.len(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }
}

struct CachedSummary {
    stamp: FileStamp,
    summary: Option<SessionSummary>,
}

/// A subscription's reusable reader of committed events.
#[derive(Clone)]
pub struct EventReader {
    path: PathBuf,
    id: String,
    stamp: Option<FileStamp>,
    offset: u64,
    seq: u64,
}

impl EventReader {
    /// Read and validate the appended suffix, returning events in `(after, through]`.
    /// The checkpoint never passes `through`: disk writes may precede publication
    /// of the journal's committed sequence. Errors leave the checkpoint unchanged.
    pub fn read_after(&mut self, after: u64, through: u64) -> Result<Vec<Event>, StoreError> {
        let file = File::open(&self.path)?;
        let stamp = FileStamp::read(&file)?;
        let reset = after < self.seq
            || through < self.seq
            || self.stamp.is_some_and(|old| {
                old.device != stamp.device
                    || old.inode != stamp.inode
                    || stamp.len < self.offset
                    || (stamp.len <= old.len && stamp != old)
            });
        let (offset, seq) = if reset {
            (0, 0)
        } else {
            (self.offset, self.seq)
        };
        let mut checkpoint = (offset, seq);
        let mut events = Vec::new();
        read_events_from(&file, &self.id, offset, seq, |event, end| {
            if event.seq <= through {
                checkpoint = (end, event.seq);
            }
            if event.seq > after && event.seq <= through {
                events.push(event);
            }
            Ok(())
        })?;
        self.stamp = Some(stamp);
        (self.offset, self.seq) = checkpoint;
        Ok(events)
    }
}

impl Store {
    /// Creates the caller-selected root with mode 0700, or tightens its permissions.
    pub fn new(root: impl Into<PathBuf>) -> Result<Self, StoreError> {
        let root = root.into();
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&root)?;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        Ok(Self {
            root,
            summaries: Mutex::new(HashMap::new()),
        })
    }

    pub fn create(
        &self,
        id: &str,
        settings: SessionSettings,
        timestamp: i64,
    ) -> Result<SessionWriter, StoreError> {
        self.create_with_sync(id, settings, timestamp, |path| File::open(path)?.sync_all())
    }

    pub fn create_chat(
        &self,
        id: &str,
        settings: SessionSettings,
        timestamp: i64,
    ) -> Result<SessionWriter, StoreError> {
        self.create_for_kind(id, settings, SessionKind::Chat, timestamp)
    }

    /// Publish the immutable session kind with the initial settings.
    pub fn create_for_kind(
        &self,
        id: &str,
        settings: SessionSettings,
        kind: SessionKind,
        timestamp: i64,
    ) -> Result<SessionWriter, StoreError> {
        self.create_inner(id, settings, kind, None, timestamp, |path| {
            File::open(path)?.sync_all()
        })
    }

    /// Publish the parent marker together with the initial settings, so a child
    /// can never appear transiently in the ordinary session list.
    pub fn create_child(
        &self,
        id: &str,
        settings: SessionSettings,
        parent: canter_protocol::SessionParent,
        timestamp: i64,
    ) -> Result<SessionWriter, StoreError> {
        self.create_inner(
            id,
            settings,
            SessionKind::Code,
            Some(EventPayload::SessionParent { parent }),
            timestamp,
            |path| File::open(path)?.sync_all(),
        )
    }

    /// Publish the session kind and schedule origin together with initial settings.
    pub fn create_scheduled(
        &self,
        id: &str,
        settings: SessionSettings,
        kind: SessionKind,
        schedule: canter_protocol::SessionSchedule,
        timestamp: i64,
    ) -> Result<SessionWriter, StoreError> {
        self.create_inner(
            id,
            settings,
            kind,
            Some(EventPayload::SessionScheduled { schedule }),
            timestamp,
            |path| File::open(path)?.sync_all(),
        )
    }

    fn create_with_sync(
        &self,
        id: &str,
        settings: SessionSettings,
        timestamp: i64,
        sync: impl FnMut(&std::path::Path) -> io::Result<()>,
    ) -> Result<SessionWriter, StoreError> {
        self.create_inner(id, settings, SessionKind::Code, None, timestamp, sync)
    }

    fn create_inner(
        &self,
        id: &str,
        settings: SessionSettings,
        kind: SessionKind,
        marker: Option<EventPayload>,
        timestamp: i64,
        mut sync: impl FnMut(&std::path::Path) -> io::Result<()>,
    ) -> Result<SessionWriter, StoreError> {
        let destination = self.session_dir(id)?;
        if destination.try_exists()? {
            return Err(
                io::Error::new(io::ErrorKind::AlreadyExists, "session already exists").into(),
            );
        }
        let staging = tempfile::Builder::new()
            .prefix(".creating-")
            .tempdir_in(&self.root)?;
        let dir = staging.path();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        let file = OpenOptions::new()
            .read(true)
            .append(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.join("events.jsonl"))?;
        lock(&file)?;
        let model_history = OpenOptions::new()
            .read(true)
            .append(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.join("model-history.jsonl"))?;
        model_history.sync_all()?;
        let mut writer = SessionWriter {
            file,
            model_history,
            session_dir: destination.clone(),
            private_telemetry: None,
            snapshot: SessionSnapshot::empty(id),
            write_failed: false,
        };
        writer.append(EventPayload::SessionUpdated { settings }, timestamp)?;
        if kind != SessionKind::Code {
            writer.append(EventPayload::SessionKind { kind }, timestamp)?;
        }
        if let Some(marker) = marker {
            writer.append(marker, timestamp)?;
        }
        sync(dir)?;
        // Published session directories are nonempty: a competing create's
        // rename cannot overwrite a successfully published session.
        fs::rename(dir, &destination)?;
        if let Err(error) = sync(&self.root) {
            fs::remove_dir_all(&destination)?;
            return Err(error.into());
        }
        Ok(writer)
    }

    pub fn open(&self, id: &str) -> Result<SessionWriter, StoreError> {
        let dir = self.session_dir(id)?;
        let file = OpenOptions::new()
            .read(true)
            .append(true)
            .open(dir.join("events.jsonl"))?;
        lock(&file)?;
        let (snapshot, committed_bytes) = replay(&file, id)?;
        if snapshot.last_event_seq == 0 {
            return Err(
                io::Error::new(io::ErrorKind::NotFound, "session has no committed events").into(),
            );
        }
        let model_history = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .mode(0o600)
            .open(dir.join("model-history.jsonl"))?;
        let model_bytes = read_jsonl(&model_history, |_: serde_json::Value| Ok(()))?;
        truncate_tail(&file, committed_bytes)?;
        truncate_tail(&model_history, model_bytes)?;
        Ok(SessionWriter {
            file,
            model_history,
            session_dir: dir,
            private_telemetry: None,
            snapshot,
            write_failed: false,
        })
    }

    pub fn list(&self) -> Result<Vec<SessionSummary>, StoreError> {
        Ok(self
            .list_all()?
            .into_iter()
            .filter(|session| session.parent.is_none())
            .collect())
    }

    /// Includes child sessions for lifecycle coordination; user-facing lists
    /// should use `list` instead.
    pub fn list_all(&self) -> Result<Vec<SessionSummary>, StoreError> {
        // One refresh at a time: waiting callers recheck metadata after the
        // previous replay, rather than each replaying the same stale entry.
        // This cache lock is independent of session writers and subscriptions.
        let mut summaries = self.summaries.lock().expect("summary cache");
        let mut sessions = Vec::new();
        let mut seen = HashSet::new();
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let Some(id) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let Ok(dir) = self.session_dir(&id) else {
                continue;
            };
            let Ok(file) = File::open(dir.join("events.jsonl")) else {
                continue;
            };
            // Capture before replay: an append during replay must invalidate the
            // entry on the next call, even if this read observes some of it.
            let Ok(stamp) = FileStamp::read(&file) else {
                continue;
            };
            seen.insert(id.clone());
            let cached = summaries
                .get(&id)
                .filter(|entry| entry.stamp == stamp)
                .map(|entry| entry.summary.clone());
            let summary = match cached {
                Some(summary) => summary,
                None => {
                    let summary = match replay(&file, &id) {
                        Ok((snapshot, _)) => {
                            (snapshot.last_event_seq > 0).then(|| snapshot.summary())
                        }
                        Err(StoreError::Json(_) | StoreError::Replay(_)) => None,
                        // A transient read failure must be retried even if the
                        // file's metadata has not changed.
                        Err(_) => continue,
                    };
                    summaries.insert(
                        id,
                        CachedSummary {
                            stamp,
                            summary: summary.clone(),
                        },
                    );
                    summary
                }
            };
            if let Some(summary) = summary {
                sessions.push(summary);
            }
        }
        summaries.retain(|id, _| seen.contains(id));
        sessions.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(sessions)
    }

    /// Read committed events strictly after `seq`, without acquiring the writer lock.
    pub fn events_after(&self, id: &str, seq: u64) -> Result<Vec<Event>, StoreError> {
        let file = File::open(self.session_dir(id)?.join("events.jsonl"))?;
        let mut events = Vec::new();
        read_events(&file, id, |event| {
            if event.seq > seq {
                events.push(event);
            }
            Ok(())
        })?;
        Ok(events)
    }

    pub fn event_reader(&self, id: &str) -> Result<EventReader, StoreError> {
        Ok(EventReader {
            path: self.session_dir(id)?.join("events.jsonl"),
            id: id.to_owned(),
            stamp: None,
            offset: 0,
            seq: 0,
        })
    }

    /// Read private model history using the caller's model-layer type.
    pub fn model_history<T: DeserializeOwned>(&self, id: &str) -> Result<Vec<T>, StoreError> {
        let file = File::open(self.session_dir(id)?.join("model-history.jsonl"))?;
        let mut entries = Vec::new();
        read_jsonl(&file, |entry| {
            entries.push(entry);
            Ok(())
        })?;
        Ok(entries)
    }

    /// Read optional private telemetry without a writer lock or repairing the file.
    /// Bound the read to its initial size; ignore damaged and uncommitted lines.
    pub fn private_telemetry(&self, id: &str) -> Result<Vec<ModelRequestTelemetry>, StoreError> {
        use std::io::Read;
        let file = match File::open(self.session_dir(id)?.join("private-telemetry.jsonl")) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let length = file.metadata()?.len();
        let mut reader = BufReader::new(file.take(length));
        let mut line = Vec::new();
        let mut records = Vec::new();
        loop {
            line.clear();
            if reader.read_until(b'\n', &mut line)? == 0 || line.last() != Some(&b'\n') {
                break;
            }
            if let Ok(record) = serde_json::from_slice(&line) {
                records.push(record);
            }
        }
        Ok(records)
    }

    /// The validated session storage path, also used to namespace session scratch space.
    pub fn session_dir(&self, id: &str) -> Result<PathBuf, StoreError> {
        if id.is_empty()
            || id.len() > 128
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(StoreError::InvalidId);
        }
        Ok(self.root.join(id))
    }

    /// Resolve a saved rewind filename within its owning session directory.
    pub fn rewind_path(&self, id: &str, name: &str) -> Result<PathBuf, StoreError> {
        if !name.starts_with("rewind-")
            || std::path::Path::new(name)
                .file_name()
                .and_then(|s| s.to_str())
                != Some(name)
        {
            return Err(
                io::Error::new(io::ErrorKind::InvalidInput, "invalid rewind filename").into(),
            );
        }
        Ok(self.session_dir(id)?.join(name))
    }

    /// Save a private file checkpoint before the tool may change the workspace.
    pub fn save_rewind(&self, id: &str, bytes: &[u8]) -> Result<String, StoreError> {
        let dir = self.session_dir(id)?;
        let mut file = tempfile::Builder::new()
            .prefix("rewind-")
            .tempfile_in(&dir)?;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
        file.write_all(bytes)?;
        file.as_file().sync_all()?;
        let (_, path) = file.keep().map_err(|error| error.error)?;
        File::open(dir)?.sync_all()?;
        Ok(path
            .file_name()
            .expect("temporary filename")
            .to_string_lossy()
            .into_owned())
    }

    /// Resolve a saved image filename within its owning session directory.
    pub fn image_path(&self, id: &str, name: &str) -> Result<PathBuf, StoreError> {
        if !name.starts_with("image-") || name.contains(['/', '\0']) {
            return Err(
                io::Error::new(io::ErrorKind::InvalidInput, "invalid image filename").into(),
            );
        }
        Ok(self.session_dir(id)?.join(name))
    }

    /// Publish attachment bytes before their referencing events/history.
    pub fn save_image(
        &self,
        id: &str,
        bytes: &[u8],
        extension: &str,
    ) -> Result<PathBuf, StoreError> {
        self.save_image_with_prefix(id, bytes, extension, "image-")
    }

    /// The prefix records that import-time resizing has already been attempted.
    pub fn save_prepared_image(
        &self,
        id: &str,
        bytes: &[u8],
        extension: &str,
    ) -> Result<PathBuf, StoreError> {
        self.save_image_with_prefix(id, bytes, extension, PREPARED_IMAGE_PREFIX)
    }

    fn save_image_with_prefix(
        &self,
        id: &str,
        bytes: &[u8],
        extension: &str,
        prefix: &str,
    ) -> Result<PathBuf, StoreError> {
        let dir = self.session_dir(id)?;
        let mut file = tempfile::Builder::new()
            .prefix(&format!(".{prefix}"))
            .suffix(&format!(".{extension}"))
            .tempfile_in(&dir)?;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
        file.write_all(bytes)?;
        file.as_file().sync_all()?;
        let name = file.path().file_name().unwrap().to_string_lossy();
        let path = dir.join(name.strip_prefix('.').unwrap());
        file.persist_noclobber(&path).map_err(|error| error.error)?;
        File::open(dir)?.sync_all()?;
        Ok(path)
    }

    /// A missing or damaged migration map is recoverable from the original images.
    pub fn prepared_images(&self, id: &str) -> BTreeMap<String, String> {
        let read = || -> Result<BTreeMap<String, String>, StoreError> {
            let bytes = fs::read(self.session_dir(id)?.join("prepared-images.json"))?;
            let images: BTreeMap<String, String> = serde_json::from_slice(&bytes)?;
            for (original, prepared) in &images {
                self.image_path(id, original)?;
                self.image_path(id, prepared)?;
                if original != prepared && !prepared.starts_with(PREPARED_IMAGE_PREFIX) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid prepared image",
                    )
                    .into());
                }
            }
            Ok(images)
        };
        read().unwrap_or_default()
    }

    pub fn save_prepared_images(
        &self,
        id: &str,
        images: &BTreeMap<String, String>,
    ) -> Result<(), StoreError> {
        write_private_file(
            &self.session_dir(id)?.join("prepared-images.json"),
            &serde_json::to_vec(images)?,
        )
    }

    /// Forks retain filenames, so historical references remain valid.
    pub fn copy_image(&self, id: &str, name: &str, bytes: &[u8]) -> Result<(), StoreError> {
        write_private_file(&self.image_path(id, name)?, bytes)
    }
}

fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), StoreError> {
    let dir = path.parent().expect("session file parent");
    let mut file = tempfile::Builder::new()
        .prefix(".image-")
        .tempfile_in(dir)?;
    file.as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|error| error.error)?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

fn lock(file: &File) -> Result<(), StoreError> {
    file.try_lock().map_err(|error| match error {
        fs::TryLockError::WouldBlock => StoreError::Locked,
        fs::TryLockError::Error(error) => StoreError::Io(error),
    })
}

fn truncate_tail(file: &File, committed_bytes: u64) -> Result<(), StoreError> {
    if file.metadata()?.len() != committed_bytes {
        // Keep the locked inode; discard only an unterminated final line.
        file.set_len(committed_bytes)?;
        file.sync_data()?;
    }
    Ok(())
}

/// Telemetry is append-only metadata: old records need not match this version's schema.
fn private_committed_bytes(file: &File) -> io::Result<u64> {
    let mut end = file.metadata()?.len();
    let mut buffer = [0; 8192];
    while end > 0 {
        let length = end.min(buffer.len() as u64) as usize;
        let start = end - length as u64;
        file.read_exact_at(&mut buffer[..length], start)?;
        if let Some(index) = buffer[..length].iter().rposition(|byte| *byte == b'\n') {
            return Ok(start + index as u64 + 1);
        }
        end = start;
    }
    Ok(0)
}

fn replay(file: &File, id: &str) -> Result<(SessionSnapshot, u64), StoreError> {
    let mut snapshot = SessionSnapshot::empty(id);
    let committed_bytes = read_events(file, id, |event| {
        apply_event_mut(&mut snapshot, &event)?;
        Ok(())
    })?;
    Ok((snapshot, committed_bytes))
}

fn read_events(
    file: &File,
    id: &str,
    mut visit: impl FnMut(Event) -> Result<(), StoreError>,
) -> Result<u64, StoreError> {
    read_events_from(file, id, 0, 0, |event, _| visit(event))
}

fn read_events_from(
    file: &File,
    id: &str,
    offset: u64,
    mut last_seq: u64,
    mut visit: impl FnMut(Event, u64) -> Result<(), StoreError>,
) -> Result<u64, StoreError> {
    read_jsonl_from(file, offset, |event: Event, end| {
        if event.session_id != id {
            return Err(ReduceError::WrongSession.into());
        }
        let expected = last_seq
            .checked_add(1)
            .ok_or(ReduceError::SequenceExhausted)?;
        if event.seq != expected {
            return Err(ReduceError::Sequence {
                expected,
                actual: event.seq,
            }
            .into());
        }
        last_seq = event.seq;
        visit(event, end)
    })
}

fn read_jsonl<T: DeserializeOwned>(
    file: &File,
    mut visit: impl FnMut(T) -> Result<(), StoreError>,
) -> Result<u64, StoreError> {
    read_jsonl_from(file, 0, |entry, _| visit(entry))
}

fn read_jsonl_from<T: DeserializeOwned>(
    mut file: &File,
    offset: u64,
    mut visit: impl FnMut(T, u64) -> Result<(), StoreError>,
) -> Result<u64, StoreError> {
    file.seek(SeekFrom::Start(offset))?;
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut committed_bytes = offset;
    loop {
        line.clear();
        let read = reader.read_until(b'\n', &mut line)?;
        #[cfg(test)]
        READ_BYTES.with(|bytes| bytes.set(bytes.get() + read as u64));
        if read == 0 || line.last() != Some(&b'\n') {
            break;
        }
        committed_bytes += read as u64;
        visit(serde_json::from_slice(&line)?, committed_bytes)?;
    }
    Ok(committed_bytes)
}

pub struct SessionWriter {
    file: File,
    model_history: File,
    session_dir: PathBuf,
    private_telemetry: Option<File>,
    snapshot: SessionSnapshot,
    write_failed: bool,
}

impl Drop for SessionWriter {
    fn drop(&mut self) {
        // A concurrent fork may still hold this file description before exec.
        // Closing our descriptor alone would leave its inherited Linux lock held.
        let _ = self.file.unlock();
    }
}

impl SessionWriter {
    /// Private request metadata is durable but never advances the public event
    /// cursor or session activity time. The events file lock also owns this file.
    pub fn append_private_telemetry(
        &mut self,
        records: &[ModelRequestTelemetry],
    ) -> Result<(), StoreError> {
        if self.write_failed {
            return Err(StoreError::WriteFailed);
        }
        if records.is_empty() {
            return Ok(());
        }
        let result = (|| {
            let opened = self.private_telemetry.is_none();
            if self.private_telemetry.is_none() {
                let file = OpenOptions::new()
                    .read(true)
                    .append(true)
                    .create(true)
                    .mode(0o600)
                    .open(self.session_dir.join("private-telemetry.jsonl"))?;
                let committed = private_committed_bytes(&file)?;
                truncate_tail(&file, committed)?;
                self.private_telemetry = Some(file);
            }
            let mut lines = Vec::new();
            for record in records {
                serde_json::to_writer(&mut lines, record)?;
                lines.push(b'\n');
            }
            let file = self.private_telemetry.as_mut().expect("opened above");
            file.write_all(&lines)?;
            file.sync_data()?;
            if opened {
                File::open(&self.session_dir)?.sync_all()?;
            }
            Ok(())
        })();
        if result.is_err() {
            // Only this metadata batch is lost; reopen on the next attempt to
            // repair a torn tail without poisoning the main session writer.
            self.private_telemetry = None;
        }
        result
    }

    /// Append one model-layer record, without producing a public event.
    pub fn append_model_history<T: Serialize>(&mut self, entry: &T) -> Result<(), StoreError> {
        if self.write_failed {
            return Err(StoreError::WriteFailed);
        }
        let mut line = serde_json::to_vec(entry)?;
        line.push(b'\n');
        if let Err(error) = self
            .model_history
            .write_all(&line)
            .and_then(|()| self.model_history.sync_data())
        {
            self.write_failed = true;
            return Err(error.into());
        }
        Ok(())
    }

    pub fn append_batch(
        &mut self,
        entries: impl IntoIterator<Item = (EventPayload, i64)>,
    ) -> Result<Vec<Event>, StoreError> {
        if self.write_failed {
            return Err(StoreError::WriteFailed);
        }
        let mut entries = entries.into_iter().peekable();
        if entries.peek().is_none() {
            return Ok(Vec::new());
        }
        // One staging copy for the entire batch, never one per delta.
        let mut next = self.snapshot.clone();
        let mut events = Vec::new();
        let mut lines = Vec::new();
        for (mut payload, timestamp) in entries {
            // The reducer has timed even deltas earlier in this batch. A fork
            // or import may already carry the original duration.
            if let EventPayload::ItemCompleted {
                turn_id,
                item: Item::Reasoning {
                    id, duration_ms, ..
                },
            } = &mut payload
                && duration_ms.is_none()
                && let Some(Item::Reasoning {
                    duration_ms: elapsed,
                    ..
                }) = next
                    .turns
                    .iter()
                    .rev()
                    .find(|turn| turn.id == *turn_id)
                    .and_then(|turn| turn.items.iter().find(|item| item.id() == Some(id)))
            {
                *duration_ms = *elapsed;
            }
            let event = Event {
                seq: next
                    .last_event_seq
                    .checked_add(1)
                    .ok_or(ReduceError::SequenceExhausted)?,
                session_id: next.id.clone(),
                timestamp,
                payload,
            };
            apply_event_mut(&mut next, &event)?;
            serde_json::to_writer(&mut lines, &event)?;
            lines.push(b'\n');
            events.push(event);
        }
        self.write_events(&lines)?;
        self.snapshot = next;
        Ok(events)
    }

    pub fn snapshot(&self) -> &SessionSnapshot {
        &self.snapshot
    }

    /// Assigns the next sequence, durably appends one line, then updates memory.
    /// After an I/O error this handle refuses further writes; reopen to recover.
    pub fn append(&mut self, payload: EventPayload, timestamp: i64) -> Result<Event, StoreError> {
        if self.write_failed {
            return Err(StoreError::WriteFailed);
        }
        let seq = self
            .snapshot
            .last_event_seq
            .checked_add(1)
            .ok_or(ReduceError::SequenceExhausted)?;
        let event = Event {
            seq,
            session_id: self.snapshot.id.clone(),
            timestamp,
            payload,
        };
        validate_event(&self.snapshot, &event)?;
        let mut line = serde_json::to_vec(&event)?;
        line.push(b'\n');
        self.write_events(&line)?;
        apply_event_mut(&mut self.snapshot, &event)?;
        Ok(event)
    }

    fn write_events(&mut self, bytes: &[u8]) -> Result<(), StoreError> {
        if let Err(error) = self
            .file
            .write_all(bytes)
            .and_then(|()| self.file.sync_data())
        {
            self.write_failed = true;
            return Err(error.into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod creation_tests {
    use super::*;

    #[test]
    fn failed_creation_cleans_up_before_and_after_publication() {
        for fail_at in 1..=2 {
            let temp = tempfile::tempdir().unwrap();
            let store = Store::new(temp.path()).unwrap();
            let settings = SessionSettings {
                tags: Default::default(),
                additional_directories: Vec::new(),
                plan_mode: false,
                pre_plan_approval_policy: None,
                plan_enabled: None,
                sandbox_enabled: None,
                restricted_mode: None,
                cwd: "/work".into(),
                name: None,
                model: "fake".into(),
                reasoning_effort: Default::default(),
                approval_policy: canter_protocol::PermissionMode::AlwaysAsk,
            };
            let mut syncs = 0;
            let result = store.create_with_sync("s1", settings.clone(), 1, |path| {
                syncs += 1;
                assert_eq!(
                    temp.path().join("s1").exists(),
                    path == temp.path(),
                    "publish only after all session files are durable"
                );
                if syncs == fail_at {
                    return Err(io::Error::other("injected filesystem sync failure"));
                }
                File::open(path)?.sync_all()
            });
            assert!(result.is_err());
            assert!(
                !temp.path().join("s1").exists(),
                "a failed creation must not reserve its id"
            );
            assert_eq!(
                fs::read_dir(temp.path()).unwrap().count(),
                0,
                "temporary creation data must be removed too"
            );
            assert!(store.create("s1", settings, 2).is_ok());
        }
    }
}
