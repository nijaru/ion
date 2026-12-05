use ion_runtime::{RuntimeError, Session};

use crate::{Action, TuiApp, TuiHost};

use super::super::{
    commands::{Choice, MenuKind},
    footer::Footer,
};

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
    match action {
        Action::Models => {
            let active = app
                .footer
                .settings
                .as_ref()
                .map(|s| Choice::Model(format!("{}/{}", s.model.provider.0, s.model.model.0)));
            app.open_menu(
                MenuKind::Model,
                Choice::rows(host.models(), Choice::Model),
                active,
            );
        }
        Action::Model(id) => {
            let (provider, model) = host.model(&id)?;
            session.set_model(provider, model).await.map_err(notice)?;
            app.footer = Footer::read(session).await.map_err(notice)?;
            app.usage = None;
        }
        Action::Think(effort) => {
            session.set_effort(effort).await.map_err(notice)?;
            app.footer = Footer::read(session).await.map_err(notice)?;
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

fn notice(err: RuntimeError) -> String {
    match err {
        RuntimeError::Compacting => "Compaction already running".into(),
        RuntimeError::Machine(ion_core::MachineError::TurnActive(_)) => {
            "A turn is active. Press Esc to stop it first.".into()
        }
        RuntimeError::PassiveTurn(_) => "A turn is paused. Type /resume to recover it.".into(),
        _ => err.to_string(),
    }
}
