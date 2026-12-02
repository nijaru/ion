//! Explicit operator publication of Markdown resources. Binding loads never
//! acquire a source or grant executable trust.
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::ErrorKind,
    os::unix::{ffi::OsStrExt, fs::DirBuilderExt},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use rustix::fs::{Dir, FlockOperation, Mode, OFlags, flock, open, openat};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

mod git;
#[cfg(test)]
mod tests;

use super::{MAX_RESOURCE_BYTES, skills, templates, valid_name};
use crate::{
    config_file::{self, Visibility::Private},
    file_io::{read_bounded, read_bounded_file},
};

const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const FILE: OFlags = OFlags::RDONLY
    .union(OFlags::NONBLOCK)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const MAX_PACKAGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_PACKAGE_FILES: usize = 64;
const MAX_INSTALLED_FILES: usize = 256;
const MAX_PACKAGES: usize = 48;
const MAX_SNAPSHOTS: usize = 64;
const MAX_INDEX_BYTES: usize = 256 * 1024;

/// Installs and selects operator-owned resource snapshots under the Ion home.
pub struct ResourcePackages {
    root: PathBuf,
}

/// One selected package, including the source key accepted by update/remove.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourcePackage {
    source: Origin,
    snapshot: Uuid,
    digest: String,
    skills: BTreeSet<String>,
    prompts: BTreeSet<String>,
}

