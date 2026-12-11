//! Versioned, streaming gzip archive for moving a session between canter servers.
use canter_protocol::SessionKind;
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use ring::digest::{Context, SHA256};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Component, Path, PathBuf},
};

pub(crate) const BUNDLE_FORMAT_VERSION: u32 = 1;
pub(crate) const MAX_BUNDLE_BYTES: u64 = 256 * 1024 * 1024;
pub(super) const MAX_UNCOMPRESSED_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_MANIFEST_BYTES: usize = 4 * 1024 * 1024;
pub(super) const MAX_ENTRIES: usize = 10_000;
const MAX_PATH_BYTES: usize = 4096;
const CHUNK_SIZE: usize = 64 * 1024;
const MAGIC: &[u8; 8] = b"CNTRMOV\0";
const TAG_EOF: u8 = 0;
const TAG_FILE: u8 = 1;

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Section {
    Session = 1,
    ChildSession = 2,
    Uploads = 3,
    ChildUploads = 4,
    ChatDir = 5,
    Git = 6,
    Work = 7,
}

impl Section {
    fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            1 => Some(Self::Session),
            2 => Some(Self::ChildSession),
            3 => Some(Self::Uploads),
            4 => Some(Self::ChildUploads),
            5 => Some(Self::ChatDir),
            6 => Some(Self::Git),
            7 => Some(Self::Work),
            _ => None,
        }
    }

    pub(super) fn subdir(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::ChildSession => "children",
            Self::Uploads => "uploads",
            Self::ChildUploads => "child-uploads",
            Self::ChatDir => "chat",
            Self::Git => "git",
            Self::Work => "work",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct BundleManifest {
    pub format_version: u32,
    pub session_id: String,
    pub kind: SessionKind,
    pub last_event_seq: u64,
    pub model: String,
    #[serde(default)]
    pub child_ids: Vec<String>,
    #[serde(default)]
    pub required_capabilities: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_enabled: Option<bool>,
}

pub(super) struct PackInput<'a> {
    pub manifest: &'a BundleManifest,
    pub session_dir: &'a Path,
    pub child_dirs: &'a [(String, PathBuf)],
    pub uploads_dir: Option<&'a Path>,
    pub child_uploads: &'a [(String, PathBuf)],
    pub chat_dir: Option<&'a Path>,
    pub work_cwd: Option<&'a Path>,
    pub git_dir: Option<&'a Path>,
}

#[derive(Debug)]
pub(super) enum PackError {
    TooLarge,
    Uncompressed,
    Entries,
    Work(String),
    Io,
}

impl PackError {
    pub(super) fn into_http(self, compressed: u64, kind: SessionKind) -> super::MoveHttpError {
        use axum::http::StatusCode;
        use canter_protocol::{ErrorCode, MoveReason};
        let limit = match self {
            Self::TooLarge if kind == SessionKind::Work => format!("{compressed} compressed bytes"),
            Self::TooLarge => format!("{compressed} bytes"),
            Self::Entries => format!("{MAX_ENTRIES} entries"),
            Self::Uncompressed => format!("{MAX_UNCOMPRESSED_BYTES} uncompressed bytes"),
            Self::Work(message) => {
                return super::MoveHttpError::new(
                    StatusCode::BAD_REQUEST,
                    ErrorCode::InvalidRequest,
                    None,
                    message,
                );
            }
            Self::Io => {
                return super::MoveHttpError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    ErrorCode::Internal,
                    None,
                    "Failed to pack session bundle",
                );
            }
        };
        super::MoveHttpError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            ErrorCode::InvalidRequest,
            Some(MoveReason::TooLarge),
            format!("Session bundle exceeds the move limit of {limit}"),
        )
    }
}

pub(super) fn capability(kind: SessionKind) -> Option<&'static str> {
    match kind {
        SessionKind::Chat => None,
        SessionKind::Code => Some("sessionMoveCode"),
        SessionKind::Work => Some("sessionMoveWork"),
    }
}

impl From<io::Error> for PackError {
    fn from(error: io::Error) -> Self {
        if error.kind() == io::ErrorKind::FileTooLarge {
            Self::TooLarge
        } else {
            Self::Io
        }
    }
}

