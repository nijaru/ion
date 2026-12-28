use std::{
    fs,
    io::{self, Read},
    path::PathBuf,
};

use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};

use ion_harness::config::ConnectionKey;

use super::{BODY_LIMIT, IonHome, Route, Snapshot};

// The cache supplies model metadata only. Rebuild routes from current config,
// never from a stored URL, command, credential or protocol.
fn path(home: &IonHome, key: &impl Serialize) -> io::Result<PathBuf> {
    let identity = serde_json::to_vec(key)?;
    Ok(home
        .path()
        .join("model-cache")
        .join(format!("{:x}.json", Sha256::digest(identity))))
}

pub(super) fn read<T: DeserializeOwned>(home: &IonHome, key: &impl Serialize) -> Option<T> {
    let path = path(home, key).ok()?;
    let meta = fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > BODY_LIMIT as u64 {
        return None;
    }
    let mut buf = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(BODY_LIMIT as u64 + 1)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() > BODY_LIMIT {
        return None;
    }
    serde_json::from_slice(&buf).ok()
}

pub(super) fn load(home: &IonHome, key: ConnectionKey<'_>) -> Option<Vec<Route>> {
    let entries: Vec<(String, Option<u64>)> = read(home, &key)?;
    if entries.windows(2).any(|pair| pair[0].0 >= pair[1].0) {
        return None;
    }
    entries
        .into_iter()
        .map(|(id, window)| {
            if id.len() > 1024 {
                return None;
            }
            let mut route = key.route(id);
            route.reported_context_window = window;
            route.validate().ok()?;
            Some(route)
        })
        .collect()
}

pub(super) fn save(home: &IonHome, snapshot: &Snapshot) -> io::Result<()> {
    let entries: Vec<_> = snapshot
        .rows
        .iter()
        .map(|r| (&r.model, r.reported_context_window))
        .collect();
    write(home, &snapshot.seed.connection(), &entries)
}

/// Serialize the freshness check and rename across CLI and picker processes.
/// The cache entry itself changes inode at every publication.
pub(super) fn publication_lock(home: &IonHome, key: &impl Serialize) -> io::Result<fs::File> {
    let path = path(home, key)?.with_extension("lock");
    ion_session::sqlite::create_private_dir_all(&home.path().join("model-cache"))?;
    let lock = fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    lock.lock()?;
    Ok(lock)
}

pub(super) fn write(
    home: &IonHome,
    key: &impl Serialize,
    entries: &impl Serialize,
) -> io::Result<()> {
    let path = path(home, key)?;
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::other("missing cache directory"))?;
    ion_session::sqlite::create_private_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut tmp, entries)?;
    if tmp.as_file().metadata()?.len() > BODY_LIMIT as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "model cache exceeds byte limit",
        ));
    }
    tmp.persist(path)?;
    Ok(())
}
