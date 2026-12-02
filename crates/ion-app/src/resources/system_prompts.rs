//! Operator-selected preamble and addenda, independent of executable project trust.
use std::{
    io,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};

use super::ProjectResourceApproval;

// Leave room for cwd and repository instructions in the shared 128 KiB budget.
const MAX_PROMPT_BYTES: usize = 64 * 1024;

/// Prompt sources for a coding Host. Defaults discover operator files in Ion home.
#[derive(Debug, Clone, Default)]
pub struct SystemPrompts {
    replacement: Option<PromptSource>,
    additions: Vec<PromptSource>,
}

#[derive(Debug, Clone)]
enum PromptSource {
    Literal(String),
    File(PathBuf),
}

#[derive(Default)]
pub(crate) struct LoadedSystemPrompts {
    pub(crate) replacement: Option<String>,
    pub(crate) additions: String,
}

impl SystemPrompts {
    /// Resolve each argument as an existing path relative to the launch directory
    /// or literal text. Once selected, a file stays a file on reload. Explicit
    /// additions replace discovery of APPEND_SYSTEM.md, in argument order.
    pub fn resolve(
        launch_cwd: &Path,
        replacement: Option<String>,
        additions: Vec<String>,
    ) -> Result<Self> {
        let launch_cwd = launch_cwd
            .canonicalize()
            .context("cannot resolve system prompt launch directory")?;
        let resolve = |text: String| -> Result<PromptSource> {
            ensure!(
                !text.trim().is_empty(),
                "system prompt argument must not be blank"
            );
            let path = launch_cwd.join(&text);
            match std::fs::symlink_metadata(&path) {
                Ok(_) => Ok(PromptSource::File(path)),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) || error.raw_os_error()
                        == Some(rustix::io::Errno::NAMETOOLONG.raw_os_error()) =>
                {
                    Ok(PromptSource::Literal(text))
                }
                Err(error) => Err(error).context("cannot select system prompt source"),
            }
        };
        Ok(Self {
            replacement: replacement.map(resolve).transpose()?,
            additions: additions.into_iter().map(resolve).collect::<Result<_>>()?,
        })
    }

    pub(super) fn load(
        &self,
        config_root: &Path,
        approval: Option<&ProjectResourceApproval>,
    ) -> Result<LoadedSystemPrompts> {
        let mut remaining = MAX_PROMPT_BYTES;
        let replacement = match &self.replacement {
            Some(source) => Some(load_explicit(source, &mut remaining)?),
            None => load_default(config_root, approval, "SYSTEM.md", &mut remaining)?,
        };
        let mut additions = String::new();
        if self.additions.is_empty() {
            additions = load_default(config_root, approval, "APPEND_SYSTEM.md", &mut remaining)?
                .unwrap_or_default();
        } else {
            for source in &self.additions {
                if !additions.is_empty() {
                    consume(2, &mut remaining)?;
                    additions.push_str("\n\n");
                }
                additions.push_str(&load_explicit(source, &mut remaining)?);
            }
        }
        Ok(LoadedSystemPrompts {
            replacement,
            additions,
        })
    }
}

fn consume(bytes: usize, remaining: &mut usize) -> Result<()> {
    ensure!(
        bytes <= *remaining,
        "combined custom system prompts exceed 64 KiB"
    );
    *remaining -= bytes;
    Ok(())
}

fn load_explicit(source: &PromptSource, remaining: &mut usize) -> Result<String> {
    match source {
        PromptSource::Literal(text) => {
            consume(text.len(), remaining)?;
            Ok(text.clone())
        }
        PromptSource::File(path) => {
            read_file(path, remaining, false, None)?.context("missing system prompt file")
        }
    }
}

fn load_default(
    config_root: &Path,
    approval: Option<&ProjectResourceApproval>,
    name: &str,
    remaining: &mut usize,
) -> Result<Option<String>> {
    if let Some(approval) = approval
        && let Some(text) = read_file(
            &approval.config_dir().join(name),
            remaining,
            true,
            Some(approval),
        )?
    {
        return Ok(Some(text));
    }
    read_file(&config_root.join(name), remaining, true, None)
}

fn read_file(
    path: &Path,
    remaining: &mut usize,
    optional: bool,
    approval: Option<&ProjectResourceApproval>,
) -> Result<Option<String>> {
    let read = match approval {
        Some(approval) => approval.read(path, *remaining),
        None => crate::file_io::read_bounded(path, *remaining),
    };
    let bytes =
        match read {
            Ok(bytes) => bytes,
            Err(error) if optional && error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).with_context(|| {
                format!(
                    "cannot read system prompt {} (regular file within remaining 64 KiB budget)",
                    path.display()
                )
            }),
        };
    consume(bytes.len(), remaining)?;
    let text = String::from_utf8(bytes)
        .with_context(|| format!("system prompt {} is not UTF-8", path.display()))?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    ensure!(
        !text.trim().is_empty(),
        "system prompt {} must not be blank",
        path.display()
    );
    Ok(Some(text.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacement_and_addenda_share_one_byte_budget() {
        let selection = SystemPrompts {
            replacement: Some(PromptSource::Literal("z".repeat(MAX_PROMPT_BYTES - 2))),
            additions: vec![
                PromptSource::Literal("a".into()),
                PromptSource::Literal("b".into()),
            ],
        };
        let error = selection.load(Path::new("."), None).err().unwrap();
        assert!(
            error
                .to_string()
                .contains("combined custom system prompts exceed 64 KiB")
        );
    }
}
