use std::{
    io,
    path::{Path, PathBuf},
};

use bstr::ByteSlice;
use gix_ignore::glob::{Pattern, pattern::Case, wildmatch::Mode};

pub(crate) struct Rules {
    dir: PathBuf,
    patterns: Vec<Pattern>,
}

impl Rules {
    fn decision(&self, path: &Path, dir: bool) -> Option<bool> {
        let rel = path.strip_prefix(&self.dir).ok()?;
        #[cfg(windows)]
        let rel = super::posix(rel);
        #[cfg(windows)]
        let bytes = rel.as_bytes();
        #[cfg(not(windows))]
        let bytes = rel.as_os_str().as_encoded_bytes();
        let base = bytes.iter().rposition(|&b| b == b'/').map(|i| i + 1);
        self.patterns
            .iter()
            .rev()
            .find(|p| {
                p.matches_repo_relative_path(
                    bytes.into(),
                    base,
                    Some(dir),
                    Case::Sensitive,
                    Mode::NO_MATCH_SLASH_LITERAL,
                )
            })
            .map(|p| !p.is_negative())
    }
}

pub(crate) fn excluded(rules: &[Rules], path: &Path, dir: bool) -> bool {
    rules
        .iter()
        .rev()
        .find_map(|r| r.decision(path, dir))
        .unwrap_or(false)
}

fn pointer(path: &Path, prefix: &str) -> Option<PathBuf> {
    let bytes = crate::file::read_regular(path, 8192).ok()??;
    let target = bytes
        .strip_prefix(prefix.as_bytes())?
        .trim_end_with(|c| matches!(c, '\r' | '\n'));
    if target.is_empty() {
        return None;
    }
    Some(path.parent()?.join(target.to_path().ok()?))
}

pub(super) fn repository(dir: &Path) -> Option<PathBuf> {
    let git = dir.join(".git");
    if git.is_dir() {
        return Some(git);
    }
    // Linked checkouts point at a per-worktree admin directory. Git keeps
    // info/exclude in the common directory, relative to that admin directory.
    let admin = pointer(&git, "gitdir: ")?;
    Some(pointer(&admin.join("commondir"), "").unwrap_or(admin))
}

pub(super) fn parents(workspace: &Path, root: &Path) -> io::Result<Vec<Rules>> {
    // Outside Git, narrowing a search still inherits the workspace's rules,
    // never rules from arbitrary directories above the workspace.
    let Some((top, git)) = root
        .ancestors()
        .find_map(|dir| repository(dir).map(|git| (dir.to_owned(), Some(git))))
        .or_else(|| workspace.canonicalize().ok().map(|dir| (dir, None)))
    else {
        return Ok(Vec::new());
    };
    let mut rules: Vec<_> = root
        .ancestors()
        .skip(1)
        .take_while(|dir| dir.starts_with(&top))
        .filter_map(|dir| read(dir, git.as_deref().filter(|_| dir == top)).transpose())
        .collect::<io::Result<_>>()?;
    rules.reverse();
    Ok(rules)
}

pub(super) fn read(dir: &Path, git: Option<&Path>) -> io::Result<Option<Rules>> {
    let exclude = git.map(|git| git.join("info/exclude"));
    rules(
        dir,
        exclude
            .as_deref()
            .into_iter()
            .chain([Path::new(".gitignore"), Path::new(".ignore")]),
    )
}

pub(crate) fn rules(
    dir: &Path,
    names: impl IntoIterator<Item = impl AsRef<Path>>,
) -> io::Result<Option<Rules>> {
    let mut patterns = Vec::new();
    for name in names {
        let path = dir.join(name);
        // Never walk a subtree with only part of its exclusion policy.
        if let Some(buf) = crate::file::read_regular(&path, 1024 * 1024).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!("cannot read ignore rules {}: {e}", path.display()),
            )
        })? {
            patterns.extend(gix_ignore::parse(&buf, false).map(|(pattern, _, _)| pattern));
        }
    }
    Ok((!patterns.is_empty()).then(|| Rules {
        dir: dir.into(),
        patterns,
    }))
}
