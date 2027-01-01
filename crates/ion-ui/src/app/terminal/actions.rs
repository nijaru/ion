use ion_agent::{CancellationToken, CompactOutcome, RuntimeError, Session, SessionClient};

use super::{auth, local::View, switch};
use crate::{
    Action, Task, TuiApp, TuiHost, UiPrefs,
    app::{host::notice, turns::ManualCompact},
};

// Only terminal handoffs and receipt-bearing work need the attachment loop.
// In particular, a warning after a successful change is not a refusal.
pub(super) enum Outcome<H> {
    Idle,
    Handled,
    Review,
    Switch(Box<Task<H>>),
    Quit(std::io::Result<()>),
    Command(Action),
    Compact(Option<String>),
    #[cfg(unix)]
    Suspend,
    EditDraft,
    AddProvider,
    Login(String, bool),
    Logout(String),
}

impl<H> Outcome<H> {
    pub(super) fn hands_off_terminal(&self) -> bool {
        match self {
            #[cfg(unix)]
            Self::Suspend => true,
            Self::EditDraft | Self::Login(..) | Self::AddProvider => true,
            _ => false,
        }
    }
}

impl<H: TuiHost> View<'_, H> {
    // Controls and preference writes must not wait for the in-flight
    // admission. Only dequeue ordinary work once its receipt has arrived.
    pub(super) async fn next(
        &self,
        app: &mut TuiApp,
        before: UiPrefs,
        pending: Option<&CancellationToken>,
        picking: bool,
    ) -> Outcome<H> {
        let front = app.session.actions.front();
        let exiting = matches!(front, Some(Action::Exit));
        if matches!(front, Some(Action::Interrupt)) {
            self.session.cancel_follow_ups();
            if let Some(cancel) = pending {
                cancel.cancel();
            }
        }
        if app.session.manual_compact == ManualCompact::Cancelling
            && let Some(job) = &self.waits.compact
        {
            job.cancel();
        }
        let queue = &mut app.session.actions;
        if let Some(i) = queue
            .iter()
            .position(|a| matches!(a, Action::SaveUiPrefs(_)))
            && let Some(Action::SaveUiPrefs(prefs)) = queue.remove(i)
            && let Err(err) = save_prefs(self.session, self.host, app, before, prefs).await
        {
            let msg = format!("Could not save settings: {err}");
            if exiting {
                return Outcome::Quit(Err(std::io::Error::other(msg)));
            }
            app.action_failed(msg);
        }
        if exiting {
            return Outcome::Quit(Ok(()));
        }
        if pending.is_some() {
            return Outcome::Idle;
        }
        let Some(action) = app.next_action() else {
            return Outcome::Idle;
        };
        match action {
            action if action.admits() || action == Action::Interrupt => {
                return Outcome::Command(action);
            }
            Action::Compact(instructions) => return Outcome::Compact(instructions),
            #[cfg(unix)]
            Action::Suspend => return Outcome::Suspend,
            Action::EditDraft => return Outcome::EditDraft,
            Action::AddProvider => return Outcome::AddProvider,
            Action::Login { provider, browse } => return Outcome::Login(provider, browse),
            Action::Logout(id) => return Outcome::Logout(id),
            Action::AttachImage => app.attach_image().await,
            Action::Providers(preferred) => app.providers(self.host, preferred),
            Action::ShowLogin | Action::ShowLogout => {
                auth::menu(app, self.host, action == Action::ShowLogout)
            }
            Action::StopJob(id) => {
                app.ui.status = Some(
                    if self.session.request_command_stop(id) {
                        "Command stop requested · /commands to collect"
                    } else {
                        "Command is no longer running"
                    }
                    .into(),
                );
                app.session.scheduler.immediate();
            }
            action => return self.change(app, action, picking).await,
        }
        Outcome::Handled
    }

    pub(super) async fn change(
        &self,
        app: &mut TuiApp,
        action: Action,
        picking: bool,
    ) -> Outcome<H> {
        app.session.scheduler.immediate();
        app.ui.status = None;
        let selecting = action.selects_target();
        let discard = matches!(action, Action::DiscardAndNavigate(_));
        let result = if let Action::Navigate(target) | Action::DiscardAndNavigate(target) = action {
            let result = match switch::select(self, app, target, picking, discard).await {
                Ok(Some(next)) => return Outcome::Switch(Box::new(next)),
                Ok(None) => Ok(()),
                Err(mut err) => {
                    err.push_str(app.restore_queue_suffix());
                    Err(err)
                }
            };
            // At startup there's no conversation beneath the picker.
            if picking {
                let warning = app.session.warning.take();
                app.start_sessions();
                if let Some(menu) = &mut app.session.menu {
                    menu.warning = warning;
                }
            }
            result
        } else {
            apply(self.session, self.host, app, action).await
        };
        if let Err(message) = result {
            app.action_failed(message);
            if selecting {
                return Outcome::Review;
            }
        }
        Outcome::Handled
    }
}