impl ResourcePackage {
    pub fn source(&self) -> Cow<'_, str> {
        self.source.key()
    }

    pub fn digest(&self) -> &str {
        &self.digest
    }

    pub fn commit(&self) -> Option<&str> {
        match &self.source {
            Origin::Directory(_) => None,
            Origin::Git(git) => Some(&git.commit),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
enum Origin {
    Directory(PathBuf),
    Git(GitOrigin),
}

impl Origin {
    fn key(&self) -> Cow<'_, str> {
        match self {
            Self::Directory(path) => path.to_string_lossy(),
            Self::Git(git) => Cow::Owned(format!("git:{}", git.remote)),
        }
    }

    fn is_directory(&self, candidate: &Path) -> bool {
        matches!(self, Self::Directory(path) if path == candidate)
    }

    fn validate(&self) -> Result<()> {
        match self {
            Self::Directory(path) => ensure!(
                path.is_absolute() && path.to_str().is_some(),
                "invalid package source directory"
            ),
            Self::Git(git) => {
                ensure!(
                    !git.remote.is_empty() && git::valid_branch(&git.branch),
                    "invalid Git package source"
                );
                ensure!(git::valid_commit(&git.commit), "invalid Git package commit");
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct GitOrigin {
    remote: String,
    branch: String,
    commit: String,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Index {
    packages: Vec<ResourcePackage>,
}

impl Index {
    fn validate(&self) -> Result<()> {
        ensure!(
            self.packages.len() <= MAX_PACKAGES,
            "too many installed packages"
        );
        let mut sources = BTreeSet::new();
        let mut snapshots = BTreeSet::new();
        let mut skills = BTreeSet::new();
        let mut prompts = BTreeSet::new();
        for entry in &self.packages {
            entry.source.validate()?;
            ensure!(
                sources.insert(entry.source.key()),
                "duplicate package source"
            );
            ensure!(
                snapshots.insert(entry.snapshot),
                "duplicate package snapshot"
            );
            ensure!(
                entry.digest.len() == 64 && entry.digest.bytes().all(|b| b.is_ascii_hexdigit()),
                "invalid package digest"
            );
            for skill in &entry.skills {
                ensure!(
                    valid_name(skill) && skills.insert(skill),
                    "duplicate or invalid package skill {skill}"
                );
            }
            for prompt in &entry.prompts {
                ensure!(
                    valid_name(prompt) && prompts.insert(prompt),
                    "duplicate or invalid package prompt {prompt}"
                );
            }
            let files = entry.skills.len() + entry.prompts.len();
            ensure!(
                (1..=MAX_PACKAGE_FILES).contains(&files),
                "invalid package file count"
            );
        }
        ensure!(
            skills.len() + prompts.len() <= MAX_INSTALLED_FILES,
            "too many installed package resources"
        );
        Ok(())
    }
}

type PackageFiles = BTreeMap<PathBuf, Vec<u8>>;

#[derive(Default)]
pub(super) struct InstalledPackages {
    pub(super) skills: Vec<PathBuf>,
    pub(super) prompts: Vec<PathBuf>,
    // Prevent removal of revision-specific skill paths while a binding uses them.
    pub(super) leases: Vec<File>,
}

impl ResourcePackages {
    pub fn new(config_root: &Path) -> Self {
        Self {
            root: config_root.join("packages"),
        }
    }

    fn index_path(&self) -> PathBuf {
        self.root.join("index.json")
    }

    fn snapshots(&self) -> PathBuf {
        self.root.join("snapshots")
    }

    fn read_index(&self) -> Result<Index> {
        let path = self.index_path();
        let bytes = match read_bounded(&path, MAX_INDEX_BYTES) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Index::default()),
            Err(error) => {
                return Err(error).with_context(|| format!("cannot read {}", path.display()));
            }
        };
        let index: Index = serde_json::from_slice(&bytes)
            .with_context(|| format!("invalid {}", path.display()))?;
        index.validate()?;
        Ok(index)
    }

    fn lock(&self) -> Result<File> {
        config_file::lock(&self.root.join("index.lock"), Private)
    }

    fn publish(&self, index: &Index) -> Result<()> {
        index.validate()?;
        let bytes = serde_json::to_vec_pretty(index)?;
        ensure!(
            bytes.len() <= MAX_INDEX_BYTES,
            "package index exceeds its size limit"
        );
        config_file::write(&self.index_path(), &bytes, Private)
            .context("cannot confirm package selection; check `ion list` before retrying")
    }

    /// Read the selected source keys without fetching or changing anything.
    pub fn list(&self) -> Result<Vec<ResourcePackage>> {
        Ok(self.read_index()?.packages)
    }

    /// Snapshot and publish an operator-selected directory or explicit Git source.
    pub async fn install(
        &self,
        cwd: &Path,
        source: &str,
        stop: CancellationToken,
    ) -> Result<ResourcePackage> {
        ensure!(!source.is_empty(), "package source is empty");
        ensure!(!stop.is_cancelled(), "package acquisition cancelled");
        let (origin, files) = if let Some(remote) = source.strip_prefix("git:") {
            acquire_git(remote, None, stop.clone()).await?
        } else {
            let path = cwd.join(source);
            let path = path
                .canonicalize()
                .with_context(|| format!("cannot resolve package source {}", path.display()))?;
            acquire_directory(path)?
        };
        self.select(origin, files, None, &stop)
    }

    /// Validate a new snapshot before replacing the selected version.
    pub async fn update(
        &self,
        cwd: &Path,
        source: &str,
        stop: CancellationToken,
    ) -> Result<ResourcePackage> {
        ensure!(!stop.is_cancelled(), "package acquisition cancelled");
        let previous = self.entry(cwd, source)?;
        let (origin, files) = match previous.source {
            Origin::Directory(path) => acquire_directory(path)?,
            Origin::Git(git) => acquire_git(&git.remote, Some(&git.branch), stop.clone()).await?,
        };
        self.select(origin, files, Some(previous.snapshot), &stop)
    }

    /// Disable this bundle without contacting its source.
    pub fn remove(&self, cwd: &Path, source: &str) -> Result<ResourcePackage> {
        let entry = self.entry(cwd, source)?;
        let _guard = self.lock()?;
        let mut index = self.read_index()?;
        let position = index
            .packages
            .iter()
            .position(|existing| existing.snapshot == entry.snapshot)
            .context("package selection changed; check `ion list`")?;
        index.packages.remove(position);
        self.publish(&index)?;
        self.reap(&index);
        Ok(entry)
    }

    fn entry(&self, cwd: &Path, source: &str) -> Result<ResourcePackage> {
        let mut entries = self.list()?;
        let missing = || format!("no installed package matches {source}; see `ion list`");
        if source.starts_with("git:") {
            return entries
                .into_iter()
                .find(|entry| entry.source.key() == source)
                .with_context(missing);
        }
        let path = cwd.join(source);
        let absolute = std::path::absolute(&path)?;
        let named = path
            .parent()
            .zip(path.file_name())
            .and_then(|(parent, name)| parent.canonicalize().ok().map(|parent| parent.join(name)));
        for key in [Some(absolute), named].into_iter().flatten() {
            if let Some(index) = entries
                .iter()
                .position(|entry| entry.source.is_directory(&key))
            {
                return Ok(entries.swap_remove(index));
            }
        }
        let canonical = path.canonicalize().ok();
        entries
            .into_iter()
            .find(|entry| {
                canonical
                    .as_ref()
                    .is_some_and(|path| entry.source.is_directory(path))
            })
            .with_context(missing)
    }

    fn select(
        &self,
        source: Origin,
        files: PackageFiles,
        previous: Option<Uuid>,
        stop: &CancellationToken,
    ) -> Result<ResourcePackage> {
        validate_files(&files)?;
        let digest = digest(&files);
        let _guard = self.lock()?;
        ensure!(!stop.is_cancelled(), "package publication cancelled");
        let mut index = self.read_index()?;
        // A previous process may have renamed the index but failed to sync
        // its parent. Confirm this selection before reaping older snapshots.
        File::open(&self.root)?
            .sync_all()
            .context("cannot confirm current package selection")?;
        let position = index
            .packages
            .iter()
            .position(|entry| entry.source.key() == source.key());
        match (position, previous) {
            (Some(position), Some(expected)) if index.packages[position].snapshot == expected => {
                let current = &index.packages[position];
                if current.source == source
                    && current.digest == digest
                    && self.pin_snapshot(current).is_ok()
                {
                    self.reap(&index);
                    return Ok(current.clone());
                }
            }
            (None, None) => {}
            (Some(_), None) => anyhow::bail!("package is already installed; use `ion update`"),
            _ => anyhow::bail!("package selection changed; check `ion list`"),
        }
        self.reap(&index);
        let snapshots = self.snapshots();
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&snapshots)?;
        ensure!(
            fs::read_dir(&snapshots)?.take(MAX_SNAPSHOTS).count() < MAX_SNAPSHOTS,
            "package snapshot limit reached; close old Ion sessions and retry"
        );
        let snapshot = Uuid::now_v7();
        let dir = snapshots.join(snapshot.to_string());
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
        let prepared = (|| {
            let mut entry = ResourcePackage {
                source,
                snapshot,
                digest,
                skills: BTreeSet::new(),
                prompts: BTreeSet::new(),
            };
            for (relative, bytes) in files {
                let path = dir.join(&relative);
                config_file::write(&path, &bytes, Private)?;
                if relative.starts_with("skills") {
                    let skill = skills::load(&path, None)
                        .with_context(|| format!("invalid {}", relative.display()))?;
                    ensure!(entry.skills.insert(skill.name), "duplicate package skill");
                } else {
                    let prompt = templates::load_template(&path, None)
                        .with_context(|| format!("invalid {}", relative.display()))?;
                    ensure!(
                        entry.prompts.insert(prompt.name),
                        "duplicate package prompt"
                    );
                }
            }
            for kind in ["skills", "prompts"] {
                match File::open(dir.join(kind)) {
                    Ok(directory) => directory.sync_all()?,
                    Err(error) if error.kind() == ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
            config_file::write(&dir.join(".lease"), b"", Private)?;
            File::open(&snapshots)?.sync_all()?;
            match position {
                Some(i) => index.packages[i] = entry.clone(),
                None => index.packages.push(entry.clone()),
            }
            index.validate()?;
            ensure!(!stop.is_cancelled(), "package publication cancelled");
            Ok::<_, anyhow::Error>(entry)
        })();
        let entry = match prepared {
            Ok(entry) => entry,
            Err(error) => {
                let _ = fs::remove_dir_all(&dir);
                return Err(error);
            }
        };
        // An index write may fail after rename. Do not delete a payload that
        // could already be selected; only a later operation can reap it.
        self.publish(&index)?;
        self.reap(&index);
        Ok(entry)
    }

    pub(super) fn installed(&self, skills: bool, prompts: bool) -> Result<InstalledPackages> {
        if !self.index_path().try_exists()? {
            return Ok(InstalledPackages::default());
        }
        let guard = File::from(
            open(self.root.join("index.lock"), FILE, Mode::empty())
                .context("cannot open package index lock; run `ion update` to restore it")?,
        );
        ensure!(guard.metadata()?.is_file(), "invalid package index lock");
        flock(&guard, FlockOperation::LockShared)?;
        let mut installed = InstalledPackages::default();
        for entry in self.read_index()?.packages {
            let skills = skills && !entry.skills.is_empty();
            let prompts = prompts && !entry.prompts.is_empty();
            if !skills && !prompts {
                continue;
            }
            let (dir, lease) = self.pin_snapshot(&entry)?;
            if skills {
                installed.skills.push(dir.join("skills"));
            }
            if prompts {
                installed.prompts.push(dir.join("prompts"));
            }
            installed.leases.push(lease);
        }
        Ok(installed)
    }

    fn pin_snapshot(&self, entry: &ResourcePackage) -> Result<(PathBuf, File)> {
        let dir = self.snapshots().join(entry.snapshot.to_string());
        let lease = File::from(open(dir.join(".lease"), FILE, Mode::empty())?);
        ensure!(lease.metadata()?.is_file(), "invalid package lease");
        flock(&lease, FlockOperation::LockShared)?;
        let files = collect(&dir).with_context(|| {
            format!(
                "cannot read installed package {}; run `ion update` to repair it",
                entry.source.key()
            )
        })?;
        ensure!(
            digest(&files) == entry.digest,
            "installed package {} changed; run `ion update` to repair it",
            entry.source.key()
        );
        Ok((dir, lease))
    }

    // Called only with the index writer lock. Unselected dirs are garbage,
    // never search roots. A live binding can keep one pinned until its next
    // reload or close; the next explicit maintenance pass collects it.
    fn reap(&self, index: &Index) {
        let active: BTreeSet<_> = index.packages.iter().map(|entry| entry.snapshot).collect();
        let Ok(entries) = fs::read_dir(self.snapshots()) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(id) = name.to_str().and_then(|name| Uuid::parse_str(name).ok()) else {
                continue;
            };
            if active.contains(&id) || !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let dir = entry.path();
            let lease = match open(dir.join(".lease"), FILE, Mode::empty()) {
                Ok(lease) => lease,
                Err(rustix::io::Errno::NOENT) => {
                    let _ = fs::remove_dir_all(dir);
                    continue;
                }
                Err(_) => continue,
            };
            if flock(&lease, FlockOperation::NonBlockingLockExclusive).is_ok() {
                let _ = fs::remove_dir_all(dir);
            }
        }
    }
}

fn acquire_directory(path: PathBuf) -> Result<(Origin, PackageFiles)> {
    let files = collect(&path).with_context(|| format!("cannot read bundle {}", path.display()))?;
    Ok((Origin::Directory(path), files))
}

async fn acquire_git(
    remote: &str,
    branch: Option<&str>,
    stop: CancellationToken,
) -> Result<(Origin, PackageFiles)> {
    let acquired = git::acquire(remote, branch, stop).await?;
    let origin = Origin::Git(GitOrigin {
        remote: remote.to_owned(),
        branch: acquired.branch,
        commit: acquired.commit,
    });
    Ok((origin, acquired.files))
}

// Every importer shares the same publication allowlist. In particular a Git
// tree path must not select file locations outside the staged resource roots.
fn validate_files(files: &PackageFiles) -> Result<()> {
    ensure!(
        (1..=MAX_PACKAGE_FILES).contains(&files.len()),
        "invalid package file count"
    );
    let mut size = 0;
    for (path, contents) in files {
        let printable = path
            .to_str()
            .context("package resource path is not UTF-8")?;
        let parts: Vec<_> = printable.split('/').collect();
        let markdown_name = |name: &str| name.strip_suffix(".md").is_some_and(valid_name);
        ensure!(
            match parts.as_slice() {
                ["skills", name, "SKILL.md"] => valid_name(name),
                ["skills" | "prompts", name] => markdown_name(name),
                _ => false,
            },
            "invalid package resource path {printable}"
        );
        ensure!(
            contents.len() <= MAX_RESOURCE_BYTES,
            "package file exceeds its byte limit"
        );
        size += contents.len();
    }
    ensure!(size <= MAX_PACKAGE_BYTES, "package exceeds its byte limit");
    Ok(())
}

fn collect(path: &Path) -> Result<PackageFiles> {
    let root = open(path, DIRECTORY, Mode::empty())?;
    let mut files = BTreeMap::new();
    let mut size = 0;
    for kind in ["skills", "prompts"] {
        let directory = match openat(&root, kind, DIRECTORY, Mode::empty()) {
            Ok(dir) => dir,
            Err(rustix::io::Errno::NOENT) => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("invalid bundle {kind} directory"));
            }
        };
        let entries = Dir::read_from(&directory)?.filter(|entry| {
            !entry
                .as_ref()
                .is_ok_and(|entry| matches!(entry.file_name().to_bytes(), b"." | b".."))
        });
        for (i, entry) in entries.enumerate() {
            ensure!(i < MAX_PACKAGE_FILES, "too many entries in package {kind}");
            let entry = entry?;
            let name = std::ffi::OsStr::from_bytes(entry.file_name().to_bytes());
            let relative = Path::new(kind).join(name);
            let markdown = relative.extension().is_some_and(|ext| ext == "md");
            let (relative, file) = if kind == "skills" && !markdown {
                ensure!(
                    name.to_str().is_some_and(valid_name),
                    "invalid package skill directory"
                );
                let skill = openat(&directory, name, DIRECTORY, Mode::empty())?;
                (
                    relative.join("SKILL.md"),
                    openat(&skill, "SKILL.md", FILE, Mode::empty())?,
                )
            } else {
                if !markdown {
                    continue;
                }
                ensure!(
                    kind != "skills" || name != "SKILL.md",
                    "put SKILL.md in a named skill directory"
                );
                (relative, openat(&directory, name, FILE, Mode::empty())?)
            };
            ensure!(
                files.len() < MAX_PACKAGE_FILES,
                "too many package resources"
            );
            let limit = MAX_RESOURCE_BYTES.min(MAX_PACKAGE_BYTES - size);
            let contents = read_bounded_file(file.into(), limit)
                .with_context(|| format!("cannot import {}", relative.display()))?;
            size += contents.len();
            files.insert(relative, contents);
        }
    }
    ensure!(
        !files.is_empty(),
        "bundle has no skills or prompt templates"
    );
    Ok(files)
}

fn digest(files: &PackageFiles) -> String {
    let mut digest = Sha256::new();
    for (path, bytes) in files {
        let path = path.as_os_str().as_encoded_bytes();
        digest.update((path.len() as u64).to_be_bytes());
        digest.update(path);
        digest.update((bytes.len() as u64).to_be_bytes());
        digest.update(bytes);
    }
    format!("{:x}", digest.finalize())
}
