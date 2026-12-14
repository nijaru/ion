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

fn generated(name: &OsStr) -> bool {
    skip(name)
        || matches!(
            name.to_str(),
            Some(".venv" | "__pycache__" | "dist" | "build")
        )
}

enum Walk<'a> {
    Search(&'a mut usize),
    Completion { remaining: usize },
}

impl Walk<'_> {
    fn missed(&mut self) {
        if let Self::Search(skipped) = self {
            **skipped += 1;
        }
    }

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
            let Ok(entry) = entry else {
                self.missed();
                continue;
            };
            let name = entry.file_name();
            let Ok(kind) = entry.file_type() else {
                self.missed();
                continue;
            };
            let omit = match self {
                Self::Search(_) => skip(&name),
                Self::Completion { .. } => {
                    let Some(s) = name.to_str() else { continue };
                    s == ".git"
                        || s.chars().any(char::is_control)
                        || kind.is_dir() && generated(&name)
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
) -> Result<usize, ToolError> {
    let mut skipped = 0;
    traverse(root, cancel, &mut Walk::Search(&mut skipped), visit)?;
    Ok(skipped)
}

/// Bounded workspace snapshot for `@` completion, without following symlink entries.
pub fn workspace_files(cwd: &Path, query: &str, cancel: &CancellationToken) -> Vec<String> {
    snapshot(cwd, query, cancel, 2_000)
}

fn snapshot(cwd: &Path, query: &str, cancel: &CancellationToken, limit: usize) -> Vec<String> {
    let query = query.strip_prefix("./").unwrap_or(query);
    let (base, leaf) = query.split_at(query.rfind('/').map_or(0, |i| i + 1));
    let mut files = Vec::new();
    if query.chars().any(char::is_control) {
        return files;
    }
    let mut root = cwd.to_path_buf();
    for (depth, part) in Path::new(base).components().enumerate() {
        use std::path::Component;
        if depth >= 32 || cancel.is_cancelled() {
            return files;
        }
        match part {
            Component::Prefix(_) | Component::RootDir => return files,
            Component::CurDir => continue,
            Component::ParentDir => root.push(".."),
            Component::Normal(name) => {
                root.push(name);
                if generated(name) || !root.symlink_metadata().is_ok_and(|m| m.is_dir()) {
                    return files;
                }
            }
        }
    }
    let leaf = leaf.to_lowercase();
    let mut mode = Walk::Completion { remaining: 16_000 };
    let _ = traverse(&root, cancel, &mut mode, |_, rel| {
        let path = posix(rel);
        if !leaf.is_empty() {
            let lower = path.to_lowercase();
            let mut chars = lower.chars();
            if !leaf.chars().all(|c| chars.any(|p| p == c)) {
                return Ok(true);
            }
        }
        files.push(format!("{base}{path}"));
        Ok(files.len() < limit)
    });
    files.sort_unstable();
    files
}

fn traverse(
    root: &Path,
    cancel: &CancellationToken,
    mode: &mut Walk,
    mut visit: impl FnMut(&Path, &Path) -> Result<bool, ToolError>,
) -> Result<(), ToolError> {
    crate::file::check_cancel(cancel)?;
    if matches!(mode, Walk::Search(_)) && root.metadata()?.is_file() {
        if let Some(name) = root.file_name() {
            visit(root, Path::new(name))?;
        }
        return Ok(());
    }
    let root = root.canonicalize()?;
    let mut rules = ignore::parents(&root);
    let mut dirs = vec![enter(root.clone(), &mut rules, 0, mode, cancel)?];
    while let Some(dir) = dirs.last_mut() {
        crate::file::check_cancel(cancel)?;
        let Some((name, meta)) = dir.entries.next() else {
            rules.truncate(dir.rules);
            dirs.pop();
            continue;
        };
        let path = dir.path.join(name);
        let start = dir.start;
        if ignore::excluded(&rules[start..], &path, meta.is_dir()) {
            continue;
        }
        if meta.is_dir() {
            if let Walk::Completion { remaining } = mode
                && (*remaining == 0 || dirs.len() >= 32)
            {
                continue;
            }
            match enter(path, &mut rules, start, mode, cancel) {
                Ok(dir) => dirs.push(dir),
                Err(_) => mode.missed(),
            }
            continue;
        }
        let file = if matches!(mode, Walk::Search(_)) && meta.is_symlink() {
            match path.metadata() {
                Ok(target) => target.is_file(),
                Err(_) => {
                    mode.missed();
                    continue;
                }
            }
        } else {
            meta.is_file()
        };
        if file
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
    start: usize,
}

fn enter(
    path: PathBuf,
    rules: &mut Vec<ignore::Rule>,
    start: usize,
    mode: &mut Walk,
    cancel: &CancellationToken,
) -> io::Result<Dir> {
    let entries = mode.entries(&path, cancel)?.into_iter();
    let n = rules.len();
    rules.extend(ignore::read(&path));
    Ok(Dir {
        start: if ignore::repository(&path) { n } else { start },
        path,
        entries,
        rules: n,
    })
}

#[cfg(test)]
#[test]
fn vanished_subtree_is_disclosed_even_at_the_result_limit() -> Result<(), ToolError> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    fs::write(root.join("a"), "")?;
    fs::create_dir(root.join("b"))?;
    let mut out = Output::new(128, Some(1), 1)?;
    let missed = walk(root, &CancellationToken::new(), |_, rel| {
        fs::remove_dir(root.join("b"))?;
        Ok(out.push(&posix(rel)))
    })?;
    assert_eq!(missed, 1);
    assert!(
        out.finish_search("empty", missed)
            .model_view
            .starts_with("a\n[Search incomplete")
    );
    Ok(())
}

#[cfg(test)]
#[test]
fn scoped_query_filters_before_the_snapshot_limit() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let cwd = dir.path().join("work");
    fs::create_dir(&cwd)?;
    let outside = dir.path().join("outside");
    fs::create_dir_all(outside.join("nested/deeper"))?;
    for file in [
        "one",
        "two",
        "nested/alpha.ts",
        "nested/deeper/also-alpha.ts",
        "nested/deeper/zzz.ts",
    ] {
        fs::write(outside.join(file), "")?;
    }
    let cancel = CancellationToken::new();
    assert_eq!(
        snapshot(&cwd, "../outside/a", &cancel, 2),
        [
            "../outside/nested/alpha.ts",
            "../outside/nested/deeper/also-alpha.ts"
        ]
    );
    assert!(workspace_files(&cwd, "../missing/a", &cancel).is_empty());
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside, cwd.join("link"))?;
        assert!(workspace_files(&cwd, "link/a", &cancel).is_empty());
    }
    Ok(())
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
    assert_eq!(snapshot(root, "", &cancel, 2), ["a/one", "z"]);
    cancel.cancel();
    assert!(workspace_files(root, "", &cancel).is_empty());
    Ok(())
}