#[derive(Debug)]
pub(super) enum UnpackError {
    EntryLimit,
    TooLarge,
    CapabilityMissing(String),
    Invalid(String),
    Io,
}

impl From<io::Error> for UnpackError {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::FileTooLarge => Self::TooLarge,
            io::ErrorKind::UnexpectedEof | io::ErrorKind::InvalidData => {
                Self::Invalid(error.to_string())
            }
            _ => Self::Io,
        }
    }
}

struct CountingWriter<W> {
    inner: W,
    written: u64,
    limit: u64,
}

impl<W: Write> Write for CountingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let next = self.written.saturating_add(buf.len() as u64);
        if next > self.limit {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                "bundle exceeds size limit",
            ));
        }
        let n = self.inner.write(buf)?;
        self.written = self.written.saturating_add(n as u64);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

struct HashingWriter<W> {
    work_entries: Option<usize>,
    uncompressed_bytes: u64,
    inner: W,
    hasher: Context,
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.uncompressed_bytes += n as u64;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

struct BoundedHashingReader<R> {
    inner: R,
    hasher: Context,
    read_bytes: u64,
    limit: u64,
    hashing: bool,
}

impl<R: Read> Read for BoundedHashingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        let next = self.read_bytes.saturating_add(n as u64);
        if next > self.limit {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                "uncompressed bundle exceeds size limit",
            ));
        }
        self.read_bytes = next;
        if self.hashing && n > 0 {
            self.hasher.update(&buf[..n]);
        }
        Ok(n)
    }
}

pub(super) fn valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub(super) fn pack_bundle(
    dest: &Path,
    input: &PackInput<'_>,
    max_compressed_bytes: u64,
) -> Result<(u64, Option<tempfile::NamedTempFile>), PackError> {
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dest)?;
    let counting = CountingWriter {
        inner: file,
        written: 0,
        limit: max_compressed_bytes,
    };
    let gz = GzEncoder::new(counting, Compression::fast());
    let mut writer = HashingWriter {
        inner: gz,
        work_entries: input.work_cwd.map(|_| 0),
        uncompressed_bytes: 0,
        hasher: Context::new(&SHA256),
    };

    writer.write_all(MAGIC)?;
    writer.write_all(&BUNDLE_FORMAT_VERSION.to_le_bytes())?;
    let manifest_bytes =
        serde_json::to_vec(input.manifest).map_err(|error| io::Error::other(error.to_string()))?;
    let manifest_len = u32::try_from(manifest_bytes.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "manifest too large"))?;
    writer.write_all(&manifest_len.to_le_bytes())?;
    writer.write_all(&manifest_bytes)?;

    let mut buffer = vec![0u8; CHUNK_SIZE];
    pack_flat_dir(
        &mut writer,
        Section::Session,
        input.session_dir,
        None,
        &mut buffer,
    )?;
    for (child_id, child_dir) in input.child_dirs {
        pack_flat_dir(
            &mut writer,
            Section::ChildSession,
            child_dir,
            Some(child_id),
            &mut buffer,
        )?;
    }
    if let Some(uploads) = input.uploads_dir
        && uploads.is_dir()
    {
        pack_tree(
            &mut writer,
            Section::Uploads,
            uploads,
            uploads,
            None,
            &mut buffer,
        )?;
    }
    for (child_id, child_upload_dir) in input.child_uploads {
        if child_upload_dir.is_dir() {
            pack_tree(
                &mut writer,
                Section::ChildUploads,
                child_upload_dir,
                child_upload_dir,
                Some(child_id),
                &mut buffer,
            )?;
        }
    }
    if let Some(chat_dir) = input.chat_dir
        && chat_dir.is_dir()
    {
        pack_tree(
            &mut writer,
            Section::ChatDir,
            chat_dir,
            chat_dir,
            None,
            &mut buffer,
        )?;
    }

    if let Some(dir) = input.git_dir {
        pack_flat_dir(&mut writer, Section::Git, dir, None, &mut buffer)?;
    }

    let record = if let Some(cwd) = input.work_cwd {
        // Reserve one Work section entry for state.json.
        let remaining = MAX_ENTRIES.saturating_sub(writer.work_entries.unwrap() + 1);
        let (files, record) =
            super::work::prepare(cwd, input.session_dir, dest.parent().unwrap(), remaining)?;
        pack_flat_dir(&mut writer, Section::Work, files.path(), None, &mut buffer)?;
        Some(record)
    } else {
        None
    };
    writer.write_all(&[TAG_EOF])?;
    let digest = writer.hasher.finish();
    // Write trailer digest directly to gzip stream (not hashed into itself).
    let mut gz = writer.inner;
    gz.write_all(digest.as_ref())?;
    let counting = gz.finish()?;
    let total_written = counting.written;
    counting.inner.sync_all()?;
    Ok((total_written, record))
}

