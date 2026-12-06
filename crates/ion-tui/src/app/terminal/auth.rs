use std::{
    future::Future,
    io::{self, Write},
    pin::Pin,
};

use ion_runtime::Session;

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
        host::is_unconfigured,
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
    if status.compacting || (status.active_turn.is_some() && !status.passive) {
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
    let msg = if is_unconfigured(&session.settings().await?.model)
        && let Some(id) = host.default_model_for(provider)
    {
        match select_model(session, host, app, &id).await {
            Ok(()) => format!("{msg} · selected {id}"),
            Err(err) => format!("{msg} · {err}"),
        }
    } else {
        msg
    };
    app.footer = Footer::read(session, host, multi_provider(host)).await?;
    Ok(msg)
}

pub(super) async fn logout(
    session: &Session,
    host: &impl TuiHost,
    app: &mut TuiApp,
    provider: &str,
) -> Result<(), TuiError> {
    app.status = Some(host.logout(provider).await.unwrap_or_else(|err| err));
    app.footer = Footer::read(session, host, multi_provider(host)).await?;
    app.scheduler.immediate();
    Ok(())
}
