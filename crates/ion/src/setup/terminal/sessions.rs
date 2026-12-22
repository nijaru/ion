use super::Host;
use crate::{
    Result,
    setup::{
        Open, Target,
        recent::{self, Listed},
        routes::{check_effort, model_ref, remember_binding, select},
    },
};
use ion_agent::Session;
use ion_harness::config::Route;
use ion_session::{Seq, SqliteHistory};
use ion_tui::PickerRow;
use ion_ui::{SessionRows, SessionSwitch, SessionTarget, UNCONFIGURED_PROVIDER, unavailable_route};
use std::{io, path::PathBuf, time::SystemTime};

impl Listed {
    pub(super) fn row(mut self, now: SystemTime) -> PickerRow<SessionTarget> {
        let session = &self.target.id.0;
        let mut chars = session.char_indices().rev();
        let short = &session[chars.nth(7).map_or(0, |(i, _)| i)..];
        let age = age(now, self.modified);
        let mut label = format!("{short} · {age}");
        if let Ok(history) = SqliteHistory::open(&self.target.path)
            && let Ok(Some(preview)) = history.preview(&self.target.id, self.target.rev, 100)
        {
            if let Some(name) = preview.name {
                self.target.named = true;
                label = format!("{name} · {label}");
            }
            if let Some(prompt) = preview.prompt {
                label.push_str(" · ");
                label.push_str(&prompt);
            }
        }
        if self.all
            && let Some(workspace) = &self.target.workspace
        {
            label.push_str(" · ");
            label.push_str(workspace);
        }
        PickerRow {
            id: self.target,
            label,
            available: true,
        }
    }
}

fn age(now: SystemTime, modified: SystemTime) -> String {
    let secs = now.duration_since(modified).unwrap_or_default().as_secs();
    if secs < 60 {
        "just now".into()
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86400 {
        format!("{}h ago", secs / 3600)
    } else {
        format!("{}d ago", secs / 86400)
    }
}

impl Host<'_> {
    pub(super) async fn branch(
        &self,
        current: &Session,
        before: Option<Seq>,
    ) -> std::result::Result<SessionSwitch, String> {
        let binding = current.history_binding().ok_or_else(|| {
            let action = if before.is_some() {
                "Forking"
            } else {
                "Cloning"
            };
            format!("{action} requires a saved session")
        })?;
        let target = tokio::task::spawn_blocking(move || -> Result<_> {
            let history = binding.open()?;
            let through = match before {
                Some(seq) => history
                    .settled_signatures(Seq(seq.0.saturating_sub(1)))?
                    .last()
                    .map_or(Seq(0), |(rev, _)| *rev),
                None => history.rev()?,
            };
            Target::fork(
                binding.path().to_owned(),
                &history,
                history.fork_cut(through)?,
            )
        })
        .await
        .map_err(|err| err.to_string())?
        .map_err(|err| err.to_string())?;
        self.open_target(current, target)
            .await
            .map_err(|err| err.to_string())
    }

    pub(super) async fn open_at(
        &self,
        current: &Session,
        id: Option<&SessionTarget>,
    ) -> Result<SessionSwitch> {
        let target = if let Some(target) = id.cloned() {
            let dir = self.setup.home.sessions();
            tokio::task::spawn_blocking(move || Target::listed(&dir, target)).await??
        } else if self.cli.no_session {
            Target::Memory
        } else {
            Target::New(None)
        };
        self.open_target(current, target).await
    }

    pub(super) async fn open_target(
        &self,
        current: &Session,
        target: Target,
    ) -> Result<SessionSwitch> {
        let settings = current.settings().await?;
        let mut setup = self.setup.clone();
        setup.opts.tuning = self.tuning.borrow().clone();
        let cwd = target
            .saved()
            .is_none_or(|s| s.cwd.is_none())
            .then_some(settings.cwd);
        let cfg = setup.home.load()?;
        let explicit = self.cli.model.as_deref();
        let binding = target.saved().and_then(|s| s.model.as_ref());
        let (model, route, suffix) = if let Some(binding) = binding.filter(|b| b.wins(explicit)) {
            let saved = binding.model();
            let route = cfg.bound_route(&saved.provider.0, &saved.model.0);
            (Some(saved.clone()), route, None)
        } else if let Some(spec) = explicit {
            let (route, effort) = select(&setup.home, &cfg, Some(spec))?;
            (Some(model_ref(&route)), Some(route), effort)
        } else if target.saved().is_none()
            && let Some(route) = cfg.active()
        {
            (Some(model_ref(&route)), Some(route), None)
        } else {
            let model = (settings.model.provider.0 != UNCONFIGURED_PROVIDER
                && (target.saved().is_some() || settings.model_available))
                .then_some(settings.model.clone());
            let route = model
                .as_ref()
                .and_then(|m| self.binding(&cfg, &m.provider.0, &m.model.0));
            (model, route, None)
        };
        (setup.client, setup.model) = route
            .as_ref()
            .and_then(|r| self.client(r).ok())
            .unwrap_or_else(|| unavailable_route(model));
        let window = route.as_ref().and_then(Route::effective_context_window);
        // Only a fork inherits temporary effort. New and resumed sessions use startup policy.
        setup.opts.effort = if matches!(target, Target::Fork(..))
            && setup.model == settings.model
            && suffix.is_none()
        {
            settings.effort
        } else {
            match self.cli.tuning.thinking {
                Some(level) => Some(level.effort()),
                None => suffix.or_else(|| route.as_ref().and_then(Route::supported_default_effort)),
            }
        };
        check_effort(route.as_ref(), setup.opts.effort)?;
        if explicit.is_some()
            && !matches!(target, Target::Memory)
            && let Some(route) = &route
            && cfg.bound_route(&route.provider, &route.model).is_none()
        {
            remember_binding(&setup.home, route)?;
        }
        let resources = self.scope.borrow_mut().prepare(cfg, route.as_ref(), None);
        setup.env = resources.env.clone();
        setup.cfg = resources.cfg.clone();
        setup
            .opts
            .prepare_compaction(&setup.cfg.compaction, window, setup.resolver(true))?;
        let mcp = resources.mcp();
        let (next, workspace) = setup.open(Open { cwd, target }, mcp.as_ref()).await?;
        self.workspace.replace(workspace);
        let mut switch = SessionSwitch::from(next);
        if let Some(prev) = self.scope.borrow_mut().finish(resources, true) {
            switch.retire = Some(Box::pin(async move {
                prev.close().await.map_err(|err| err.to_string())
            }));
        }
        Ok(switch)
    }

    pub(super) async fn session_rows(
        &self,
        cwd: Option<PathBuf>,
    ) -> std::result::Result<SessionRows, String> {
        let dir = self.setup.home.sessions();
        let cancel = ion_agent::CancellationToken::new();
        let _guard = cancel.clone().drop_guard();
        tokio::task::spawn_blocking(move || -> io::Result<SessionRows> {
            let rows = recent::list(&dir, cwd.as_deref(), &cancel)?;
            let now = SystemTime::now();
            Ok(Box::new(rows.map(move |row| row.row(now))))
        })
        .await
        .map_err(|err| err.to_string())?
        .map_err(|err| err.to_string())
    }
}