fn is_transient_session_file(name: &str) -> bool {
    name.starts_with('.')
}

fn pack_flat_dir<W: Write>(
    writer: &mut HashingWriter<W>,
    section: Section,
    dir: &Path,
    prefix: Option<&str>,
    buffer: &mut [u8],
) -> Result<(), PackError> {
    let mut entries: Vec<_> = fs::read_dir(dir)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let meta = fs::symlink_metadata(entry.path())?;
        if !meta.file_type().is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if is_transient_session_file(&name) {
            continue;
        }
        let rel = match prefix {
            Some(prefix) => format!("{prefix}/{name}"),
            None => name,
        };
        write_file_entry(writer, section, &rel, &entry.path(), &meta, buffer)?;
    }
    Ok(())
}

fn pack_tree<W: Write>(
    writer: &mut HashingWriter<W>,
    section: Section,
    root: &Path,
    current: &Path,
    prefix: Option<&str>,
    buffer: &mut [u8],
) -> Result<(), PackError> {
    let mut entries: Vec<_> = fs::read_dir(current)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if matches!(section, Section::Uploads | Section::ChildUploads)
            && name.starts_with(".upload-")
        {
            continue;
        }
        if meta.file_type().is_dir() {
            pack_tree(writer, section, root, &path, prefix, buffer)?;
        } else if meta.file_type().is_file() {
            let rel_path = path
                .strip_prefix(root)
                .map_err(|error| io::Error::other(error.to_string()))?;
            let Some(rel_str) = rel_path.to_str() else {
                continue;
            };
            let rel = match prefix {
                Some(prefix) => format!("{prefix}/{rel_str}"),
                None => rel_str.to_owned(),
            };
            write_file_entry(writer, section, &rel, &path, &meta, buffer)?;
        }
    }
    Ok(())
}

fn write_file_entry<W: Write>(
    writer: &mut HashingWriter<W>,
    section: Section,
    rel: &str,
    path: &Path,
    meta: &fs::Metadata,
    buffer: &mut [u8],
) -> Result<(), PackError> {
    if let Some(entries) = &mut writer.work_entries {
        // Entry header (16 bytes), UTF-8 name and body, then EOF and SHA-256.
        let overhead = 16 + rel.len() as u64 + 1 + 32;
        if writer
            .uncompressed_bytes
            .saturating_add(meta.len())
            .saturating_add(overhead)
            > MAX_UNCOMPRESSED_BYTES
        {
            return Err(PackError::Uncompressed);
        }
        *entries += 1;
        if *entries > MAX_ENTRIES {
            return Err(PackError::Entries);
        }
    }
    let path_bytes = rel.as_bytes();
    let path_len = u16::try_from(path_bytes.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "entry path too long"))?;
    let mut file = File::open(path)?;
    let size = meta.len();
    let mode = meta.permissions().mode() & 0o777;
    writer.write_all(&[TAG_FILE, section as u8])?;
    writer.write_all(&path_len.to_le_bytes())?;
    writer.write_all(path_bytes)?;
    writer.write_all(&mode.to_le_bytes())?;
    writer.write_all(&size.to_le_bytes())?;

    let mut remaining = size;
    while remaining > 0 {
        let want = (remaining as usize).min(buffer.len());
        let read = file.read(&mut buffer[..want])?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "source file shrank while packing",
            )
            .into());
        }
        writer.write_all(&buffer[..read])?;
        remaining -= read as u64;
    }
    Ok(())
}

