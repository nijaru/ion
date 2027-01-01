mod catalog;
#[cfg(test)]
mod tests;

pub(super) use catalog::Catalog;
use catalog::Summary;
use ion_agent::CancellationToken;
use ion_harness::SessionTarget;
use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub(super) struct Listed {
    pub target: SessionTarget,
    pub(super) modified: SystemTime,
    pub(super) all: bool,
}

struct Candidate {
    path: PathBuf,
    summary: io::Result<Summary>,
    modified: SystemTime,
}

impl Candidate {
    fn unavailable(&self) -> bool {
        !self.summary.as_ref().is_ok_and(|s| s.rev.is_ok())
    }

    fn target(self) -> io::Result<SessionTarget> {
        let summary = self.summary?;
        let rev = summary.rev.map_err(|err| {
            io::Error::other(format!(
                "Cannot continue {}: {err}; use --session PATH to choose another journal",
                self.path.display()
            ))
        })?;
        Ok(SessionTarget {
            path: self.path,
            id: summary.id,
            rev,
            named: false,
            workspace: summary.workspace,
        })
    }
}

// Rank before rejecting an unavailable journal. Skipping it could send the
// user's next prompt to a different conversation without their knowledge.
pub(super) fn latest(dir: &Path, cwd: &Path) -> io::Result<Option<SessionTarget>> {
    candidates(
        dir,
        Some(cwd),
        &CancellationToken::new(),
        Duration::from_secs(5),
    )?
    .into_iter()
    .next()
    .map(Candidate::target)
    .transpose()
}

pub(super) fn list(
    dir: &Path,
    cwd: Option<&Path>,
    cancel: &CancellationToken,
) -> io::Result<std::vec::IntoIter<Listed>> {
    let mut rows = Vec::new();
    for row in candidates(dir, cwd, cancel, Duration::ZERO)? {
        let modified = row.modified;
        if let Ok(target) = row.target() {
            rows.push(Listed {
                target,
                modified,
                all: cwd.is_none(),
            });
        }
    }
    Ok(rows.into_iter())
}

fn candidates(
    dir: &Path,
    cwd: Option<&Path>,
    cancel: &CancellationToken,
    busy_timeout: Duration,
) -> io::Result<Vec<Candidate>> {
    let cwd = cwd.map(Path::canonicalize).transpose()?;
    let dir = match dir.canonicalize() {
        Ok(dir) => dir,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let files = fs::read_dir(&dir)?;
    let mut catalog = Catalog::load(&dir);
    let mut folders = HashMap::new();
    let mut rows = Vec::new();
    for file in files {
        if cancel.is_cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let file = file?;
        let path = file.path();
        if path.extension().is_none_or(|ext| ext != "db") || !file.file_type()?.is_file() {
            continue;
        }
        let summary = match catalog.read(&path, busy_timeout) {
            Ok(None) => continue,
            Ok(Some(summary)) if summary.delegated || !summary.visible => continue,
            Ok(Some(summary)) => Ok(summary),
            Err(err) => Err(io::Error::other(format!(
                "Cannot continue: could not verify {}: {err}; use --session PATH to choose a journal",
                path.display()
            ))),
        };
        if let (Some(cwd), Ok(summary)) = (&cwd, &summary) {
            let Some(saved) = &summary.workspace else {
                continue;
            };
            if !*folders
                .entry(saved.clone())
                .or_insert_with(|| Path::new(saved).canonicalize().as_ref().ok() == Some(cwd))
            {
                continue;
            }
        }
        let modified = match summary
            .as_ref()
            .ok()
            .and_then(|s| s.activity)
            .and_then(|t| UNIX_EPOCH.checked_add(Duration::from_millis(t.0)))
        {
            Some(time) => time,
            None => {
                // Unreadable and named empty journals have no usable turn
                // clock. A write may only be in the WAL; ignore empty WALs.
                let db = file.metadata()?.modified()?;
                match fs::symlink_metadata(path.with_extension("db-wal")) {
                    Ok(wal) if wal.is_file() && wal.len() != 0 => db.max(wal.modified()?),
                    _ => db,
                }
            }
        };
        rows.push(Candidate {
            path,
            summary,
            modified,
        });
    }
    if cancel.is_cancelled() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    catalog.finish();
    // An unverified entry tied for newest must block automatic selection.
    rows.sort_unstable_by(|a, b| {
        (b.modified, b.unavailable(), &b.path).cmp(&(a.modified, a.unavailable(), &a.path))
    });
    Ok(rows)
}
