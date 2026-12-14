use ion_runtime::{CompactOutcome, RuntimeError, Session};

use crate::{Action, SessionSwitch, TuiApp, TuiHost, UiPrefs, app::host::notice};

pub(super) async fn save_prefs(
    session: &Session,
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
    app.auto_compact = enabled;
    if let Some(s) = &mut app.footer.settings {
        s.auto_compact = enabled;
    }
    Ok(())
}

pub(super) fn multi_provider(host: &impl TuiHost) -> bool {
    let Ok(rows) = host.models() else {
        return false;
    };
    let mut providers = rows
        .iter()
        .filter_map(|r| r.id.split_once('/').map(|(p, _)| p));
    providers
        .next()
        .is_some_and(|first| providers.any(|p| p != first))
}

fn cycle(app: &TuiApp, host: &impl TuiHost, backward: bool) -> Result<String, String> {
    let saved = host.saved_models()?;
    let rows = host.cycle_order(host.models()?, app.cycling(host, &saved));
    let mut seen = std::collections::HashSet::new();
    let rows: Vec<_> = rows
        .iter()
        .filter(|r| r.available && seen.insert(&r.id))
        .collect();
    let n = rows.len();
    let active = app
        .footer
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

fn exact<'a>(
    host: &impl TuiHost,
    rows: &'a [crate::PickerRow<String>],
    query: &str,
) -> Option<&'a str> {
    let qualified = query
        .split_once('/')
        .is_some_and(|(p, _)| host.known_provider(p, rows));
    if qualified && let Some(row) = rows.iter().find(|row| row.id == query) {
        return row.available.then_some(row.id.as_str());
    }
    let mut matches = rows.iter().filter(|row| {
        let id = if qualified {
            row.id.as_str()
        } else {
            row.id.split_once('/').map_or("", |(_, model)| model)
        };
        id.eq_ignore_ascii_case(query)
    });
    let row = matches.next()?;
    (row.available && matches.next().is_none()).then_some(row.id.as_str())
}

pub(super) async fn host_action(
    session: &Session,
    host: &impl TuiHost,
    app: &mut TuiApp,
    action: Action,
) -> Option<SessionSwitch> {
    app.scheduler.immediate();
    app.status = None;
    match change(session, host, app, action).await {
        Ok(next) => next,
        Err(err) => {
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
            if let Some(id) = exact(host, &host.models()?, &query) {
                Action::Model(id.to_owned())
            } else {
                app.start_models(&query);
                return Ok(None);
            }
        }
        Action::CycleModel { backward } => Action::Model(cycle(app, host, backward)?),
        action => action,
    };
    match action {
        Action::ScopedModels => app.scoped_models(host)?,
        Action::ApplyModels { before, models } => {
            if let Some(before) = before {
                host.save_models(&before, &models)
                    .map_err(|err| format!("Could not save model scope: {err}"))?;
                app.status = Some(if host.cli_models().is_empty() {
                    "Model scope saved to config.json".into()
                } else {
                    "Model scope saved to config.json · --models still overrides at startup".into()
                });
            } else {
                app.status = Some("Model scope applied to this session".into());
            }
            app.model_scope = Some(models);
        }
        Action::Model(id) => select_model(session, host, app, &id, false).await?,
        Action::SaveModel(id) => select_model(session, host, app, &id, true).await?,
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
                    app.footer.name = None;
                    "Session name cleared".into()
                }
                _ => {
                    session.set_name(Some(name.clone())).await.map_err(notice)?;
                    app.footer.name = Some(name);
                    "Session name saved".into()
                }
            });
        }
        Action::Reload => {
            let reload = host.reload(session).await?;
            let mut prefs = host.ui_prefs();
            let settings = session.settings().await.map_err(notice)?;
            prefs.auto_compact = settings.auto_compact;
            prefs.subagents = session.catalog().iter_specs().any(|s| s.name == "subagent");
            app.apply_ui_prefs(prefs);
            apply_model(app, host, settings, reload.meta);
            app.footer.refresh = true;
            app.invalidate_resources();
            reload
                .retired
                .map_err(|err| format!("Reloaded; could not retire old MCP resources: {err}"))?;
            app.status = Some("Reloaded configuration and resources".into());
        }
        Action::SetSubagents(enabled) => {
            let result = host.set_subagents(session, enabled).await;
            app.subagents = session.catalog().iter_specs().any(|s| s.name == "subagent");
            result?;
            app.status = Some(
                if enabled {
                    "Subagents enabled"
                } else {
                    "Subagents disabled"
                }
                .into(),
            );
        }
        Action::Think(effort) | Action::SaveThinking(effort) => {
            session.set_effort(effort).await.map_err(notice)?;
            let settings = app
                .footer
                .settings
                .insert(session.settings().await.map_err(notice)?);
            let label = crate::app::commands::effort(effort);
            if matches!(action, Action::SaveThinking(_)) {
                host.save_model_effort(&settings.model, effort)
                    .map_err(|err| {
                        format!("Thinking set to {label}, but could not save the default: {err}")
                    })?;
                app.footer.meta.default_effort = effort;
                app.status = Some(format!("Default thinking level: {label}"));
            } else {
                app.status = Some(format!("Thinking level: {label}"));
            }
        }
        Action::Tree(target) => {
            let next = host.tree(session, &target).await?;
            app.save_switch_draft();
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
            app.save_switch_draft();
            app.status = Some("Cloned session".into());
            return Ok(Some(next));
        }
        Action::Fork(target) => {
            let next = host.fork(session, &target).await?;
            app.save_switch_draft();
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
            let next = host.open(session, id).await?;
            app.save_switch_draft();
            return Ok(Some(next));
        }
        _ => {}
    }
    Ok(None)
}

async fn session_info(
    session: &Session,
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
    rows.extend(app.footer.stats(&app.usage).split(" · ").map(str::to_owned));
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

fn apply_model(
    app: &mut TuiApp,
    host: &impl TuiHost,
    settings: ion_runtime::SessionSettings,
    meta: crate::ModelMeta,
) {
    app.usage.set_price(settings.model.clone(), meta.pricing);
    app.footer.settings = Some(settings);
    app.footer.meta = meta;
    app.footer.multi_provider = multi_provider(host);
}

pub(super) async fn select_model(
    session: &Session,
    host: &impl TuiHost,
    app: &mut TuiApp,
    id: &str,
    save: bool,
) -> Result<(), String> {
    let selected = host.switch_model(session, id, save).await?;
    let settings = session.settings().await.map_err(notice)?;
    apply_model(app, host, settings, selected.meta);
    app.subagents = session.catalog().iter_specs().any(|s| s.name == "subagent");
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
        app.status = Some(if save {
            format!("Default model: {id}")
        } else {
            format!("Model: {id}")
        });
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
