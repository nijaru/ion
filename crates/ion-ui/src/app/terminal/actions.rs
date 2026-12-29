use ion_agent::{CompactOutcome, RuntimeError, Session, SessionClient};

use crate::{Action, TuiApp, TuiHost, UiPrefs, app::host::notice};

pub(super) async fn save_prefs(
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

async fn cycle(app: &TuiApp, host: &impl TuiHost, backward: bool) -> Result<String, String> {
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
    Ok(rows[i].id.clone())
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum HostOutcome {
    Handled,
    TargetRejected,
}

pub(super) async fn host_action(
    session: &Session,
    host: &impl TuiHost,
    app: &mut TuiApp,
    action: Action,
) -> HostOutcome {
    app.session.scheduler.immediate();
    app.ui.status = None;
    let selecting = action.selects_target();
    if let Err(err) = change(session, host, app, action).await {
        app.action_failed(err);
        if selecting {
            return HostOutcome::TargetRejected;
        }
    }
    HostOutcome::Handled
}

async fn change(
    session: &Session,
    host: &impl TuiHost,
    app: &mut TuiApp,
    action: Action,
) -> Result<(), String> {
    let action = match action {
        Action::Agent(agent) => {
            let id = host.agent_model(&agent)?;
            let options = crate::ModelOptions {
                save: crate::ModelSave::Remember,
                ..Default::default()
            };
            return select_model(session, host, app, &id, options, Some(&agent)).await;
        }
        Action::FindModel(query) => {
            let catalog = app.model_routes(host.models().await?);
            let mut rows = catalog.rows.iter().chain(&catalog.offline);
            let found = crate::ModelQuery::resolve(&query, rows.clone().map(|r| r.id.as_str()));
            if let [i] = found.matches.as_slice()
                && let Some(row) = rows.nth(*i).filter(|r| r.available)
            {
                Action::Model {
                    id: row.id.clone(),
                    fast: None,
                    effort: found.effort.map(Some),
                    save: crate::ModelSave::Remember,
                }
            } else {
                app.start_models(&query);
                if let Some(id) = app.models_request() {
                    app.model_rows(host, id, Ok(catalog), None);
                }
                return Ok(());
            }
        }
        Action::CycleModel { backward } => Action::Model {
            id: cycle(app, host, backward).await?,
            fast: None,
            effort: None,
            save: crate::ModelSave::Temporary,
        },
        action => action,
    };
    match action {
        Action::Agents => app.agents(host).await?,
        Action::ConfigureAgent(id, change) => {
            use crate::AgentChange::*;
            if change == Disable && app.session.snapshot.peer() == Some(id.as_str()) {
                return Err(
                    "Switch away from the active peer with /agent ion before disabling it".into(),
                );
            }
            host.configure_agent(&id, change).await?;
            app.agents(host).await?;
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
        Action::Model {
            id,
            effort,
            save,
            fast,
        } => {
            select_model(
                session,
                host,
                app,
                &id,
                crate::ModelOptions { effort, save, fast },
                None,
            )
            .await?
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
            let reload = host.reload(session).await?;
            let mut prefs = host.ui_prefs();
            let settings = session.settings().await.map_err(notice)?;
            prefs.auto_compact = settings.auto_compact;
            app.apply_ui_prefs(prefs);
            app.session.model_scope = None;
            apply_model(app, settings, reload.meta);
            app.session.snapshot.refresh = true;
            app.invalidate_resources();
            let history = app.sync_input_history(host).await;
            app.refresh_workspace_notice(host, session).await;
            reload
                .retired
                .map_err(|err| format!("Reloaded; could not retire old MCP resources: {err}"))?;
            history.map_err(|err| format!("Reloaded; {err}"))?;
            app.session.warning = None;
            app.ui.status = Some("Reloaded configuration and resources".into());
        }
        Action::SetTool(tool, enabled) => {
            host.set_tool(session, tool, enabled).await?;
            let state = if enabled { "enabled" } else { "disabled" };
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
        _ => {}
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
    id: &str,
    options: crate::ModelOptions,
    agent: Option<&str>,
) -> Result<(), String> {
    if options.save != crate::ModelSave::Temporary {
        let owner = host.model_owner(id)?;
        let active = app
            .session
            .snapshot
            .settings
            .as_ref()
            .and_then(|s| s.peer_id.as_ref());
        if active == owner.as_ref() {
            if let Some(agent) = agent {
                app.ui.status = Some(format!("Already using {agent}"));
                return Ok(());
            }
        } else if let Some(excerpt) = session.handoff_excerpt().await.map_err(notice)? {
            app.offer_handoff(
                crate::Destination {
                    id: id.into(),
                    owner,
                    options,
                },
                excerpt,
                None,
            );
            return Ok(());
        }
    }
    let selected = host.switch_model(session, id, options).await?;
    let fast = selected.meta.fast;
    let settings = session.settings().await.map_err(notice)?;
    rebind_model(app, settings, selected.meta);
    // Preference or cleanup warnings do not roll back the accepted target.
    match selected.check(id) {
        Ok(()) => app.ui.status = Some(model_status(id, fast)),
        Err(warning) => app.action_failed(warning),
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
