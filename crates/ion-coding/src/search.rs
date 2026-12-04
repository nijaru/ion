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

pub(crate) fn entries(dir: &Path) -> io::Result<Vec<(OsString, FileType)>> {
    let mut entries: Vec<_> = fs::read_dir(dir)?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name();
            if skip(&name) {
                return None;
            }
            Some((name, entry.file_type().ok()?))
        })
        .collect();
    entries.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
    Ok(entries)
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
    gitignore: bool,
    cancel: &CancellationToken,
    mut visit: impl FnMut(&Path, &Path) -> Result<bool, ToolError>,
) -> Result<(), ToolError> {
    if root.is_file() {
        if let Some(name) = root.file_name() {
            visit(root, Path::new(name))?;
        }
        return Ok(());
    }
    let root = root.canonicalize()?;
    let mut rules = if gitignore {
        ignore::parents(&root)
    } else {
        Vec::new()
    };
    let mut dirs = vec![enter(root.clone(), gitignore, &mut rules)?];
    while let Some(dir) = dirs.last_mut() {
        crate::file::check_cancel(cancel)?;
        let Some((name, meta)) = dir.entries.next() else {
            rules.truncate(dir.rules);
            dirs.pop();
            continue;
        };
        let path = dir.path.join(name);
        if rules
            .iter()
            .rev()
            .find(|rule| rule.applies(&path, meta.is_dir()))
            .is_some_and(|rule| !rule.include)
        {
            continue;
        }
        if meta.is_dir() {
            if let Ok(dir) = enter(path, gitignore, &mut rules) {
                dirs.push(dir);
            }
        } else if (meta.is_file() || (meta.is_symlink() && path.is_file()))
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

fn enter(path: PathBuf, gitignore: bool, rules: &mut Vec<ignore::Rule>) -> io::Result<Dir> {
    let entries = entries(&path)?.into_iter();
    let n = rules.len();
    if gitignore {
        rules.extend(ignore::read(&path));
    }
    Ok(Dir {
        path,
        entries,
        rules: n,
    })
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