async fn save_prefs(
    session: &SessionClient,
    host: &impl TuiHost,
    app: &mut TuiApp,
    before: UiPrefs,
    prefs: UiPrefs,
) -> Result<(), String> {
    let changed = prefs.auto_compact != before.auto_compact && !host.auto_compact_locked();
    let enabled =
        prefs.auto_compact && !host.auto_compact_locked() && app.session.snapshot.peer().is_none();
    if changed && let Err(err) = session.set_auto_compact(enabled).await {
        app.apply_ui_prefs(before);
        return Err(notice(err));
    }
    if let Err(err) = host.save_ui_prefs(before, prefs) {
        app.apply_ui_prefs(before);
        if changed && let Err(rollback) = session.set_auto_compact(before.auto_compact).await {
            return Err(format!("{err}; restoring auto-compaction: {rollback}"));
        }
        return Err(err);
    }
    if prefs.default_fullscreen != before.default_fullscreen {
        app.set_mode(if prefs.default_fullscreen {
            crate::Mode::Fullscreen
        } else {
            crate::Mode::Inline
        });
    }
    app.ui.auto_compact = enabled;
    if let Some(s) = &mut app.session.snapshot.settings {
        s.auto_compact = enabled;
    }
    Ok(())
}

async fn cycle(
    app: &TuiApp,
    host: &impl TuiHost,
    backward: bool,
) -> Result<(String, crate::ExpectedOwner), String> {
    let catalog = host.models().await?;
    let owner = |provider: &str| catalog.agents.get(provider);
    let active_owner = app.session.snapshot.peer();
    let rows = host.cycle_order(catalog.rows, app.cycling(host, &catalog.saved));
    let mut seen = std::collections::HashSet::new();
    let rows: Vec<_> = rows
        .iter()
        .filter(|r| r.available && seen.insert(&r.id))
        .filter(|r| {
            r.id.split_once('/')
                .and_then(|(p, _)| owner(p))
                .map(String::as_str)
                == active_owner
        })
        .collect();
    let n = rows.len();
    let active = app
        .session
        .snapshot
        .settings
        .as_ref()
        .map(|s| format!("{}/{}", s.model.provider.0, s.model.model.0));
    let i = rows.iter().position(|r| Some(&r.id) == active.as_ref());
    if n == 0 || (n == 1 && i.is_some()) {
        return Err("No other model available".into());
    }
    let i = match (i, backward) {
        (Some(i), true) => (i + n - 1) % n,
        (Some(i), false) => (i + 1) % n,
        (None, true) => n - 1,
        (None, false) => 0,
    };
    let id = rows[i].id.clone();
    let expected =
        crate::ExpectedOwner::catalog(&id, &catalog.agents, &catalog.agent_owners, &catalog.facts);
    Ok((id, expected))
}

