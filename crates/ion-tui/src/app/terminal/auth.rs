use std::{
    future::Future,
    io::{self, Write},
    pin::Pin,
};

use ion_runtime::Session;
use ion_wire::ModelRef;

use super::{
    actions::{multi_provider, select_model},
    local::{resume, suspend},
    tty::Terminal,
};
use crate::{
    ShadowDiff, TuiApp, TuiError, TuiHost,
    app::{
        commands::{Choice, MenuKind},
        footer::Footer,
        host::{is_unconfigured, unconfigured_route},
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
    }
}

pub(super) async fn login<W: Write>(
    session: &Session,
    app: &mut TuiApp,
    tty: &mut Terminal,
    out: &mut ShadowDiff<W>,
    host: &impl TuiHost,
    provider: &str,
    signal: Pin<&mut impl Future<Output = io::Result<()>>>,
) -> Result<bool, TuiError> {
    app.scheduler.immediate();
    let status = session.status_detail().await?;
    if status.compacting
        || (status.active_turn.is_some()
            && (!status.passive || session.settings().await?.model.provider.0 == provider))
    {
        app.status = Some("Wait for the current turn to finish before signing in".into());
        return Ok(false);
    }
    suspend(app, tty, out).await?;
    let result = tokio::select! {
        result = host.login(provider) => result,
        res = signal => return res.map(|()| true).map_err(Into::into),
    };
    resume(app, tty, out)?;
    app.status = Some(match result {
        Ok(msg) => signed_in(session, host, app, provider, msg).await?,
        Err(err) => err,
    });
    Ok(false)
}

async fn signed_in(
    session: &Session,
    host: &impl TuiHost,
    app: &mut TuiApp,
    provider: &str,
    msg: String,
) -> Result<String, TuiError> {
    let model = session.settings().await?.model;
    let msg = if model.provider.0 == provider {
        let id = format!("{provider}/{}", model.model.0);
        let route = host.model(&id);
        if let Some(err) = apply_route(session, host, app, route).await? {
            format!("{msg} · Could not reload {id}: {err}")
        } else {
            login_notice(host, &model, msg)
        }
    } else if is_unconfigured(&model)
        && let Some(id) = host.default_model_for(provider)
    {
        match select_model(session, host, app, &id).await {
            Ok(()) => login_notice(
                host,
                &session.settings().await?.model,
                format!("{msg} · selected {id}"),
            ),
            Err(err) => format!("{msg} · {err}"),
        }
    } else {
        msg
    };
    app.footer = Footer::read(session, host, multi_provider(host)).await?;
    Ok(msg)
}

fn login_notice(host: &impl TuiHost, model: &ModelRef, msg: String) -> String {
    match host.model_credential_env(model) {
        Ok(Some(env)) => format!("{msg} · {env} overrides the saved key"),
        Ok(None) => msg,
        Err(err) => format!("{msg} · Could not check credential source: {err}"),
    }
}

async fn apply_route(
    session: &Session,
    host: &impl TuiHost,
    app: &mut TuiApp,
    route: Result<crate::ModelRoute, String>,
) -> Result<Option<String>, TuiError> {
    let ((client, model), err) = match route {
        Ok(route) => (route, None),
        Err(err) => (unconfigured_route(), Some(err)),
    };
    let meta = host.model_meta(&model);
    session
        .set_model(
            client,
            model.clone(),
            meta.context_window,
            meta.default_effort,
        )
        .await?;
    app.usage.set_price(model, meta.pricing);
    app.usage.last = None;
    Ok(err)
}

pub(super) async fn logout(
    session: &Session,
    host: &impl TuiHost,
    app: &mut TuiApp,
    provider: &str,
) -> Result<(), TuiError> {
    app.scheduler.immediate();
    let model = session.settings().await?.model;
    let active = model.provider.0 == provider;
    if active {
        let status = session.status_detail().await?;
        if status.compacting || status.active_turn.is_some() {
            app.status = Some("Wait for the current turn to finish before signing out".into());
            return Ok(());
        }
    }
    app.status = Some(match host.logout(provider).await {
        Ok(msg) if active => {
            let (route, env) = match host.model_credential_env(&model) {
                Ok(Some(env)) => (
                    host.model(&format!("{provider}/{}", model.model.0)),
                    Some(env),
                ),
                Ok(None) => (Ok(unconfigured_route()), None),
                Err(err) => (Err(err), None),
            };
            if let Some(err) = apply_route(session, host, app, route).await? {
                format!("{msg} · Could not reload active model: {err}")
            } else if let Some(env) = env {
                format!("Still using {env} · {msg}")
            } else {
                format!("{msg} · No model configured")
            }
        }
        Ok(msg) | Err(msg) => msg,
    });
    app.footer = Footer::read(session, host, multi_provider(host)).await?;
    Ok(())
}
