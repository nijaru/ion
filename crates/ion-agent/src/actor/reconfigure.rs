use std::sync::Arc;

use super::{Activation, SessionActor, command::Reconfigure};
use crate::{RuntimeError, RuntimeProfile, ToolUpdate};

struct Update {
    next: Activation,
    restorer: Option<Arc<dyn crate::RestoreTools>>,
}

impl SessionActor {
    /// Owner-only configuration changes. Complete every fallible check and
    /// required journal write before installing any part of the change.
    pub(super) async fn reconfigure(&mut self, change: Reconfigure) -> Result<(), RuntimeError> {
        match change {
            Reconfigure::Model {
                backend,
                model,
                context_window,
                effort,
                tools,
            } => {
                self.idle().await?;
                if model.provider.0.is_empty() || model.model.0.is_empty() {
                    return Err(RuntimeError::InvalidConfig("invalid model route".into()));
                }
                if context_window == Some(0) {
                    return Err(RuntimeError::InvalidConfig(
                        "context window must be positive".into(),
                    ));
                }
                backend.validate(&model, effort, &self.profile.policy)?;
                // Reapplying the same model (e.g. changing speed) is not
                // consent to move the conversation to a different server.
                if model == self.profile.model
                    && self.profile.backend.available()
                    && backend.available()
                    && backend.destination() != self.profile.backend.destination()
                    && self.head().await?.rev.0 != 0
                {
                    return Err(RuntimeError::InvalidConfig(
                        "Model destination changed; restore the connection or start /new".into(),
                    ));
                }
                let same_peer = backend.peer_id() == self.profile.backend.peer_id()
                    && model.provider == self.profile.model.provider;
                let entry = ion_session::Entry::ModelSelected {
                    destination: Some(backend.destinations(&self.profile.compaction)),
                    model: model.clone(),
                    peer_id: backend.peer_id().map(str::to_owned),
                };
                // Snapshot before the commit. Publishing the selection must not
                // consume a new catalog staged while the writer was busy.
                let tools = tools.map(|update| self.prepare_update(update));
                self.store
                    .commit(move |s| {
                        let head = s.journal().head()?;
                        s.commit(ion_session::CommitPlan::new(&head, vec![entry]))?;
                        Ok(())
                    })
                    .await?;
                if !same_peer {
                    self.close_peer().await;
                }
                let profile = Arc::make_mut(&mut self.profile);
                profile.backend = backend;
                profile.model = model;
                profile.compaction.context_window = context_window;
                profile.effort = effort;
                if let Some(update) = tools {
                    self.install_update(update);
                }
                self.provider_changed();
            }
            Reconfigure::Providers {
                active,
                summary,
                tools,
            } => {
                if active.as_ref().is_some_and(|(_, m)| {
                    *m != self.profile.model || self.profile.backend.provider().is_none()
                }) || summary.as_ref().is_some_and(|(_, m)| {
                    self.profile
                        .compaction
                        .summarizer
                        .as_ref()
                        .is_none_or(|route| route.model != *m)
                }) {
                    return Err(RuntimeError::InvalidConfig(
                        "model changed before provider reload".into(),
                    ));
                }
                match self.idle().await {
                    Ok(()) | Err(RuntimeError::PassiveTurn(_)) => {}
                    Err(err) => return Err(err),
                }
                let next = tools.map(|update| self.prepare_update(update));
                if let Some((provider, model)) = &active {
                    RuntimeProfile::validate_effort(provider.as_ref(), model, self.profile.effort)?;
                }
                let profile = Arc::make_mut(&mut self.profile);
                if let Some((provider, model)) = summary
                    && let Some(route) = &mut profile.compaction.summarizer
                {
                    RuntimeProfile::validate_effort(provider.as_ref(), &model, route.effort)?;
                    route.provider = provider;
                }
                if let Some((provider, _)) = active {
                    profile.backend = crate::ExecutionBackend::Model(provider);
                    self.provider_changed();
                }
                if let Some(update) = next {
                    self.install_update(update);
                }
            }
            Reconfigure::Assignment(profile, catalog) => {
                self.idle().await?;
                if self.depth == 0 || self.profile.cwd != profile.cwd {
                    return Err(RuntimeError::InvalidConfig(
                        "expected a delegated session in the same workspace".into(),
                    ));
                }
                // No ModelSelected entry: this is a new assignment, not a
                // durable selection until its input and authority commit.
                self.install_profile(profile).await;
                self.catalog = catalog;
            }
            Reconfigure::Reload(mut profile) => {
                self.require_idle_root("profile reload requires an idle root session")
                    .await?;
                profile.validate()?;
                if self.profile.backend.available()
                    && profile.backend.available()
                    && !self
                        .profile
                        .backend
                        .destinations(&self.profile.compaction)
                        .permits(&profile.backend.destinations(&profile.compaction))
                {
                    return Err(RuntimeError::InvalidConfig(
                        "Model destination changed; restore the connection or start /new".into(),
                    ));
                }
                if profile.backend.peer_id() != self.profile.backend.peer_id()
                    || profile.model != self.profile.model
                    || profile.cwd != self.profile.cwd
                    || profile
                        .peer_group
                        .as_ref()
                        .and_then(crate::AgentGroup::name)
                        != self
                            .profile
                            .peer_group
                            .as_ref()
                            .and_then(crate::AgentGroup::name)
                {
                    return Err(RuntimeError::InvalidConfig(
                        "reload must preserve the session's model, workspace and peer group".into(),
                    ));
                }
                let staged = self.catalog.staged();
                // The launch owns membership, not a replacement tool catalog.
                Arc::make_mut(&mut profile)
                    .peer_group
                    .clone_from(&self.profile.peer_group);
                self.install_profile(profile).await;
                self.publish_tools(staged.as_ref());
            }
            Reconfigure::Update(update) => {
                self.require_idle_root("tool changes require an idle root session")
                    .await?;
                self.install_update(self.prepare_update(update));
            }
            Reconfigure::Tools { tools, enabled } => {
                self.require_idle_root("tool changes require an idle root session")
                    .await?;
                let mut next = self.prepare_tools();
                next.tools = if enabled {
                    next.tools.with_tools(tools, &self.profile.policy)?
                } else {
                    next.tools
                        .without_tools(tools.into_iter().map(|t| t.spec().name))
                };
                self.install(next);
            }
        }
        Ok(())
    }

