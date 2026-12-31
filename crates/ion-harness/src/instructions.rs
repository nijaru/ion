use std::{
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
};

use crate::file::read_following;

const NAMES: [&str; 5] = [
    "AGENTS.override.md",
    "AGENTS.md",
    "AGENTS.MD",
    "CLAUDE.md",
    "CLAUDE.MD",
];
const FILE_LIMIT: usize = 64 * 1024;
const TOTAL_LIMIT: usize = 256 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub struct Instruction {
    pub path: PathBuf,
    pub text: String,
}

pub fn discover(cwd: &Path, root: Option<&Path>) -> io::Result<Vec<Instruction>> {
    discover_with_home(cwd, root, None)
}

pub fn discover_with_home(
    cwd: &Path,
    root: Option<&Path>,
    home: Option<&Path>,
) -> io::Result<Vec<Instruction>> {
    let found = discover_with_warnings(cwd, root, home)?;
    for warning in found.warnings {
        eprintln!("warning: {warning}");
    }
    Ok(found.docs)
}

#[derive(Debug, Default)]
pub struct Discovery {
    pub docs: Vec<Instruction>,
    pub warnings: Vec<String>,
}

pub fn discover_with_warnings(
    cwd: &Path,
    root: Option<&Path>,
    home: Option<&Path>,
) -> io::Result<Discovery> {
    let cwd = cwd.canonicalize()?;
    if !cwd.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            "cwd is not a directory",
        ));
    }
    let root = root
        .map(Path::canonicalize)
        .transpose()?
        .unwrap_or_else(|| workspace_root(&cwd).to_owned());
    if !cwd.starts_with(&root) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cwd is outside the workspace root",
        ));
    }
    let mut out = Discovery::default();
    let home = home.and_then(|dir| match dir.canonicalize() {
        Ok(dir) => first(&dir, &mut out.warnings),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => {
            out.warnings
                .push(format!("instruction directory {}: {err}", dir.display()));
            None
        }
    });
    let mut left = TOTAL_LIMIT - home.as_ref().map_or(0, |doc| doc.text.len());
    let mut seen = HashSet::new();
    if let Some(doc) = &home {
        seen.insert(key(doc));
    }
    for dir in cwd.ancestors().take_while(|dir| dir.starts_with(&root)) {
        if let Some(doc) = first(dir, &mut out.warnings)
            && seen.insert(key(&doc))
        {
            if doc.text.len() > left {
                out.warnings.push(format!(
                    "Instruction budget exceeded ({TOTAL_LIMIT} bytes); skipped {}",
                    doc.path.display()
                ));
                continue;
            }
            left -= doc.text.len();
            out.docs.push(doc);
        }
    }
    out.docs.extend(home);
    out.docs.reverse();
    Ok(out)
}

/// Without a repository, parent directories are not part of the workspace.
pub(crate) fn workspace_root(cwd: &Path) -> &Path {
    cwd.ancestors()
        .find(|dir| fs::metadata(dir.join(".git")).is_ok_and(|m| m.is_file() || m.is_dir()))
        .unwrap_or(cwd)
}

fn key(doc: &Instruction) -> PathBuf {
    doc.path.canonicalize().unwrap_or_else(|_| doc.path.clone())
}

fn first(dir: &Path, warnings: &mut Vec<String>) -> Option<Instruction> {
    NAMES.into_iter().find_map(|name| {
        let path = dir.join(name);
        match read(&path) {
            Ok(doc) => doc,
            Err(err) => {
                warnings.push(format!("instruction file {}: {err}", path.display()));
                None
            }
        }
    })
}

