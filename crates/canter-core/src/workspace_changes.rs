//! Metadata observed at the two ends of a top-level Work turn.
use canter_protocol::{EventPayload, Item};
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

const ENTRY_LIMIT: usize = 10_000;
const TIME_LIMIT: Duration = Duration::from_secs(1);

pub(crate) struct Workspace {
    cwd: String,
    before: io::Result<Scan>,
}

impl Workspace {
    pub(crate) async fn start(cwd: String) -> Self {
        let before = Scan::capture(Path::new(&cwd), ENTRY_LIMIT).await;
        Self { cwd, before }
    }

    pub(crate) async fn finish(&self, turn_id: &str) -> Option<EventPayload> {
        let after = Scan::capture(Path::new(&self.cwd), ENTRY_LIMIT).await;
        match (&self.before, &after) {
            (Ok(before), Ok(after)) => {
                before
                    .compare(after)
                    .map(|item| EventPayload::ItemCompleted {
                        turn_id: turn_id.to_owned(),
                        item,
                    })
            }
            (Err(error), _) | (_, Err(error)) => Some(EventPayload::Warning {
                message: format!("Could not compare workspace files: {error}"),
            }),
        }
    }
}

struct Scan {
    files: BTreeMap<String, (u64, SystemTime)>,
    // Includes the current directory until its final entry has been read.
    // A missing path beneath one of these may just be beyond the cutoff.
    pending: BTreeSet<PathBuf>,
    // Directories that could not be read in full; what lies beneath them is unknown.
    unreadable: BTreeSet<PathBuf>,
}

impl Scan {
    async fn capture(cwd: &Path, limit: usize) -> io::Result<Self> {
        let mut scan = Self {
            files: BTreeMap::new(),
            pending: BTreeSet::from([PathBuf::new()]),
            unreadable: BTreeSet::new(),
        };
        if let Ok(result) = tokio::time::timeout(TIME_LIMIT, scan.walk(cwd, limit)).await {
            result?;
        }
        Ok(scan)
    }

    async fn walk(&mut self, cwd: &Path, mut remaining: usize) -> io::Result<()> {
        while let Some(dir) = self.pending.first().cloned() {
            let mut entries = match tokio::fs::read_dir(cwd.join(&dir)).await {
                Ok(entries) => entries,
                // Only the folder itself being unreadable is an error.
                Err(error) if dir.as_os_str().is_empty() => return Err(error),
                Err(_) => {
                    self.skip(dir);
                    continue;
                }
            };
            loop {
                let entry = match entries.next_entry().await {
                    Ok(Some(entry)) => entry,
                    Ok(None) => break,
                    Err(_) => {
                        self.unreadable.insert(dir.clone());
                        break;
                    }
                };
                if remaining == 0 {
                    return Ok(());
                }
                remaining -= 1;
                let name = entry.file_name();
                if name == ".DS_Store" {
                    continue;
                }
                let metadata = match entry.metadata().await {
                    Ok(metadata) => metadata,
                    // Removed while scanning: it is simply not there.
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(_) => {
                        self.unreadable.insert(dir.clone());
                        continue;
                    }
                };
                let path = dir.join(&name);
                if metadata.is_dir() && name != ".git" {
                    self.pending.insert(path);
                } else if metadata.is_file() {
                    let (Ok(path), Ok(modified)) =
                        (path.into_os_string().into_string(), metadata.modified())
                    else {
                        self.unreadable.insert(dir.clone());
                        continue;
                    };
                    self.files.insert(path, (metadata.len(), modified));
                }
            }
            self.pending.remove(&dir);
        }
        Ok(())
    }

    /// Stops reading a directory, leaving what lies beneath it unknown.
    fn skip(&mut self, dir: PathBuf) {
        self.pending.remove(&dir);
        self.unreadable.insert(dir);
    }

    fn known_absent(&self, path: &str) -> bool {
        !self.files.contains_key(path)
            && !Path::new(path)
                .ancestors()
                .skip(1)
                .any(|dir| self.pending.contains(dir) || self.unreadable.contains(dir))
    }

    fn compare(&self, after: &Self) -> Option<Item> {
        let mut created = Vec::new();
        let mut modified = Vec::new();
        for (path, stamp) in &after.files {
            match self.files.get(path) {
                Some(before) if before != stamp => modified.push(path.clone()),
                None if self.known_absent(path) => created.push(path.clone()),
                _ => {}
            }
        }
        let deleted: Vec<_> = self
            .files
            .keys()
            .filter(|p| after.known_absent(p))
            .cloned()
            .collect();
        let complete = self.pending.is_empty()
            && after.pending.is_empty()
            && self.unreadable.is_empty()
            && after.unreadable.is_empty();
        if complete && created.is_empty() && modified.is_empty() && deleted.is_empty() {
            return None;
        }
        Some(Item::WorkspaceChanges {
            id: crate::session::id("files"),
            created,
            modified,
            deleted,
            complete,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn entry_limit_reports_confirmed_changes_only() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a", "b", "c"] {
            std::fs::write(dir.path().join(name), "").unwrap();
        }
        let limited = Scan::capture(dir.path(), 2).await.unwrap();
        assert_eq!(limited.files.len(), 2);
        let paths: Vec<_> = limited.files.keys().cloned().collect();
        std::fs::write(dir.path().join(&paths[0]), "edited").unwrap();
        std::fs::remove_file(dir.path().join(&paths[1])).unwrap();
        let full = Scan::capture(dir.path(), 2).await.unwrap();
        assert!(full.pending.is_empty());
        let Some(Item::WorkspaceChanges {
            complete,
            created,
            modified,
            deleted,
            ..
        }) = limited.compare(&full)
        else {
            panic!("expected partial comparison")
        };
        assert!(!complete);
        assert!(created.is_empty());
        assert_eq!(modified, paths[..1]);
        assert_eq!(deleted, paths[1..]);
        let Some(Item::WorkspaceChanges {
            complete,
            created,
            deleted,
            ..
        }) = full.compare(&limited)
        else {
            panic!("expected partial comparison")
        };
        assert!(!complete);
        assert_eq!(created, paths[1..]);
        assert!(deleted.is_empty());
    }

    #[tokio::test]
    async fn unreadable_subdirectory_marks_scan_incomplete_but_keeps_other_changes() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::write(locked.join("inside"), "").unwrap();
        std::fs::write(dir.path().join("old"), "").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let before = Scan::capture(dir.path(), ENTRY_LIMIT).await;
        std::fs::write(dir.path().join("new"), "").unwrap();
        let after = Scan::capture(dir.path(), ENTRY_LIMIT).await;
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        let Some(Item::WorkspaceChanges {
            complete,
            created,
            modified,
            deleted,
            ..
        }) = before.unwrap().compare(&after.unwrap())
        else {
            panic!("expected a comparison")
        };
        assert!(!complete);
        assert_eq!(created, ["new"]);
        assert!(modified.is_empty() && deleted.is_empty());
    }
}
