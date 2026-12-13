use std::{
    fs, io,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use ion_core::SqliteHistory;
use ion_tui::{PickerRow, SessionTarget};

pub(in crate::setup) struct Listed {
    pub target: SessionTarget,
    modified: SystemTime,
    all: bool,
}

pub(in crate::setup) fn recent(
    dir: &Path,
    cwd: Option<&Path>,
    cancel: &ion_runtime::CancellationToken,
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
                || ion_runtime::ChildSession::is_journal_path(&path)
                || !file.file_type().ok()?.is_file()
            {
                return None;
            }
            let history = SqliteHistory::open(&path).ok()?;
            let hdr = history.header().ok()?;
            if (!hdr.has_turns && history.name().ok().flatten().is_none())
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

impl Listed {
    pub(super) fn row(mut self, now: SystemTime) -> PickerRow<SessionTarget> {
        let session = &self.target.id.0;
        let mut chars = session.char_indices().rev();
        let short = &session[chars.nth(7).map_or(0, |(i, _)| i)..];
        let age = age(now, self.modified);
        let mut label = format!("{short} · {age}");
        if let Ok(history) = SqliteHistory::open(&self.target.path)
            && let Ok(Some(preview)) = history.preview(&self.target.id, self.target.rev, 100)
        {
            if let Some(name) = preview.name {
                self.target.named = true;
                label = format!("{name} · {label}");
            }
            if let Some(prompt) = preview.prompt {
                label.push_str(" · ");
                label.push_str(&prompt);
            }
        }
        if self.all
            && let Some(workspace) = &self.target.workspace
        {
            label.push_str(" · ");
            label.push_str(workspace);
        }
        PickerRow {
            id: self.target,
            label,
            available: true,
        }
    }
}

fn age(now: SystemTime, modified: SystemTime) -> String {
    let secs = now.duration_since(modified).unwrap_or_default().as_secs();
    if secs < 60 {
        "just now".into()
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86400 {
        format!("{}h ago", secs / 3600)
    } else {
        format!("{}d ago", secs / 86400)
    }
}
