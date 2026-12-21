use ion_agent::{CompactOutcome, RuntimeError, Session, SessionClient};

use crate::{Action, SessionSwitch, TuiApp, TuiHost, UiPrefs, app::host::notice};

pub(super) async fn save_prefs(
    session: &SessionClient,
    host: &impl TuiHost,
    app: &mut TuiApp,
    before: UiPrefs,
    prefs: UiPrefs,
) -> Result<(), String> {
    let changed = prefs.auto_compact != before.auto_compact && !host.auto_compact_locked();
    let enabled = prefs.auto_compact && !host.auto_compact_locked();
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
    app.auto_compact = enabled;
    if let Some(s) = &mut app.session.settings {
        s.auto_compact = enabled;
    }
    Ok(())
}

fn cycle(app: &TuiApp, host: &impl TuiHost, backward: bool) -> Result<String, String> {
    let saved = host.saved_models()?;
    let rows = host.cycle_order(host.models()?.rows, app.cycling(host, &saved));
    let mut seen = std::collections::HashSet::new();
    let rows: Vec<_> = rows
        .iter()
        .filter(|r| r.available && seen.insert(&r.id))
        .collect();
    let n = rows.len();
    let active = app
        .session
        .settings
        .as_ref()
        .map(|s| format!("{}/{}", s.model.provider.0, s.model.model.0));
    let i = rows.iter().position(|r| Some(&r.id) == active.as_ref());
    if n == 0 || (n == 1 && i.is_some()) {
        return Err("No other model route available".into());
    }
    let i = match (i, backward) {
        (Some(i), true) => (i + n - 1) % n,
        (Some(i), false) => (i + 1) % n,
        (None, true) => n - 1,
        (None, false) => 0,
    };
    Ok(rows[i].id.clone())
}

// Only swap editors once the host has accepted the switch. Keep folds,
// undo and the draft behind a recalled command together. Workspace recall
// is reloaded separately, and a backup may have the same session ID.
fn switch_draft(app: &mut TuiApp, current: &SessionClient, next: &SessionClient) {
    app.status = None;
    app.save_switch_draft();
    if let Some(path) = current.history_path() {
        let mut editor = std::mem::take(&mut app.composer);
        if editor.has_draft() {
            editor.clear_history();
            app.drafts
                .insert((current.id().clone(), path.to_owned()), editor);
        }
        if let Some(status) = &mut app.status {
            status.push_str(" in previous session");
        }
    }
    if let Some(path) = next.history_path()
        && let Some(draft) = app.drafts.remove(&(next.id().clone(), path.to_owned()))
    {
        app.composer = draft;
    }
}

pub(super) async fn host_action(
    session: &Session,
    host: &impl TuiHost,
    app: &mut TuiApp,
    action: Action,
) -> Option<SessionSwitch> {
    app.scheduler.immediate();
    app.status = None;
    let switching = matches!(action, Action::Switch(_) | Action::New);
    match change(session, host, app, action).await {
        Ok(next) => next,
        Err(mut err) => {
            if switching {
                err.push_str(app.restore_queue_suffix());
            }
            app.status = Some(err);
            None
        }
    }
}

