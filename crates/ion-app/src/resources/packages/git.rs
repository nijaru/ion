//! Explicit Git acquisition into a disposable, bare object store. Only the
//! selected commit's resource blobs cross into the package publisher.

use std::{
    collections::BTreeMap,
    env,
    ffi::{OsStr, OsString},
    fs,
    os::unix::{ffi::OsStrExt, fs::DirBuilderExt},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use rustix::process::{Pid, Resource, getrlimit};
use tokio::{io::AsyncReadExt, process::Command, time::Instant};
use tokio_util::sync::CancellationToken;
use url::Url;
use uuid::Uuid;

use super::{
    super::{MAX_RESOURCE_BYTES, valid_name},
    MAX_PACKAGE_BYTES, MAX_PACKAGE_FILES, PackageFiles,
};
use crate::{
    local_tools::command::{kill_child, observe_exit},
    preparation::Preparation,
};

const DEADLINE: Duration = Duration::from_secs(60);
const METADATA_LIMIT: usize = 32 * 1024;
const MAX_SOURCE_BYTES: usize = 8 * 1024;
// A shallow fetch can still contain a huge tip tree. Keep incoming objects
// packed and cap each on-disk file, including the incoming pack and index.
// This isn't a filesystem quota or a cap on Git's memory use.
const MAX_DISK_FILE_BYTES: u64 = 64 * 1024 * 1024;
const PACKAGE_REF: &str = "refs/heads/ion-package";

#[derive(Debug)]
pub(super) struct Acquired {
    pub(super) files: PackageFiles,
    /// Short branch name (without `refs/heads/`). Persist this on install.
    pub(super) branch: String,
    pub(super) commit: String,
}

/// Request stop via `stop` and await the result to observe joined cleanup.
/// Dropping the await requests stop but leaves cleanup with the retained task.
pub(super) async fn acquire(
    url: &str,
    previous_branch: Option<&str>,
    stop: CancellationToken,
) -> Result<Acquired> {
    let source = Source::parse(url)?;
    ensure!(
        previous_branch.is_none_or(valid_branch),
        "invalid installed Git package branch"
    );
    let previous_branch = previous_branch.map(str::to_owned);
    let deadline = Instant::now() + DEADLINE;
    let mut work = Preparation::start(stop.child_token(), move |stop| async move {
        active(&stop, deadline)?;
        let scratch = tokio::task::spawn_blocking(Scratch::new).await??;
        let result = match Git::new(scratch.path(), &source, &stop, deadline) {
            Ok(git) => git.acquire(previous_branch.as_deref()).await,
            Err(error) => Err(error),
        };
        tokio::task::spawn_blocking(move || scratch.clean()).await??;
        active(&stop, deadline)?;
        result
    });
    work.join().await
}

struct Source {
    url: String,
    protocol: &'static str,
}

impl Source {
    fn parse(input: &str) -> Result<Self> {
        ensure!(
            input.len() <= MAX_SOURCE_BYTES
                && !input.chars().any(char::is_control)
                && !input.contains(['?', '#']),
            "invalid Git package source"
        );
        if Path::new(input).is_absolute() {
            let url = Url::from_file_path(input)
                .map_err(|()| anyhow!("invalid absolute Git package path"))?;
            // Use Git's non-local fetch path, never run client commands in
            // the source. upload-pack reads source config, but only honors
            // packObjectsHook from protected config; lazy fetching is off.
            // This relies on patched Git's upload-pack safety, not an OS
            // sandbox. '/.' also prevents resolving a sibling '/source.git'.
            let path_url = url.as_str().strip_suffix('/').unwrap_or(url.as_str());
            return Ok(Self {
                url: format!("{path_url}/."),
                protocol: "file",
            });
        }
        let authority = input
            .strip_prefix("https://")
            .and_then(|rest| rest.split_once('/').map(|(authority, _)| authority))
            .filter(|authority| !authority.is_empty() && !authority.contains('@'));
        ensure!(
            authority.is_some() && !input.contains('\\') && input.trim() == input,
            "Git package source must be a credential-free HTTPS URL or an absolute path"
        );
        let url = Url::parse(input).map_err(|_| anyhow!("invalid Git package HTTPS URL"))?;
        ensure!(
            url.host().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.path() != "/",
            "invalid Git package HTTPS URL"
        );
        Ok(Self {
            url: url.into(),
            protocol: "https",
        })
    }
}

pub(super) fn valid_branch(branch: &str) -> bool {
    // Git ref-format rules for a UTF-8 suffix of refs/heads/, without
    // revision aliases, wildcard refspecs or option syntax.
    branch.len() <= 1024
        && !branch.starts_with('-')
        && !branch.ends_with('.')
        && !branch.contains("..")
        && !branch.contains("@{")
        && !branch.chars().any(char::is_control)
        && !branch
            .bytes()
            .any(|b| b <= b' ' || b == 0x7f || b"~^:?*[\\".contains(&b))
        && branch
            .split('/')
            .all(|part| !part.is_empty() && !part.starts_with('.') && !part.ends_with(".lock"))
}

pub(super) fn valid_commit(oid: &str) -> bool {
    matches!(oid.len(), 40 | 64)
        && oid
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

struct Scratch(Option<PathBuf>);

impl Scratch {
    fn new() -> Result<Self> {
        let path =
            std::path::absolute(env::temp_dir())?.join(format!("ion-package-{}", Uuid::new_v4()));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .context("cannot create temporary Git package directory")?;
        Ok(Self(Some(path)))
    }

    fn path(&self) -> &Path {
        self.0
            .as_deref()
            .expect("scratch directory not yet cleaned")
    }

    fn clean(mut self) -> Result<()> {
        fs::remove_dir_all(self.0.take().expect("scratch directory not yet cleaned"))
            .context("cannot clean up temporary Git package directory")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = fs::remove_dir_all(path);
        }
    }
}

struct Git<'a> {
    cwd: &'a Path,
    source: &'a Source,
    stop: &'a CancellationToken,
    deadline: Instant,
    path: OsString,
    file_limit: String,
}

