use std::{
    collections::VecDeque,
    fs::Metadata,
    io,
    path::Path,
    sync::{Arc, Mutex},
};

const ENTRIES: usize = 64;

#[cfg(unix)]
type Stamp = (u64, u64, u64, i64, i64, i64, i64);
#[cfg(not(unix))]
type Stamp = (u64, u64, std::time::SystemTime);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FileStamp(Stamp);

impl FileStamp {
    pub(super) fn new(path: &Path, meta: &Metadata) -> io::Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;

            let _ = path;
            Ok(Self((
                meta.dev(),
                meta.ino(),
                meta.len(),
                meta.mtime(),
                meta.mtime_nsec(),
                meta.ctime(),
                meta.ctime_nsec(),
            )))
        }
        #[cfg(not(unix))]
        {
            use std::hash::{DefaultHasher, Hash, Hasher};

            let mut hash = DefaultHasher::new();
            path.hash(&mut hash);
            Ok(Self((hash.finish(), meta.len(), meta.modified()?)))
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Stats {
    pub digest: [u8; 32],
    pub lines: usize,
    pub blocks: Arc<[(usize, usize)]>,
}

impl Stats {
    pub fn checkpoint(&self, start: usize, byte: Option<usize>) -> (usize, usize) {
        // A block can begin mid-line. Line lookups must start strictly
        // earlier; byte lookups can start exactly at the requested byte.
        let n = self.blocks.partition_point(|&(at, line)| match byte {
            Some(pos) => at <= pos,
            None => line < start,
        });
        n.checked_sub(1).map_or((0, 1), |i| self.blocks[i])
    }
}

#[derive(Debug, Default)]
pub(super) struct Cache(Mutex<VecDeque<(FileStamp, Stats)>>);

impl Cache {
    pub(super) fn get(&self, stamp: FileStamp) -> Option<Stats> {
        let mut entries = self.0.lock().unwrap_or_else(|err| err.into_inner());
        let i = entries.iter().position(|(key, _)| *key == stamp)?;
        let entry = entries.remove(i)?;
        let stats = entry.1.clone();
        entries.push_back(entry);
        Some(stats)
    }

    pub(super) fn insert(&self, stamp: FileStamp, stats: Stats) {
        let mut entries = self.0.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(i) = entries.iter().position(|(key, _)| *key == stamp) {
            entries.remove(i);
        } else if entries.len() == ENTRIES {
            entries.pop_front();
        }
        entries.push_back((stamp, stats));
    }
}

#[cfg(test)]
mod tests;
