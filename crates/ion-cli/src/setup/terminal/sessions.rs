use std::{
    fs, io,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use ion_core::{Entry, Seq, SqliteHistory, TurnId};
use ion_tui::PickerRow;
use ion_wire::ContentPart;

use super::input;
use crate::Result;

pub(super) fn journal_path(dir: &Path, id: &str) -> Result<PathBuf> {
    let path = Path::new(id);
    if path.file_name().is_none_or(|name| name != id)
        || path.extension().is_none_or(|ext| ext != "db")
    {
        return Err(input("Invalid saved session").into());
    }
    Ok(dir.join(path))
}

pub(in crate::setup) fn recent(
    dir: &Path,
    cwd: Option<&Path>,
    limit: usize,
) -> io::Result<Vec<PickerRow<String>>> {
    let cwd = cwd.map(Path::canonicalize).transpose()?;
    let files = match fs::read_dir(dir) {
        Ok(files) => files,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let mut files: Vec<_> = files
        .filter_map(|file| {
            let file = file.ok()?;
            let path = file.path();
            let id = file.file_name().into_string().ok()?;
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
            Some((modified, id, path, head.session.0, workspace))
        })
        .collect();
    files.sort_unstable_by(|a, b| b.cmp(a));
    let now = SystemTime::now();
    let rows = files
        .into_iter()
        .take(limit)
        .map(|(modified, id, path, session, workspace)| {
            let short: String = session
                .rsplit('-')
                .next()
                .unwrap_or(&session)
                .chars()
                .take(8)
                .collect();
            let age = age(now, modified);
            let mut label = format!("{short} · {age}");
            if let Some(Entry::TurnStarted { input, .. }) = SqliteHistory::open(path)
                .and_then(|history| history.page(Seq(0), 1))
                .ok()
                .and_then(|rows| rows.into_iter().next())
                .map(|rec| rec.entry)
                && let Some(preview) = input.parts.iter().find_map(|p| match p {
                    ContentPart::Text(s) => s.trim().lines().next(),
                    _ => None,
                })
            {
                label.push_str(" · ");
                label.extend(preview.chars().take(100));
            }
            if cwd.is_none()
                && let Some(workspace) = workspace
            {
                label.push_str(" · ");
                label.push_str(&workspace);
            }
            PickerRow {
                id,
                label,
                available: true,
            }
        })
        .collect();
    Ok(rows)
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