    async fn install_profile(&mut self, profile: Arc<RuntimeProfile>) {
        self.close_peer().await;
        self.profile = profile;
        self.owner.requests = Default::default();
        self.hint = Default::default();
    }

    fn prepare_update(&self, update: ToolUpdate) -> Update {
        let staged = self.catalog.staged();
        let (catalog, restorer) = match update {
            ToolUpdate::Replace(catalog, restorer) => (catalog, restorer),
            ToolUpdate::Patch { remove, install } => {
                let base = staged.as_deref().unwrap_or(&self.profile.tools);
                (
                    base.clone().without_tools(remove).overlay(install),
                    self.profile.restorer.clone(),
                )
            }
        };
        let tools = catalog.for_policy(&self.profile.policy);
        Update {
            next: Activation { staged, tools },
            restorer,
        }
    }

    fn install_update(&mut self, update: Update) {
        Arc::make_mut(&mut self.profile).restorer = update.restorer;
        self.install(update.next);
    }

    async fn require_idle_root(&self, message: &str) -> Result<(), RuntimeError> {
        self.idle().await?;
        if self.depth != 0 || self.stop_hook.is_some() {
            return Err(RuntimeError::InvalidConfig(message.into()));
        }
        Ok(())
    }

    fn provider_changed(&mut self) {
        self.owner.requests.reset_images();
        self.hint = Default::default();
    }
}