async fn apply(
    session: &Session,
    host: &impl TuiHost,
    app: &mut TuiApp,
    action: Action,
) -> Result<(), String> {
    use crate::{ModelOptions, ModelSave};
    let remember = ModelOptions {
        save: ModelSave::Remember,
        ..Default::default()
    };
    match action {
        Action::Agent(agent, displayed) => {
            let (id, expected) = host.agent_model(&agent)?;
            if displayed.is_some() && expected != crate::ExpectedOwner::Peer(displayed) {
                return Err("Agent command changed on disk; reopen /agent".into());
            }
            select_model(
                session,
                host,
                app,
                id,
                remember,
                Some(expected),
                Some(&agent),
            )
            .await?;
        }
        Action::FindModel(query) => {
            let catalog = app.model_routes(host.models().await?);
            let mut rows = catalog.rows.iter().chain(&catalog.offline);
            let found = crate::ModelQuery::resolve(&query, rows.clone().map(|r| r.id.as_str()));
            if let [i] = found.matches.as_slice()
                && let Some(row) = rows.nth(*i).filter(|r| r.available)
            {
                let options = ModelOptions {
                    effort: crate::EffortChoice::from_override(found.effort),
                    ..remember
                };
                let owner = crate::ExpectedOwner::catalog(
                    &row.id,
                    &catalog.agents,
                    &catalog.agent_owners,
                    &catalog.facts,
                );
                select_model(
                    session,
                    host,
                    app,
                    row.id.clone(),
                    options,
                    Some(owner),
                    None,
                )
                .await?;
            } else {
                app.start_models(&query);
                if let Some(id) = app.models_request() {
                    app.model_rows(host, id, Ok(catalog), None);
                }
            }
        }
        Action::CycleModel { backward } => {
            let (id, expected) = cycle(app, host, backward).await?;
            select_model(
                session,
                host,
                app,
                id,
                ModelOptions::default(),
                Some(expected),
                None,
            )
            .await?;
        }
        Action::Model { id, owner, options } => {
            select_model(session, host, app, id, options, Some(owner), None).await?;
        }
        Action::Agents => app.agents(host)?,
        Action::ConfigureAgent(id, change, expected) => {
            use crate::AgentChange::*;
            if change == Disable && app.session.snapshot.peer() == Some(id.as_str()) {
                return Err(
                    "Switch away from the active peer with /agent ion before disabling it".into(),
                );
            }
            host.configure_agent(&id, change, expected).await?;
            app.agents(host)?;
            let message = match change {
                EnableAntigravity => "Antigravity enabled · choose a model with Ctrl+L".into(),
                Refresh => format!("Refreshed {id} models"),
                Disable => format!("Disabled {id}"),
            };
            app.ui.status = Some(message);
        }
        Action::ScopedModels => app.scoped_models(host).await?,
        Action::SaveModels { before, models } => {
            host.save_models(&before, &models)
                .map_err(|err| format!("Could not save model selection: {err}"))?;
            let favorite =
                app.session.menu.as_ref().is_some_and(|m| {
                    matches!(m.screen, crate::app::commands::MenuScreen::Models(_))
                });
            let change = models.len().cmp(&before.len());
            app.scope_saved(host, models).await;
            app.ui.status = Some(if favorite {
                match change {
                    std::cmp::Ordering::Greater => "Added to favorites",
                    std::cmp::Ordering::Less => "Removed from favorites",
                    std::cmp::Ordering::Equal => "Favorites reordered",
                }
                .into()
            } else if host.cli_models().is_empty() {
                "Selection saved to config.json".into()
            } else {
                "Selection saved to config.json · --models still overrides at startup".into()
            });
        }
        Action::SaveDefaultModel { id, before } => {
            host.save_default_model(&id, before.as_deref())?;
            let pin = before.as_ref() != Some(&id);
            app.model_pin_saved(&id, pin);
            let label = if pin {
                "Default model"
            } else {
                "Unpinned model"
            };
            app.ui.status = Some(format!("{label}: {id}"));
        }
        Action::SaveSpeed(fast) => {
            let settings = session.settings().await.map_err(notice)?;
            let saved = host.save_model_speed(session, &settings.model, fast).await;
            if let Err(err) = saved {
                if let Some(current) = host.model_meta(&settings.model).default_fast {
                    app.speed_saved(current);
                }
                return Err(err);
            }
            app.speed_saved(fast);
            app.ui.status = Some("Default speed saved".into());
        }
        Action::SessionInfo => session_info(session, host, app).await?,
        Action::SessionName(name) => {
            app.ui.status = Some(match name.as_str() {
                "" => session
                    .name()
                    .await
                    .map_err(notice)?
                    .map_or_else(|| "Session is unnamed".into(), |n| format!("Session: {n}")),
                "--clear" => {
                    session.set_name(None).await.map_err(notice)?;
                    app.session.snapshot.name = None;
                    "Session name cleared".into()
                }
                _ => {
                    session.set_name(Some(name.clone())).await.map_err(notice)?;
                    app.session.snapshot.name = Some(name);
                    "Session name saved".into()
                }
            });
        }
        Action::Reload => {
            if app.busy() {
                return Err("Reload when the session is idle".into());
            }
            let mut reload = host.reload(session).await?;
            app.attach_tools(session, host);
            let mut prefs = host.ui_prefs();
            let settings = session.settings().await.map_err(notice)?;
            prefs.auto_compact = settings.auto_compact;
            app.apply_ui_prefs(prefs);
            app.session.model_scope = None;
            apply_model(app, settings, reload.meta);
            app.session.snapshot.refresh = true;
            app.invalidate_resources();
            if let Err(warning) = app.sync_input_history(host).await {
                reload.warnings.push(warning.into());
            }
            app.refresh_workspace(host, session).await;
            if reload.warnings.is_empty() {
                app.session.warning = None;
                app.ui.status = Some("Reloaded configuration and resources".into());
            } else {
                app.action_failed(format!("Reloaded; {}", reload.warnings.join("; ")));
            }
        }
        Action::SetSearch(settings) => {
            let result = host.set_search(session, settings).await;
            app.ui.search_settings = host.search_settings();
            result?;
            app.ui.status = Some("Search providers saved".into());
        }
        Action::SetTool(tool, enabled) => {
            let result = host.set_tool(session, tool, enabled).await;
            app.ui.search_settings = host.search_settings();
            result?;
            let state = if tool == crate::ToolSetting::WebSearch
                && enabled
                && app
                    .ui
                    .search_settings
                    .as_ref()
                    .is_some_and(|s| !s.installed)
            {
                "unavailable"
            } else if enabled {
                "enabled"
            } else {
                "disabled"
            };
            app.ui.status = Some(format!("{} {state}", tool.label()));
        }
        Action::Think(effort) => {
            session.set_effort(effort).await.map_err(notice)?;
            app.session.snapshot.settings = Some(session.settings().await.map_err(notice)?);
            app.ui.status = Some(format!(
                "Thinking level: {}",
                crate::app::commands::effort(effort)
            ));
        }
        Action::SaveThinking(effort) => {
            let settings = session.settings().await.map_err(notice)?;
            let saved = host
                .save_model_effort(session, &settings.model, effort)
                .await;
            // A subagent refresh can fail after the preference was persisted.
            let default_effort = match &saved {
                Ok(()) => effort,
                Err(_) => host.model_meta(&settings.model).default_effort,
            };
            app.set_model_meta(crate::ModelMeta {
                default_effort,
                ..app.session.snapshot.meta
            });
            saved?;
        }
        _ => unreachable!("not a host change"),
    }
    Ok(())
}

