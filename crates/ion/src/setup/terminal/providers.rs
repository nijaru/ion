use std::collections::BTreeMap;

use ion_harness::{
    auth::{AuthStatus, CODEX_PROVIDER_ID},
    config::{Config, ConfigError, Credential, IonHome, PROVIDERS},
};
use ion_ui::{ProviderAccess as Access, ProviderInfo};

pub(super) fn list(home: &IonHome, cfg: &Config) -> Result<Vec<ProviderInfo>, String> {
    let mut credentials = home.catalog_credentials().map_err(|e| e.to_string())?;
    let mut rows = BTreeMap::new();
    let codex = &credentials.codex;
    rows.insert(
        CODEX_PROVIDER_ID.to_owned(),
        ProviderInfo {
            id: CODEX_PROVIDER_ID.into(),
            access: Access::Subscription {
                status: match codex {
                    AuthStatus::Ready { .. } => "Signed in".into(),
                    AuthStatus::SignedOut => "Signed out".into(),
                    _ => codex.label(),
                },
                usable: codex.is_usable(),
            },
            saved: !matches!(codex, AuthStatus::SignedOut),
        },
    );
    let mut add = |id: &str, credential: Result<Option<Credential>, ConfigError>| {
        let access = match credential {
            Ok(Some(c)) => Access::Key {
                env: Some(c.env),
                present: c.present,
            },
            Ok(None) => Access::NoKey,
            Err(err) => Access::Error(err.to_string()),
        };
        rows.entry(id.to_owned())
            .and_modify(|p| match (&mut p.access, &access) {
                (Access::Error(_), _) => {}
                (_, Access::Error(_)) => p.access = access.clone(),
                (
                    Access::Key { env, present },
                    Access::Key {
                        env: other,
                        present: on,
                    },
                ) => {
                    if env != other {
                        *env = None;
                    }
                    *present |= on;
                }
                (a, b) if a != b => *a = Access::Mixed,
                _ => {}
            })
            .or_insert_with(|| ProviderInfo {
                id: id.into(),
                access,
                saved: false,
            });
    };
    for p in PROVIDERS.iter().filter(|p| !p.is_subscription()) {
        add(p.id, Ok(credentials.get(p.id, p.api_key_env)));
    }
    for r in cfg
        .routes()
        .filter(|r| !r.provider.is_empty() && r.provider != CODEX_PROVIDER_ID)
    {
        add(&r.provider, credentials.route(&r));
    }
    for peer in cfg.acp_providers() {
        rows.insert(
            peer.id.clone(),
            ProviderInfo {
                id: peer.id.clone(),
                access: Access::Agent,
                saved: false,
            },
        );
    }
    // Keys outlive routes, including routes that can no longer be parsed.
    for id in credentials.saved_providers() {
        rows.entry(id.clone())
            .and_modify(|p| p.saved = true)
            .or_insert(ProviderInfo {
                id,
                access: Access::Unrouted,
                saved: true,
            });
    }
    Ok(rows.into_values().collect())
}
