use super::Host;
use crate::{
    Result,
    setup::{
        Open, Target,
        prepare::{Request, Resolved, Selection},
        recent::{self, Listed},
        routes::remember_binding,
        startup,
    },
};
use ion_agent::Session;
use ion_harness::SessionTarget;
use ion_harness::config::Config;
use ion_harness::routes::{UNCONFIGURED_PROVIDER, bind, unavailable_route};
use ion_session::{Seq, SqliteHistory};
use ion_tui::PickerRow;
use ion_ui::{SessionRows, Task};
use std::{io, path::PathBuf, time::SystemTime};

impl Listed {
    pub(super) fn row(mut self, now: SystemTime) -> PickerRow<SessionTarget> {
        let short = self.target.id.short();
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
    ) -> std::result::Result<Task<Self>, String> {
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

    fn require_saved_sessions(&self) -> std::result::Result<(), String> {
        if self.cli.no_session {
            return Err("/resume cannot be used with --no-session".into());
        }
        Ok(())
    }

    pub(super) async fn open_at(
        &self,
        current: &Session,
        id: Option<&SessionTarget>,
    ) -> Result<Task<Self>> {
        let target = if let Some(target) = id.cloned() {
            self.require_saved_sessions().map_err(crate::setup::input)?;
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
    ) -> Result<Task<Self>> {
        let settings = current.settings().await?;
        let setup = self.setup;
        let cwd = target
            .saved()
            .is_none_or(|s| s.workspace.is_none())
            .then_some(settings.cwd);
        let cfg = self.load_config()?;
        let explicit = self.cli.model.as_deref();
        let mut selected = startup::launch(
            &setup.home,
            &cfg,
            self.cli.agent.as_deref(),
            explicit,
            target.saved(),
            startup::Mode::Terminal,
            &setup.opts,
        )?;
        // If no default route is configured, keep a live temporary custom binding.
        if selected.model.provider.0 == UNCONFIGURED_PROVIDER
            && settings.model.provider.0 != UNCONFIGURED_PROVIDER
            && let Some(temp) = self.setup.temporary_route(&cfg)
            && temp.provider == settings.model.provider.0
            && temp.model == settings.model.model.0
        {
            selected = Selection::native(
                bind(&setup.home, &temp)
                    .unwrap_or_else(|_| unavailable_route(Some(settings.model.clone()))),
                Some(temp),
                None,
                None,
            );
        }
        // Only a fork inherits temporary effort. New and resumed sessions use startup policy.
        let fork_effort = (matches!(target, Target::Fork(..))
            && selected.model == settings.model
            && selected.effort.is_none())
        .then_some(settings.effort)
        .flatten();
        let inferred = selected.inferred(&cfg);
        let resolved = self.prepare(
            &selected,
            cfg,
            Request::Reopen {
                inherited: fork_effort,
            },
        )?;
        let setup = self.session_setup(resolved)?;
        if explicit.is_some()
            && !matches!(target, Target::Memory)
            && let Some(route) = inferred
        {
            remember_binding(&setup.home, route)?;
        }
        let mut task = self.open_prepared(setup, Open { cwd, target }).await?;
        task.notice = selected.notice;
        Ok(task)
    }

    pub(super) fn prepare(
        &self,
        selection: &Selection,
        cfg: Config,
        request: Request,
    ) -> Result<Resolved> {
        let mut opts = self.setup.opts.clone();
        opts.tuning = match request {
            Request::Reload { .. } => self.cli.tuning.clone(),
            _ => self.tuning.borrow().clone(),
        };
        selection.prepare(
            self.setup.home.clone(),
            opts,
            cfg,
            self.scope.borrow().current().env.clone(),
            request,
        )
    }

    pub(super) fn session_setup(&self, resolved: Resolved) -> Result<super::Setup> {
        resolved.session(self.setup.mcp_cfg.clone(), self.setup.worktrees.clone())
    }

    pub(super) async fn open_prepared(
        &self,
        setup: super::Setup,
        open: Open,
    ) -> Result<Task<Self>> {
        let scope = self.scope.borrow().for_session((*setup.cfg).clone(), None);
        let (session, workspace) = setup.open_scoped(open, &scope).await?;
        let mut host = Self::new(self.setup, scope, self.cli, workspace);
        // A handoff still needs the original discovery results to revalidate
        // the chosen connection under the config lock after opening.
        host.discovered = self.discovered.clone();
        host.tuning.replace(setup.opts.tuning);
        host.prefs.set(self.prefs.get());
        Ok(Task::new(session, host))
    }

    pub(super) async fn session_rows(
        &self,
        cwd: Option<PathBuf>,
    ) -> std::result::Result<SessionRows, String> {
        self.require_saved_sessions()?;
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
