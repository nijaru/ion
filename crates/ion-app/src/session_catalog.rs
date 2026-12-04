//! Host-side discovery for local Sessions. Conversation facts stay in SQLite.

use std::{
    fs::{self, DirBuilder},
    io,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    time::SystemTime,
};

use anyhow::{Context, Result, bail, ensure};
use ion_ai::ModelRef;
use ion_core::{Session, SessionError, SessionInputPreview, SessionMetadata};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Clone)]
pub struct SessionCatalog {
    root: PathBuf,
    cwd: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct SessionSummary {
    pub id: uuid::Uuid,
    pub path: PathBuf,
    pub cwd: Option<PathBuf>,
    pub name: Option<String>,
    pub preview: Option<String>,
    pub latest_prompt: Option<String>,
    pub model: Option<ModelRef>,
    pub turns: usize,
    pub updated: SystemTime,
}

/// A passive resume candidate and its picker-lifetime search projection.
#[derive(Debug)]
pub struct SessionBrowseEntry {
    pub summary: SessionSummary,
    /// Lowercase committed conversation text with normalized whitespace.
    pub conversation: String,
}

type RankedPath = (SystemTime, Uuid, PathBuf);

impl SessionCatalog {
    pub fn new(root: PathBuf, cwd: Option<PathBuf>) -> Self {
        Self { root, cwd }
    }

    pub(crate) fn in_workspace(&self, cwd: Option<PathBuf>) -> Self {
        Self::new(self.root.clone(), cwd)
    }

    /// Concrete workspace directory; inspecting it creates no files.
    pub(crate) fn directory(&self) -> PathBuf {
        let key = self.cwd.as_ref().map_or_else(
            || "workspace-free".to_owned(),
            |cwd| format!("{:x}", Sha256::digest(cwd.as_os_str().as_encoded_bytes())),
        );
        self.root.join(key)
    }

    pub(crate) fn cwd(&self) -> Option<&Path> {
        self.cwd.as_deref()
    }

    pub fn new_path(&self) -> Result<PathBuf> {
        let directory = self.directory();
        if !directory.exists() {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&directory)
                .with_context(|| format!("cannot create {}", directory.display()))?;
        }
        for _ in 0..16 {
            let mut bytes = [0u8; 16];
            getrandom::fill(&mut bytes)
                .map_err(|error| anyhow::anyhow!("cannot generate session ID: {error}"))?;
            let id = bytes
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            let path = directory.join(format!("{id}.sqlite"));
            if !path.exists() {
                return Ok(path);
            }
        }
        bail!("could not allocate a unique session ID")
    }

    pub fn list(&self) -> Result<Vec<SessionSummary>> {
        self.scan(&CancellationToken::new())
            .map(|sessions| sessions.expect("an uncancelled scan completes"))
    }

    /// Whether a saved database belongs to this catalog's workspace bucket.
    pub fn is_managed_path(&self, path: &Path) -> bool {
        path.extension().is_some_and(|ext| ext == "sqlite")
            && self.directory().canonicalize().ok().as_deref() == path.parent()
    }

    /// Scan while retaining cancellation as a distinct outcome. Checks occur
    /// between directory entries and journal records; an in-flight filesystem
    /// call or record decode remains uninterruptible.
    pub fn scan(&self, stop: &CancellationToken) -> Result<Option<Vec<SessionSummary>>> {
        let Some(paths) = self.paths_until(Some(stop))? else {
            return Ok(None);
        };
        let mut sessions = Vec::new();
        for path in paths {
            if stop.is_cancelled() {
                return Ok(None);
            }
            match Session::inspect_metadata_until(&path, stop) {
                Ok(metadata) => sessions.extend(self.scoped_summary(path, metadata, false)),
                Err(SessionError::InspectionCancelled) => return Ok(None),
                Err(_) => {} // Damaged and incomplete databases are not discoverable.
            }
        }
        sessions.sort_by(|a, b| (b.updated, b.id, &b.path).cmp(&(a.updated, a.id, &a.path)));
        Ok((!stop.is_cancelled()).then_some(sessions))
    }