pub(crate) struct Output {
    text: String,
    cap: usize,
    limit: usize,
    count: usize,
    truncated: Option<&'static str>,
    pub(crate) clipped_row: bool,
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
            truncated: None,
            clipped_row: false,
        })
    }

    pub(crate) fn push(&mut self, row: &str) -> bool {
        let extra = row.len().saturating_add(usize::from(self.count != 0));
        if self.count == self.limit || self.text.len().saturating_add(extra) > self.cap {
            self.truncated = Some(if self.count == self.limit {
                "result limit"
            } else {
                "byte budget"
            });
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
        self.truncated = Some("match limit");
    }

    pub(crate) fn finish_search(mut self, empty: &str, skipped: usize) -> ToolOutput {
        if skipped == 0 {
            return self.finish(empty);
        }
        let kind = if skipped == 1 {
            "file or directory"
        } else {
            "files or directories"
        };
        let detail = format!("[Search incomplete: could not scan {skipped} {kind}]");
        let truncated = format!(
            "[Search incomplete; results truncated: {}]",
            self.truncated.unwrap_or("byte budget")
        );
        let note: &str = if self.truncated.is_none()
            && self.text.len() + detail.len() + usize::from(!self.text.is_empty()) <= self.cap
        {
            &detail
        } else if truncated.len() <= self.cap {
            &truncated
        } else if self.cap >= "[Search incomplete]".len() {
            "[Search incomplete]"
        } else {
            let short = "[Incomplete]";
            &short[..short.len().min(self.cap)]
        };
        self.footer(note);
        ToolOutput {
            truncated: true,
            ..crate::text(self.text)
        }
    }

    fn footer(&mut self, note: &str) {
        if note.len() > self.cap {
            return;
        }
        while self.text.len() + note.len() + 1 > self.cap && !self.text.is_empty() {
            self.text.truncate(self.text.rfind('\n').unwrap_or(0));
        }
        if !self.text.is_empty() {
            self.text.push('\n');
        }
        self.text.push_str(note);
    }

    pub(crate) fn finish(mut self, empty: &str) -> ToolOutput {
        if let Some(reason) = self.truncated {
            let note = format!("[Results truncated: {reason}]");
            if note.len() <= self.cap {
                self.footer(&note);
            } else {
                let short = match reason {
                    "byte budget" => "[bytes]",
                    "match limit" => "[matches]",
                    _ => "[results]",
                };
                self.footer(&short[..short.len().min(self.cap)]);
            }
        } else if self.text.is_empty() {
            self.text
                .push_str(&empty[..empty.floor_char_boundary(self.cap)]);
        }
        ToolOutput {
            truncated: self.truncated.is_some() || self.clipped_row,
            ..crate::text(self.text)
        }
    }
}
