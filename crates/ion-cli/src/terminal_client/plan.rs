//! Account and model choices for the native ChatGPT plan route.
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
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
    LogoutAccounts,
    SignOut(ProfileId),
    Models(ProfileId, Option<ModelRef>),
}

impl PlanRequest {
    pub fn title(&self) -> &'static str {
        match self {
            Self::LoginAccounts | Self::ModelAccounts(_) | Self::SetupAccounts => {
                "ChatGPT accounts"
            }
            Self::SignIn { .. } => "Continue with ChatGPT in your browser",
            Self::LogoutAccounts => "Log out",
            Self::SignOut(_) => "ChatGPT sign-out",
            Self::Models(..) => "ChatGPT plan models",
        }
    }

    pub fn progress(&self) -> &'static str {
        match self {
            Self::LoginAccounts | Self::ModelAccounts(_) | Self::SetupAccounts => {
                "reading saved accounts…"
            }
            Self::SignIn { .. } => "waiting for authorization…",
            Self::LogoutAccounts => "reading saved credentials…",
            Self::SignOut(_) => "revoking account access…",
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
            Self::LogoutAccounts => logout_accounts(&host, &stop).await,
            Self::SignOut(profile) => {
                return match chatgpt::sign_out(&host, &profile, &stop).await {
                    Ok(outcome) => Ok(PickerOutput::AccountNotice(chatgpt::sign_out_status(
                        outcome, &profile,
                    ))),
                    Err(error) if cancelled(&error) => Ok(PickerOutput::AccountNotice(format!(
                        "ChatGPT sign-out interrupted for {profile}. Check the account before retrying."
                    ))),
                    Err(error) => Err(error),
                };
            }
            Self::Models(profile, current) => {
                match chatgpt::plan_models(&host, profile.clone(), &stop).await {
                    Ok(models) => {
                        let models = Arc::new(models);
                        let default = host.models().saved_default()?;
                        let mut items = Vec::new();
                        let mut selected = 0;
                        for entry in models.entries() {
                            let is_current = current.as_ref().is_some_and(|model| {
                                models.provider() == model.provider && entry.slug() == model.model
                            });
                            if is_current {
                                selected = items.len();
                            }
                            let is_default = default.as_ref().is_some_and(|model| {
                                models.provider() == model.provider && entry.slug() == model.model
                            });
                            items.push(PickerItem {
                                label: format!(
                                    "{}{}{}",
                                    entry.slug(),
                                    if is_current { " (current)" } else { "" },
                                    if is_default { " (default)" } else { "" },
                                ),
                                detail: (entry.display_name() != entry.slug())
                                    .then(|| crate::metadata_field(entry.display_name())),
                                value: PickerValue::PlanModel(
                                    models.clone(),
                                    entry.slug().to_owned(),
                                    false,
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
    finish_sign_in(
        host,
        chatgpt::sign_in(host, &action, stop).await,
        setup,
        stop,
    )
    .await
}

async fn finish_sign_in(
    host: &Host,
    result: Result<ProfileId>,
    setup: bool,
    stop: &CancellationToken,
) -> Result<PickerOutput> {
    match result {
        Ok(_) => {}
        Err(error)
            if matches!(
                error.downcast_ref::<StoreError>(),
                Some(StoreError::SignIn(SignInError::CallbackTimeout))
            ) =>
        {
            return Ok(reopen_accounts(
                host,
                setup,
                stop,
                "ChatGPT sign-in expired. Close the old browser tab and start a new sign-in."
                    .into(),
            )
            .await);
        }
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
    }
    let saved = "Signed in to ChatGPT.";
    if !setup {
        return Ok(PickerOutput::AccountNotice(format!(
            "{saved} Use /model to choose a plan model. If plan usage is disabled, enable it in /login."
        )));
    }
    // The credential is already committed. A cancelled/failed inventory read
    // must not erase that outcome or automatically retry sign-in.
    Ok(reopen_accounts(host, true, stop, saved.into()).await)
}

async fn reopen_accounts(
    host: &Host,
    setup: bool,
    stop: &CancellationToken,
    notice: String,
) -> PickerOutput {
    match chatgpt::profiles(host, stop).await {
        Ok(profiles) => {
            let picker = if setup {
                setup_accounts(&profiles)
            } else {
                account_picker("ChatGPT login", login_items(&profiles, false))
            };
            PickerOutput::AccountPicker(Box::new(picker), Some(notice))
        }
        Err(error) if !cancelled(&error) => {
            PickerOutput::AccountNotice(format!("{notice} Could not reload accounts: {error:#}"))
        }
        Err(_) => PickerOutput::AccountNotice(notice),
    }
}

fn cancelled(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<StoreError>(),
        Some(StoreError::Cancelled | StoreError::SignIn(SignInError::Cancelled))
    )
}

fn label(profile: &Profile, accounts: &[Profile]) -> String {
    account_label(
        profile.id(),
        profile.email(),
        accounts
            .iter()
            .filter(|other| other.id() != profile.id())
            .filter_map(Profile::email),
    )
}

fn account_label<'a>(
    id: &ProfileId,
    email: Option<&str>,
    mut other_emails: impl Iterator<Item = &'a str>,
) -> String {
    let Some(email) = email.map(str::trim).filter(|email| !email.is_empty()) else {
        return id.to_string();
    };
    let label = crate::metadata_field(email);
    if other_emails.any(|other| other.trim().eq_ignore_ascii_case(email)) {
        format!("{label} ({id})")
    } else {
        label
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
                label: format!("{verb} {}", label(profile, profiles)),
                detail: Some(chatgpt::connection_label(profile.status()).into()),
                value: PickerValue::Plan(PlanRequest::SignIn { action, setup }),
            })
        })
        .collect();
    items.push(PickerItem {
        label: if profiles.is_empty() {
            "Sign in to ChatGPT"
        } else {
            "Sign in to another account"
        }
        .into(),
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
            label: label(profile, profiles),
            detail: None,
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

async fn logout_accounts(host: &Host, stop: &CancellationToken) -> Result<Picker> {
    let credentials = host.credentials().clone();
    let keys = tokio::task::spawn_blocking(move || credentials.saved_providers())
        .await
        .context("join saved-key inspection")??;
    let profiles = chatgpt::profiles(host, stop).await?;
    let mut items = keys
        .into_iter()
        .map(|provider| PickerItem {
            label: format!("{provider} API key"),
            detail: Some(
                "Remove the saved key from this installation. Environment keys are unaffected."
                    .into(),
            ),
            value: PickerValue::LogoutKey(provider),
        })
        .collect::<Vec<_>>();
    items.extend(
        profiles
            .iter()
            .filter(|profile| {
                !matches!(
                    profile.status(),
                    ConnectionStatus::SignedOut | ConnectionStatus::RemoteUnconfirmed
                )
            })
            .map(|profile| PickerItem {
                label: format!("{} · ChatGPT plan", label(profile, &profiles)),
                detail: Some(
                    "Sign out of this account. Stop any other running clients using it first."
                        .into(),
                ),
                value: PickerValue::Plan(PlanRequest::SignOut(profile.id().clone())),
            }),
    );
    ensure!(!items.is_empty(), "No saved credentials to remove");
    Ok(account_picker("Log out", items))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_label_prefers_email_without_losing_disambiguation() {
        let id: ProfileId = "oaiapp_fixture_registration".parse().unwrap();
        let email = "reader@example.test";
        assert_eq!(
            account_label(&id, Some(email), ["other@example.test"].into_iter()),
            email
        );
        assert_eq!(account_label(&id, None, std::iter::empty()), id.as_str());
        assert_eq!(
            account_label(&id, Some(" "), std::iter::empty()),
            id.as_str()
        );
        assert_eq!(
            account_label(&id, Some(email), ["Reader@example.test"].into_iter()),
            format!("{email} ({id})"),
        );
    }

    #[tokio::test]
    async fn successful_sign_in_notices_do_not_expose_the_registration() {
        let root =
            std::env::temp_dir().join(format!("ion-plan-signed-in-{}", uuid::Uuid::now_v7()));
        let host = Host::new(root.join("config"), root.join("state"));
        let profile: ProfileId = "oaiapp_fixture_registration".parse().unwrap();
        for setup in [true, false] {
            let result =
                finish_sign_in(&host, Ok(profile.clone()), setup, &CancellationToken::new())
                    .await
                    .unwrap();
            match result {
                PickerOutput::AccountPicker(picker, Some(notice)) if setup => {
                    assert_eq!(picker.title, "Choose ChatGPT account");
                    assert_eq!(notice, "Signed in to ChatGPT.");
                }
                PickerOutput::AccountNotice(notice) if !setup => {
                    assert!(
                        notice.starts_with("Signed in to ChatGPT.") && notice.contains("/model")
                    );
                    assert!(!notice.contains(profile.as_str()));
                }
                _ => panic!("unexpected sign-in result"),
            }
        }
        assert!(!root.exists());
    }

    #[tokio::test]
    async fn expired_sign_in_offers_a_fresh_explicit_attempt_in_the_same_flow() {
        let root = std::env::temp_dir().join(format!("ion-plan-expiry-{}", uuid::Uuid::now_v7()));
        let host = Host::new(root.join("config"), root.join("state"));
        for (setup, title) in [(true, "Choose ChatGPT account"), (false, "ChatGPT login")] {
            let result = finish_sign_in(
                &host,
                Err(StoreError::SignIn(SignInError::CallbackTimeout).into()),
                setup,
                &CancellationToken::new(),
            )
            .await
            .unwrap();
            let PickerOutput::AccountPicker(picker, Some(notice)) = result else {
                panic!("expiration must give an explicit retry choice");
            };
            assert_eq!(picker.title, title);
            assert!(notice.contains("expired") && notice.contains("Close the old browser tab"));
            assert_eq!(picker.items.len(), 1);
            assert!(matches!(
                picker.items[0].value,
                PickerValue::Plan(PlanRequest::SignIn { action: AccountAction::SignIn(None), setup: retry }) if retry == setup
            ));
        }
        assert!(!root.exists(), "offering retry must not start an attempt");
    }
}