    /// Visit each validated resume candidate without opening a writer. The
    /// order prioritizes saved activity from an initial header read, but each
    /// result's summary and search text come from the same validated cut.
    /// All workspaces excludes workspace-free apps and nested managed children.
    /// Discovery does not grant authority to enter any workspace. Returns
    /// `None` on cancellation, including after publishing some candidates.
    pub fn browse(
        &self,
        all_workspaces: bool,
        stop: &CancellationToken,
        mut candidate: impl FnMut(SessionBrowseEntry),
    ) -> Result<Option<()>> {
        let paths = if all_workspaces {
            self.workspace_paths(stop)?
        } else {
            self.paths_until(Some(stop))?
        };
        let Some(paths) = paths.and_then(|paths| self.rank(paths, all_workspaces, Some(stop)))
        else {
            return Ok(None);
        };
        for (_, id, path) in paths {
            if stop.is_cancelled() {
                return Ok(None);
            }
            let mut conversation = String::new();
            let result = Session::inspect_conversation_until(
                &path,
                |text| {
                    for word in text.to_lowercase().split_whitespace() {
                        if !conversation.is_empty() {
                            conversation.push(' ');
                        }
                        conversation.push_str(word);
                    }
                },
                stop,
            );
            let metadata = match result {
                Ok(metadata) if metadata.id == id => metadata,
                Err(SessionError::InspectionCancelled) => return Ok(None),
                _ => continue, // Unreadable, invalid, or replaced after ranking.
            };
            if stop.is_cancelled() {
                return Ok(None);
            }
            if let Some(summary) = self.scoped_summary(path, metadata, all_workspaces) {
                candidate(SessionBrowseEntry {
                    summary,
                    conversation,
                });
            }
        }
        Ok((!stop.is_cancelled()).then_some(()))
    }

