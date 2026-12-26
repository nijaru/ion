use std::{
    fs, io,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use ion_session::SqliteHistory;
use ion_ui::SessionTarget;

pub(super) struct Listed {
    pub target: SessionTarget,
    pub(super) modified: SystemTime,
    pub(super) all: bool,
}

pub(super) fn list(
    dir: &Path,
    cwd: Option<&Path>,
    cancel: &ion_agent::CancellationToken,
) -> io::Result<std::vec::IntoIter<Listed>> {
    let cwd = cwd.map(Path::canonicalize).transpose()?;
    let files = match dir.canonicalize().and_then(fs::read_dir) {
        Ok(files) => files,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(Vec::new().into_iter());
        }
        Err(err) => return Err(err),
    };
    let mut files: Vec<_> = files
        .take_while(|_| !cancel.is_cancelled())
        .filter_map(|file| {
            let file = file.ok()?;
            let path = file.path();
            if path.extension()? != "db"
                || ion_agent::ChildSession::is_journal_path(&path)
                || !file.file_type().ok()?.is_file()
            {
                return None;
            }
            let history = SqliteHistory::open(&path).ok()?;
            let hdr = history.header().ok()?;
            if hdr.delegation.is_some()
                || (!hdr.has_turns && history.name().ok().flatten().is_none())
                || cwd.as_ref().is_some_and(|cwd| {
                    hdr.workspace
                        .as_deref()
                        .and_then(|p| Path::new(p).canonicalize().ok())
                        .as_ref()
                        != Some(cwd)
                })
            {
                return None;
            }
            let modified = hdr
                .last_activity_ms
                .and_then(|t| UNIX_EPOCH.checked_add(std::time::Duration::from_millis(t.0)))
                .or_else(|| file.metadata().ok()?.modified().ok())?;
            Some(Listed {
                target: SessionTarget {
                    path,
                    id: hdr.session,
                    rev: hdr.rev,
                    named: false,
                    workspace: hdr.workspace,
                },
                modified,
                all: cwd.is_none(),
            })
        })
        .collect();
    if cancel.is_cancelled() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    files.sort_unstable_by(|a, b| (b.modified, &b.target.path).cmp(&(a.modified, &a.target.path)));
    Ok(files.into_iter())
}
