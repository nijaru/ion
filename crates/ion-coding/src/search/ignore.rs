use std::path::{Path, PathBuf};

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

pub(super) fn repository(dir: &Path) -> bool {
    use std::io::Read;

    let git = dir.join(".git");
    let mut prefix = [0; 7];
    git.is_dir()
        || (crate::file::open_regular(&git).is_ok_and(|mut f| f.read_exact(&mut prefix).is_ok())
            && &prefix == b"gitdir:")
}

pub(super) fn parents(root: &Path) -> Vec<Rules> {
    let Some(top) = root.ancestors().find(|dir| repository(dir)) else {
        return Vec::new();
    };
    let ancestors: Vec<_> = root
        .ancestors()
        .skip(1)
        .take_while(|dir| dir.starts_with(top))
        .collect();
    ancestors.into_iter().rev().filter_map(read).collect()
}

pub(super) fn read(dir: &Path) -> Option<Rules> {
    rules(dir, &[".git/info/exclude", ".gitignore", ".ignore"])
}

pub(crate) fn rules(dir: &Path, names: &[&str]) -> Option<Rules> {
    let mut patterns = Vec::new();
    for name in names {
        if let Ok(Some(buf)) = crate::file::read_regular(&dir.join(name), 256 * 1024) {
            patterns.extend(gix_ignore::parse(&buf, false).map(|(pattern, _, _)| pattern));
        }
    }
    (!patterns.is_empty()).then(|| Rules {
        dir: dir.into(),
        patterns,
    })
}
