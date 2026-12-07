use std::path::{Path, PathBuf};

use ion_coding::config::IonHome;
use ion_core::{Seq, SessionId, SqliteHistory};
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
    cwd: Option<String>,
    pub cut: Cut,
    pub model: Option<Binding>,
}

impl Saved {
    pub fn read(path: &Path) -> Result<Self> {
        let history = SqliteHistory::open(path)?;
        let head = history.head()?;
        let active = head.active;
        let auth = active.as_ref().and_then(|a| a.authority());
        let cwd = match auth.and_then(|a| a.cwd()) {
            Some(cwd) => Some(cwd.to_owned()),
            None => history.last_workspace()?,
        };
        let cut = match active.as_deref() {
            None => Cut::Idle,
            Some(a) if a.is_operator() => Cut::Operator,
            Some(_) => Cut::Model,
        };
        let model = match cut {
            Cut::Model => auth.map(|a| Binding::Required(a.model().clone())),
            Cut::Operator | Cut::Idle => history.last_model()?.map(Binding::Previous),
        };
        Ok(Self {
            at: (head.session, head.rev),
            cwd,
            cut,
            model,
        })
    }

    pub fn selected(target: &ion_tui::SessionTarget) -> Result<Self> {
        let saved = Self::read(&target.path)?;
        if saved.at.0 != target.id {
            return Err(input("Session changed since listing; select it again").into());
        }
        Ok(saved)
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

    pub fn workspace(&self, current: PathBuf) -> Result<PathBuf> {
        let Some(saved) = &self.cwd else {
            return Ok(current);
        };
        Self::checked_workspace(saved)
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
            let saved = Saved::selected(&row.id)?;
            (saved.workspace(cwd)?, Some(row.id.path), Some(saved))
        } else {
            (cwd, None, None)
        };
        Ok(Self { cwd, path, saved })
    }
}

pub(super) fn route_id(model: &ModelRef) -> String {
    format!("{}/{}", model.provider.0, model.model.0)
}
