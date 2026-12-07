use std::path::{Path, PathBuf};

use ion_coding::config::IonHome;
use ion_core::SqliteHistory;
use ion_wire::ModelRef;

use super::{input, terminal::sessions::recent, workspace};
use crate::Result;

pub(super) struct Saved {
    cwd: Option<String>,
    pub model: Option<ModelRef>,
}

#[derive(Clone)]
pub(super) struct Paused {
    pub cwd: Option<PathBuf>,
    pub model: Option<ModelRef>,
}

impl Saved {
    pub fn read(path: &Path) -> Result<Self> {
        let history = SqliteHistory::open(path)?;
        let active = history.unfinished_turn()?;
        let auth = active.as_ref().and_then(|a| a.authority());
        let cwd = match auth.and_then(|a| a.cwd()) {
            Some(cwd) => Some(cwd.to_owned()),
            None => history.last_workspace()?,
        };
        Ok(Self {
            cwd,
            model: auth
                .filter(|_| active.as_ref().is_some_and(|a| !a.is_operator()))
                .map(|a| a.model().clone()),
        })
    }

    pub fn paused(path: &Path) -> Result<Option<Paused>> {
        if !path.exists() {
            return Ok(None);
        }
        let history = SqliteHistory::open(path)?;
        let Some(active) = history.unfinished_turn()? else {
            return Ok(None);
        };
        let Some(auth) = active.authority() else {
            return Ok(None);
        };
        let cwd = match auth.cwd() {
            Some(saved) => Some(workspace(Some(PathBuf::from(saved))).map_err(|_| {
                input(format!(
                    "Saved workspace {saved} unavailable; session was not opened"
                ))
            })?),
            None => None,
        };
        Ok(Some(Paused {
            cwd,
            model: (!active.is_operator()).then(|| auth.model().clone()),
        }))
    }

    pub fn workspace(&self, current: PathBuf) -> Result<PathBuf> {
        let Some(saved) = &self.cwd else {
            return Ok(current);
        };
        match workspace(Some(PathBuf::from(saved))) {
            Ok(cwd) => Ok(cwd),
            _ => Err(input(format!(
                "Saved workspace {saved} unavailable; session was not opened"
            ))
            .into()),
        }
    }
}

#[derive(Clone)]
pub(super) struct Continuation {
    pub cwd: PathBuf,
    pub path: Option<PathBuf>,
    pub model: Option<ModelRef>,
}

impl Continuation {
    pub fn find(home: &IonHome, cwd: Option<PathBuf>) -> Result<Self> {
        let cwd = workspace(cwd)?;
        let dir = home.sessions();
        let path = recent(&dir, Some(&cwd), 1)?
            .pop()
            .map(|row| dir.join(row.id));
        let (cwd, model) = if let Some(path) = &path {
            let saved = Saved::read(path)?;
            (saved.workspace(cwd)?, saved.model)
        } else {
            (cwd, None)
        };
        Ok(Self { cwd, path, model })
    }
}

pub(super) fn route_id(model: &ModelRef) -> String {
    format!("{}/{}", model.provider.0, model.model.0)
}
