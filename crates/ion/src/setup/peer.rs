//! Bind a trusted command from configuration, never from discovery or history.
use ion_agent::ExecutionBackend;
use ion_ai::{ModelId, ModelRef, ProviderId};
use ion_harness::{
    ChildEnv,
    config::{AcpProvider, Config, IonHome},
    routes::{AcpCatalog, ModelQuery},
};
use ion_proto::acp::AcpBackend;
use ion_ui::ModelMeta;
use sha2::{Digest, Sha256};
use std::sync::Arc;

use super::{discover::acp, input};
use crate::Result;

pub(super) fn provider(cfg: &Config, id: &str) -> Option<AcpProvider> {
    // Transcript pricing lookups also pass through this path. Don't walk PATH
    // for every native model in the journal.
    if id == ion_harness::config::ANTIGRAVITY {
        cfg.acp_providers().into_iter().find(|p| p.id == id)
    } else {
        cfg.acp.iter().find(|p| p.id == id).cloned()
    }
}

pub(super) fn backend(peer: &AcpProvider, env: &ChildEnv) -> Result<ExecutionBackend> {
    // A changed argv must never inherit another agent's private session ID.
    let identity = format!(
        "acp:{:x}",
        Sha256::digest(serde_json::to_vec(&(&peer.id, &peer.command))?)
    );
    let peer = peer.clone();
    let env = env.clone();
    // Recheck the shared credential exclusions on every spawn, including reconnects.
    let backend = AcpBackend::with_connector(identity, move |cwd, policy| {
        let mut config = acp::client_config(&peer, &env)
            .ok_or(ion_proto::ProtoError::InvalidRequest("missing ACP command"))?;
        config.cwd = Some(cwd.to_path_buf());
        config.permission_policy = policy;
        ion_proto::acp::client::AcpClient::spawn(config)
    });
    Ok(ExecutionBackend::Agent(Arc::new(backend)))
}

pub(super) fn meta(cfg: &Config, id: &str, catalog: Option<&AcpCatalog>) -> ModelMeta {
    let route = catalog.and_then(|c| {
        c.routes()
            .find(|r| id.split_once('/').is_some_and(|(_, m)| r.model == m))
    });
    ModelMeta {
        default_effort: cfg.acp_effort(id),
        efforts: route.map(|r| r.enabled_efforts.iter().copied().collect()),
        ..Default::default()
    }
}

/// Explicit, qualified routes can start without the disposable catalog. The
/// live agent must confirm every selection before Ion commits prompt intent.
pub(super) fn select(
    home: &IonHome,
    cfg: &Config,
    spec: &str,
    literal: bool,
) -> Result<Option<super::startup::Selection>> {
    let Some((provider_id, _)) = spec.split_once('/') else {
        return Ok(None);
    };
    let Some(peer) = provider(cfg, provider_id) else {
        return Ok(None);
    };
    let catalog = acp::cached(home, &peer);
    let (id, suffix) = if literal {
        (spec, None)
    } else {
        let ids: Vec<_> = catalog
            .iter()
            .flat_map(AcpCatalog::routes)
            .map(|r| format!("{provider_id}/{}", r.model))
            .collect();
        let query = ModelQuery::resolve(spec, ids.iter().map(String::as_str));
        (query.name, query.effort)
    };
    let (_, model) = id
        .split_once('/')
        .ok_or_else(|| input("expected PROVIDER/MODEL"))?;
    if model.is_empty()
        || model.len() > 1024
        || model.trim() != model
        || model.chars().any(char::is_control)
    {
        return Err(input("invalid ACP model ID").into());
    }
    let meta = meta(cfg, id, catalog.as_ref());
    Ok(Some(super::startup::Selection {
        model: ModelRef {
            provider: ProviderId(peer.id.clone()),
            model: ModelId(model.into()),
        },
        source: super::startup::Source::Agent(peer, meta),
        effort: suffix,
        notice: None,
    }))
}
