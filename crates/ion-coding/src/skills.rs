mod frontmatter;

use std::{
    collections::HashSet,
    io,
    path::{Path, PathBuf},
};

use crate::{file::read_following, paths};

const MANIFEST_LIMIT: u64 = 256 * 1024;
const DIR_LIMIT: usize = 1024;
const ENTRY_LIMIT: usize = 8192;
const SKILL_LIMIT: usize = 128;
const PROMPT_LIMIT: usize = 32 * 1024;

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
    pub ion_home: Option<&'a Path>,
    pub user_home: Option<&'a Path>,
    pub explicit: &'a [PathBuf],
}

#[derive(Debug, Default)]
pub struct Discovery {
    pub skills: Vec<Skill>,
    pub warnings: Vec<String>,
}

pub fn discover(opts: SkillOptions<'_>) -> Discovery {
    let mut discovery = Discovery::default();
    let mut scan = Scan::default();
    let cwd = opts
        .cwd
        .canonicalize()
        .unwrap_or_else(|_| opts.cwd.to_owned());
    let root = crate::instructions::git_root(&cwd);
    // A shared user root is not a project override, even for workspaces under ~.
    let user_home = opts
        .user_home
        .map(|p| p.canonicalize().unwrap_or_else(|_| p.to_owned()));
    let dirs = std::iter::once(cwd.join(".ion/skills"))
        .chain(
            cwd.ancestors()
                .take_while(|dir| root.is_none_or(|root| dir.starts_with(root)))
                .filter(|dir| Some(*dir) != user_home.as_deref())
                .map(|dir| dir.join(".agents/skills")),
        )
        .chain(opts.ion_home.map(|home| home.join("skills")));
    let roots = dirs
        .map(|path| (path, false))
        .chain(opts.explicit.iter().map(|raw| {
            (
                paths::resolve_read(Path::new(""), opts.cwd, &raw.to_string_lossy()),
                true,
            )
        }))
        .chain(
            user_home
                .as_ref()
                .map(|home| (home.join(".agents/skills"), false)),
        );
    for (path, explicit) in roots {
        if !scan.visit(path, explicit, &mut discovery) {
            discovery
                .warnings
                .push("Some skills were omitted: discovery limit reached.".into());
            break;
        }
    }
    let mut names = HashSet::new();
    discovery
        .skills
        .retain(|skill| names.insert(skill.name.clone()));
    discovery
}

#[derive(Default)]
struct Scan {
    seen: HashSet<PathBuf>,
    dirs: usize,
    entries: usize,
    manifests: usize,
}

impl Scan {
    fn visit(&mut self, path: PathBuf, explicit: bool, out: &mut Discovery) -> bool {
        let mut stack = vec![path];
        while let Some(path) = stack.pop() {
            if self.entries >= ENTRY_LIMIT {
                return false;
            }
            self.entries += 1;
            let key = match path.canonicalize() {
                Ok(key) => key,
                Err(err) if !explicit && err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => {
                    warn(out, &path, &err);
                    continue;
                }
            };
            if !self.seen.insert(key) {
                continue;
            }
            if path.is_dir() {
                if self.dirs == DIR_LIMIT {
                    return false;
                }
                self.dirs += 1;
                let manifest = path.join("SKILL.md");
                if manifest.is_file() {
                    stack.push(manifest);
                    continue;
                }
                let dirs = match self.children(&path) {
                    Ok(Some(dirs)) => dirs,
                    Ok(None) => return false,
                    Err(err) => {
                        warn(out, &path, &err);
                        continue;
                    }
                };
                stack.extend(dirs.into_iter().rev());
            } else {
                if self.manifests == SKILL_LIMIT {
                    return false;
                }
                self.manifests += 1;
                match load(&path) {
                    Ok(skill) => out.skills.push(skill),
                    Err(err) => warn(out, &path, &err),
                }
            }
        }
        true
    }

    fn children(&mut self, path: &Path) -> io::Result<Option<Vec<PathBuf>>> {
        let mut dirs = Vec::new();
        for entry in path.read_dir()? {
            if self.entries == ENTRY_LIMIT {
                return Ok(None);
            }
            self.entries += 1;
            let Ok(entry) = entry else { continue };
            if crate::search::skip(&entry.file_name()) {
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() || (kind.is_symlink() && entry.path().is_dir()) {
                dirs.push(entry.path());
            }
        }
        dirs.sort_unstable();
        Ok(Some(dirs))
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

    const OPEN: &str = "<available_skills>\n";
    const CLOSE: &str = "</available_skills>";
    const OMITTED: &str = "  <!-- Additional skills omitted: prompt byte limit reached. -->\n";
    let mut out = OPEN.to_owned();
    let mut omitted = false;
    for skill in skills.iter().filter(|s| !s.disable_model_invocation) {
        if skill.name.len().saturating_add(skill.description.len()) > PROMPT_LIMIT {
            omitted = true;
            continue;
        }
        let name = escape(&skill.name);
        let description = escape(&skill.description);
        let path = escape(&crate::search::posix(&skill.path));
        let start = out.len();
        let _ = writeln!(
            out,
            "  <skill>\n    <name>{name}</name>\n    <description>{description}</description>\n    <location>{path}</location>\n  </skill>"
        );
        if out.len() + CLOSE.len() + OMITTED.len() > PROMPT_LIMIT {
            out.truncate(start);
            omitted = true;
        }
    }
    if omitted {
        out.push_str(OMITTED);
    } else if out.len() == OPEN.len() {
        return String::new();
    }
    out.push_str(CLOSE);
    out
}

pub(crate) fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn discovery_bounds_traversal_and_manifest_loads() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("skills");
        std::fs::create_dir(&root).unwrap();
        for i in 0..=SKILL_LIMIT {
            let path = root.join(format!("skill-{i:03}"));
            std::fs::create_dir(&path).unwrap();
            std::fs::write(path.join("SKILL.md"), "---\ndescription: fixture\n---\n").unwrap();
        }
        let out = discover(SkillOptions {
            cwd: dir.path(),
            ion_home: None,
            user_home: None,
            explicit: std::slice::from_ref(&root),
        });
        assert_eq!(out.skills.len(), SKILL_LIMIT);
        assert!(
            out.warnings
                .iter()
                .any(|msg| msg.contains("discovery limit"))
        );
        for mut scan in [
            Scan {
                dirs: DIR_LIMIT,
                ..Scan::default()
            },
            Scan {
                entries: ENTRY_LIMIT - 1,
                ..Scan::default()
            },
        ] {
            let mut out = Discovery::default();
            assert!(!scan.visit(root.clone(), true, &mut out));
            assert!(out.skills.is_empty());
        }
    }

    #[test]
    fn rendered_skill_cap_includes_escaping_and_omission() {
        let skills: Vec<_> = (0..SKILL_LIMIT)
            .map(|i| Skill {
                path: "SKILL.md".into(),
                name: format!("skill-{i}"),
                description: "&".repeat(1000),
                disable_model_invocation: false,
            })
            .collect();
        let prompt = format_available_skills(&skills);
        assert!(prompt.len() <= PROMPT_LIMIT);
        assert!(prompt.contains("&amp;") && prompt.contains("skills omitted"));
        assert!(prompt.ends_with("</available_skills>"));
        assert!(!prompt.contains("skill-127"));
    }
}