pub(super) fn unpack_bundle(
    bundle_path: &Path,
    staging_dir: &Path,
    max_uncompressed: u64,
    supported_capabilities: &[&str],
) -> Result<BundleManifest, UnpackError> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(staging_dir)?;
    let file = File::open(bundle_path)?;
    let gz = GzDecoder::new(file);
    let mut reader = BoundedHashingReader {
        inner: gz,
        hasher: Context::new(&SHA256),
        read_bytes: 0,
        limit: max_uncompressed,
        hashing: true,
    };

    let mut magic = [0u8; 8];
    reader.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(UnpackError::Invalid("Invalid move bundle header".into()));
    }
    let version = read_u32(&mut reader)?;
    if version != BUNDLE_FORMAT_VERSION {
        return Err(UnpackError::Invalid(format!(
            "Unsupported move bundle format version {version}"
        )));
    }
    let manifest_len = read_u32(&mut reader)? as usize;
    if manifest_len == 0 || manifest_len > MAX_MANIFEST_BYTES {
        return Err(UnpackError::Invalid(
            "Invalid move bundle manifest size".into(),
        ));
    }
    let mut manifest_bytes = vec![0u8; manifest_len];
    reader.read_exact(&mut manifest_bytes)?;
    let manifest: BundleManifest = serde_json::from_slice(&manifest_bytes)
        .map_err(|_| UnpackError::Invalid("Malformed move bundle manifest".into()))?;
    if manifest.format_version != BUNDLE_FORMAT_VERSION {
        return Err(UnpackError::Invalid(
            "Manifest format version does not match header".into(),
        ));
    }
    if !valid_session_id(&manifest.session_id) {
        return Err(UnpackError::Invalid("Invalid session ID in bundle".into()));
    }
    let mut child_set = HashSet::new();
    for child in &manifest.child_ids {
        if !valid_session_id(child)
            || child == &manifest.session_id
            || !child_set.insert(child.as_str())
        {
            return Err(UnpackError::Invalid(
                "Invalid child session ID in bundle".into(),
            ));
        }
    }
    for cap in &manifest.required_capabilities {
        if !supported_capabilities.contains(&cap.as_str()) {
            return Err(UnpackError::CapabilityMissing(format!(
                "Target server does not support required move capability '{cap}'"
            )));
        }
    }
    if capability(manifest.kind)
        .is_some_and(|cap| !manifest.required_capabilities.iter().any(|c| c == cap))
    {
        return Err(UnpackError::CapabilityMissing(format!(
            "Target server cannot import {:?} sessions yet",
            manifest.kind
        )));
    }

    let mut buffer = vec![0u8; CHUNK_SIZE];
    let mut entries = 0usize;
    loop {
        let tag = read_u8(&mut reader)?;
        match tag {
            TAG_EOF => break,
            TAG_FILE => {
                entries += 1;
                if entries > MAX_ENTRIES {
                    if manifest.kind == SessionKind::Work {
                        return Err(UnpackError::EntryLimit);
                    }
                    return Err(UnpackError::Invalid(
                        "Move bundle exceeds maximum file entry limit".into(),
                    ));
                }
                let section_byte = read_u8(&mut reader)?;
                let section = Section::from_byte(section_byte).ok_or_else(|| {
                    UnpackError::CapabilityMissing(format!(
                        "Unsupported move bundle section {section_byte}"
                    ))
                })?;
                if section == Section::Work && manifest.kind != SessionKind::Work {
                    return Err(UnpackError::Invalid("Unexpected Work section".into()));
                }
                let path_len = read_u16(&mut reader)? as usize;
                if path_len == 0 || path_len > MAX_PATH_BYTES {
                    return Err(UnpackError::Invalid("Invalid entry path length".into()));
                }
                let mut path_bytes = vec![0u8; path_len];
                reader.read_exact(&mut path_bytes)?;
                let rel_str = std::str::from_utf8(&path_bytes)
                    .map_err(|_| UnpackError::Invalid("Entry path is not UTF-8".into()))?;
                validate_entry_path(section, rel_str, &child_set)?;
                let _mode = read_u32(&mut reader)?;
                let content_len = read_u64(&mut reader)?;

                let dest_path = staging_dir.join(section.subdir()).join(rel_str);
                if let Some(parent) = dest_path.parent() {
                    fs::DirBuilder::new()
                        .recursive(true)
                        .mode(0o700)
                        .create(parent)?;
                }
                let mut out = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&dest_path)?;
                let mut remaining = content_len;
                while remaining > 0 {
                    let want = (remaining as usize).min(buffer.len());
                    let read = reader.read(&mut buffer[..want])?;
                    if read == 0 {
                        return Err(UnpackError::Invalid("Truncated move bundle entry".into()));
                    }
                    out.write_all(&buffer[..read])?;
                    remaining -= read as u64;
                }
                out.sync_all()?;
            }
            _ => {
                return Err(UnpackError::Invalid(format!(
                    "Unknown move bundle entry tag {tag}"
                )));
            }
        }
    }

    reader.hashing = false;
    let mut expected_digest = [0u8; 32];
    reader.read_exact(&mut expected_digest)?;
    let mut trailing = [0u8; 1];
    if reader.read(&mut trailing)? != 0 {
        return Err(UnpackError::Invalid(
            "Unexpected trailing bytes after move bundle digest".into(),
        ));
    }
    let actual_digest = reader.hasher.finish();
    if actual_digest.as_ref() != expected_digest {
        return Err(UnpackError::Invalid(
            "Move bundle checksum verification failed".into(),
        ));
    }
    Ok(manifest)
}

