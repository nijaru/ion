use ion_runtime::{RuntimeError, Session};

use crate::{Action, TuiApp, TuiHost};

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
        Action::Compact(instructions) => {
            if session.compact(instructions).await.map_err(notice)? {
                app.set_compacting(true);
            } else {
                app.status = Some("No settled context to compact".into());
            }
        }
        Action::New | Action::Switch(_) => {
            let id = match &action {
                Action::Switch(id) => Some(id.as_str()),
                _ => None,
            };
            return host.open(session, id).await.map(Some);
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
        .set_model(provider, model.clone(), meta.context_window)
        .await
        .map_err(notice)?;
    let saved = host.save_active_model(id);
    let effort = match meta.default_effort {
        Some(level) => session.set_effort(Some(level)).await.map_err(notice),
        None => Ok(()),
    };
    app.footer.settings = Some(session.settings().await.map_err(notice)?);
    app.footer.meta = meta;
    app.footer.multi_provider = multi_provider(host);
    app.usage.set_price(model, meta.pricing);
    app.usage.last = None;
    saved.map_err(|err| format!("Could not save active model: {err}"))?;
    effort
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
