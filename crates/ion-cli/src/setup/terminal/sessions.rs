use std::{
    fs, io,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use ion_core::{SqliteHistory, TurnId};
use ion_tui::{PickerRow, SessionTarget};

pub(in crate::setup) fn recent(
    dir: &Path,
    cwd: Option<&Path>,
    cancel: &ion_runtime::CancellationToken,
) -> io::Result<ion_tui::SessionRows> {
    let cwd = cwd.map(Path::canonicalize).transpose()?;
    let files = match dir.canonicalize().and_then(fs::read_dir) {
        Ok(files) => files,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(Box::new(std::iter::empty()));
        }
        Err(err) => return Err(err),
    };
    let mut files: Vec<_> = files
        .take_while(|_| !cancel.is_cancelled())
        .filter_map(|file| {
            let file = file.ok()?;
            let path = file.path();
            if path.extension()? != "db" || !file.file_type().ok()?.is_file() {
                return None;
            }
            let history = SqliteHistory::open(&path).ok()?;
            let head = history.head().ok()?;
            if head.next_turn == TurnId(1) {
                return None;
            }
            let workspace = history.last_workspace().ok()?;
            if cwd.as_ref().is_some_and(|cwd| {
                workspace
                    .as_deref()
                    .and_then(|p| Path::new(p).canonicalize().ok())
                    .as_ref()
                    != Some(cwd)
            }) {
                return None;
            }
            let modified = head
                .last_activity_ms
                .and_then(|t| UNIX_EPOCH.checked_add(std::time::Duration::from_millis(t.0)))
                .or_else(|| file.metadata().ok()?.modified().ok())?;
            Some((modified, path, head.session.0, workspace))
        })
        .collect();
    if cancel.is_cancelled() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    files.sort_unstable_by(|a, b| b.cmp(a));
    let now = SystemTime::now();
    let rows = files
        .into_iter()
        .map(move |(modified, path, session, workspace)| {
            let short: String = session
                .rsplit('-')
                .next()
                .unwrap_or(&session)
                .chars()
                .take(8)
                .collect();
            let age = age(now, modified);
            let mut label = format!("{short} · {age}");
            if let Ok(Some(preview)) = SqliteHistory::open(&path).and_then(|h| {
                if h.head()?.session.0 != session {
                    return Ok(None);
                }
                h.prompt_preview(100)
            }) {
                label.push_str(" · ");
                label.push_str(&preview);
            }
            if cwd.is_none()
                && let Some(workspace) = workspace
            {
                label.push_str(" · ");
                label.push_str(&workspace);
            }
            PickerRow {
                id: SessionTarget {
                    path,
                    id: ion_core::SessionId(session),
                },
                label,
                available: true,
            }
        });
    Ok(Box::new(rows))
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
