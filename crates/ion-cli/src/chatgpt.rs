//! System-browser and CLI presentation for Ion's native ChatGPT profile store.
use std::process::Stdio;

use anyhow::{Context, Result, ensure};
use ion_app::{
    ChatGptModel, ChatGptPlan, Host,
    auth::chatgpt::{ConnectionStatus, Disconnect, Profile, ProfileStore, SignIn, StoreError},
};
use tokio::{
    process::Command,
    signal::unix::{SignalKind, signal},
};
use tokio_util::sync::CancellationToken;

use crate::{
    cli::{ChatGptAction, PlanSelection},
    metadata_field, print_stderr, print_stdout,
};

async fn store(host: &Host, stop: &CancellationToken) -> Result<ProfileStore> {
    Ok(ProfileStore::open(host.config_root().join("chatgpt"), stop).await?)
}

pub(crate) async fn resolve(
    host: &Host,
    explicit: Option<PlanSelection>,
    saved: Option<&ion_ai::ModelRef>,
    stop: &CancellationToken,
) -> Result<ChatGptModel> {
    if let Some(selected) = explicit {
        ensure!(
            host.config_root().join("chatgpt").try_exists()?,
            "no ChatGPT account is saved for {}/{}. Run `ion chatgpt login` and `ion chatgpt accounts`. `ion inspect` works offline.",
            selected.profile,
            selected.slug
        );
        let resolved: Result<_> = async {
            Ok(
                ChatGptPlan::new(store(host, stop).await?, selected.profile.clone())?
                    .models(stop)
                    .await?
                    .bind(&selected.slug)?,
            )
        }
        .await;
        resolved.with_context(|| format!(
            "ChatGPT plan binding {}/{}. Check `ion chatgpt accounts` or use `ion inspect` offline",
            selected.profile, selected.slug
        ))
    } else {
        let model = saved.context("a saved ChatGPT plan model is required")?;
        let bound = restore_saved(host, model)?;
        let service = bound.service();
        tokio::select! {
            biased;
            () = stop.cancelled() => anyhow::bail!("ChatGPT account check interrupted"),
            result = service.validate_access() => result?,
        }
        Ok(bound)
    }
}

pub(crate) fn restore_saved(host: &Host, model: &ion_ai::ModelRef) -> Result<ChatGptModel> {
    Ok(ChatGptModel::saved(
        host.config_root().join("chatgpt"),
        model.clone(),
    )?)
}

pub(crate) async fn run(host: &Host, action: ChatGptAction) -> Result<()> {
    let stop = CancellationToken::new();
    let termination = crate::termination::Termination::listen(stop.clone(), None)?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let work = manage(host, action, &stop);
    tokio::pin!(work);
    let result = tokio::select! {
        biased;
        _ = interrupt.recv() => {
            stop.cancel();
            work.await
        }
        result = &mut work => result,
    };
    termination.finish(result).await
}

async fn manage(host: &Host, action: ChatGptAction, stop: &CancellationToken) -> Result<()> {
    // The SDK requires an existing parent and owns vault permissions itself.
    // A read or invalid account does not initialize a new installation.
    if !host.config_root().join("chatgpt").try_exists()? {
        match &action {
            ChatGptAction::Accounts => return Ok(()),
            ChatGptAction::Login { profile: None } => std::fs::create_dir_all(host.config_root())?,
            _ => anyhow::bail!("no ChatGPT account is saved; use `ion chatgpt login`"),
        }
    }
    let store = store(host, stop).await?;
    match action {
        ChatGptAction::Accounts => {
            for profile in store.profiles(stop).await? {
                show(&profile)?;
            }
        }
        ChatGptAction::Login { profile } => {
            let attempt = match store.begin_sign_in(profile.as_ref(), stop).await {
                Err(StoreError::PlanDisabled) if let Some(profile) = &profile => {
                    anyhow::bail!(
                        "plan usage is disabled for ChatGPT profile {profile}. Run `ion chatgpt enable-plan {profile}`."
                    )
                }
                result => result?,
            };
            authenticate(&store, attempt, "login", stop).await?;
        }
        ChatGptAction::EnablePlan { profile } => {
            let attempt = store.begin_plan_consent(&profile, stop).await?;
            authenticate(&store, attempt, "enable-plan", stop).await?;
        }
        ChatGptAction::Models { profile } => {
            let choices = ChatGptPlan::new(store, profile.clone())?
                .models(stop)
                .await?;
            for model in choices.entries() {
                print_stdout(format_args!(
                    "{profile}/{}\t{}\tChatGPT plan ({profile})",
                    metadata_field(model.slug()),
                    metadata_field(model.display_name())
                ))?;
            }
        }
        ChatGptAction::Logout { profile } => match store.disconnect(&profile, stop).await? {
            Disconnect::AlreadySignedOut => {
                print_stdout(format_args!("Already signed out: {profile}"))?
            }
            Disconnect::Revoked | Disconnect::NoRenewableSession => {
                print_stdout(format_args!("Signed out: {profile}"))?
            }
            Disconnect::RemoteUnconfirmed => print_stderr(format_args!(
                "Signed out locally: {profile}. Remote revocation was not confirmed. Check ChatGPT Settings → Usage (https://chatgpt.com/settings/usage)."
            ))?,
        },
    }
    Ok(())
}

fn show(profile: &Profile) -> Result<()> {
    let status = match profile.status() {
        ConnectionStatus::SignedOut => "signed out",
        ConnectionStatus::Connected => "plan enabled",
        ConnectionStatus::PlanDisabled => "plan disabled",
        ConnectionStatus::NeedsSignIn => "needs sign-in",
        ConnectionStatus::VerificationPending => "identity verification pending",
        ConnectionStatus::RevocationPending => "sign-out pending",
        ConnectionStatus::RemoteUnconfirmed => "signed out locally (remote unconfirmed)",
    };
    print_stdout(format_args!(
        "{}\t{}\t{status}",
        profile.id(),
        metadata_field(profile.email().unwrap_or(""))
    ))
}

async fn authenticate(
    store: &ProfileStore,
    attempt: SignIn,
    command: &str,
    stop: &CancellationToken,
) -> Result<()> {
    print_stderr(format_args!(
        "Continue with ChatGPT in your system browser. Press Ctrl+C to cancel."
    ))?;
    // The URL may contain an identity hint. Suppress child diagnostics and
    // never print its command, arguments or the callback. A browser is a user
    // process: closing the attempt must not kill an existing browser session.
    let launcher = if cfg!(target_os = "macos") {
        "/usr/bin/open"
    } else {
        "xdg-open"
    };
    let mut browser = Command::new(launcher)
        .arg(attempt.url().as_str())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| anyhow::anyhow!("could not launch the system browser"))?;
    let callback = attempt.callback(stop);
    tokio::pin!(callback);
    let pending = tokio::select! {
        biased;
        result = &mut callback => result?,
        opened = browser.wait() => {
            ensure!(opened.is_ok_and(|status| status.success()), "system browser could not be opened");
            callback.await?
        }
    };
    let profile = pending.profile_id().clone();
    pending.finish(stop).await.with_context(|| {
        format!("ChatGPT sign-in did not finish; to retry, run `ion chatgpt {command} {profile}`")
    })?;
    let profile = store.profile(&profile, stop).await?;
    show(&profile)?;
    if profile.status() == ConnectionStatus::PlanDisabled {
        print_stderr(format_args!(
            "Plan usage is disabled. To enable it, run `ion chatgpt enable-plan {}`. API-key billing is configured separately.",
            profile.id()
        ))?;
    }
    Ok(())
}
