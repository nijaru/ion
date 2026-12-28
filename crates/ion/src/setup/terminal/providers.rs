use std::collections::BTreeMap;

use ion_harness::{
    auth::{AuthStatus, AuthStore, CODEX_PROVIDER_ID},
    config::{Config, ConfigError, Credential, IonHome, PROVIDERS},
};
use ion_ui::{ProviderAccess as Access, ProviderInfo};

pub(super) fn list(home: &IonHome, cfg: &Config) -> Result<Vec<ProviderInfo>, String> {
    let store = AuthStore::new(home.clone());
    let mut rows = BTreeMap::new();
    let codex = store.status();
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
            saved: store.has_codex_record().unwrap_or(false),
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
        add(p.id, home.provider_credential(p));
    }
    for r in cfg
        .routes()
        .filter(|r| !r.provider.is_empty() && r.provider != CODEX_PROVIDER_ID)
    {
        add(&r.provider, home.route_credential(&r));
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
    for id in store.saved_api_keys().map_err(|e| e.to_string())? {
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
