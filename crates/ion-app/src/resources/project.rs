//! Invocation-local consent for declarative resources in one checkout.
use std::{
    fs::{self, File},
    io,
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result};
use rustix::fs::{Mode, OFlags, open, openat};
use serde::Deserialize;
use serde_json::value::RawValue;

use crate::{config_file::project_root, file_io::read_bounded_file};

const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const MAX_SETTINGS_BYTES: usize = 64 * 1024;

/// Approval for project prompt resources, not for executing any project code.
#[derive(Debug, Clone)]
pub struct ProjectResourceApproval {
    root: PathBuf,
    directory: Arc<File>,
}

impl ProjectResourceApproval {
    /// Capture the launch checkout. A later workspace change cannot move the grant.
    pub fn new(cwd: &Path) -> Result<Self> {
        let root = project_root(cwd)?;
        let directory = open(&root, DIRECTORY, Mode::empty())
            .with_context(|| format!("cannot open project resource root {}", root.display()))?;
        Ok(Self {
            root,
            directory: Arc::new(directory.into()),
        })
    }

    pub(super) fn applies_to(&self, cwd: &Path) -> Result<bool> {
        if project_root(cwd)? != self.root {
            return Ok(false);
        }
        let current = fs::symlink_metadata(&self.root)?;
        let approved = self.directory.metadata()?;
        Ok(current.is_dir() && current.dev() == approved.dev() && current.ino() == approved.ino())
    }

    pub(super) fn directories<'a>(&'a self, cwd: &'a Path) -> impl Iterator<Item = &'a Path> {
        cwd.ancestors()
            .take_while(|dir| dir.starts_with(&self.root))
    }

    pub(super) fn config_dir(&self) -> PathBuf {
        self.root.join(".ion")
    }

    pub(super) fn resolve(&self, path: &Path) -> io::Result<PathBuf> {
        let physical = path.canonicalize()?;
        if !physical.starts_with(&self.root)
            || physical
                .ancestors()
                .take_while(|path| *path != self.root)
                .any(|path| path.join(".git").exists())
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "resource resolves outside the approved checkout",
            ));
        }
        Ok(physical)
    }

    pub(super) fn read(&self, path: &Path, limit: usize) -> io::Result<Vec<u8>> {
        let physical = self.resolve(path)?;
        let relative = physical
            .strip_prefix(&self.root)
            .map_err(io::Error::other)?;
        let mut components = relative.components().peekable();
        // Follow checked in-tree aliases, but never allow a later path swap to
        // redirect this open through a symlink. Anchor all opens at the grant.
        let mut directory = self.directory.try_clone()?;
        while let Some(Component::Normal(component)) = components.next() {
            if components.peek().is_none() {
                let file = openat(
                    &directory,
                    component,
                    OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                )?;
                return read_bounded_file(file.into(), limit);
            }
            directory = openat(&directory, component, DIRECTORY, Mode::empty())?.into();
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a resource file",
        ))
    }

    pub(super) fn settings(&self, skills: bool, prompts: bool) -> Result<ProjectResourcePaths> {
        let directory = self.config_dir();
        let path = directory.join("settings.json");
        let bytes = match self.read(&path, MAX_SETTINGS_BYTES) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(ProjectResourcePaths::default());
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("cannot read project resource settings {}", path.display())
                });
            }
        };
        // Inspect only enabled resource fields. Operator settings and project
        // executable options never enter this decoding path.
        #[derive(Deserialize)]
        struct Fields<'a> {
            #[serde(borrow)]
            skills: Option<&'a RawValue>,
            #[serde(borrow)]
            prompts: Option<&'a RawValue>,
        }
        let settings: Fields<'_> = serde_json::from_slice(&bytes)
            .with_context(|| format!("invalid project resource settings {}", path.display()))?;
        let paths = |values: Option<&RawValue>, name: &str| -> Result<Vec<PathBuf>> {
            let Some(values) = values else {
                return Ok(Vec::new());
            };
            let paths: Vec<PathBuf> = serde_json::from_str(values.get())
                .with_context(|| format!("invalid {name} paths in {}", path.display()))?;
            paths
                .into_iter()
                .map(|relative| {
                    anyhow::ensure!(
                        !relative.as_os_str().is_empty() && relative.is_relative(),
                        "resource paths in {} must be nonempty and relative",
                        path.display()
                    );
                    Ok(directory.join(relative))
                })
                .collect()
        };
        Ok(ProjectResourcePaths {
            skills: paths(settings.skills.filter(|_| skills), "skills")?,
            prompts: paths(settings.prompts.filter(|_| prompts), "prompts")?,
        })
    }
}

#[derive(Default)]
pub(super) struct ProjectResourcePaths {
    pub(super) skills: Vec<PathBuf>,
    pub(super) prompts: Vec<PathBuf>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ResourceSelection, Resources};

    #[test]
    fn approval_does_not_cross_checkout_or_follow_skill_replacement_outside() -> Result<()> {
        let base =
            std::env::temp_dir().join(format!("ion-resource-grant-{}", uuid::Uuid::now_v7()));
        let checkout = base.join("checkout");
        let nested = checkout.join("nested");
        let skill = checkout.join(".ion/skills/review/SKILL.md");
        for dir in [
            checkout.join(".git"),
            nested.join(".git"),
            skill.parent().unwrap().to_owned(),
        ] {
            fs::create_dir_all(dir)?;
        }
        let body = "---\nname: review\ndescription: Review this checkout\n---\n";
        fs::write(&skill, format!("{body}APPROVED_SKILL"))?;
        fs::create_dir_all(nested.join(".ion"))?;
        fs::write(nested.join(".ion/SYSTEM.md"), "NESTED_REPLACEMENT")?;
        fs::write(
            checkout.join(".ion/settings.json"),
            r#"{"skills":"not a path list","prompts":["../nested/.ion/SYSTEM.md"]}"#,
        )?;
        let approval = ProjectResourceApproval::new(&checkout)?;
        assert!(approval.settings(true, false).is_err());
        let settings = approval.settings(false, true)?;
        assert!(settings.skills.is_empty());
        let nested_prompt = approval.read(&settings.prompts[0], 4096).unwrap_err();
        assert_eq!(nested_prompt.kind(), io::ErrorKind::PermissionDenied);
        fs::remove_file(checkout.join(".ion/settings.json"))?;
        let selection = ResourceSelection {
            project: Some(approval),
            ..ResourceSelection::default()
        };
        let config = base.join("config");
        let resources = Resources::load_selected(&checkout, &config, None, &selection)?;
        assert!(
            resources
                .expand_command("/skill:review", 4096)
                .unwrap()?
                .contains("APPROVED_SKILL")
        );
        let switched = Resources::load_selected(&nested, &config, None, &selection)?;
        assert_eq!(switched.skills().count(), 0);
        assert!(!switched.instructions().contains("NESTED_REPLACEMENT"));

        let outside = base.join("outside.md");
        fs::write(&outside, format!("{body}OUTSIDE_SKILL"))?;
        fs::remove_file(&skill)?;
        std::os::unix::fs::symlink(outside, skill)?;
        let error = resources
            .expand_command("/skill:review", 4096)
            .unwrap()
            .unwrap_err();
        assert!(format!("{error:#}").contains("outside the approved checkout"));
        assert!(!format!("{error:#}").contains("OUTSIDE_SKILL"));
        fs::remove_dir_all(base)?;
        Ok(())
    }
}