impl<'a> Git<'a> {
    fn new(
        cwd: &'a Path,
        source: &'a Source,
        stop: &'a CancellationToken,
        deadline: Instant,
    ) -> Result<Self> {
        let path = env::var_os("PATH").context("no operator PATH for Git")?;
        let path = env::join_paths(env::split_paths(&path).filter(|dir| dir.is_absolute()))?;
        ensure!(
            !path.is_empty(),
            "no absolute operator PATH entries for Git"
        );
        let file_limit = getrlimit(Resource::Fsize)
            .current
            .unwrap_or(MAX_DISK_FILE_BYTES)
            .min(MAX_DISK_FILE_BYTES);
        Ok(Self {
            cwd,
            source,
            stop,
            deadline,
            path,
            // Supported /bin/sh implementations use 512-byte or 1-KiB
            // blocks. Round down conservatively without raising an inherited
            // limit. The fixed script never interprets a Git argument as code.
            file_limit: (file_limit / 1024).to_string(),
        })
    }

    async fn run(&self, operation: &str, args: &[&str], limit: usize) -> Result<Vec<u8>> {
        let mut command = Command::new("/bin/sh");
        command
            .current_dir(self.cwd)
            .env_clear()
            .env("PATH", &self.path)
            .env("HOME", self.cwd)
            .env("XDG_CONFIG_HOME", self.cwd)
            .env("LC_ALL", "C")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_ALLOW_PROTOCOL", self.source.protocol)
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ASKPASS", "/usr/bin/false")
            .args([
                "-c",
                "ulimit -f \"$1\" && shift && exec git \"$@\"",
                "ion-package-git",
                &self.file_limit,
                "--git-dir=repo",
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "credential.helper=",
                "-c",
                "credential.interactive=false",
                "-c",
                "http.emptyAuth=false",
                "-c",
                "http.proactiveAuth=none",
                "-c",
                "http.followRedirects=false",
                "-c",
                "http.sslVerify=true",
                "-c",
                "fetch.fsckObjects=true",
                "-c",
                "fetch.unpackLimit=1",
            ])
            .args(args);
        capture(command, operation, limit, self.deadline, self.stop).await
    }

