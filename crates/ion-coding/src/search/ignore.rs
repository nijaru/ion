use std::path::{Path, PathBuf};

use super::{Glob, posix};

pub(crate) struct Rule {
    dir: PathBuf,
    glob: Glob,
    directories_only: bool,
    include: bool,
}

impl Rule {
    fn applies(&self, path: &Path, is_dir: bool) -> bool {
        (!self.directories_only || is_dir)
            && path
                .strip_prefix(&self.dir)
                .is_ok_and(|rel| self.glob.matches(&posix(rel)))
    }
}

pub(crate) fn excluded(rules: &[Rule], path: &Path, dir: bool) -> bool {
    rules
        .iter()
        .rev()
        .find(|rule| rule.applies(path, dir))
        .is_some_and(|rule| !rule.include)
}

pub(super) fn repository(dir: &Path) -> bool {
    use std::io::Read;

    let git = dir.join(".git");
    let mut prefix = [0; 7];
    git.is_dir()
        || (crate::file::open_regular(&git).is_ok_and(|mut f| f.read_exact(&mut prefix).is_ok())
            && &prefix == b"gitdir:")
}

pub(super) fn parents(root: &Path) -> Vec<Rule> {
    let Some(top) = root.ancestors().find(|dir| repository(dir)) else {
        return Vec::new();
    };
    let ancestors: Vec<_> = root
        .ancestors()
        .skip(1)
        .take_while(|dir| dir.starts_with(top))
        .collect();
    ancestors.into_iter().rev().flat_map(read).collect()
}

pub(super) fn read(dir: &Path) -> Vec<Rule> {
    [".git/info/exclude", ".gitignore", ".ignore"]
        .into_iter()
        .flat_map(|name| rules(dir, name))
        .collect()
}

pub(crate) fn rules(dir: &Path, name: &str) -> Vec<Rule> {
    let Ok(Some(buf)) = crate::file::read_regular(&dir.join(name), 256 * 1024) else {
        return Vec::new();
    };
    let Ok(src) = std::str::from_utf8(&buf) else {
        return Vec::new();
    };
    src.lines()
        .filter_map(|line| {
            let line = line.trim_end();
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            let include = line.starts_with('!');
            let line = line.strip_prefix('!').unwrap_or(line);
            let directories_only = line.ends_with('/');
            let line = line.strip_suffix('/').unwrap_or(line);
            let glob = Glob::ignore(line).ok()?;
            Some(Rule {
                dir: dir.into(),
                glob,
                directories_only,
                include,
            })
        })
        .collect()
}
