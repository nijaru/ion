use std::{
    collections::HashSet,
    io,
    path::{Path, PathBuf},
};

use crate::{file::read_following, paths, search::ignore};

const MANIFEST_LIMIT: u64 = 256 * 1024;
const MANIFEST_BYTES_LIMIT: usize = 8 * 1024 * 1024;
const DIR_LIMIT: usize = 1024;
const ENTRY_LIMIT: usize = 8192;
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
    let shared = user_home.as_ref().map(|home| home.join(".agents/skills"));
    discover_in(opts.cwd, opts.explicit, dirs.chain(shared))
}

pub(super) fn discover_in(
    cwd: &Path,
    explicit: &[PathBuf],
    defaults: impl IntoIterator<Item = PathBuf>,
) -> Discovery {
    let mut discovery = Discovery::default();
    let mut scan = Scan::default();
    let roots = explicit
        .iter()
        .cloned()
        .map(|p| (p, true))
        .chain(defaults.into_iter().map(|p| (p, false)));
    for (path, explicit) in roots {
        let path = if explicit {
            match paths::resolve_read(Path::new(""), cwd, &path.to_string_lossy()) {
                Ok(path) => path,
                Err(err) => {
                    warn(&mut discovery, &path, &err);
                    continue;
                }
            }
        } else {
            path
        };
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
    manifest_bytes: usize,
}

impl Scan {
    fn visit(&mut self, root: PathBuf, explicit: bool, out: &mut Discovery) -> bool {
        let mut stack = vec![(root.clone(), 0)];
        let mut rules = Vec::new();
        while let Some((path, inherited)) = stack.pop() {
            rules.truncate(inherited);
            if self.entries >= ENTRY_LIMIT {
                return false;
            }
            self.entries += 1;
            let dir = path.is_dir();
            if ignore::excluded(&rules, &path, dir) {
                continue;
            }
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
            if dir {
                if self.dirs == DIR_LIMIT {
                    return false;
                }
                self.dirs += 1;
                match ignore::rules(&path, [".gitignore", ".ignore", ".fdignore"]) {
                    Ok(local) => rules.extend(local),
                    Err(err) => {
                        warn(out, &path, &err);
                        continue;
                    }
                }
                let manifest = path.join("SKILL.md");
                if manifest.is_file() && !ignore::excluded(&rules, &manifest, false) {
                    stack.push((manifest, rules.len()));
                    continue;
                }
                let children = match self.children(&path, path == root) {
                    Ok(Some(children)) => children,
                    Ok(None) => return false,
                    Err(err) => {
                        warn(out, &path, &err);
                        continue;
                    }
                };
                stack.extend(children.into_iter().rev().map(|p| (p, rules.len())));
            } else {
                if self.manifest_bytes >= MANIFEST_BYTES_LIMIT {
                    return false;
                }
                match manifest(&path) {
                    Ok(src) => {
                        self.manifest_bytes = self.manifest_bytes.saturating_add(src.len().max(1));
                        match parse(&path, &src) {
                            Ok((skill, _)) => out.skills.push(skill),
                            Err(err) if path == root || path.ends_with("SKILL.md") => {
                                warn(out, &path, &err)
                            }
                            Err(_) => {} // Ordinary Markdown in a skills root need not be a skill.
                        }
                    }
                    Err(err) if path == root || path.ends_with("SKILL.md") => {
                        warn(out, &path, &err)
                    }
                    Err(_) => {}
                }
            }
        }
        true
    }

    fn children(&mut self, path: &Path, root: bool) -> io::Result<Option<Vec<PathBuf>>> {
        let mut children = Vec::new();
        for entry in path.read_dir()? {
            if self.entries == ENTRY_LIMIT {
                return Ok(None);
            }
            self.entries += 1;
            let Ok(entry) = entry else { continue };
            let name = entry.file_name();
            if name.as_encoded_bytes().starts_with(b".")
                || matches!(name.to_str(), Some("node_modules" | "target"))
            {
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            let kind = if kind.is_symlink() {
                let Ok(meta) = path.metadata() else { continue };
                meta.file_type()
            } else {
                kind
            };
            if kind.is_dir()
                || (root && kind.is_file() && path.extension().is_some_and(|ext| ext == "md"))
            {
                children.push(path);
            }
        }
        children.sort_unstable();
        Ok(Some(children))
    }
}

fn manifest(path: &Path) -> io::Result<String> {
    let buf = read_following(path, MANIFEST_LIMIT)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing skill file"))?;
    String::from_utf8(buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

#[derive(serde::Deserialize)]
struct Metadata {
    // A String target coerces plain YAML booleans and numbers into text.
    #[serde(default)]
    name: serde_json::Value,
    #[serde(default)]
    description: serde_json::Value,
    #[serde(default, rename = "disable-model-invocation")]
    disabled: bool,
}

fn parse<'a>(path: &Path, src: &'a str) -> io::Result<(Skill, &'a str)> {
    let invalid = |msg| io::Error::new(io::ErrorKind::InvalidData, msg);
    let (parsed, body) = crate::frontmatter::parse::<Metadata>(src, MANIFEST_LIMIT as usize)?;
    let parsed = parsed.ok_or_else(|| invalid("missing skill YAML frontmatter"))?;
    let description = parsed
        .description
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| invalid("missing skill description"))?;
    let name = parsed
        .name
        .as_str()
        .filter(|name| !name.is_empty())
        .or_else(|| {
            let fallback = if path.ends_with("SKILL.md") {
                path.parent()?.file_name()?
            } else {
                path.file_stem()?
            };
            fallback.to_str()
        })
        .ok_or_else(|| invalid("missing skill name"))?;
    if name.len() > 128 || name.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(invalid("skill name must be one word of at most 128 bytes"));
    }
    let body = body.trim();
    if body.is_empty() {
        return Err(invalid("skill body is empty"));
    }
    Ok((
        Skill {
            path: path.to_owned(),
            name: name.to_owned(),
            description: description.to_owned(),
            disable_model_invocation: parsed.disabled,
        },
        body,
    ))
}

/// Render one explicitly selected skill as a prompt block, following the pinned Pi
/// `_expandSkillCommand` (b1f64e1284). `path` comes from discovery and the name is verified
/// against the file, never used to construct a lookup path.
pub fn expand(path: &Path, name: &str, args: &str) -> io::Result<String> {
    let invalid = |msg| io::Error::new(io::ErrorKind::InvalidData, msg);
    let src = manifest(path)?;
    let (skill, body) = parse(path, &src)?;
    if skill.name != name {
        return Err(invalid("skill name does not match selection"));
    }
    let body = body.replace("\r\n", "\n");
    let base = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut out = format!(
        "<skill name=\"{}\" location=\"{}\">\nReferences are relative to {}.\n\n{body}\n</skill>",
        escape(name),
        escape(&crate::search::posix(path)),
        crate::search::posix(base),
    );
    let args = args.trim();
    if !args.is_empty() {
        out.push_str("\n\n");
        out.push_str(args);
    }
    Ok(out)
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
    fn discovery_bounds_traversal_and_manifest_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let root_a = dir.path().join("skills-a");
        let root_b = dir.path().join("skills-b");
        std::fs::create_dir(&root_a).unwrap();
        std::fs::create_dir(&root_b).unwrap();
        for i in 0..130 {
            std::fs::write(root_a.join(format!("note-{i:03}.md")), "# plain note\n").unwrap();
        }
        let skill_a = root_a.join("real-a");
        std::fs::create_dir(&skill_a).unwrap();
        std::fs::write(
            skill_a.join("SKILL.md"),
            "---\ndescription: from a\n---\nBody A",
        )
        .unwrap();
        let skill_b = root_b.join("real-b");
        std::fs::create_dir(&skill_b).unwrap();
        std::fs::write(
            skill_b.join("SKILL.md"),
            "---\ndescription: from b\n---\nBody B",
        )
        .unwrap();
        let out = discover(SkillOptions {
            cwd: dir.path(),
            ion_home: None,
            user_home: None,
            explicit: &[root_a.clone(), root_b],
        });
        let names: Vec<_> = out.skills.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["real-a", "real-b"]);
        assert!(out.warnings.is_empty(), "{:?}", out.warnings);
        for mut scan in [
            Scan {
                dirs: DIR_LIMIT,
                ..Scan::default()
            },
            Scan {
                entries: ENTRY_LIMIT - 1,
                ..Scan::default()
            },
            Scan {
                manifest_bytes: MANIFEST_BYTES_LIMIT,
                ..Scan::default()
            },
        ] {
            let mut out = Discovery::default();
            assert!(!scan.visit(root_a.clone(), true, &mut out));
            assert!(out.skills.is_empty());
        }
    }

    fn skill_file(dir: &std::path::Path, name: &str, body: &str) -> (PathBuf, PathBuf) {
        let root = dir.join(name);
        std::fs::create_dir(&root).unwrap();
        let file = root.join("SKILL.md");
        std::fs::write(
            &file,
            format!("---\nname: {name}\ndescription: fixture\n---\n\n{body}\n"),
        )
        .unwrap();
        (root, file)
    }

    #[test]
    fn empty_body_cannot_shadow_a_valid_skill() {
        let high = tempfile::tempdir().unwrap();
        let low = tempfile::tempdir().unwrap();
        let (_, broken) = skill_file(high.path(), "demo", " \t\r\n");
        let (_, valid) = skill_file(low.path(), "demo", "Use this one.");
        let found = discover_in(high.path(), &[broken], [low.path().to_owned()]);
        assert_eq!(found.skills.len(), 1);
        assert_eq!(found.skills[0].path, valid);
        assert!(
            found
                .warnings
                .iter()
                .any(|s| s.contains("skill body is empty"))
        );
    }

    #[test]
    fn expand_renders_pi_style_block_and_appends_args() {
        let dir = tempfile::tempdir().unwrap();
        let (root, file) = skill_file(dir.path(), "demo", "Use with care.");
        let out = expand(&file, "demo", "--flag").unwrap();
        let expected = format!(
            "<skill name=\"demo\" location=\"{}\">\nReferences are relative to {}.\n\nUse with care.\n</skill>\n\n--flag",
            crate::search::posix(&file),
            crate::search::posix(&root)
        );
        assert_eq!(out, expected);
    }

    #[test]
    fn expand_allows_disabled_model_invocation_skills() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("private");
        std::fs::create_dir(&root).unwrap();
        let file = root.join("SKILL.md");
        std::fs::write(
            &file,
            "---\nname: private\ndescription: fixture\ndisable-model-invocation: true\n---\n\nHidden but invocable.\n",
        )
        .unwrap();
        let out = expand(&file, "private", "").unwrap();
        assert!(out.contains("Hidden but invocable."));
        assert!(out.ends_with("</skill>"));
    }

    #[test]
    fn expand_escapes_attributes_but_not_body_or_args() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("de&mo");
        std::fs::create_dir(&root).unwrap();
        let file = root.join("SKILL.md");
        std::fs::write(
            &file,
            "---\nname: de&mo\ndescription: fixture\n---\n\na < b & c\n",
        )
        .unwrap();
        let out = expand(&file, "de&mo", "x & y").unwrap();
        let location = escape(&crate::search::posix(&file));
        assert!(out.contains("name=\"de&amp;mo\""));
        assert!(out.contains(&format!("location=\"{location}\"")));
        assert!(out.contains("a < b & c"));
        assert!(out.ends_with("x & y"));
    }

    #[test]
    fn expand_handles_mixed_line_endings_and_eof() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("demo");
        std::fs::create_dir(&root).unwrap();
        let file = root.join("SKILL.md");
        std::fs::write(
            &file,
            "---\r\nname: demo\r\ndescription: fixture\r\n---\r\nFirst.\nSecond.",
        )
        .unwrap();
        let out = expand(&file, "demo", "").unwrap();
        assert!(out.contains("First.\nSecond.\n</skill>"));
        assert!(!out.contains('\r'));
    }

    #[test]
    fn expand_normalizes_crlf_and_bom() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("demo");
        std::fs::create_dir(&root).unwrap();
        let file = root.join("SKILL.md");
        std::fs::write(
            &file,
            "\u{feff}---\r\nname: demo\r\ndescription: fixture\r\n---\r\n\r\nBody.\r\n",
        )
        .unwrap();
        let out = expand(&file, "demo", "").unwrap();
        assert!(out.contains("Body."));
        assert!(!out.contains('\r'));
        assert!(!out.contains("description"));
        assert!(out.ends_with("</skill>"));
    }

    #[test]
    fn expand_rejects_name_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("demo");
        std::fs::create_dir(&root).unwrap();
        let file = root.join("SKILL.md");
        std::fs::write(
            &file,
            "---\nname: other\ndescription: fixture\n---\nBody.\n",
        )
        .unwrap();
        assert!(expand(&file, "demo", "").is_err());
        assert!(expand(&file, "third", "").is_err());
    }

    #[test]
    fn expand_falls_back_to_directory_name() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("demo");
        std::fs::create_dir(&root).unwrap();
        let file = root.join("SKILL.md");
        std::fs::write(&file, "---\ndescription: fixture\n---\nBody.\n").unwrap();
        assert!(expand(&file, "demo", "").is_ok());
        assert!(expand(&file, "other", "").is_err());
    }

    #[test]
    fn expand_rejects_empty_body() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("demo");
        std::fs::create_dir(&root).unwrap();
        let file = root.join("SKILL.md");
        std::fs::write(&file, "---\nname: demo\ndescription: fixture\n---\n\n").unwrap();
        let err = expand(&file, "demo", "").unwrap_err();
        assert!(err.to_string().contains("empty"));
    }

    #[test]
    fn expand_rejects_unusable_files() {
        let dir = tempfile::tempdir().unwrap();
        // Missing file and non-regular target.
        assert!(expand(&dir.path().join("gone/SKILL.md"), "demo", "").is_err());
        assert!(expand(dir.path(), "demo", "").is_err());
        // Invalid UTF-8 and missing frontmatter.
        let plain = dir.path().join("plain.md");
        std::fs::write(&plain, "Body only.\n").unwrap();
        assert!(expand(&plain, "plain", "").is_err());
        let binary = dir.path().join("binary.md");
        std::fs::write(&binary, [0xff, 0xfe, 0xfd]).unwrap();
        assert!(expand(&binary, "binary", "").is_err());
        // Oversized manifest.
        let big = dir.path().join("big.md");
        std::fs::write(&big, vec![b'a'; MANIFEST_LIMIT as usize + 1]).unwrap();
        assert!(expand(&big, "big", "").is_err());
    }

    #[test]
    fn rendered_skill_cap_includes_escaping_and_omission() {
        let skills: Vec<_> = (0..128)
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
