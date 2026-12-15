use std::io::Write;

use ion_runtime::Session;
use ion_wire::ModelRef;

use super::{
    actions::select_model,
    local::{resume, suspend},
    tty::{Shutdown, Terminal},
};
use crate::{
    ShadowDiff, TuiApp, TuiError, TuiHost,
    app::{
        commands::{Choice, MenuKind},
        host::{is_unconfigured, unavailable_route},
        session::Snapshot,
    },
};

pub(super) fn menu(app: &mut TuiApp, host: &impl TuiHost, logout: bool) {
    let (kind, rows, choice, empty): (_, _, fn(String) -> Choice, _) = if logout {
        (
            MenuKind::Logout,
            host.logout_providers(),
            Choice::Logout,
            "No stored credentials in auth.json (environment variables are unchanged)",
        )
    } else {
        (
            MenuKind::Login,
            host.login_providers(),
            Choice::Login,
            "Login is unavailable",
        )
    };
    app.scheduler.immediate();
    if rows.is_empty() {
        app.status = Some(empty.into());
    } else {
        app.status = None;
        app.open_menu(kind, Choice::rows(rows, choice), None);
        if !logout
            && let Some(s) = &app.session.settings
            && !s.model_available
            && !is_unconfigured(&s.model)
            && let Some(menu) = &mut app.menu
        {
            menu.filter(Some(Choice::Login(s.model.provider.0.clone())));
        }
    }
}

pub(super) async fn can_prompt(
    session: &Session,
    app: &mut TuiApp,
    action: &str,
) -> Result<bool, TuiError> {
    let status = session.status_detail().await?;
    if status.compacting
        || app.manual_compact != crate::app::turns::Admission::Idle
        || status.running_turn().is_some()
    {
        app.status = Some(format!(
            "Wait for the current turn to finish before {action}"
        ));
        return Ok(false);
    }
    Ok(true)
}

pub(super) async fn login<W: Write>(
    session: &Session,
    app: &mut TuiApp,
    tty: &mut Terminal,
    out: &mut ShadowDiff<W>,
    host: &impl TuiHost,
    (provider, browse): (&str, bool),
    signal: &mut Shutdown,
) -> Result<(), TuiError> {
    app.scheduler.immediate();
    if !can_prompt(session, app, "signing in").await? {
        return Ok(());
    }
    suspend(app, tty, out).await?;
    let result = tokio::select! {
        result = host.login(provider) => result,
        res = signal.recv(false) => return Err(TuiError::Signal(res?)),
    };
    resume(app, tty, out)?;
    app.status = Some(match result {
        Ok(msg)
            if browse
                && !app
                    .session
                    .settings
                    .as_ref()
                    .is_some_and(|s| s.model.provider.0 == provider) =>
        {
            let msg = reload(session, host, app, provider, msg, false).await?;
            app.start_models(&format!("{provider}/"));
            msg
        }
        Ok(msg) => signed_in(session, host, app, provider, msg).await?,
        Err(err) => err,
    });
    Ok(())
}

async fn signed_in(
    session: &Session,
    host: &impl TuiHost,
    app: &mut TuiApp,
    provider: &str,
    msg: String,
) -> Result<String, TuiError> {
    let model = session.settings().await?.model;
    let mut msg = reload(session, host, app, provider, msg, false).await?;
    if is_unconfigured(&model)
        && session.passive_authority().await?.is_none()
        && let Some(id) = host.default_model_for(provider)
    {
        msg = match select_model(session, host, app, &id, None, true).await {
            Ok(()) => login_notice(
                host,
                &session.settings().await?.model,
                format!("{msg} · selected {id}"),
            ),
            Err(err) => format!("{msg} · {err}"),
        };
    }
    Ok(msg)
}

fn login_notice(host: &impl TuiHost, model: &ModelRef, msg: String) -> String {
    match host.model_credential_env(model, false) {
        Ok(Some(env)) => format!("{msg} · {env} overrides the saved key"),
        Ok(None) => msg,
        Err(err) => format!("{msg} · Could not check credential source: {err}"),
    }
}

async fn reload(
    session: &Session,
    host: &impl TuiHost,
    app: &mut TuiApp,
    provider: &str,
    mut msg: String,
    logout: bool,
) -> Result<String, TuiError> {
    let s = session.settings().await?;
    let refresh_active = s.model.provider.0 == provider;
    let mut active = None;
    let mut summarizer = None;
    for (model, summary) in s
        .compaction_model
        .into_iter()
        .map(|m| (m, true))
        .chain(std::iter::once((s.model, false)))
        .filter(|(m, _)| m.provider.0 == provider)
    {
        let id = format!("{provider}/{}", model.model.0);
        let label = if summary {
            "Compaction model"
        } else {
            "Active model"
        };
        let mut env_override = None;
        let configured = host.auth_route(&id, summary).await;
        let route = if logout {
            match host.model_credential_env(&model, summary) {
                Ok(Some(env)) => {
                    env_override = Some(env);
                    configured
                }
                Ok(None) => Err("credentials removed".into()),
                Err(err) => Err(err),
            }
        } else {
            configured
        };
        let (client, model) = match route {
            Ok(route) => {
                if let Some(env) = env_override {
                    msg = if summary {
                        format!("{label} still using {env} · {msg}")
                    } else {
                        format!("Still using {env} · {msg}")
                    };
                } else if logout {
                    msg = format!("{label} {id} reloaded · {msg}");
                } else {
                    match host.model_credential_env(&model, summary) {
                        Ok(Some(env)) => {
                            msg = format!("{msg} · {env} overrides the saved key");
                        }
                        Ok(None) => msg = format!("{msg} · {label} {id} reloaded"),
                        Err(err) => {
                            msg = format!("{msg} · Could not check credential source: {err}");
                        }
                    }
                }
                route
            }
            Err(err) => {
                if summary {
                    msg = if refresh_active {
                        format!("{msg} · Compaction model unavailable")
                    } else {
                        format!("{label} {id} unavailable · {msg}")
                    };
                } else if logout {
                    msg = format!("{msg} · No model configured");
                } else {
                    msg = format!("{msg} · {label} {id} unavailable: {err} · No model configured");
                }
                unavailable_route(Some(model))
            }
        };
        if summary {
            summarizer = Some((client, model));
        } else {
            active = Some((client, model));
        }
    }
    if active.is_some() || summarizer.is_some() {
        session.refresh_providers(active, summarizer).await?;
        if refresh_active {
            app.usage.last = None;
        }
    }
    app.session = Snapshot::read(session, host).await?;
    Ok(msg)
}

pub(super) async fn logout(
    session: &Session,
    host: &impl TuiHost,
    app: &mut TuiApp,
    provider: &str,
) -> Result<(), TuiError> {
    app.scheduler.immediate();
    let s = session.settings().await?;
    if s.model.provider.0 == provider
        || s.compaction_model.is_some_and(|m| m.provider.0 == provider)
    {
        let status = session.status_detail().await?;
        if status.compacting
            || app.manual_compact != crate::app::turns::Admission::Idle
            || status.running_turn().is_some()
        {
            app.status = Some("Wait for the current turn to finish before signing out".into());
            return Ok(());
        }
    }
    app.status = Some(match host.logout(provider).await {
        Ok(msg) => reload(session, host, app, provider, msg, true).await?,
        Err(msg) => msg,
    });
    Ok(())
}
