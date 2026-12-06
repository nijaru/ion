mod frontmatter;

use std::{
    collections::HashSet,
    io,
    path::{Path, PathBuf},
};

use crate::{file::read_following, paths};

const MANIFEST_LIMIT: u64 = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    pub path: PathBuf,
    pub name: String,
    pub description: String,
    pub disable_model_invocation: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct SkillOptions<'a> {
    pub cwd: &'a Path,
    pub home: Option<&'a Path>,
    pub explicit: &'a [PathBuf],
}

#[derive(Debug, Default)]
pub struct Discovery {
    pub skills: Vec<Skill>,
    pub warnings: Vec<String>,
}

pub fn discover(opts: SkillOptions<'_>) -> Discovery {
    let mut discovery = Discovery::default();
    let mut seen = HashSet::new();
    let cwd = opts
        .cwd
        .canonicalize()
        .unwrap_or_else(|_| opts.cwd.to_owned());
    let root = crate::instructions::git_root(&cwd);
    let dirs = std::iter::once(cwd.join(".ion/skills"))
        .chain(
            cwd.ancestors()
                .take_while(|dir| root.is_none_or(|root| dir.starts_with(root)))
                .map(|dir| dir.join(".agents/skills")),
        )
        .chain(opts.home.map(|home| home.join("skills")));
    for dir in dirs {
        scan(dir, &mut seen, &mut discovery);
    }
    for raw in opts.explicit {
        let path = paths::resolve_read(Path::new(""), opts.cwd, &raw.to_string_lossy());
        if !path.exists() {
            discovery
                .warnings
                .push(format!("skill path does not exist: {}", path.display()));
        } else {
            scan(path, &mut seen, &mut discovery);
        }
    }
    let mut names = HashSet::new();
    discovery
        .skills
        .retain(|skill| names.insert(skill.name.clone()));
    discovery
}

fn scan(path: PathBuf, seen: &mut HashSet<PathBuf>, out: &mut Discovery) {
    let mut stack = vec![path];
    while let Some(path) = stack.pop() {
        let key = match path.canonicalize() {
            Ok(key) => key,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => {
                warn(out, &path, &err);
                continue;
            }
        };
        if !seen.insert(key) {
            continue;
        }
        if path.is_dir() {
            let manifest = path.join("SKILL.md");
            if manifest.is_file() {
                stack.push(manifest);
                continue;
            }
            match crate::search::entries(&path) {
                Ok(entries) => {
                    stack.extend(entries.into_iter().rev().filter_map(|(name, kind)| {
                        let path = path.join(name);
                        (kind.is_dir() || (kind.is_symlink() && path.is_dir())).then_some(path)
                    }))
                }
                Err(err) => warn(out, &path, &err),
            }
        } else {
            match load(&path) {
                Ok(skill) => out.skills.push(skill),
                Err(err) => warn(out, &path, &err),
            }
        }
    }
}

fn load(path: &Path) -> io::Result<Skill> {
    let invalid = |msg| io::Error::new(io::ErrorKind::InvalidData, msg);
    let buf = read_following(path, MANIFEST_LIMIT)?.ok_or_else(|| invalid("missing skill file"))?;
    let src = std::str::from_utf8(&buf).map_err(io::Error::other)?;
    let meta = frontmatter::parse(src).ok_or_else(|| invalid("missing skill YAML frontmatter"))?;
    let description = meta
        .get("description")
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| invalid("missing skill description"))?
        .clone();
    let name = meta
        .get("name")
        .filter(|s| !s.is_empty())
        .cloned()
        .or_else(|| path.parent()?.file_name()?.to_str().map(str::to_owned))
        .ok_or_else(|| invalid("missing skill name"))?;
    Ok(Skill {
        path: path.to_owned(),
        name,
        description,
        disable_model_invocation: meta.disabled,
    })
}

fn warn(out: &mut Discovery, path: &Path, err: &io::Error) {
    out.warnings
        .push(format!("skill {}: {err}", path.display()));
}

pub fn format_available_skills(skills: &[Skill]) -> String {
    use std::fmt::Write;

    let mut out = String::new();
    for skill in skills.iter().filter(|s| !s.disable_model_invocation) {
        let name = escape(&skill.name);
        let description = escape(&skill.description);
        let path = escape(&crate::search::posix(&skill.path));
        let _ = writeln!(
            out,
            "  <skill>\n    <name>{name}</name>\n    <description>{description}</description>\n    <location>{path}</location>\n  </skill>"
        );
    }
    if out.is_empty() {
        return out;
    }
    format!("<available_skills>\n{out}</available_skills>")
}

pub(crate) fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}
