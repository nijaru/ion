//! Account and model choices for the native ChatGPT plan route.
use std::sync::Arc;

use anyhow::{Result, ensure};
use ion_ai::ModelRef;
use ion_app::{
    Host,
    auth::chatgpt::{ConnectionStatus, Profile, ProfileId, SignInError, StoreError},
};
use tokio_util::sync::CancellationToken;

use super::picker::{Picker, PickerItem, PickerOutput, PickerValue};
use crate::chatgpt::{self, AccountAction};

#[derive(Clone)]
pub(super) enum PlanRequest {
    LoginAccounts,
    ModelAccounts(ModelRef),
    SetupAccounts,
    SignIn { action: AccountAction, setup: bool },
    Models(ProfileId, Option<ModelRef>),
}

impl PlanRequest {
    pub fn title(&self) -> &'static str {
        match self {
            Self::LoginAccounts | Self::ModelAccounts(_) | Self::SetupAccounts => {
                "ChatGPT accounts"
            }
            Self::SignIn { .. } => "Continue with ChatGPT in your browser",
            Self::Models(..) => "ChatGPT plan models",
        }
    }

    pub fn progress(&self) -> &'static str {
        match self {
            Self::LoginAccounts | Self::ModelAccounts(_) | Self::SetupAccounts => {
                "reading saved accounts…"
            }
            Self::SignIn { .. } => "waiting for authorization…",
            Self::Models(..) => "loading models for this account…",
        }
    }

    pub async fn run(self, host: Arc<Host>, stop: CancellationToken) -> Result<PickerOutput> {
        let result = match self {
            Self::LoginAccounts => chatgpt::profiles(&host, &stop)
                .await
                .map(|profiles| account_picker("ChatGPT login", login_items(&profiles, false))),
            Self::ModelAccounts(current) => chatgpt::profiles(&host, &stop)
                .await
                .and_then(|profiles| model_accounts(&profiles, Some(&current))),
            Self::SetupAccounts => chatgpt::profiles(&host, &stop)
                .await
                .map(|profiles| setup_accounts(&profiles)),
            Self::SignIn { action, setup } => return sign_in(&host, action, setup, &stop).await,
            Self::Models(profile, current) => {
                match chatgpt::plan_models(&host, profile.clone(), &stop).await {
                    Ok(models) => {
                        let models = Arc::new(models);
                        let mut items = Vec::new();
                        let mut selected = 0;
                        for entry in models.entries() {
                            let is_current = current.as_ref().is_some_and(|model| {
                                models.provider() == model.provider && entry.slug() == model.model
                            });
                            if is_current {
                                selected = items.len();
                            }
                            items.push(PickerItem {
                                label: format!(
                                    "{}{}",
                                    entry.slug(),
                                    if is_current { " (current)" } else { "" }
                                ),
                                detail: Some(format!(
                                    "{} · ChatGPT plan ({profile})",
                                    crate::metadata_field(entry.display_name())
                                )),
                                value: PickerValue::PlanModel(
                                    models.clone(),
                                    entry.slug().to_owned(),
                                ),
                            });
                        }
                        ensure!(
                            !items.is_empty(),
                            "No models listed for this ChatGPT account"
                        );
                        Ok(Picker {
                            title: "Choose ChatGPT plan model",
                            query: String::new(),
                            selected,
                            items,
                        })
                    }
                    Err(error) => Err(error),
                }
            }
        };
        if stop.is_cancelled() {
            Ok(PickerOutput::AccountNotice(
                "ChatGPT selection cancelled".into(),
            ))
        } else {
            result.map(|picker| PickerOutput::AccountPicker(Box::new(picker), None))
        }
    }
}

