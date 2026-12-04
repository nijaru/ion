use std::{
    fs, io,
    path::{Path, PathBuf},
};

use crate::file::read_regular;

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
        .unwrap_or_else(|| {
            cwd.ancestors()
                .find(|dir| fs::metadata(dir.join(".git")).is_ok_and(|m| m.is_file() || m.is_dir()))
                .unwrap_or(&cwd)
                .to_owned()
        });
    if !cwd.starts_with(&root) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cwd is outside the workspace root",
        ));
    }
    let home = home
        .map(|dir| dir.join("AGENTS.md"))
        .map(read)
        .transpose()?
        .flatten();
    let mut out = Vec::new();
    let mut left = TOTAL_LIMIT - home.as_ref().map_or(0, |doc| doc.text.len());
    for dir in cwd.ancestors().take_while(|dir| dir.starts_with(&root)) {
        for name in NAMES {
            let Some(doc) = read(dir.join(name))? else {
                continue;
            };
            if doc.text.len() <= left && home.as_ref().is_none_or(|h| h.path != doc.path) {
                left -= doc.text.len();
                out.push(doc);
            }
            break;
        }
    }
    out.extend(home);
    out.reverse();
    Ok(out)
}

fn read(path: PathBuf) -> io::Result<Option<Instruction>> {
    let read = || {
        let Some(buf) = read_regular(&path, FILE_LIMIT as u64)? else {
            return Ok(None);
        };
        let mut text = String::from_utf8(buf)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        if text.starts_with('\u{feff}') {
            text.drain(..'\u{feff}'.len_utf8());
        }
        Ok(Some(Instruction {
            path: path.clone(),
            text,
        }))
    };
    read().map_err(|err: io::Error| {
        io::Error::new(
            err.kind(),
            format!("instruction file {}: {err}", path.display()),
        )
    })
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
        let docs = discover_with_home(&dir, Some(tmp.path()), Some(home.path()))?;
        assert_eq!(
            docs.iter()
                .map(|doc| doc.text.as_bytes()[0])
                .collect::<Vec<_>>(),
            b"g234n"
        );
        Ok(())
    }

    #[test]
    fn rejects_invalid_preferred_candidate() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("AGENTS.override.md");
        fs::write(tmp.path().join("AGENTS.md"), "fallback")?;
        for buf in [vec![0xff], vec![b'x'; FILE_LIMIT + 1]] {
            fs::write(&path, buf)?;
            assert!(discover(tmp.path(), None).is_err());
        }
        fs::remove_file(&path)?;
        fs::create_dir(&path)?;
        assert!(discover(tmp.path(), None).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn rejects_instruction_symlinks_and_fifos() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("AGENTS.override.md");
        let target = tmp.path().join("AGENTS.md");
        fs::write(&target, "fallback")?;
        std::os::unix::fs::symlink(&target, &path)?;
        assert!(discover(tmp.path(), None).is_err());
        fs::remove_file(&target)?;
        assert!(discover(tmp.path(), None).is_err());
        fs::remove_file(&path)?;
        nix::unistd::mkfifo(&path, nix::sys::stat::Mode::S_IRUSR)?;
        assert!(discover(tmp.path(), None).is_err());
        Ok(())
    }
}