    fn workspace_paths(&self, stop: &CancellationToken) -> Result<Option<Vec<PathBuf>>> {
        if stop.is_cancelled() {
            return Ok(None);
        }
        let mut paths = Vec::new();
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Some(paths));
            }
            Err(error) => return Err(error).context("cannot list Session workspaces"),
        };
        let mut entries = entries;
        loop {
            if stop.is_cancelled() {
                return Ok(None);
            }
            let Some(entry) = entries.next() else { break };
            let entry = entry?;
            if stop.is_cancelled() {
                return Ok(None);
            }
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let Some(workspace_paths) = paths_in(&entry.path(), Some(stop))? else {
                return Ok(None);
            };
            paths.extend(workspace_paths);
        }
        Ok(Some(paths))
    }

    fn rank(
        &self,
        paths: Vec<PathBuf>,
        all_workspaces: bool,
        stop: Option<&CancellationToken>,
    ) -> Option<Vec<RankedPath>> {
        let cancelled = || stop.is_some_and(CancellationToken::is_cancelled);
        let mut recent = Vec::new();
        for path in paths {
            if cancelled() {
                return None;
            }
            if let Ok(location) = Session::inspect_location(&path)
                && self.in_scope(location.cwd.as_deref(), all_workspaces)
                && let Some(updated) = activity_or_file_time(&path, location.activity_at)
            {
                recent.push((updated, location.id, path));
            }
        }
        recent.sort_unstable_by(|a, b| b.cmp(a));
        (!cancelled()).then_some(recent)
    }

    fn paths(&self) -> Result<Vec<PathBuf>> {
        self.paths_until(None)
            .map(|paths| paths.expect("an uncancelled directory scan completes"))
    }

    fn paths_until(&self, stop: Option<&CancellationToken>) -> Result<Option<Vec<PathBuf>>> {
        paths_in(&self.directory(), stop)
    }

    fn local_summary(&self, path: PathBuf) -> Result<Option<SessionSummary>, SessionError> {
        let view = Session::inspect_metadata(&path)?;
        Ok(self.scoped_summary(path, view, false))
    }

    fn scoped_summary(
        &self,
        path: PathBuf,
        view: SessionMetadata,
        all_workspaces: bool,
    ) -> Option<SessionSummary> {
        self.in_scope(view.cwd.as_deref(), all_workspaces)
            .then(|| summary(path, view))
            .flatten()
    }

    fn in_scope(&self, cwd: Option<&Path>, all_workspaces: bool) -> bool {
        if all_workspaces {
            cwd.is_some()
        } else {
            cwd == self.cwd.as_deref()
        }
    }

    pub fn latest(&self) -> Result<SessionSummary> {
        // Rank header snapshots first so continuing does not replay every
        // saved history in the workspace. Validate the chosen journal below.
        let recent = self
            .rank(self.paths()?, false, None)
            .expect("uncancelled rank completes");
        recent
            .into_iter()
            .find_map(|(_, id, path)| {
                self.local_summary(path)
                    .ok()
                    .flatten()
                    .filter(|summary| summary.id == id)
            })
            .context("no saved session for this directory")
    }

    pub fn by_id(&self, id: &str) -> Result<SessionSummary> {
        if id.is_empty() {
            bail!("session ID is empty");
        }
        let mut matches = self
            .paths()?
            .into_iter()
            .filter(|path| {
                Session::inspect_id(path).is_ok_and(|identity| identity.to_string().starts_with(id))
            })
            .filter_map(|path| self.local_summary(path).ok().flatten())
            .filter(|summary| summary.id.to_string().starts_with(id));
        let first = matches.next().context("session ID was not found")?;
        if matches.next().is_some() {
            bail!("session ID is ambiguous; use more characters")
        }
        Ok(first)
    }

    pub fn resolve_explicit(&self, value: PathBuf) -> Result<(PathBuf, Option<uuid::Uuid>)> {
        let path = self
            .cwd
            .as_ref()
            .map_or_else(|| value.clone(), |cwd| cwd.join(&value));
        if path.exists() || value.components().count() > 1 || value.extension().is_some() {
            Ok((path, None))
        } else {
            let saved = self.by_id(&value.to_string_lossy())?;
            Ok((saved.path, Some(saved.id)))
        }
    }

    /// Resolve a passive selection before binding a saved workspace. Full UUIDs
    /// work across workspaces; prefixes remain local. An exact
    /// lookup reads only headers; the opener must validate history and check
    /// the returned identity before using it.
    pub fn resolve_launch(
        &self,
        value: PathBuf,
        stop: &CancellationToken,
    ) -> Result<(PathBuf, Option<uuid::Uuid>)> {
        // A bare UUID is an ID even if cwd contains a same-named file.
        // Explicit paths (including ./UUID) still bypass the catalog.
        let Some(id) = value
            .to_str()
            .and_then(|value| uuid::Uuid::parse_str(value).ok())
        else {
            return self.resolve_explicit(value);
        };
        let Some(paths) = self.workspace_paths(stop)? else {
            bail!("Session lookup interrupted");
        };
        let mut matched = None;
        for path in paths {
            if stop.is_cancelled() {
                bail!("Session lookup interrupted");
            }
            if Session::inspect_location(&path)
                .is_ok_and(|location| location.id == id && location.cwd.is_some())
            {
                ensure!(
                    matched.is_none(),
                    "session ID matches multiple saved databases; use an explicit path"
                );
                matched = Some(path);
            }
        }
        ensure!(!stop.is_cancelled(), "Session lookup interrupted");
        matched
            .map(|path| (path, Some(id)))
            .context("session ID was not found")
    }
}

fn paths_in(directory: &Path, stop: Option<&CancellationToken>) -> Result<Option<Vec<PathBuf>>> {
    let cancelled = || stop.is_some_and(CancellationToken::is_cancelled);
    if cancelled() {
        return Ok(None);
    }
    let mut paths = Vec::new();
    match fs::read_dir(directory) {
        Ok(mut entries) => loop {
            if cancelled() {
                return Ok(None);
            }
            // `for` would traverse before checking cancellation. Check first,
            // then surface an observed traversal error before any later stop.
            let Some(entry) = entries.next() else {
                break;
            };
            let entry = entry?;
            if cancelled() {
                return Ok(None);
            }
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "sqlite") && entry.file_type()?.is_file() {
                paths.push(path);
            }
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("cannot list sessions"),
    }
    if cancelled() {
        return Ok(None);
    }
    Ok(Some(paths))
}