async fn change(
    session: &Session,
    host: &impl TuiHost,
    app: &mut TuiApp,
    action: Action,
) -> Result<Option<SessionSwitch>, String> {
    let action = match action {
        Action::FindModel(query) => {
            let mut catalog = app.model_routes(host)?;
            let rows = &mut catalog.rows;
            rows.extend(catalog.offline);
            let found = crate::ModelQuery::resolve(&query, rows.iter().map(|r| r.id.as_str()));
            if let [i] = found.matches.as_slice()
                && rows[*i].available
            {
                Action::Model {
                    id: rows[*i].id.clone(),
                    fast: false,
                    effort: found.effort,
                    save: false,
                }
            } else {
                app.start_models(&query);
                return Ok(None);
            }
        }
        Action::CycleModel { backward } => Action::Model {
            id: cycle(app, host, backward)?,
            fast: false,
            effort: None,
            save: false,
        },
        action => action,
    };
    match action {
        Action::ScopedModels => app.scoped_models(host)?,
        Action::SaveModels { before, models } => {
            host.save_models(&before, &models)
                .map_err(|err| format!("Could not save model selection: {err}"))?;
            app.scope_saved(models);
            app.status = Some(if host.cli_models().is_empty() {
                "Selection saved to config.json".into()
            } else {
                "Selection saved to config.json · --models still overrides at startup".into()
            });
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
            )
            .await?
        }
        Action::SessionInfo => session_info(session, host, app).await?,
        Action::SessionName(name) => {
            app.status = Some(match name.as_str() {
                "" => session
                    .name()
                    .await
                    .map_err(notice)?
                    .map_or_else(|| "Session is unnamed".into(), |n| format!("Session: {n}")),
                "--clear" => {
                    session.set_name(None).await.map_err(notice)?;
                    app.session.name = None;
                    "Session name cleared".into()
                }
                _ => {
                    session.set_name(Some(name.clone())).await.map_err(notice)?;
                    app.session.name = Some(name);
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
            app.model_scope = None;
            app.sync_tools(session);
            apply_model(app, settings, reload.meta);
            app.session.refresh = true;
            app.invalidate_resources();
            let history = app.sync_input_history(host).await;
            app.refresh_workspace_notice(host, session).await;
            reload
                .retired
                .map_err(|err| format!("Reloaded; could not retire old MCP resources: {err}"))?;
            history.map_err(|err| format!("Reloaded; {err}"))?;
            app.status = Some("Reloaded configuration and resources".into());
        }
        Action::SetTool(tool, enabled) => {
            let result = host.set_tool(session, tool, enabled).await;
            app.sync_tools(session);
            result?;
            let state = if enabled { "enabled" } else { "disabled" };
            app.status = Some(format!("{} {state}", tool.label()));
        }
        Action::Think(effort) | Action::SaveThinking(effort) => {
            session.set_effort(effort).await.map_err(notice)?;
            let settings = app
                .session
                .settings
                .insert(session.settings().await.map_err(notice)?);
            let label = crate::app::commands::effort(effort);
            if matches!(action, Action::SaveThinking(_)) {
                host.save_model_effort(&settings.model, effort)
                    .map_err(|err| {
                        format!("Thinking set to {label}, but could not save the default: {err}")
                    })?;
                app.session.meta.default_effort = effort;
                app.status = Some(if effort.is_none() {
                    "Cleared default thinking level".into()
                } else {
                    format!("Default thinking level: {label}")
                });
            } else {
                app.status = Some(format!("Thinking level: {label}"));
            }
        }
        Action::Tree(target) => {
            let next = host.tree(session, &target).await?;
            switch_draft(app, session, &next.session);
            if !target.text.is_empty() {
                app.restore_prompt(&target.text);
            }
            app.status = Some(
                if !target.text.is_empty() {
                    "Navigated session tree — edit the restored prompt and submit"
                } else if next.session.id() == &target.session {
                    "Navigated to the branch tip"
                } else {
                    "Navigated to an earlier revision"
                }
                .into(),
            );
            return Ok(Some(next));
        }
        Action::CloneSession => {
            let next = host.clone_session(session).await?;
            switch_draft(app, session, &next.session);
            app.status = Some("Cloned session".into());
            return Ok(Some(next));
        }
        Action::Fork(target) => {
            let next = host.fork(session, &target).await?;
            switch_draft(app, session, &next.session);
            app.restore_prompt(&target.text);
            app.status = Some("Forked session — edit the restored prompt and submit".into());
            return Ok(Some(next));
        }
        Action::New | Action::Switch(_) => {
            let id = match &action {
                Action::Switch(target)
                    if session.id() == &target.id
                        && session.history_path() == Some(target.path.as_path()) =>
                {
                    return Ok(None);
                }
                Action::Switch(target) => Some(target),
                _ => None,
            };
            // An in-memory session cannot be revisited. Carry its input
            // unless that would overwrite a parked editor.
            if let Some(target) = id
                && session.history_path().is_none()
                && (app.composer.has_draft() || app.pending.len() != 0 || app.pending.starting())
                && app
                    .drafts
                    .contains_key(&(target.id.clone(), target.path.clone()))
            {
                return Err(
                    "Session has a draft — finish the current input before resuming".into(),
                );
            }
            let next = host.open(session, id).await?;
            if id.is_some() {
                switch_draft(app, session, &next.session);
            } else {
                app.save_switch_draft();
            }
            return Ok(Some(next));
        }
        _ => {}
    }
    Ok(None)
}

async fn session_info(
    session: &SessionClient,
    host: &impl TuiHost,
    app: &mut TuiApp,
) -> Result<(), String> {
    use crate::app::commands::{Choice, MenuKind};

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
    if let Some(summary) = host.execution_summary() {
        rows.push(format!("Execution: {summary}"));
    }
    rows.extend(
        app.session
            .stats(&app.usage)
            .split(" · ")
            .map(str::to_owned),
    );
    app.open_menu(
        MenuKind::SessionInfo,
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
    app.usage.set_price(settings.model.clone(), meta.pricing);
    app.session.settings = Some(settings);
    app.session.meta = meta;
}

pub(super) async fn select_model(
    session: &Session,
    host: &impl TuiHost,
    app: &mut TuiApp,
    id: &str,
    options: crate::ModelOptions,
) -> Result<(), String> {
    let selected = host.switch_model(session, id, options).await?;
    let crate::ModelOptions { save, fast, .. } = options;
    let settings = session.settings().await.map_err(notice)?;
    apply_model(app, settings, selected.meta);
    app.sync_tools(session);
    app.usage.last = None;
    let errors = [
        selected.saved.err().map(|err| {
            if save {
                format!("could not save the default: {err}")
            } else {
                format!("could not save the route for resume: {err}")
            }
        }),
        selected
            .retired
            .err()
            .map(|err| format!("could not retire old tools: {err}")),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>();
    if errors.is_empty() {
        let label = if save { "Default model" } else { "Model" };
        let speed = if fast {
            " · Fast for this session"
        } else {
            ""
        };
        app.status = Some(format!("{label}: {id}{speed}"));
        Ok(())
    } else {
        Err(format!("Switched to {id}, but {}", errors.join("; ")))
    }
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
