use std::{
    fs,
    io::{self, Read},
    path::PathBuf,
};

use sha2::{Digest, Sha256};

use ion_harness::config::ConnectionKey;

use super::{BODY_LIMIT, IonHome, Route, Snapshot};

// The cache supplies only IDs and windows. Rebuild routes from current config,
// never from a stored URL, credential or protocol.
fn path(home: &IonHome, key: ConnectionKey<'_>) -> io::Result<PathBuf> {
    let identity = serde_json::to_vec(&key)?;
    Ok(home
        .path()
        .join("model-cache")
        .join(format!("{:x}.json", Sha256::digest(identity))))
}

pub(super) fn load(home: &IonHome, key: ConnectionKey<'_>) -> Option<Vec<Route>> {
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
    let entries: Vec<(String, Option<u64>)> = serde_json::from_slice(&buf).ok()?;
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
    let path = path(home, snapshot.seed.connection())?;
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::other("missing cache directory"))?;
    ion_session::sqlite::create_private_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    let entries: Vec<_> = snapshot
        .rows
        .iter()
        .map(|r| (&r.model, r.reported_context_window))
        .collect();
    serde_json::to_writer(&mut tmp, &entries)?;
    if tmp.as_file().metadata()?.len() > BODY_LIMIT as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "model cache exceeds byte limit",
        ));
    }
    tmp.persist(path)?;
    Ok(())
}
