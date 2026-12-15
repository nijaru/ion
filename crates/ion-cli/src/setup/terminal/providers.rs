use std::collections::BTreeMap;

use ion_coding::{
    auth::{AuthStatus, AuthStore, CODEX_PROVIDER_ID},
    config::{ConfigError, Credential, IonHome, PROVIDERS},
};
use ion_tui::{ProviderAccess as Access, ProviderInfo};

pub(super) fn list(home: &IonHome) -> Result<Vec<ProviderInfo>, String> {
    let cfg = home.load().map_err(|e| e.to_string())?;
    let store = AuthStore::new(home.clone());
    let mut rows = BTreeMap::new();
    let codex = store.status();
    rows.insert(
        CODEX_PROVIDER_ID,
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
    let mut add = |id, credential: Result<Option<Credential>, ConfigError>| {
        let saved = matches!(&credential, Ok(Some(c)) if c.saved);
        let access = match credential {
            Ok(Some(c)) => Access::Key {
                env: c.env,
                present: c.present,
            },
            Ok(None) => Access::NoKey,
            Err(err) => Access::Error(err.to_string()),
        };
        rows.entry(id)
            .and_modify(|p| {
                p.saved |= saved;
                if p.access != access {
                    p.access = Access::Mixed;
                }
            })
            .or_insert_with(|| ProviderInfo {
                id: id.into(),
                access,
                saved,
            });
    };
    for p in PROVIDERS.iter().filter(|p| !p.is_subscription()) {
        add(p.id, home.provider_credential(p));
    }
    for r in cfg.routes().filter(|r| r.provider != CODEX_PROVIDER_ID) {
        add(&r.provider, home.route_credential(r));
    }
    Ok(rows.into_values().collect())
}