async fn session_info(
    session: &SessionClient,
    host: &impl TuiHost,
    app: &mut TuiApp,
) -> Result<(), String> {
    use crate::app::commands::{Choice, MenuScreen};

    let settings = session.settings().await.map_err(notice)?;
    let status = session.status_detail().await.map_err(notice)?;
    let path = session
        .history_path()
        .map_or_else(|| "in memory".into(), |p| p.display().to_string());
    let state = if status.passive() {
        "paused — /recover"
    } else if status.stopping_turn().is_some() {
        "stopping"
    } else if status.compacting {
        "compacting"
    } else if status.active_turn().is_some() {
        "active"
    } else {
        "idle"
    };
    let mut rows = vec![
        format!("Session: {}", session.id().0),
        format!("Journal: {path}"),
        format!("Workspace: {}", settings.cwd.display()),
        format!(
            "Model: {}/{}",
            settings.model.provider.0, settings.model.model.0
        ),
        format!("State: {state} · Revision {}", status.rev.0),
    ];
    if let Some(name) = session.name().await.map_err(notice)? {
        rows.insert(0, format!("Name: {name}"));
    }
    if let Some(peer) = app.session.snapshot.peer() {
        rows.push(format!("Execution: ACP · {peer} · peer tools"));
    } else if let Some(summary) = host.execution_summary() {
        rows.push(format!("Execution: {summary}"));
    }
    rows.extend(
        app.session
            .snapshot
            .stats(&app.session.usage)
            .split(" · ")
            .map(str::to_owned),
    );
    app.open_menu(
        MenuScreen::SessionInfo,
        rows.into_iter()
            .enumerate()
            .map(|(i, label)| crate::PickerRow {
                id: Choice::Shortcut(i),
                label,
                available: true,
            })
            .collect(),
        None,
    );
    Ok(())
}

