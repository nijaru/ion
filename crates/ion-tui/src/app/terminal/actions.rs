use ion_runtime::{CompactOutcome, RuntimeError, Session};

use crate::{Action, TuiApp, TuiHost, UiPrefs};

pub(super) async fn save_prefs(
    session: &Session,
    host: &impl TuiHost,
    app: &mut TuiApp,
    prefs: UiPrefs,
) -> Result<(), String> {
    if let Err(err) = host.save_ui_prefs(prefs) {
        if let Some(s) = &app.footer.settings {
            app.auto_compact = s.auto_compact;
        }
        return Err(err);
    }
    let enabled = prefs.auto_compact && !host.auto_compact_locked();
    session.set_auto_compact(enabled).await.map_err(notice)?;
    app.auto_compact = enabled;
    if let Some(s) = &mut app.footer.settings {
        s.auto_compact = enabled;
    }
    Ok(())
}

pub(super) fn multi_provider(host: &impl TuiHost) -> bool {
    let rows = host.models();
    let mut providers = rows
        .iter()
        .filter_map(|r| r.id.split_once('/').map(|(p, _)| p));
    providers
        .next()
        .is_some_and(|first| providers.any(|p| p != first))
}

fn cycle(app: &TuiApp, host: &impl TuiHost, backward: bool) -> Result<String, String> {
    let mut rows: Vec<_> = host.models().into_iter().filter(|r| r.available).collect();
    // Persisting a discovered route moves it into the saved list, not the cycle order.
    rows.sort_unstable_by(|a, b| a.id.cmp(&b.id));
    rows.dedup_by(|a, b| a.id == b.id);
    let n = rows.len();
    if n < 2 {
        return Err("Fewer than two model routes available".into());
    }
    let active = app
        .footer
        .settings
        .as_ref()
        .map(|s| format!("{}/{}", s.model.provider.0, s.model.model.0));
    let i = rows.iter().position(|r| Some(&r.id) == active.as_ref());
    let i = match (i, backward) {
        (Some(i), true) => (i + n - 1) % n,
        (Some(i), false) => (i + 1) % n,
        (None, true) => n - 1,
        (None, false) => 0,
    };
    Ok(rows.swap_remove(i).id)
}

pub(super) async fn host_action(
    session: &Session,
    host: &impl TuiHost,
    app: &mut TuiApp,
    action: Action,
) -> Option<Session> {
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
) -> Result<Option<Session>, String> {
    let action = match action {
        Action::CycleModel { backward } => Action::Model(cycle(app, host, backward)?),
        action => action,
    };
    match action {
        Action::Model(id) => select_model(session, host, app, &id).await?,
        Action::Think(effort) => {
            let settings = session.settings().await.map_err(notice)?;
            if !host.model_meta(&settings.model).supports(effort) {
                return Err("Thinking level unsupported by this model".into());
            }
            session.set_effort(effort).await.map_err(notice)?;
            let settings = session.settings().await.map_err(notice)?;
            let saved = host.save_model_effort(&settings.model, effort);
            app.footer.settings = Some(settings);
            if saved.is_ok() {
                app.footer.meta.default_effort = effort;
            }
            saved.map_err(|err| format!("Could not save model effort: {err}"))?;
            if effort.is_none() {
                app.status = Some("Thinking off".into());
            }
        }
        Action::New | Action::Switch(_) => {
            let id = match &action {
                Action::Switch(id) => Some(id.as_str()),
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

pub(super) async fn select_model(
    session: &Session,
    host: &impl TuiHost,
    app: &mut TuiApp,
    id: &str,
) -> Result<(), String> {
    let (provider, model) = host.model(id)?;
    let meta = host.model_meta(&model);
    session
        .set_model(
            provider,
            model.clone(),
            meta.context_window,
            meta.default_effort,
        )
        .await
        .map_err(notice)?;
    let saved = host.save_active_model(id);
    app.footer.settings = Some(session.settings().await.map_err(notice)?);
    app.footer.meta = meta;
    app.footer.multi_provider = multi_provider(host);
    app.usage.set_price(model, meta.pricing);
    app.usage.last = None;
    saved.map_err(|err| format!("Could not save active model: {err}"))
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

fn notice(err: RuntimeError) -> String {
    match err {
        RuntimeError::Compacting => "Compaction already running".into(),
        RuntimeError::Machine(ion_core::MachineError::TurnActive(_)) => {
            "A turn is active. Press Esc to stop it first.".into()
        }
        RuntimeError::PassiveTurn(_) => "A turn is paused. Type /recover to recover it.".into(),
        _ => err.to_string(),
    }
}