fn read(path: &Path) -> io::Result<Option<Instruction>> {
    let Some(buf) = read_following(path, FILE_LIMIT as u64)? else {
        return Ok(None);
    };
    let mut text =
        String::from_utf8(buf).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    if text.starts_with('\u{feff}') {
        text.drain(..'\u{feff}'.len_utf8());
    }
    Ok(Some(Instruction {
        path: path.into(),
        text,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_in_priority_and_renders_root_to_cwd() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("root");
        let cwd = root.join("src/nested");
        fs::create_dir_all(&cwd)?;
        fs::write(tmp.path().join("AGENTS.md"), "outside")?;
        fs::write(root.join(".git"), "gitdir: elsewhere")?;
        fs::write(root.join("AGENTS.md"), "root")?;
        fs::write(root.join("src/AGENTS.override.md"), "")?;
        fs::write(root.join("src/AGENTS.md"), "shadowed")?;
        fs::write(cwd.join("CLAUDE.md"), "nested")?;
        let docs = discover(&cwd, None)?;
        assert_eq!(
            docs.iter().map(|doc| doc.text.as_str()).collect::<Vec<_>>(),
            ["root", "", "nested"]
        );
        assert_eq!(discover(&cwd, Some(&cwd))?.len(), 1);
        Ok(())
    }

    #[test]
    fn nearer_instructions_get_budget_first() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut dir = tmp.path().to_owned();
        for i in 0..5 {
            fs::write(
                dir.join("AGENTS.md"),
                format!("{i}{}", "x".repeat(FILE_LIMIT - 1)),
            )?;
            dir.push("child");
            fs::create_dir(&dir)?;
        }
        fs::write(dir.join("AGENTS.md"), "nearest")?;
        let home = tempfile::tempdir()?;
        fs::write(home.path().join("AGENTS.md"), "global")?;
        let Discovery { docs, warnings } =
            discover_with_warnings(&dir, Some(tmp.path()), Some(home.path()))?;
        assert_eq!(warnings.len(), 2);
        assert!(warnings.iter().all(|w| w.contains("budget exceeded")));
        let root = tmp.path().canonicalize()?.join("AGENTS.md");
        assert!(warnings[1].ends_with(root.to_string_lossy().as_ref()));
        assert_eq!(
            docs.iter()
                .map(|doc| doc.text.as_bytes()[0])
                .collect::<Vec<_>>(),
            b"g234n"
        );
        Ok(())
    }

    #[test]
    fn skips_invalid_preferred_candidate() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("AGENTS.override.md");
        fs::write(tmp.path().join("AGENTS.md"), "fallback")?;
        for buf in [vec![0xff], vec![b'x'; FILE_LIMIT + 1]] {
            fs::write(&path, buf)?;
            let found = discover_with_warnings(tmp.path(), None, None)?;
            assert_eq!(found.docs[0].text, "fallback");
            assert_eq!(found.warnings.len(), 1);
        }
        fs::remove_file(&path)?;
        fs::create_dir(&path)?;
        let found = discover_with_warnings(tmp.path(), None, None)?;
        assert_eq!(found.docs[0].text, "fallback");
        assert_eq!(found.warnings.len(), 1);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn follows_regular_instruction_links_and_skips_fifos() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("AGENTS.override.md");
        let target = tmp.path().join("AGENTS.md");
        fs::write(&target, "fallback")?;
        std::os::unix::fs::symlink(&target, &path)?;
        let home = tmp.path().join("home-link");
        std::os::unix::fs::symlink(tmp.path(), &home)?;
        let found = discover_with_warnings(tmp.path(), None, Some(&home))?;
        assert_eq!(found.docs.len(), 1);
        assert_eq!(found.docs[0].text, "fallback");
        assert_eq!(
            found.docs[0].path,
            path.canonicalize()?.with_file_name("AGENTS.override.md")
        );
        fs::remove_file(&target)?;
        assert!(discover(tmp.path(), None)?.is_empty());
        fs::remove_file(&path)?;
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&path)
                .status()?
                .success()
        );
        let found = discover_with_warnings(tmp.path(), None, None)?;
        assert!(found.docs.is_empty());
        assert_eq!(found.warnings.len(), 1);
        Ok(())
    }
}