fn summary(path: PathBuf, view: SessionMetadata) -> Option<SessionSummary> {
    let updated = activity_or_file_time(&path, view.activity_at)?;
    let plain = |text: &str| {
        text.chars()
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .collect::<String>()
    };
    let preview = view.first_input.map(|input| match input {
        SessionInputPreview::Prompt { text } => {
            text.as_deref().map_or_else(|| "[image]".into(), plain)
        }
        SessionInputPreview::Shell { command, excluded } => {
            format!("{}{}", if excluded { "!!" } else { "!" }, plain(&command))
        }
    });
    preview.as_ref()?;
    Some(SessionSummary {
        id: view.id,
        path,
        cwd: view.cwd,
        name: view.name,
        latest_prompt: view.latest_prompt.as_deref().map(plain),
        preview,
        model: view.last_model,
        turns: view.turns,
        updated,
    })
}

fn activity_or_file_time(path: &Path, activity_at: Option<SystemTime>) -> Option<SystemTime> {
    activity_at.or_else(|| modified(path).ok())
}

// Approximate recency only for journals that have no recorded activity yet.
fn modified(path: &Path) -> Result<SystemTime> {
    let database = fs::metadata(path)?.modified()?;
    let wal = path.with_extension("sqlite-wal");
    match fs::metadata(wal) {
        // A passive open can create an empty WAL without writing any Session
        // data. Its timestamp must not make old work appear recent.
        Ok(metadata) if metadata.len() == 0 => Ok(database),
        Ok(metadata) => Ok(database.max(metadata.modified()?)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(database),
        Err(error) => Err(error).context("cannot inspect session activity"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use ion_ai::{
        Content, Message, ModelResponse, ModelStreamEvent, ResponseTermination, Role, Script,
        ScriptedModelService, Usage,
    };
    use ion_core::{Agent, AgentLimits};

    use crate::LocalTools;
    use tokio_util::sync::CancellationToken;

    fn browse(
        catalog: &SessionCatalog,
        all_workspaces: bool,
        stop: &CancellationToken,
    ) -> Result<Option<Vec<SessionBrowseEntry>>> {
        let mut rows = Vec::new();
        let complete = catalog.browse(all_workspaces, stop, |row| rows.push(row))?;
        Ok(complete.map(|()| rows))
    }

    fn fixture() -> (PathBuf, SessionCatalog) {
        let root = std::env::temp_dir().join(format!("ion-catalog-{}", uuid::Uuid::now_v7()));
        let workspace = root.join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        let catalog =
            SessionCatalog::new(root.join("state"), Some(workspace.canonicalize().unwrap()));
        (root, catalog)
    }

    fn agent(catalog: &SessionCatalog, responses: usize) -> Agent {
        Agent::new(
            Arc::new(ScriptedModelService::new((0..responses).map(|_| {
                Script::Stream(vec![ModelStreamEvent::Completed(ModelResponse {
                    message: Message {
                        role: Role::Assistant,
                        content: vec![Content::Text("done".into())],
                        provider_replay: None,
                    },
                    usage: Usage::unknown(),
                    termination: ResponseTermination::Completed,
                    returned_model: None,
                })])
            }))),
            Arc::new(LocalTools::new(catalog.cwd.as_deref().unwrap()).unwrap()),
            ModelRef {
                provider: "script".into(),
                model: "script".into(),
            },
        )
        .with_limits(AgentLimits {
            image_input: true,
            ..AgentLimits::default()
        })
    }

    fn assert_passive_preview(catalog: &SessionCatalog, path: &Path, preview: &str, turns: usize) {
        let before = Session::inspect(path).unwrap().entries;
        for reopen in [false, true] {
            let reopened = reopen.then(|| Session::open(path).unwrap());
            let listed = catalog.list().unwrap();
            let summary = listed.iter().find(|summary| summary.path == path).unwrap();
            assert_eq!(summary.preview.as_deref(), Some(preview));
            assert_eq!(summary.turns, turns);
            assert_eq!(Session::inspect(path).unwrap().entries, before);
            drop(reopened);
        }
    }

    #[tokio::test]
    async fn empty_sessions_do_not_displace_recent_work() {
        let (root, catalog) = fixture();
        assert!(catalog.list().unwrap().is_empty());
        let first = catalog.new_path().unwrap();
        let second = catalog.new_path().unwrap();
        assert_ne!(first, second);
        let session = Arc::new(Session::create(&first, catalog.cwd.as_deref()).unwrap());
        session.set_name(Some("First task")).unwrap();
        agent(&catalog, 1)
            .submit(
                session.clone(),
                "first prompt".into(),
                String::new(),
                CancellationToken::new(),
                |_| {},
            )
            .await
            .unwrap();
        let retirement = session.retirement();
        session.shutdown().await.unwrap();
        drop(session);
        retirement.join().await.unwrap();
        let session = Session::create(&second, catalog.cwd.as_deref()).unwrap();
        session.set_name(Some("Second task")).unwrap();
        drop(session);
        let listed = catalog.list().unwrap();
        assert_eq!(listed.len(), 1);
        let id = &listed[0].id.to_string();
        assert_eq!(catalog.by_id(id).unwrap().path, listed[0].path);
        let elsewhere = SessionCatalog::new(catalog.root.clone(), Some(root.join("elsewhere")));
        let stop = CancellationToken::new();
        assert_eq!(
            elsewhere.resolve_launch(PathBuf::from(id), &stop).unwrap(),
            (first.clone(), Some(listed[0].id))
        );
        assert!(elsewhere.by_id(id).is_err());
        let duplicate = first.with_file_name("duplicate.sqlite");
        fs::copy(&first, &duplicate).unwrap();
        let error = elsewhere
            .resolve_launch(PathBuf::from(id), &stop)
            .unwrap_err();
        assert!(error.to_string().contains("multiple saved databases"));
        fs::remove_file(duplicate).unwrap();
        assert_eq!(catalog.latest().unwrap().path, listed[0].path);
        assert_eq!(listed[0].name.as_deref(), Some("First task"));
        fs::write(first.with_file_name("damaged.sqlite"), b"partial database").unwrap();
        assert_eq!(catalog.list().unwrap().len(), 1);
        assert_eq!(catalog.latest().unwrap().path, listed[0].path);
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn catalog_ranks_activity_above_copied_or_touched_file_times() {
        use std::{fs::FileTimes, time::Duration};

        let (root, catalog) = fixture();
        let old = catalog.new_path().unwrap();
        let new = catalog.new_path().unwrap();
        for (path, prompt) in [(&old, "earlier work"), (&new, "later work")] {
            let session = Arc::new(Session::create(path, catalog.cwd.as_deref()).unwrap());
            agent(&catalog, 1)
                .submit(
                    session.clone(),
                    prompt.into(),
                    String::new(),
                    CancellationToken::new(),
                    |_| {},
                )
                .await
                .unwrap();
            session.shutdown().await.unwrap();
        }
        let older = Session::inspect_location(&old).unwrap();
        let newer = Session::inspect_location(&new).unwrap();
        let (old_activity, new_activity) = (older.activity_at.unwrap(), newer.activity_at.unwrap());
        assert!(old_activity < new_activity);
        let retimestamped = new_activity + Duration::from_secs(600);
        fs::File::open(&old)
            .unwrap()
            .set_times(FileTimes::new().set_modified(retimestamped))
            .unwrap();
        let copy = catalog.directory().join("physical-copy.sqlite");
        fs::copy(&old, &copy).unwrap();
        assert_eq!(catalog.latest().unwrap().id, newer.id);
        let listed = catalog.list().unwrap();
        assert_eq!(listed.len(), 3);
        assert_eq!(listed[0].id, newer.id);
        assert_eq!(listed[0].updated, new_activity);
        assert!(
            listed[1..]
                .iter()
                .all(|row| row.id == older.id && row.updated == old_activity)
        );
        let browse = browse(&catalog, false, &CancellationToken::new())
            .unwrap()
            .unwrap();
        assert_eq!(browse[0].summary.id, newer.id);
        assert_eq!(browse[0].conversation, "later work done");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_empty_wal_does_not_change_session_recency() {
        use std::{fs::FileTimes, time::Duration};

        let (root, catalog) = fixture();
        let path = catalog.new_path().unwrap();
        let database = fs::File::create(&path).unwrap();
        database
            .set_times(
                FileTimes::new().set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1)),
            )
            .unwrap();
        let database_time = database.metadata().unwrap().modified().unwrap();
        let wal = path.with_extension("sqlite-wal");
        fs::write(&wal, []).unwrap();
        assert!(fs::metadata(&wal).unwrap().modified().unwrap() > database_time);
        assert_eq!(modified(&path).unwrap(), database_time);

        fs::write(&wal, b"nonempty WAL").unwrap();
        assert_eq!(
            modified(&path).unwrap(),
            fs::metadata(&wal).unwrap().modified().unwrap()
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn first_input_previews_include_images_and_preserve_bounded_text() {
        let (root, catalog) = fixture();
        let image: ion_ai::ImageContent = serde_json::from_value(serde_json::json!({
            "mime_type": "image/png",
            "data": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg=="
        })).unwrap();
        let text = format!("\t{}Z\nSECOND_LINE", "🦀é界".repeat(40));
        let expected = "🦀é界".repeat(40);
        for (content, preview) in [
            (vec![Content::Image(image.clone())], "[image]".to_owned()),
            (
                vec![Content::Text(text.clone()), Content::Image(image)],
                expected.clone(),
            ),
            (vec![Content::Text(text)], expected),
        ] {
            let path = catalog.new_path().unwrap();
            let session = Arc::new(Session::create(&path, catalog.cwd.as_deref()).unwrap());
            let agent = agent(&catalog, 2);
            agent
                .submit_message(
                    session.clone(),
                    Message {
                        role: Role::User,
                        content,
                        provider_replay: None,
                    },
                    String::new(),
                    CancellationToken::new(),
                    |_| {},
                )
                .await
                .unwrap();
            agent
                .submit(
                    session.clone(),
                    "latest prompt".into(),
                    String::new(),
                    CancellationToken::new(),
                    |_| {},
                )
                .await
                .unwrap();
            session.shutdown().await.unwrap();
            drop(session);
            assert_passive_preview(&catalog, &path, &preview, 2);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn shell_previews_sanitize_controls_without_rewriting_native_evidence() {
        let (root, catalog) = fixture();
        let controls = "\u{1b}\u{85}\u{7f}";
        let command = format!(
            "printf '%s' '{controls}' #\t{}Z\n# SECOND_LINE",
            "🦀é界".repeat(40)
        );
        let label = format!(
            "printf '%s' '   ' # {}",
            "🦀é界".repeat(40).chars().take(100).collect::<String>()
        );
        for excluded in [false, true] {
            let path = catalog.new_path().unwrap();
            let session = Arc::new(Session::create(&path, catalog.cwd.as_deref()).unwrap());
            let tools = LocalTools::new(catalog.cwd.as_deref().unwrap()).unwrap();
            let output = session
                .run_user_shell(
                    command.clone(),
                    excluded,
                    CancellationToken::new(),
                    move |command, stop, artifacts| async move {
                        tools
                            .run_user_shell(&command, stop, Some(artifacts), None)
                            .await
                    },
                )
                .await
                .unwrap();
            assert!(!output.is_error, "{output:?}");
            assert_eq!(output.value["stdout"], controls);
            let entries = session.view().unwrap().entries;
            assert!(entries.iter().any(|entry| matches!(entry,
                ion_core::SessionEntry::UserShellAdmitted { command: raw, exclude_from_context }
                    if raw == &command && *exclude_from_context == excluded
            )));
            assert!(entries.iter().any(|entry| matches!(entry,
                ion_core::SessionEntry::UserShellSettled {
                    outcome: ion_core::UserShellOutcome::Observed { output: raw }, ..
                } if raw == &output
            )));
            agent(&catalog, 1)
                .submit(
                    session.clone(),
                    "latest prompt".into(),
                    String::new(),
                    CancellationToken::new(),
                    |_| {},
                )
                .await
                .unwrap();
            session.shutdown().await.unwrap();
            drop(session);
            let preview = format!("{}{label}", if excluded { "!!" } else { "!" });
            assert_passive_preview(&catalog, &path, &preview, 1);
        }
        fs::remove_dir_all(root).unwrap();
    }
    #[tokio::test]
    async fn all_workspace_discovery_is_passive_and_excludes_non_root_coding_sessions() {
        let (root, catalog) = fixture();
        let other_cwd = root.join("other");
        fs::create_dir(&other_cwd).unwrap();
        let other =
            SessionCatalog::new(root.join("state"), Some(other_cwd.canonicalize().unwrap()));
        let workspace_free = SessionCatalog::new(root.join("state"), None);
        let child = catalog.directory().join("children/child.sqlite");
        fs::create_dir_all(child.parent().unwrap()).unwrap();
        let mut saved = Vec::new();
        for (path, cwd) in [
            (catalog.new_path().unwrap(), catalog.cwd.as_deref()),
            (other.new_path().unwrap(), other.cwd.as_deref()),
            (workspace_free.new_path().unwrap(), None),
            (child, catalog.cwd.as_deref()),
        ] {
            let session = Arc::new(Session::create(&path, cwd).unwrap());
            agent(&catalog, 1)
                .submit(
                    session.clone(),
                    "saved prompt".into(),
                    String::new(),
                    CancellationToken::new(),
                    |_| {},
                )
                .await
                .unwrap();
            session.shutdown().await.unwrap();
            saved.push((path, session.view().unwrap().entries));
        }
        assert_eq!(catalog.list().unwrap().len(), 1);
        assert_eq!(workspace_free.list().unwrap().len(), 1);
        let all = browse(&catalog, true, &CancellationToken::new())
            .unwrap()
            .unwrap();
        assert_eq!(all.len(), 2);
        assert!(all.iter().any(|item| item.summary.cwd == catalog.cwd));
        assert!(all.iter().any(|item| item.summary.cwd == other.cwd));
        assert!(
            all.iter()
                .all(|item| item.conversation.contains("saved prompt"))
        );
        for (path, before) in saved {
            assert_eq!(Session::inspect(&path).unwrap().entries, before);
        }
        let stop = CancellationToken::new();
        let mut partial = Vec::new();
        assert!(
            catalog
                .browse(true, &stop, |row| {
                    partial.push(row);
                    stop.cancel();
                })
                .unwrap()
                .is_none()
        );
        assert_eq!(partial.len(), 1);
        assert_eq!(partial[0].summary.id, all[0].summary.id);
        assert!(browse(&catalog, true, &stop).unwrap().is_none());
        let missing = SessionCatalog::new(root.join("absent"), None);
        assert!(
            browse(&missing, true, &CancellationToken::new())
                .unwrap()
                .unwrap()
                .is_empty()
        );
        assert!(browse(&missing, true, &stop).unwrap().is_none());
        assert!(!root.join("absent").exists());
        let broken = root.join("broken");
        fs::write(&broken, b"not a directory").unwrap();
        assert!(
            browse(
                &SessionCatalog::new(broken, None),
                true,
                &CancellationToken::new()
            )
            .is_err()
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn scan_distinguishes_completion_cancellation_and_directory_errors() {
        let (root, catalog) = fixture();
        let path = catalog.new_path().unwrap();
        let session = Arc::new(Session::create(&path, catalog.cwd.as_deref()).unwrap());
        agent(&catalog, 1)
            .submit(
                session.clone(),
                "saved prompt".into(),
                String::new(),
                CancellationToken::new(),
                |_| {},
            )
            .await
            .unwrap();
        session.shutdown().await.unwrap();
        drop(session);
        fs::write(catalog.directory().join("notes.txt"), b"not a session").unwrap();

        let complete = catalog
            .scan(&CancellationToken::new())
            .unwrap()
            .expect("uncancelled scan completes");
        assert_eq!(complete.len(), 1);
        assert_eq!(complete[0].path, path);
        assert_eq!(catalog.list().unwrap().len(), 1);
        let stop = CancellationToken::new();
        stop.cancel();
        assert!(catalog.scan(&stop).unwrap().is_none());

        let blocked = root.join("state-file");
        fs::write(&blocked, b"not a directory").unwrap();
        let error = SessionCatalog::new(blocked, None)
            .scan(&CancellationToken::new())
            .unwrap_err();
        assert!(format!("{error:#}").contains("cannot list sessions"));
        fs::remove_dir_all(root).unwrap();
    }
}