    async fn acquire(&self, previous_branch: Option<&str>) -> Result<Acquired> {
        let target = previous_branch.map(|branch| format!("refs/heads/{branch}"));
        let wanted = target.as_deref().unwrap_or("HEAD");
        let output = self
            .run(
                "find package branch",
                &[
                    "ls-remote",
                    "--exit-code",
                    "--symref",
                    "--",
                    &self.source.url,
                    wanted,
                ],
                METADATA_LIMIT,
            )
            .await?;
        let (branch, commit) = advertised_tip(&output, wanted, previous_branch)?;
        let format = if commit.len() == 40 {
            "--object-format=sha1"
        } else {
            "--object-format=sha256"
        };
        self.run(
            "initialize object store",
            &["init", "--bare", "--quiet", "--template=", format],
            0,
        )
        .await?;
        // Fetch the exact advertised OID, not a name Git could DWIM to a tag
        // (even `refs/heads/foo` can match `refs/tags/refs/heads/foo`). If it
        // can't be fetched, don't re-resolve the name or try a different ref.
        let refspec = format!("{commit}:{PACKAGE_REF}");
        self.run(
            "fetch package commit",
            &[
                "fetch",
                "--quiet",
                "--keep",
                "--no-tags",
                "--depth=1",
                "--no-recurse-submodules",
                "--no-auto-maintenance",
                "--",
                &self.source.url,
                &refspec,
            ],
            0,
        )
        .await?;
        let files = self.resources(commit).await?;
        Ok(Acquired {
            files,
            branch: branch.to_owned(),
            commit: commit.to_owned(),
        })
    }

    async fn tree(&self, oid: &str, paths: &[&str]) -> Result<Vec<u8>> {
        let mut args = vec!["ls-tree", "-z", "--full-tree", oid, "--"];
        args.extend_from_slice(paths);
        self.run("read package tree", &args, METADATA_LIMIT).await
    }

    async fn resources(&self, commit: &str) -> Result<PackageFiles> {
        let mut selected = BTreeMap::new();
        let roots = self.tree(commit, &["skills", "prompts"]).await?;
        for root in entries(&roots) {
            let root = root?;
            ensure!(
                root.mode == "040000",
                "Git package resource root is not a tree"
            );
            let kind = Path::new(root.name);
            ensure!(
                kind == Path::new("skills") || kind == Path::new("prompts"),
                "invalid Git package resource root"
            );
            let skills = kind == Path::new("skills");
            let tree = self.tree(root.oid, &[]).await?;
            for (i, entry) in entries(&tree).enumerate() {
                ensure!(
                    i < MAX_PACKAGE_FILES,
                    "too many entries in Git package resource tree"
                );
                let entry = entry?;
                let mut path = kind.join(entry.name);
                let skill_tree;
                let file = if path.extension().is_some_and(|ext| ext == "md") {
                    ensure!(
                        !skills || entry.name != "SKILL.md",
                        "put SKILL.md in a named skill directory"
                    );
                    entry
                } else if skills {
                    ensure!(
                        entry.name.to_str().is_some_and(valid_name),
                        "invalid Git package skill directory name"
                    );
                    ensure!(
                        entry.mode == "040000",
                        "Git package skill directory is not a tree"
                    );
                    skill_tree = self.tree(entry.oid, &["SKILL.md"]).await?;
                    let mut matches = entries(&skill_tree);
                    let file = matches
                        .next()
                        .context("Git package skill has no SKILL.md")??;
                    ensure!(
                        file.name == "SKILL.md" && matches.next().is_none(),
                        "invalid Git package skill tree"
                    );
                    path.push("SKILL.md");
                    file
                } else {
                    continue;
                };
                ensure!(
                    matches!(file.mode, "100644" | "100755"),
                    "Git package Markdown resource is not a regular file"
                );
                ensure!(
                    path.to_str()
                        .is_some_and(|s| !s.chars().any(char::is_control)),
                    "invalid Git package resource path"
                );
                ensure!(
                    selected.len() < MAX_PACKAGE_FILES,
                    "too many Git package resources"
                );
                ensure!(
                    selected.insert(path, file.oid.to_owned()).is_none(),
                    "duplicate Git package resource path"
                );
            }
        }
        ensure!(
            !selected.is_empty(),
            "bundle has no skills or prompt templates"
        );
        let mut files = BTreeMap::new();
        let mut size = 0;
        for (path, oid) in selected {
            let limit = MAX_RESOURCE_BYTES.min(MAX_PACKAGE_BYTES - size);
            let bytes = self
                .run("read package blob", &["cat-file", "blob", &oid], limit)
                .await?;
            size += bytes.len();
            files.insert(path, bytes);
        }
        Ok(files)
    }
}

