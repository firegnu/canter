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
}

impl Scan {
    async fn capture(cwd: &Path, limit: usize) -> io::Result<Self> {
        let mut scan = Self {
            files: BTreeMap::new(),
            pending: BTreeSet::from([PathBuf::new()]),
        };
        if let Ok(result) = tokio::time::timeout(TIME_LIMIT, scan.walk(cwd, limit)).await {
            result?;
        }
        Ok(scan)
    }

    async fn walk(&mut self, cwd: &Path, mut remaining: usize) -> io::Result<()> {
        while let Some(dir) = self.pending.first().cloned() {
            let mut entries = tokio::fs::read_dir(cwd.join(&dir)).await?;
            while let Some(entry) = entries.next_entry().await? {
                if remaining == 0 {
                    return Ok(());
                }
                remaining -= 1;
                let name = entry.file_name();
                if name == ".DS_Store" {
                    continue;
                }
                let metadata = entry.metadata().await?;
                let path = dir.join(&name);
                if metadata.is_dir() && name != ".git" {
                    self.pending.insert(path);
                } else if metadata.is_file() {
                    let path = path.into_os_string().into_string().map_err(|_| {
                        io::Error::new(io::ErrorKind::InvalidData, "file path is not UTF-8")
                    })?;
                    self.files
                        .insert(path, (metadata.len(), metadata.modified()?));
                }
            }
            self.pending.remove(&dir);
        }
        Ok(())
    }

    fn known_absent(&self, path: &str) -> bool {
        !self.files.contains_key(path)
            && !Path::new(path)
                .ancestors()
                .skip(1)
                .any(|dir| self.pending.contains(dir))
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
        let complete = self.pending.is_empty() && after.pending.is_empty();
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
}
