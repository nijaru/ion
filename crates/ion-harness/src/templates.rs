//! Editor commands, never part of the model's system prompt.

use std::{
    fs::File,
    io::{self, Read},
    path::Path,
};

mod expand;
#[cfg(test)]
mod tests;

const FILE_LIMIT: usize = 64 * 1024;
const DIRECTORY_BYTES: usize = 2 * 1024 * 1024;
const ENTRY_LIMIT: usize = 512;

#[derive(Default)]
pub struct Discovery {
    pub templates: Vec<Template>,
    pub warning: Option<String>,
}

#[derive(Debug)]
pub struct Template {
    pub name: String,
    pub description: String,
    pub argument_hint: Option<String>,
    body: String,
}

#[derive(Default, serde::Deserialize)]
#[serde(default, rename_all = "kebab-case")]
struct Metadata {
    description: serde_json::Value,
    argument_hint: serde_json::Value,
}

impl Template {
    pub fn parse(name: &str, source: &str) -> io::Result<Self> {
        let invalid = |reason| io::Error::new(io::ErrorKind::InvalidData, reason);
        if name.is_empty()
            || name.len() > 128
            || name.starts_with('.')
            || !name
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.'))
        {
            return Err(invalid("invalid template name"));
        }
        if source.len() > FILE_LIMIT {
            return Err(invalid("template exceeds 64 KiB"));
        }
        let (meta, body) = crate::frontmatter::parse::<Metadata>(source, FILE_LIMIT)?;
        let meta = meta.unwrap_or_default();
        let first = body
            .lines()
            .map(str::trim)
            .find(|s| !s.is_empty())
            .ok_or_else(|| invalid("empty template"))?;
        let description = meta
            .description
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(first);
        Ok(Self {
            name: name.into(),
            description: label(description),
            argument_hint: meta
                .argument_hint
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .map(label),
            body: body.replace("\r\n", "\n"),
        })
    }
}

fn label(text: &str) -> String {
    text.trim()
        .chars()
        .take(120)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// Reserve personal names before reading bodies. A broken or over-budget
/// personal command must not silently invoke a project template instead.
pub fn discover(cwd: &Path, home: &Path) -> Discovery {
    let mut out = Discovery::default();
    let mut personal = Vec::new();
    for (root, project) in [(home, false), (cwd, true)] {
        let (mut files, open) = match directory(root, project) {
            Ok(dir) => dir,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => {
                // Without the personal listing we cannot prove any project
                // command is unshadowed.
                out.warning
                    .get_or_insert_with(|| format!("Could not list prompt templates: {err}"));
                break;
            }
        };
        if project {
            files.retain(|file| personal.binary_search(file).is_err());
        }
        files.sort_unstable();
        out.scan(&files, open);
        if !project {
            personal = files;
        }
    }
    out.templates.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    out
}

impl Discovery {
    fn scan(&mut self, files: &[String], open: impl Fn(&str) -> io::Result<File>) {
        let mut remaining = DIRECTORY_BYTES;
        for file in files {
            let Some(name) = file.strip_suffix(".md") else {
                continue;
            };
            if remaining == 0 {
                self.warning
                    .get_or_insert_with(|| "Prompt template directory exceeds 2 MiB".into());
                break;
            }
            let result = open(file).and_then(|file| {
                if !file.metadata()?.is_file() {
                    return Err(io::Error::other("not a regular file"));
                }
                let limit = FILE_LIMIT.min(remaining);
                let mut bytes = Vec::new();
                let read = (&file).take(limit as u64).read_to_end(&mut bytes);
                remaining -= bytes.len();
                read?;
                // Check the open regular file at the boundary instead of spending
                // another byte of this directory's budget on an EOF probe.
                if bytes.len() == limit && file.metadata()?.len() > limit as u64 {
                    return Err(io::Error::other(if limit == FILE_LIMIT {
                        "template exceeds 64 KiB"
                    } else {
                        "directory exceeds 2 MiB"
                    }));
                }
                let source = std::str::from_utf8(&bytes).map_err(io::Error::other)?;
                Template::parse(name, source)
            });
            match result {
                Ok(template) => self.templates.push(template),
                Err(err) => {
                    self.warning
                        .get_or_insert_with(|| format!("Skipped {file:?}: {err}"));
                }
            }
        }
    }
}

// Open each component relative to the pinned parent. Checking a path before
// reading it by name would let a replaced .ion or prompts redirect the scan.
#[cfg(unix)]
fn directory(
    root: &Path,
    project: bool,
) -> io::Result<(Vec<String>, impl Fn(&str) -> io::Result<File>)> {
    use rustix::fs::{Dir, FileType, Mode, OFlags, open, openat};
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let mut dir = open(root, flags | OFlags::DIRECTORY, Mode::empty())?;
    let flags = flags | OFlags::NOFOLLOW;
    for part in project.then_some(".ion").into_iter().chain(["prompts"]) {
        dir = openat(&dir, part, flags | OFlags::DIRECTORY, Mode::empty())?;
    }
    let mut files = Vec::new();
    let mut count = 0;
    for entry in Dir::read_from(&dir)? {
        let entry = entry?;
        let name = entry.file_name().to_bytes();
        if matches!(name, b"." | b"..") {
            continue;
        }
        count += 1;
        if count > ENTRY_LIMIT {
            return Err(io::Error::other("over 512 directory entries"));
        }
        if matches!(entry.file_type(), FileType::RegularFile | FileType::Unknown)
            && let Ok(name) = std::str::from_utf8(name)
        {
            files.push(name.to_owned());
        }
    }
    Ok((files, move |name: &str| {
        Ok(File::from(openat(&dir, name, flags, Mode::empty())?))
    }))
}

#[cfg(not(unix))]
fn directory(
    root: &Path,
    project: bool,
) -> io::Result<(Vec<String>, impl Fn(&str) -> io::Result<File>)> {
    let mut dir = root.to_owned();
    for part in project.then_some(".ion").into_iter().chain(["prompts"]) {
        dir.push(part);
        if !dir.symlink_metadata()?.is_dir() {
            return Err(io::Error::other("not a directory"));
        }
    }
    let mut files = Vec::new();
    for (i, entry) in dir.read_dir()?.enumerate() {
        if i >= ENTRY_LIMIT {
            return Err(io::Error::other("over 512 directory entries"));
        }
        let entry = entry?;
        if entry.file_type()?.is_file()
            && let Ok(name) = entry.file_name().into_string()
        {
            files.push(name);
        }
    }
    Ok((files, move |name: &str| File::open(dir.join(name))))
}
