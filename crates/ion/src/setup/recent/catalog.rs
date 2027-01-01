//! Disposable directory index. Paths always come from read_dir; a cache hit
//! replaces only the detached header read, never opening the selected journal.
use std::{
    collections::HashMap,
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use ion_session::{Seq, SessionId, SqliteHistory, WallMs};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Clone, Serialize, Deserialize)]
pub(in crate::setup) struct Summary {
    pub id: SessionId,
    pub rev: Result<Seq, String>,
    pub workspace: Option<String>,
    pub activity: Option<WallMs>,
    pub delegated: bool,
    pub visible: bool,
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
struct Stamp {
    dev: u64,
    ino: u64,
    len: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl Stamp {
    // Don't open extra descriptors on SQLite files: closing one can release
    // this process's POSIX locks. A nonempty WAL can already have its final
    // size and timestamps before SQLite publishes the commit to readers.
    // Always ask SQLite in that case. Absent and empty WALs carry no frames.
    #[cfg(unix)]
    fn read(path: &Path) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        // Check the WAL first: a checkpoint can update the DB and then
        // remove the WAL between the two stats, never the other way round.
        match fs::symlink_metadata(path.with_extension("db-wal")) {
            Ok(wal) if wal.is_file() && wal.len() == 0 => (),
            Err(err) if err.kind() == io::ErrorKind::NotFound => (),
            _ => return None,
        }
        let db = fs::symlink_metadata(path).ok()?;
        if !db.is_file() || db.nlink() != 1 {
            return None;
        }
        Some(Self {
            dev: db.dev(),
            ino: db.ino(),
            len: db.len(),
            modified: (db.mtime(), db.mtime_nsec()),
            changed: (db.ctime(), db.ctime_nsec()),
        })
    }

    #[cfg(not(unix))]
    fn read(_: &Path) -> Option<Self> {
        None // No stable file identity and change time via std on this host.
    }
}

#[derive(Serialize, Deserialize)]
struct Cached {
    stamp: Stamp,
    summary: Summary,
    #[serde(skip)]
    seen: bool,
}

const LIMIT: u64 = 32 * 1024 * 1024;
const DIGEST_BYTES: usize = 32;

type Rows = HashMap<String, Cached>;

pub(in crate::setup) struct Catalog {
    path: PathBuf,
    rows: Rows,
    dirty: bool,
    #[cfg(test)]
    pub(super) reads: usize,
}

impl Catalog {
    pub(in crate::setup) fn load(dir: &Path) -> Self {
        let path = dir.join(format!(".ion-catalog-{}", SqliteHistory::FORMAT));
        Self {
            rows: load(&path).unwrap_or_default(),
            path,
            dirty: false,
            #[cfg(test)]
            reads: 0,
        }
    }

    pub(in crate::setup) fn read(
        &mut self,
        path: &Path,
        busy_timeout: Duration,
    ) -> io::Result<Option<Summary>> {
        let key = path.file_name().and_then(|name| name.to_str());
        let before = key.and_then(|_| Stamp::read(path));
        let cached = key.and_then(|key| self.rows.get_mut(key));
        let known = cached.is_some();
        if let Some(row) = cached {
            // Retain the hint across failed scans, never the stale workspace
            // or activity as evidence that the journal can be skipped.
            row.seen = true;
            if Some(&row.stamp) == before.as_ref() {
                return Ok(Some(row.summary.clone()));
            }
        }
        #[cfg(test)]
        {
            self.reads += 1;
        }
        let Some(listing) =
            SqliteHistory::discover(path, busy_timeout).map_err(io::Error::other)?
        else {
            let generated = path
                .file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(super::super::reopen::generated_id);
            // A truncated journal may no longer have any recognizable schema.
            // Its generated name or a prior listing still identifies a candidate.
            if known || generated {
                return Err(io::Error::other("unrecognized journal header"));
            }
            return Ok(None);
        };
        let summary = Summary {
            id: listing.session,
            rev: listing.revision.map_err(|err| err.to_string()),
            workspace: listing.workspace,
            activity: listing.last_activity_ms,
            delegated: listing.delegated,
            visible: listing.visible,
        };
        if let (Some(key), Some(stamp)) = (key, before)
            && summary.rev.is_ok()
            && Stamp::read(path).as_ref() == Some(&stamp)
        {
            self.rows.insert(
                key.to_owned(),
                Cached {
                    stamp,
                    summary: summary.clone(),
                    seen: true,
                },
            );
            self.dirty = true;
        }
        Ok(Some(summary))
    }

    // Publish only complete scans. Concurrent scans can replace each other's
    // work: every reader rechecks every directory entry against the filesystem.
    pub(in crate::setup) fn finish(mut self) {
        let count = self.rows.len();
        self.rows.retain(|_, row| row.seen);
        if self.dirty || count != self.rows.len() {
            let _ = self.save();
        }
    }

    fn save(&self) -> io::Result<()> {
        if let Ok(meta) = fs::symlink_metadata(&self.path)
            && !private(&meta)
        {
            return Ok(());
        }
        let bytes = serde_json::to_vec(&self.rows)?;
        if bytes.len() as u64 > LIMIT {
            return Ok(());
        }
        let dir = self.path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        tmp.write_all(&Sha256::digest(&bytes))?;
        tmp.write_all(&bytes)?;
        tmp.persist(&self.path)?;
        Ok(())
    }
}

#[cfg(unix)]
fn private(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    meta.is_file()
        && meta.nlink() == 1
        && meta.mode() & 0o077 == 0
        && meta.uid() == rustix::process::geteuid().as_raw()
}

#[cfg(not(unix))]
fn private(_: &fs::Metadata) -> bool {
    false
}

fn load(path: &Path) -> Option<Rows> {
    if !private(&fs::symlink_metadata(path).ok()?) {
        return None;
    }
    let mut options = fs::File::options();
    #[cfg(unix)]
    {
        use rustix::fs::OFlags;
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
    }
    let file = options.read(true).open(path).ok()?;
    if !private(&file.metadata().ok()?) {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(LIMIT + DIGEST_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    let (digest, data) = bytes.split_at_checked(DIGEST_BYTES)?;
    if data.len() as u64 > LIMIT || digest != &Sha256::digest(data)[..] {
        return None;
    }
    serde_json::from_slice(data).ok()
}