async fn sign_in(
    host: &Host,
    action: AccountAction,
    setup: bool,
    stop: &CancellationToken,
) -> Result<PickerOutput> {
    let profile = match chatgpt::sign_in(host, &action, stop).await {
        Ok(profile) => profile,
        Err(error) if cancelled(&error) => {
            let where_to = if setup {
                "the ChatGPT account picker"
            } else {
                "/login"
            };
            return Ok(PickerOutput::AccountNotice(format!(
                "ChatGPT sign-in interrupted. Check the account in {where_to} before retrying."
            )));
        }
        Err(error) => return Err(error),
    };
    let saved = format!("ChatGPT sign-in saved for {profile}.");
    if !setup {
        return Ok(PickerOutput::AccountNotice(format!(
            "{saved} Use /model to choose a plan model. If plan usage is disabled, enable it in /login."
        )));
    }
    // The credential is already committed. A cancelled/failed inventory read
    // must not erase that outcome or automatically retry sign-in.
    match chatgpt::profiles(host, stop).await {
        Ok(profiles) => Ok(PickerOutput::AccountPicker(
            Box::new(setup_accounts(&profiles)),
            Some(saved),
        )),
        Err(error) if !cancelled(&error) => Ok(PickerOutput::AccountNotice(format!(
            "{saved} Could not reload accounts: {error:#}"
        ))),
        Err(_) => Ok(PickerOutput::AccountNotice(saved)),
    }
}

fn cancelled(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<StoreError>(),
        Some(StoreError::Cancelled | StoreError::SignIn(SignInError::Cancelled))
    )
}

fn label(profile: &Profile) -> String {
    let id = profile.id();
    if let Some(email) = profile.email() {
        format!("{} ({id})", crate::metadata_field(email))
    } else {
        id.to_string()
    }
}

fn login_items(profiles: &[Profile], setup: bool) -> Vec<PickerItem> {
    let mut items: Vec<_> = profiles
        .iter()
        .filter_map(|profile| {
            let id = profile.id().clone();
            let (verb, action) = match profile.status() {
                ConnectionStatus::PlanDisabled => {
                    ("Enable plan for", AccountAction::EnablePlan(id))
                }
                ConnectionStatus::SignedOut
                | ConnectionStatus::NeedsSignIn
                | ConnectionStatus::RemoteUnconfirmed => {
                    ("Sign in as", AccountAction::SignIn(Some(id)))
                }
                _ => return None,
            };
            Some(PickerItem {
                label: format!("{verb} {}", label(profile)),
                detail: Some(chatgpt::connection_label(profile.status()).into()),
                value: PickerValue::Plan(PlanRequest::SignIn { action, setup }),
            })
        })
        .collect();
    items.push(PickerItem {
        label: "Sign in to ChatGPT".into(),
        detail: Some(
            "Open the system browser to connect a new account. API keys are separate.".into(),
        ),
        value: PickerValue::Plan(PlanRequest::SignIn {
            action: AccountAction::SignIn(None),
            setup,
        }),
    });
    items
}

fn model_items(profiles: &[Profile], current: Option<&ModelRef>) -> Vec<PickerItem> {
    profiles
        .iter()
        .filter(|profile| {
            matches!(
                profile.status(),
                ConnectionStatus::Connected | ConnectionStatus::VerificationPending
            )
        })
        .map(|profile| PickerItem {
            label: format!("{} · ChatGPT plan", label(profile)),
            detail: Some("Fetch the available models for this account".into()),
            value: PickerValue::Plan(PlanRequest::Models(profile.id().clone(), current.cloned())),
        })
        .collect()
}

fn model_accounts(profiles: &[Profile], current: Option<&ModelRef>) -> Result<Picker> {
    let items = model_items(profiles, current);
    ensure!(
        !items.is_empty(),
        "No enabled ChatGPT plan accounts. Use /login to sign in or enable plan usage."
    );
    Ok(account_picker("Choose ChatGPT account", items))
}

fn setup_accounts(profiles: &[Profile]) -> Picker {
    let mut items = model_items(profiles, None);
    items.extend(login_items(profiles, true));
    account_picker("Choose ChatGPT account", items)
}

fn account_picker(title: &'static str, items: Vec<PickerItem>) -> Picker {
    Picker {
        title,
        query: String::new(),
        selected: 0,
        items,
    }
}