fn advertised_tip<'a>(
    output: &'a [u8],
    wanted: &str,
    previous: Option<&'a str>,
) -> Result<(&'a str, &'a str)> {
    let output = std::str::from_utf8(output).context("invalid Git package ref advertisement")?;
    let mut default = None;
    let mut commit = None;
    for line in output.lines() {
        let (value, reference) = line
            .split_once('\t')
            .context("invalid Git package ref advertisement")?;
        if reference != wanted {
            continue;
        }
        if let Some(target) = value.strip_prefix("ref: ") {
            let branch = target
                .strip_prefix("refs/heads/")
                .filter(|name| valid_branch(name));
            if previous.is_none() {
                ensure!(
                    default.is_none() && branch.is_some(),
                    "invalid Git package default branch"
                );
                default = branch;
            } else {
                // Don't follow a persisted branch if it became a symbolic alias.
                bail!("installed Git package branch is now a symbolic ref");
            }
        } else {
            ensure!(
                commit.is_none() && valid_commit(value),
                "invalid Git package commit advertisement"
            );
            commit = Some(value);
        }
    }
    Ok((
        previous
            .or(default)
            .context("Git package has no symbolic default branch")?,
        commit.context("Git package branch is missing or has no commit")?,
    ))
}

struct TreeEntry<'a> {
    mode: &'a str,
    oid: &'a str,
    name: &'a OsStr,
}

fn entries(bytes: &[u8]) -> impl Iterator<Item = Result<TreeEntry<'_>>> {
    bytes.split_inclusive(|&b| b == 0).map(|record| {
        let record = record
            .strip_suffix(b"\0")
            .context("invalid Git tree record")?;
        let tab = record
            .iter()
            .position(|&b| b == b'\t')
            .context("invalid Git tree record")?;
        let name = &record[tab + 1..];
        ensure!(
            !name.is_empty() && !name.contains(&b'/') && !matches!(name, b"." | b".."),
            "invalid Git tree entry name"
        );
        let header = std::str::from_utf8(&record[..tab]).context("invalid Git tree header")?;
        let (mode, rest) = header.split_once(' ').context("invalid Git tree header")?;
        let (kind, oid) = rest.split_once(' ').context("invalid Git tree header")?;
        ensure!(
            valid_commit(oid)
                && matches!(
                    (mode, kind),
                    ("040000", "tree")
                        | ("100644" | "100755" | "120000", "blob")
                        | ("160000", "commit")
                ),
            "invalid Git tree entry type"
        );
        Ok(TreeEntry {
            mode,
            oid,
            name: OsStr::from_bytes(name),
        })
    })
}

fn active(stop: &CancellationToken, deadline: Instant) -> Result<()> {
    ensure!(!stop.is_cancelled(), "Git package acquisition cancelled");
    ensure!(
        Instant::now() < deadline,
        "Git package acquisition timed out"
    );
    Ok(())
}

async fn capture(
    mut command: Command,
    operation: &str,
    limit: usize,
    deadline: Instant,
    stop: &CancellationToken,
) -> Result<Vec<u8>> {
    active(stop, deadline)?;
    let mut exits = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child())
        .context("cannot observe Git package helper exit")?;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        // Git diagnostics may include untrusted URLs and other remote text.
        .stderr(Stdio::null())
        .process_group(0)
        .kill_on_drop(true);
    let mut child = command.spawn().context("cannot start Git package helper")?;
    let pid = child
        .id()
        .and_then(|pid| i32::try_from(pid).ok())
        .and_then(Pid::from_raw)
        .expect("spawned unreaped Git helper has a positive Unix pid");
    let stdout = child.stdout.take().expect("Git helper stdout is piped");
    let read = async {
        let mut bytes = Vec::new();
        stdout
            .take((limit + 1) as u64)
            .read_to_end(&mut bytes)
            .await?;
        ensure!(
            bytes.len() <= limit,
            "Git package output exceeds byte limit"
        );
        Ok::<_, anyhow::Error>(bytes)
    };
    let exchange = async {
        let exit = async { Ok::<_, anyhow::Error>(observe_exit(pid, &mut exits).await?) };
        let (bytes, success) = tokio::try_join!(read, exit)?;
        ensure!(success, "Git could not {operation}");
        Ok(bytes)
    };
    let result = tokio::select! {
        biased;
        () = stop.cancelled() => Err(anyhow!("Git package acquisition cancelled")),
        () = tokio::time::sleep_until(deadline) => Err(anyhow!("Git package acquisition timed out")),
        result = exchange => result,
    };
    // Observe with WNOWAIT until the owned group is stopped. Reap the root
    // only after signalling the group; never signal a recycled group ID.
    kill_child(&mut child, Some(pid))
        .await
        .context("cannot join Git package helper")?;
    active(stop, deadline)?;
    result
}

#[cfg(test)]
mod tests;