fn apply_model(app: &mut TuiApp, settings: ion_agent::SessionSettings, meta: crate::ModelMeta) {
    app.session
        .usage
        .set_price(settings.model.clone(), meta.pricing);
    app.ui.auto_compact = settings.auto_compact;
    app.session.snapshot.settings = Some(settings);
    app.set_model_meta(meta);
}

pub(super) fn rebind_model(
    app: &mut TuiApp,
    settings: ion_agent::SessionSettings,
    meta: crate::ModelMeta,
) {
    apply_model(app, settings, meta);
    app.session.usage.reset_request();
}

async fn select_model(
    session: &Session,
    host: &impl TuiHost,
    app: &mut TuiApp,
    id: String,
    options: crate::ModelOptions,
    expected: Option<crate::ExpectedOwner>,
    agent: Option<&str>,
) -> Result<(), String> {
    let active = app
        .session
        .snapshot
        .settings
        .as_ref()
        .and_then(|s| s.peer_id.clone());
    let temporary = options.save == crate::ModelSave::Temporary;
    // Temporary actions cannot cross owners. The host rechecks the exact
    // destination against disk before replacing tools or opening a session.
    let owner = if temporary {
        active.clone()
    } else {
        host.model_owner(&id)?
    };
    if expected
        .as_ref()
        .is_some_and(|expected| !expected.matches(owner.as_deref()))
    {
        return Err("Model ownership changed on disk; reopen /model".into());
    }
    let connection = match expected {
        Some(crate::ExpectedOwner::Connection(key)) => Some(key),
        _ => None,
    };
    let target = crate::Destination {
        id,
        owner,
        options,
        connection,
    };
    if active == target.owner {
        if let Some(agent) = agent {
            app.ui.status = Some(format!("Already using {agent}"));
            return Ok(());
        }
    } else if let Some(excerpt) = session.handoff_excerpt().await.map_err(notice)? {
        app.offer_handoff(target, excerpt, None);
        return Ok(());
    }
    let selected = host.switch_model(session, &target).await?;
    let id = target.id;
    app.ui.search_settings = host.search_settings();
    let fast = selected.meta.fast;
    let settings = session.settings().await.map_err(notice)?;
    rebind_model(app, settings, selected.meta);
    // Preference or cleanup warnings do not roll back the accepted target.
    if let Some(warning) = selected.switch_warning(&id) {
        app.action_failed(warning);
    } else {
        app.ui.status = Some(model_status(&id, fast));
    }
    Ok(())
}

pub(super) fn model_status(id: &str, fast: bool) -> String {
    if id.starts_with(ion_harness::routes::UNCONFIGURED_PROVIDER) {
        return "Ion · choose a model with /model".into();
    }
    let speed = if fast { " · fast" } else { "" };
    format!("Model: {id}{speed}")
}

pub(super) fn compact_status(out: Result<CompactOutcome, RuntimeError>) -> String {
    match out {
        Ok(CompactOutcome::Compacted) => "Context compacted".into(),
        Ok(CompactOutcome::LocalFallback) => "Context compacted with local fallback".into(),
        Ok(CompactOutcome::NothingToCompact) => "No settled context to compact".into(),
        Ok(CompactOutcome::Cancelled) => "Compaction cancelled".into(),
        Err(RuntimeError::Wire(err)) => format!("Compaction failed: {err}"),
        Err(err) => notice(err),
    }
}
