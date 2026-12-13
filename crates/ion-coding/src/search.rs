mod glob;
mod ignore;

use std::{
    ffi::{OsStr, OsString},
    fs::{self, FileType},
    io,
    path::{Path, PathBuf},
};

use ion_runtime::{CancellationToken, ToolError, ToolOutput};

pub(crate) use glob::Glob;

pub(crate) fn skip(name: &OsStr) -> bool {
    matches!(name.to_str(), Some(".git" | "node_modules" | "target"))
}

enum Walk {
    Search,
    Completion { remaining: usize },
}

impl Walk {
    fn entries(
        &mut self,
        dir: &Path,
        cancel: &CancellationToken,
    ) -> io::Result<Vec<(OsString, FileType)>> {
        let mut entries = Vec::new();
        for entry in fs::read_dir(dir)? {
            if cancel.is_cancelled() {
                break;
            }
            if let Self::Completion { remaining } = self {
                if *remaining == 0 {
                    break;
                }
                *remaining -= 1;
            }
            let Ok(entry) = entry else { continue };
            let name = entry.file_name();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let omit = match self {
                Self::Search => skip(&name),
                Self::Completion { .. } => {
                    let Some(s) = name.to_str() else { continue };
                    let generated =
                        skip(&name) || matches!(s, ".venv" | "__pycache__" | "dist" | "build");
                    s == ".git" || s.chars().any(char::is_control) || kind.is_dir() && generated
                }
            };
            if omit {
                continue;
            }
            entries.push((name, kind));
        }
        // Reserve space for direct matches before a subtree can exhaust the snapshot.
        let direct = matches!(self, Self::Completion { .. });
        entries.sort_unstable_by(|(a, ka), (b, kb)| {
            (direct && ka.is_dir(), a).cmp(&(direct && kb.is_dir(), b))
        });
        Ok(entries)
    }
}

pub(crate) fn posix(path: &Path) -> String {
    #[cfg(windows)]
    {
        let path = path.to_string_lossy().replace('\\', "/");
        if let Some(unc) = path.strip_prefix("//?/UNC/") {
            return format!("//{unc}");
        }
        path.strip_prefix("//?/").map(str::to_owned).unwrap_or(path)
    }
    #[cfg(not(windows))]
    path.to_string_lossy().into_owned()
}

pub(crate) fn walk(
    root: &Path,
    cancel: &CancellationToken,
    visit: impl FnMut(&Path, &Path) -> Result<bool, ToolError>,
) -> Result<(), ToolError> {
    traverse(root, cancel, Walk::Search, visit)
}

/// Bounded workspace snapshot for `@` completion, without following symlink entries.
pub fn workspace_files(cwd: &Path, cancel: &CancellationToken) -> Vec<String> {
    snapshot(cwd, cancel, 2_000)
}

fn snapshot(cwd: &Path, cancel: &CancellationToken, limit: usize) -> Vec<String> {
    let mut files = Vec::new();
    let mode = Walk::Completion { remaining: 16_000 };
    let _ = traverse(cwd, cancel, mode, |_, rel| {
        files.push(posix(rel));
        Ok(files.len() < limit)
    });
    files.sort_unstable();
    files
}

fn traverse(
    root: &Path,
    cancel: &CancellationToken,
    mut mode: Walk,
    mut visit: impl FnMut(&Path, &Path) -> Result<bool, ToolError>,
) -> Result<(), ToolError> {
    crate::file::check_cancel(cancel)?;
    if matches!(mode, Walk::Search) && root.is_file() {
        if let Some(name) = root.file_name() {
            visit(root, Path::new(name))?;
        }
        return Ok(());
    }
    let root = root.canonicalize()?;
    let mut rules = ignore::parents(&root);
    let mut dirs = vec![enter(root.clone(), &mut rules, &mut mode, cancel)?];
    while let Some(dir) = dirs.last_mut() {
        crate::file::check_cancel(cancel)?;
        let Some((name, meta)) = dir.entries.next() else {
            rules.truncate(dir.rules);
            dirs.pop();
            continue;
        };
        let path = dir.path.join(name);
        if ignore::excluded(&rules, &path, meta.is_dir()) {
            continue;
        }
        if meta.is_dir() {
            if let Walk::Completion { remaining } = mode
                && (remaining == 0 || dirs.len() >= 32)
            {
                continue;
            }
            if let Ok(dir) = enter(path, &mut rules, &mut mode, cancel) {
                dirs.push(dir);
            }
        } else if (meta.is_file()
            || (matches!(mode, Walk::Search) && meta.is_symlink() && path.is_file()))
            && let Ok(rel) = path.strip_prefix(&root)
            && !visit(&path, rel)?
        {
            break;
        }
    }
    Ok(())
}

struct Dir {
    path: PathBuf,
    entries: std::vec::IntoIter<(OsString, FileType)>,
    rules: usize,
}

fn enter(
    path: PathBuf,
    rules: &mut Vec<ignore::Rule>,
    mode: &mut Walk,
    cancel: &CancellationToken,
) -> io::Result<Dir> {
    let entries = mode.entries(&path, cancel)?.into_iter();
    let n = rules.len();
    rules.extend(ignore::read(&path));
    Ok(Dir {
        path,
        entries,
        rules: n,
    })
}

#[cfg(test)]
#[test]
fn completion_keeps_direct_files_when_a_subtree_fills_the_limit() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    fs::create_dir(root.join("a"))?;
    for file in ["a/one", "a/two", "z"] {
        fs::write(root.join(file), "")?;
    }
    let cancel = CancellationToken::new();
    assert_eq!(snapshot(root, &cancel, 2), ["a/one", "z"]);
    cancel.cancel();
    assert!(workspace_files(root, &cancel).is_empty());
    Ok(())
}

pub(crate) struct Output {
    text: String,
    cap: usize,
    limit: usize,
    count: usize,
    truncated: bool,
}

impl Output {
    pub(crate) fn new(
        budget: usize,
        limit: Option<usize>,
        default: usize,
    ) -> Result<Self, ToolError> {
        let limit = limit.unwrap_or(default);
        if limit == 0 {
            return Err(ToolError::InvalidArgs("limit must be positive".into()));
        }
        Ok(Self {
            text: String::new(),
            cap: budget.min(crate::CAP),
            limit,
            count: 0,
            truncated: false,
        })
    }

    pub(crate) fn push(&mut self, row: &str) -> bool {
        let extra = row.len().saturating_add(usize::from(self.count != 0));
        if self.count == self.limit || self.text.len().saturating_add(extra) > self.cap {
            self.truncated = true;
            return false;
        }
        if self.count != 0 {
            self.text.push('\n');
        }
        self.text.push_str(row);
        self.count += 1;
        true
    }

    pub(crate) fn omit(&mut self) {
        self.truncated = true;
    }

    pub(crate) fn finish(mut self, empty: &str) -> ToolOutput {
        if self.truncated {
            let note = "[Results truncated]";
            if note.len() <= self.cap {
                while self.text.len() + note.len() + 1 > self.cap && !self.text.is_empty() {
                    self.text.truncate(self.text.rfind('\n').unwrap_or(0));
                }
                if !self.text.is_empty() {
                    self.text.push('\n');
                }
                self.text.push_str(note);
            }
        } else if self.text.is_empty() {
            self.text
                .push_str(&empty[..empty.floor_char_boundary(self.cap)]);
        }
        crate::text(self.text)
    }
}
