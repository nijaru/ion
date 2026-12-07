use std::path::{Path, PathBuf};

use ion_coding::config::IonHome;
use ion_core::{Seq, SessionId, SqliteHistory, sqlite::ReopenState};
use ion_wire::ModelRef;

use super::{input, terminal::sessions::recent, workspace};
use crate::Result;

#[derive(Clone)]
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

#[derive(Clone)]
pub(super) struct Saved {
    pub at: (SessionId, Seq),
    pub cwd: Option<String>,
    pub cut: Cut,
    pub model: Option<Binding>,
}

impl Saved {
    pub fn read(path: &Path) -> Result<Self> {
        let ReopenState {
            head,
            workspace,
            model,
        } = SqliteHistory::open(path)?.reopen_state()?;
        let cut = match head.active.as_deref() {
            None => Cut::Idle,
            Some(a) if a.is_operator() => Cut::Operator,
            Some(_) => Cut::Model,
        };
        let model = model.map(match cut {
            Cut::Model => Binding::Required,
            Cut::Operator | Cut::Idle => Binding::Previous,
        });
        Ok(Self {
            at: (head.session, head.rev),
            cwd: workspace,
            cut,
            model,
        })
    }

    pub fn selected(target: &ion_tui::SessionTarget, current: PathBuf) -> Result<(PathBuf, Self)> {
        let saved = Self::read(&target.path)?;
        let changed = || input("Session changed since listing; list sessions again");
        if (&saved.at.0, saved.at.1) != (&target.id, target.rev) {
            return Err(changed().into());
        }
        let cwd = match &saved.cwd {
            Some(cwd) => Self::checked_workspace(cwd)?,
            None if target.folder.is_some() => return Err(changed().into()),
            None => current,
        };
        if target.folder.as_ref().is_some_and(|folder| folder != &cwd) {
            return Err(changed().into());
        }
        Ok((cwd, saved))
    }

    pub fn paused_cwd(&self) -> Result<Option<PathBuf>> {
        self.cwd
            .as_ref()
            .filter(|_| self.cut != Cut::Idle)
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

#[derive(Clone)]
pub(super) struct Continuation {
    pub cwd: PathBuf,
    pub path: Option<PathBuf>,
    pub saved: Option<Saved>,
}

impl Continuation {
    pub fn find(home: &IonHome, cwd: Option<PathBuf>) -> Result<Self> {
        let cwd = workspace(cwd)?;
        let dir = home.sessions();
        let (cwd, path, saved) = if let Some(row) =
            recent(&dir, Some(&cwd), &ion_runtime::CancellationToken::new())?.next()
        {
            let (cwd, saved) = Saved::selected(&row.target, cwd)?;
            (cwd, Some(row.target.path), Some(saved))
        } else {
            (cwd, None, None)
        };
        Ok(Self { cwd, path, saved })
    }
}

pub(super) fn route_id(model: &ModelRef) -> String {
    format!("{}/{}", model.provider.0, model.model.0)
}
