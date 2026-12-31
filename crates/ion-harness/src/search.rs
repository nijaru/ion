mod glob;
pub(crate) mod ignore;

use std::{
    collections::BinaryHeap,
    ffi::OsString,
    fs::{self, FileType},
    io,
    path::{Path, PathBuf},
};

use ion_agent::{CancellationToken, ToolError, ToolOutput};

pub(crate) use glob::Glob;

enum Walk<'a> {
    Search(&'a mut usize),
    Completion { remaining: usize, limited: bool },
}

impl Walk<'_> {
    fn missed(&mut self) {
        match self {
            Self::Search(skipped) => **skipped += 1,
            Self::Completion { limited, .. } => *limited = true,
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
            if let Self::Completion { remaining, limited } = self {
                if *remaining == 0 {
                    *limited = true;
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
            // .git can also be a worktree pointer file. Let the repository
            // decide which other names refer to generated content.
            if name == ".git" {
                continue;
            }
            if matches!(self, Self::Completion { .. })
                && name
                    .to_str()
                    .is_none_or(|s| s.chars().any(char::is_control))
            {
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
    workspace: &Path,
    root: &Path,
    cancel: &CancellationToken,
    matches: impl Fn(&Path, &str) -> bool,
    mut visit: impl FnMut(&Path, &str) -> Result<bool, ToolError>,
) -> Result<usize, ToolError> {
    let mut skipped = 0;
    traverse(
        workspace,
        root,
        cancel,
        &mut Walk::Search(&mut skipped),
        matches,
        |path, rel, _| visit(path, &rel),
    )?;
    Ok(skipped)
}

/// Bounded workspace snapshot for `@` completion, without following symlink entries.
/// Directories carry a trailing `/` so completion can keep their token active.
#[derive(Default, Debug)]
pub struct FileMatches {
    pub paths: Vec<String>,
    /// Traversal stopped before all entries could be examined.
    pub limited: bool,
}

pub fn workspace_files(cwd: &Path, query: &str, cancel: &CancellationToken) -> FileMatches {
    snapshot(cwd, query, cancel, 2_000, 64_000)
}

// Keep the strongest basename matches when a broad query fills the result budget.
fn rank(path: &str, query: &str) -> Option<(bool, bool, usize)> {
    let lower = path.trim_end_matches('/').to_lowercase();
    let mut chars = lower.chars();
    if !query.chars().all(|c| chars.any(|p| p == c)) {
        return None;
    }
    let name = lower.rsplit('/').next()?;
    Some((!name.starts_with(query), !lower.contains(query), path.len()))
}

fn snapshot(
    cwd: &Path,
    query: &str,
    cancel: &CancellationToken,
    limit: usize,
    budget: usize,
) -> FileMatches {
    let query = query.strip_prefix("./").unwrap_or(query);
    let (base, leaf) = query.split_at(query.rfind('/').map_or(0, |i| i + 1));
    if limit == 0 || query.chars().any(char::is_control) || cancel.is_cancelled() {
        return FileMatches::default();
    }
    let mut root = cwd.to_path_buf();
    for part in Path::new(base).components() {
        use std::path::Component;
        if cancel.is_cancelled() {
            return FileMatches::default();
        }
        match part {
            Component::Prefix(_) | Component::RootDir => return FileMatches::default(),
            Component::CurDir => continue,
            Component::ParentDir => root.push(".."),
            Component::Normal(name) => {
                root.push(name);
                if name == ".git" || !root.symlink_metadata().is_ok_and(|m| m.is_dir()) {
                    return FileMatches::default();
                }
            }
        }
    }
    let leaf = leaf.to_lowercase();
    let mut mode = Walk::Completion {
        remaining: budget,
        limited: false,
    };
    let mut heap = BinaryHeap::new();
    let scan = traverse(
        cwd,
        &root,
        cancel,
        &mut mode,
        |_, _| true,
        |_, mut path, dir| {
            if dir {
                path.push('/');
            }
            if let Some(score) = rank(&path, &leaf) {
                let hit = (score, path);
                if heap.len() < limit {
                    heap.push(hit);
                } else if let Some(mut worst) = heap.peek_mut()
                    && hit < *worst
                {
                    *worst = hit;
                }
            }
            Ok(true)
        },
    );
    let mut files: Vec<_> = heap
        .into_iter()
        .map(|(_, path)| format!("{base}{path}"))
        .collect();
    files.sort_unstable();
    FileMatches {
        paths: files,
        limited: scan.is_err() || matches!(mode, Walk::Completion { limited: true, .. }),
    }
}

fn traverse(
    workspace: &Path,
    root: &Path,
    cancel: &CancellationToken,
    mode: &mut Walk,
    matches: impl Fn(&Path, &str) -> bool,
    mut visit: impl FnMut(&Path, String, bool) -> Result<bool, ToolError>,
) -> Result<(), ToolError> {
    crate::file::check_cancel(cancel)?;
    if matches!(mode, Walk::Search(_)) && root.metadata()?.is_file() {
        if let Some(name) = root.file_name() {
            let rel = posix(Path::new(name));
            if matches(root, &rel) {
                visit(root, rel, false)?;
            }
        }
        return Ok(());
    }
    let root = root.canonicalize()?;
    let mut rules = ignore::parents(workspace, &root)?;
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
            if matches!(mode, Walk::Completion { .. })
                && let Ok(rel) = path.strip_prefix(&root)
                && !visit(&path, posix(rel), true)?
            {
                break;
            }
            if let Walk::Completion {
                remaining: 0,
                limited,
            } = mode
            {
                *limited = true;
                continue;
            }
            match enter(path, &mut rules, start, mode, cancel) {
                Ok(dir) => dirs.push(dir),
                Err(_) => mode.missed(),
            }
            continue;
        }
        let link = matches!(mode, Walk::Search(_)) && meta.is_symlink();
        if !meta.is_file() && !link {
            continue;
        }
        // Directory links are never traversed. Only a matching name can
        // contribute a file, so other broken links cannot invalidate offsets.
        let Ok(rel) = path.strip_prefix(&root) else {
            continue;
        };
        let rel = posix(rel);
        if !matches(&path, &rel) {
            continue;
        }
        if link {
            match path.metadata() {
                Ok(target) if target.is_file() => {}
                Ok(_) => continue,
                Err(_) => {
                    mode.missed();
                    continue;
                }
            }
        }
        if !visit(&path, rel, false)? {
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
    rules: &mut Vec<ignore::Rules>,
    start: usize,
    mode: &mut Walk,
    cancel: &CancellationToken,
) -> io::Result<Dir> {
    let entries = mode.entries(&path, cancel)?.into_iter();
    let n = rules.len();
    let git = ignore::repository(&path);
    rules.extend(ignore::read(&path, git.as_deref())?);
    Ok(Dir {
        start: if git.is_some() { n } else { start },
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
    let missed = walk(
        root,
        root,
        &CancellationToken::new(),
        |_, _| true,
        |_, rel| {
            fs::remove_dir(root.join("b"))?;
            Ok(out.push(rel))
        },
    )?;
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
        snapshot(&cwd, "../outside/a", &cancel, 2, 100).paths,
        [
            "../outside/nested/alpha.ts",
            "../outside/nested/deeper/also-alpha.ts"
        ]
    );
    assert!(
        workspace_files(&cwd, "../missing/a", &cancel)
            .paths
            .is_empty()
    );
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside, cwd.join("link"))?;
        assert!(workspace_files(&cwd, "link/a", &cancel).paths.is_empty());
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn completion_finds_files_beyond_depth_32() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let mut deep = dir.path().to_path_buf();
    let mut prefix = String::new();
    for i in 0..40 {
        let seg = format!("d{i:02}");
        deep.push(&seg);
        prefix.push_str(&seg);
        prefix.push('/');
    }
    fs::create_dir_all(&deep)?;
    fs::write(deep.join("target_leaf.rs"), "")?;
    let cancel = CancellationToken::new();
    let expected = format!("{prefix}target_leaf.rs");
    assert_eq!(
        workspace_files(dir.path(), "target_leaf", &cancel).paths,
        [expected.as_str()]
    );
    assert_eq!(
        workspace_files(dir.path(), &format!("{prefix}target"), &cancel).paths,
        [expected.as_str()]
    );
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
    let hits = snapshot(root, "", &cancel, 2, 4);
    assert_eq!(hits.paths, ["a/", "z"]);
    assert!(!hits.limited);
    for budget in 1..4 {
        let miss = snapshot(root, "absent", &cancel, 2, budget);
        assert!(miss.limited && miss.paths.is_empty());
    }
    cancel.cancel();
    assert!(workspace_files(root, "", &cancel).paths.is_empty());
    Ok(())
}

#[cfg(test)]
#[test]
fn completion_lists_directories_with_a_slash_and_descends_into_them() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    fs::create_dir_all(root.join("src/nested"))?;
    fs::write(root.join("README.md"), "")?;
    fs::write(root.join("src/main.rs"), "")?;
    fs::write(root.join("src/nested/lib.rs"), "")?;
    let cancel = CancellationToken::new();
    assert_eq!(
        workspace_files(root, "sr", &cancel).paths,
        ["src/", "src/main.rs", "src/nested/", "src/nested/lib.rs"]
    );
    assert_eq!(
        workspace_files(root, "src/", &cancel).paths,
        ["src/main.rs", "src/nested/", "src/nested/lib.rs"]
    );
    assert_eq!(
        workspace_files(root, "src/nested/", &cancel).paths,
        ["src/nested/lib.rs"]
    );
    Ok(())
}

#[cfg(test)]
#[test]
fn query_aware_completion_finds_best_matches_beyond_two_thousand_files() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    for i in 0..2_100 {
        fs::write(root.join(format!("bulk-{i:04}-item.txt")), "")?;
    }
    fs::create_dir(root.join("zz"))?;
    fs::write(root.join("item.txt"), "")?;
    fs::write(root.join("zz/unique.rs"), "")?;
    let cancel = CancellationToken::new();
    assert_eq!(
        workspace_files(root, "unique", &cancel).paths,
        ["zz/unique.rs"]
    );
    let best = snapshot(root, "item.txt", &cancel, 2, 3000).paths;
    assert_eq!(best.len(), 2);
    assert!(best.contains(&"item.txt".into()), "{best:?}");
    Ok(())
}

pub(crate) struct Output {
    text: String,
    cap: usize,
    limit: usize,
    count: usize,
    truncated: Option<&'static str>,
    pub(crate) clipped_row: bool,
    // Byte ends of primary results, excluding optional context rows. A footer
    // can displace rows, so a cursor cannot just count scanner hits.
    ends: Vec<usize>,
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
            ends: Vec::new(),
        })
    }

    pub(crate) fn grep_room(&self) -> usize {
        // Reserve space for a continuation after the first result. Never
        // shrink later matches to fit a page tail: push will defer them and
        // finish_page can roll back whole results to make room for the footer.
        const DIGITS: usize = usize::MAX.ilog10() as usize + 1;
        let footer = "\n[Results truncated: match limit; next_offset=]".len() + DIGITS;
        let first = self.cap - footer.min(self.cap / 2);
        if self.ends.is_empty() {
            first
        } else {
            first.max(self.remaining())
        }
    }

    pub(crate) fn remaining(&self) -> usize {
        self.cap
            .saturating_sub(self.text.len() + usize::from(self.count != 0))
    }

    pub(crate) fn push(&mut self, row: &str) -> bool {
        if self.count == self.limit || row.len() > self.remaining() {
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

    pub(crate) fn result(&mut self, row: &str) -> bool {
        if !self.push(row) {
            return false;
        }
        self.ends.push(self.text.len());
        true
    }

    pub(crate) fn finish_grep(
        mut self,
        binary: usize,
        skipped: usize,
        offset: usize,
    ) -> ToolOutput {
        if binary == 0 {
            return self.finish_page("(no matches)", skipped, offset);
        }
        // Unlike traversal errors, skipping binary files doesn't invalidate text offsets.
        // A late NUL can leave less room for rows already collected on this page.
        let plural = if binary == 1 { "" } else { "s" };
        let mut note = format!("[Skipped {binary} binary file{plural}]");
        if note.len() > self.cap {
            note.truncate(self.cap);
            self.clipped_row = true;
        }
        self.cap = self.cap.saturating_sub(note.len() + 1);
        if self.text.len() > self.cap {
            self.truncated.get_or_insert("byte budget");
        }
        let mut out = self.finish_page("", skipped, offset);
        if !out.model_view.is_empty() {
            note.push('\n');
        }
        out.model_view.insert_str(0, &note);
        out
    }

    pub(crate) fn finish_page(mut self, empty: &str, skipped: usize, offset: usize) -> ToolOutput {
        // An incomplete traversal has no reliable continuation position.
        if skipped == 0
            && let Some(reason) = self.truncated
        {
            let total = self.ends.len();
            while let Some(&end) = self.ends.last() {
                let next = offset.saturating_add(self.ends.len());
                let mut note = format!("[Results truncated: {reason}; next_offset={next}]");
                // Keep the cursor if a disclosure would otherwise displace the only result.
                if self.ends.len() == 1 && end + note.len() >= self.cap {
                    note = format!("[next_offset={next}]");
                }
                if end + note.len() < self.cap {
                    if self.ends.len() != total {
                        self.text.truncate(end);
                    }
                    self.footer(&note);
                    return ToolOutput {
                        truncated: true,
                        ..crate::text(self.text)
                    };
                }
                self.ends.pop();
            }
        }
        self.finish_search(empty, skipped)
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
            evidence: ion_session::ToolEvidence::incomplete_search(),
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