fn validate_entry_path(
    section: Section,
    rel: &str,
    child_ids: &HashSet<&str>,
) -> Result<(), UnpackError> {
    if rel.is_empty()
        || rel.contains('\0')
        || rel.contains('\\')
        || rel.chars().any(char::is_control)
    {
        return Err(UnpackError::Invalid(
            "Invalid characters in bundle entry path".into(),
        ));
    }
    let path = Path::new(rel);
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => {
                let s = part
                    .to_str()
                    .ok_or_else(|| UnpackError::Invalid("Non-UTF-8 path component".into()))?;
                if s.is_empty() || matches!(s, "." | "..") {
                    return Err(UnpackError::Invalid("Unsafe bundle entry path".into()));
                }
                parts.push(s);
            }
            _ => {
                return Err(UnpackError::Invalid(
                    "Bundle entry path must be strictly relative".into(),
                ));
            }
        }
    }
    if parts.is_empty() {
        return Err(UnpackError::Invalid("Empty bundle entry path".into()));
    }
    match section {
        Section::Session => {
            if parts.len() != 1 || parts[0].starts_with('.') {
                return Err(UnpackError::Invalid(
                    "Invalid session file path in bundle".into(),
                ));
            }
        }
        Section::ChildSession => {
            if parts.len() != 2 || !child_ids.contains(parts[0]) || parts[1].starts_with('.') {
                return Err(UnpackError::Invalid(
                    "Invalid child session path in bundle".into(),
                ));
            }
        }
        Section::ChildUploads => {
            if parts.len() < 2 || !child_ids.contains(parts[0]) {
                return Err(UnpackError::Invalid(
                    "Invalid child upload path in bundle".into(),
                ));
            }
        }
        Section::Git if !matches!(rel, "state.json" | "workspace.bundle") => {
            return Err(UnpackError::Invalid("Unexpected Git section entry".into()));
        }
        Section::Work
            if !(rel == "state.json"
                || (rel.len() == 64 && rel.bytes().all(|b| b.is_ascii_hexdigit()))) =>
        {
            return Err(UnpackError::Invalid("Invalid Work section entry".into()));
        }
        Section::Work | Section::Git | Section::Uploads | Section::ChatDir => {}
    }
    Ok(())
}

fn read_u8<R: Read>(reader: &mut R) -> io::Result<u8> {
    let mut buf = [0u8; 1];
    reader.read_exact(&mut buf)?;
    Ok(buf[0])
}

fn read_u16<R: Read>(reader: &mut R) -> io::Result<u16> {
    let mut buf = [0u8; 2];
    reader.read_exact(&mut buf)?;
    Ok(u16::from_le_bytes(buf))
}

fn read_u32<R: Read>(reader: &mut R) -> io::Result<u32> {
    let mut buf = [0u8; 4];
    reader.read_exact(&mut buf)?;
    Ok(u32::from_le_bytes(buf))
}

fn read_u64<R: Read>(reader: &mut R) -> io::Result<u64> {
    let mut buf = [0u8; 8];
    reader.read_exact(&mut buf)?;
    Ok(u64::from_le_bytes(buf))
}
