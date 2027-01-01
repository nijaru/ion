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
    summary: Summary,
    modified: SystemTime,
}

impl Candidate {
    fn target(self) -> io::Result<SessionTarget> {
        let summary = self.summary;
        let (rev, digest) = summary.rev.map_err(|err| {
            io::Error::other(format!(
                "Cannot continue {}: {err}; use --session PATH to choose another journal",
                self.path.display()
            ))
        })?;
        Ok(SessionTarget {
            path: self.path,
            id: summary.id,
            rev,
            digest,
            named: false,
            workspace: summary.workspace,
        })
    }
}

// Rank recognizable but incompatible journals before rejecting them. A
// filename orders picker rows, but cannot break an activity tie for -c.
pub(super) fn latest(dir: &Path, cwd: &Path) -> io::Result<Option<SessionTarget>> {
    let mut rows = candidates(dir, Some(cwd), Scan::Continue)?.into_iter();
    let Some(first) = rows.next() else {
        return Ok(None);
    };
    let modified = first.modified;
    let target = first.target()?;
    if rows.next().is_some_and(|other| other.modified == modified) {
        return Err(io::Error::other(
            "Cannot continue: multiple latest sessions have the same activity time; choose with -r or --session PATH",
        ));
    }
    Ok(Some(target))
}

pub(super) fn list(
    dir: &Path,
    cwd: Option<&Path>,
    cancel: &CancellationToken,
) -> io::Result<std::vec::IntoIter<Listed>> {
    let mut rows = Vec::new();
    for row in candidates(dir, cwd, Scan::Picker(cancel))? {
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

enum Scan<'a> {
    Continue,
    Picker(&'a CancellationToken),
}

impl Scan<'_> {
    fn cancelled(&self) -> bool {
        matches!(self, Self::Picker(cancel) if cancel.is_cancelled())
    }
}

fn candidates(dir: &Path, cwd: Option<&Path>, scan: Scan<'_>) -> io::Result<Vec<Candidate>> {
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
        if scan.cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let file = file?;
        let path = file.path();
        if path.extension().is_none_or(|ext| ext != "db") || !file.file_type()?.is_file() {
            continue;
        }
        let summary = match catalog.read(&path) {
            Ok(None) => continue,
            Ok(Some(summary)) if summary.delegated || !summary.visible => continue,
            Ok(Some(summary)) => summary,
            // A picker can omit an unreadable row. Automatic continuation
            // cannot infer its workspace or turn clock from file timestamps.
            Err(_) if matches!(scan, Scan::Picker(_)) => continue,
            Err(err) => {
                return Err(io::Error::other(format!(
                    "Cannot continue: could not verify {}: {err}; use --session PATH to choose a journal",
                    path.display()
                )));
            }
        };
        if let Some(cwd) = &cwd {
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
            .activity
            .and_then(|t| UNIX_EPOCH.checked_add(Duration::from_millis(t.0)))
        {
            Some(time) => time,
            None => {
                // Named empty journals have no turn clock. A write may
                // only be in the WAL; ignore empty WALs.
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
    if scan.cancelled() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    catalog.finish();
    // An unverified entry tied for newest must block automatic selection.
    rows.sort_unstable_by(|a, b| {
        (b.modified, b.summary.rev.is_err(), &b.path).cmp(&(
            a.modified,
            a.summary.rev.is_err(),
            &a.path,
        ))
    });
    Ok(rows)
}
