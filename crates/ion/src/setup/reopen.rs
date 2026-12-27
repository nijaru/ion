use std::{
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use ion_ai::ModelRef;
use ion_harness::SessionTarget;
use ion_harness::config::IonHome;
use ion_session::{
    Seq, SessionId, SqliteHistory, SqliteJournal,
    sqlite::{ForkCut, HistoryBinding, ReopenState, SessionHeader},
};

use super::{input, recent, workspace};
use crate::Result;

#[derive(Clone, PartialEq, Eq)]
pub(super) enum Binding {
    Required(ModelRef),
    Previous(ModelRef),
}

impl Binding {
    pub fn model(&self) -> &ModelRef {
        match self {
            Self::Required(m) | Self::Previous(m) => m,
        }
    }

    pub fn wins(&self, explicit: Option<&str>) -> bool {
        matches!(self, Self::Required(_)) || explicit.is_none()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Cut {
    Idle,
    Operator,
    Model,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Saved {
    pub at: (SessionId, Seq),
    pub cwd: Option<String>,
    pub cut: Cut,
    pub model: Option<Binding>,
}

impl From<ReopenState> for Saved {
    fn from(
        ReopenState {
            head,
            workspace,
            model,
            ..
        }: ReopenState,
    ) -> Self {
        let cut = match head.active.as_deref() {
            None => Cut::Idle,
            Some(a) if a.is_operator() => Cut::Operator,
            Some(_) => Cut::Model,
        };
        let model = model.map(match cut {
            Cut::Model => Binding::Required,
            Cut::Operator | Cut::Idle => Binding::Previous,
        });
        Self {
            at: (head.session, head.rev),
            cwd: workspace,
            cut,
            model,
        }
    }
}

impl Saved {
    pub fn read(path: &Path) -> Result<Self> {
        let state = SqliteHistory::open(path)?.reopen_state()?;
        if state.delegation.is_some() {
            return Err(input(
                "Delegated child journals cannot be opened as root sessions; use ion inspect",
            )
            .into());
        }
        Ok(state.into())
    }

    fn listed(target: &SessionTarget) -> Result<Self> {
        let saved = Self::read(&target.path)?;
        let changed = || input("Session changed since listing; list sessions again");
        if (&saved.at.0, saved.at.1) != (&target.id, target.rev) || saved.cwd != target.workspace {
            return Err(changed().into());
        }
        Ok(saved)
    }

    fn selected(target: &SessionTarget, current: PathBuf) -> Result<(PathBuf, Self)> {
        let saved = Self::listed(target)?;
        let cwd = match &saved.cwd {
            Some(cwd) => Self::checked_workspace(cwd)?,
            None => current,
        };
        Ok((cwd, saved))
    }

    pub fn recorded_cwd(&self) -> Result<Option<PathBuf>> {
        self.cwd
            .as_ref()
            .map(|cwd| Self::checked_workspace(cwd))
            .transpose()
    }

    fn checked_workspace(saved: &str) -> Result<PathBuf> {
        workspace(Some(PathBuf::from(saved))).map_err(|_| {
            input(format!(
                "Saved workspace {saved} unavailable; session was not opened"
            ))
            .into()
        })
    }
}

pub(super) enum Target {
    Picker,
    Memory,
    New(Option<PathBuf>),
    Existing(PathBuf, Saved),
    Fork(PathBuf, Box<ForkCut>, Saved),
}

impl Target {
    pub fn saved(&self) -> Option<&Saved> {
        match self {
            Self::Existing(_, saved) | Self::Fork(_, _, saved) => Some(saved),
            _ => None,
        }
    }

    pub fn in_catalog(dir: &Path, path: &Path) -> io::Result<bool> {
        Ok(path.parent() == Some(dir.canonicalize()?.as_path())
            && path.extension().is_some_and(|e| e == "db"))
    }

    pub fn listed(dir: &Path, target: SessionTarget) -> Result<Self> {
        if !Self::in_catalog(dir, &target.path)? {
            return Err(input("Invalid saved session").into());
        }
        let saved = Saved::listed(&target)?;
        Ok(Self::Existing(target.path, saved))
    }

    pub fn fork(path: PathBuf, history: &SqliteHistory, cut: ForkCut) -> Result<Self> {
        let (cwd, model) = history.fork_binding(cut.through)?;
        let saved = Saved {
            at: (
                SessionId(format!("{FORK_PREFIX}{}", uuid::Uuid::now_v7())),
                cut.through,
            ),
            cwd,
            cut: Cut::Idle,
            model: model.map(Binding::Previous),
        };
        Ok(Self::Fork(path, Box::new(cut), saved))
    }

    pub fn named(home: &IonHome, path: PathBuf, recover: bool) -> Result<Self> {
        if let Some((path, expected)) = resolve_arg(home, &path)? {
            let saved = Saved::read(&path)?;
            if saved.at.0 != expected {
                return Err(input("Session changed during ID lookup; retry").into());
            }
            return Ok(Self::Existing(path, saved));
        }
        if recover || path.try_exists()? {
            let saved = Saved::read(&path)?;
            Ok(Self::Existing(path, saved))
        } else {
            Ok(Self::New(Some(path)))
        }
    }

    pub fn recent(
        home: &IonHome,
        cwd: PathBuf,
        interactive: bool,
    ) -> Result<(PathBuf, Self, Option<&'static str>)> {
        if let Some(target) = recent::latest(&home.sessions(), &cwd)? {
            let (cwd, saved) = Saved::selected(&target, cwd)?;
            return Ok((cwd, Self::Existing(target.path, saved), None));
        }
        if !interactive {
            return Err(input(format!(
                "No previous session in this folder: {}",
                cwd.display()
            ))
            .into());
        }
        Ok((
            cwd,
            Self::New(None),
            Some("No previous session in this folder; started a new session"),
        ))
    }
}

const FORK_PREFIX: &str = "fork-";

pub(super) fn fork_journal(
    src: &Path,
    dir: &Path,
    id: SessionId,
    cut: &ForkCut,
) -> Result<PathBuf> {
    ion_session::sqlite::create_private_dir_all(dir)?;
    let dst = dir.canonicalize()?.join(format!("{}.db", id.0));
    SqliteJournal::fork_journal(src, &dst, id, cut)
        .map_err(|err| io::Error::other(format!("{err}; fork destination: {}", dst.display())))?;
    Ok(dst)
}

pub(super) fn branch_target(path: &Path, id: SessionId, rev: Seq) -> Result<SessionTarget> {
    let path = path.canonicalize()?;
    let workspace = SqliteHistory::open(&path)?.header()?.workspace;
    Ok(SessionTarget {
        path,
        id,
        rev,
        named: false,
        workspace,
    })
}

fn bare_id(raw: &str) -> bool {
    raw.len() >= 8
        && raw
            .strip_prefix(FORK_PREFIX)
            .unwrap_or(raw)
            .bytes()
            .all(|c| c.is_ascii_hexdigit() || c == b'-')
}

fn generated_id(id: &str) -> bool {
    let id = id.strip_prefix(FORK_PREFIX).unwrap_or(id);
    uuid::Uuid::parse_str(id).is_ok_and(|uuid| uuid.to_string() == id)
}

/// Only a complete, unique lookup is safe for unattended restoration.
/// Never fall back to a path: --session PATH creates a missing journal.
pub(super) fn resume_selector(
    home: &IonHome,
    binding: &HistoryBinding,
    id: &SessionId,
    cancel: &ion_agent::CancellationToken,
) -> Option<String> {
    if !home.path().is_absolute() || !generated_id(&id.0) {
        return None;
    }
    let selector = format!("id:{}", id.0);
    let (path, found) = lookup(
        home,
        Path::new(&selector),
        LookupScope::Verify(&|| cancel.is_cancelled()),
    )
    .ok()??;
    if path != binding.path() || found != *id {
        return None;
    }
    binding.open().ok()?;
    Some(selector)
}

enum LookupScope<'a> {
    Roots,
    Inspectable,
    // Before advertising a command, check every identity directly. Stopping
    // the scan must never turn an incomplete match into a unique one.
    Verify(&'a dyn Fn() -> bool),
}

/// A path is still a path, except for an explicit id: selector or a bare session ID fragment.
/// The latter must refer to an existing journal; it can never create a file.
pub(crate) fn resolve_arg(home: &IonHome, arg: &Path) -> Result<Option<(PathBuf, SessionId)>> {
    lookup(home, arg, LookupScope::Roots)
}

pub(crate) fn resolve_inspect_arg(
    home: &IonHome,
    arg: &Path,
) -> Result<Option<(PathBuf, SessionId)>> {
    lookup(home, arg, LookupScope::Inspectable)
}

fn lookup(
    home: &IonHome,
    arg: &Path,
    scope: LookupScope<'_>,
) -> Result<Option<(PathBuf, SessionId)>> {
    let Some(raw) = arg.to_str() else {
        return Ok(None);
    };
    let query = if let Some(id) = raw.strip_prefix("id:") {
        id
    } else if !arg.try_exists()? && bare_id(raw) {
        raw
    } else {
        return Ok(None);
    };
    if query.is_empty() {
        return Err(input("provide a session ID").into());
    }
    let dir = match home.sessions().canonicalize() {
        Ok(dir) => dir,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(input(format!("No saved session matches {query}")).into());
        }
        Err(err) => return Err(err.into()),
    };
    let mut dirs = vec![dir.clone()];
    if matches!(scope, LookupScope::Inspectable) {
        let children = dir.join(ion_agent::ChildSession::CHILDREN_DIR);
        if fs::symlink_metadata(&children)
            .ok()
            .is_some_and(|meta| meta.file_type().is_dir())
        {
            dirs.push(children);
        }
    }
    // A missing full id:UUID must never resolve to, e.g., fork-UUID.
    // Keep fragments available for manual selection.
    let allow_partial = query.len() >= 8 && !(raw.starts_with("id:") && generated_id(query));
    let mut exact = Vec::new();
    let mut partial = Vec::new();
    for dir in dirs {
        let files = match fs::read_dir(&dir) {
            Ok(files) => files,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        };
        let mut catalog =
            (!matches!(scope, LookupScope::Verify(_))).then(|| recent::Catalog::load(&dir));
        for file in files {
            if matches!(scope, LookupScope::Verify(stop) if stop()) {
                return Ok(None);
            }
            let file = file?;
            let path = file.path();
            if path.extension().is_none_or(|ext| ext != "db") || !file.file_type()?.is_file() {
                continue;
            }
            let session = if let Some(catalog) = &mut catalog {
                let Some(row) = catalog.read(&path) else {
                    continue;
                };
                if matches!(scope, LookupScope::Roots) && row.delegated {
                    continue;
                }
                row.id
            } else {
                // An unreadable journal could be a backup with the same ID.
                // Don't advertise a selector on incomplete evidence.
                SqliteHistory::try_session_id(&path)?
            };
            let id = &session.0;
            if id == query {
                exact.push((path, session));
            } else if allow_partial && (id.starts_with(query) || id.ends_with(query)) {
                partial.push((path, session));
            }
        }
        if let Some(catalog) = catalog {
            catalog.finish();
        }
    }
    let matches = if exact.is_empty() { partial } else { exact };
    let mut matches = matches.into_iter();
    let Some((path, id)) = matches.next() else {
        return Err(input(format!("No saved session matches {query}")).into());
    };
    if matches.len() == 0 {
        return Ok(Some((path, id)));
    }
    let hint = if matches.all(|(_, other)| other == id) {
        "multiple journals share this ID; use a journal path"
    } else {
        "use a unique full ID or path"
    };
    Err(input(format!("Ambiguous session ID {query}; {hint}")).into())
}

// The picker hides unnamed journals until their first turn. Don't leave
// an unsent draft there, or print a quit hint for an unused journal.
pub(super) fn visible_header(binding: &HistoryBinding) -> Option<SessionHeader> {
    let history = binding.open().ok()?;
    let hdr = history.header().ok()?;
    (hdr.has_turns || history.name().ok()?.is_some()).then_some(hdr)
}

impl super::Setup {
    pub async fn resume_command(&self, binding: HistoryBinding) -> Option<String> {
        let home = self.home.clone();
        tokio::task::spawn_blocking(move || {
            let id = visible_header(&binding)?.session.0;
            let path = binding.path();
            // Backups can share an ID. Only advertise a selector that resolves
            // to this journal, never the newest journal in the workspace.
            // A short selector is optional. Never make quitting wait for a full archive scan.
            let deadline = Instant::now() + Duration::from_millis(25);
            if bare_id(&id)
                && path.extension().is_some_and(|ext| ext == "db")
                && path.parent() == home.sessions().canonicalize().ok().as_deref()
                && matches!(
                    lookup(&home, Path::new(&id), LookupScope::Verify(&|| Instant::now() >= deadline)),
                    Ok(Some((p, _))) if p == path
                )
            {
                return Some(format!("ion --session {id}"));
            }
            let path = path.to_str()?;
            if path.chars().any(char::is_control) {
                return None;
            }
            #[cfg(unix)]
            let path = path.replace('\'', "'\\''");
            #[cfg(windows)]
            let path = path.replace('\'', "''");
            Some(format!("ion --session '{path}'"))
        })
        .await
        .ok()
        .flatten()
    }
}

pub(super) fn route_id(model: &ModelRef) -> String {
    format!("{}/{}", model.provider.0, model.model.0)
}
