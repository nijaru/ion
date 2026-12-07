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

#[derive(Clone)]
pub(super) struct Saved {
    pub at: (SessionId, Seq),
    cwd: Option<String>,
    paused: bool,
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
        let model = match active.as_deref() {
            Some(a) if a.is_operator() => None,
            Some(_) => auth.map(|a| Binding::Required(a.model().clone())),
            None => history.last_model()?.map(Binding::Previous),
        };
        Ok(Self {
            at: (head.session, head.rev),
            cwd,
            paused: active.is_some(),
            model,
        })
    }

    pub fn paused_cwd(&self) -> Result<Option<PathBuf>> {
        self.cwd
            .as_ref()
            .filter(|_| self.paused)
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
        let path = recent(&dir, Some(&cwd), 1)?
            .pop()
            .map(|row| dir.join(row.id));
        let (cwd, saved) = if let Some(path) = &path {
            let saved = Saved::read(path)?;
            (saved.workspace(cwd)?, Some(saved))
        } else {
            (cwd, None)
        };
        Ok(Self { cwd, path, saved })
    }
}

pub(super) fn route_id(model: &ModelRef) -> String {
    format!("{}/{}", model.provider.0, model.model.0)
}
