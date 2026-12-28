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
    cfg.acp.iter().find(|p| p.id == id).cloned()
}

pub(super) fn identity(peer: &AcpProvider) -> Result<String> {
    Ok(format!(
        "acp:{:x}",
        Sha256::digest(serde_json::to_vec(&(&peer.id, &peer.command))?)
    ))
}

/// Qualify an agent-local model without probing a peer or changing the native default.
pub(super) fn agent_model(
    cfg: &Config,
    agent: &str,
    model: Option<&str>,
) -> Result<Option<String>> {
    let mut saved = cfg.default_model.iter().chain(&cfg.last_model);
    if agent == "ion" {
        let native = |id: &str| {
            !id.split_once('/')
                .is_some_and(|(p, _)| provider(cfg, p).is_some())
        };
        if model.is_some_and(|id| !native(id)) {
            return Err(input("--agent ion requires a native model").into());
        }
        return Ok(model
            .map(str::to_owned)
            .or_else(|| saved.find(|id| native(id)).cloned()));
    }
    let peer = provider(cfg, agent)
        .ok_or_else(|| input(format!("Unknown agent {agent}; configure it with /agent")))?;
    let prefix = format!("{}/", peer.id);
    if let Some(model) = model {
        let local = model.strip_prefix(&prefix).unwrap_or(model);
        return Ok(Some(format!("{prefix}{local}")));
    }
    Ok(Some(
        saved
            .find(|id| id.starts_with(&prefix))
            .cloned()
            .unwrap_or_else(|| format!("{prefix}{}", ion_agent::AGENT_DEFAULT_MODEL)),
    ))
}

/// Only the terminal's connected session can supply live choices. Never persist
/// them over an explicit listing (which may include other model families).
#[derive(Clone, Default)]
pub(super) struct Live(Arc<std::sync::Mutex<Option<Arc<AcpCatalog>>>>);

impl Live {
    pub(super) fn catalog(&self, home: &IonHome, peer: &AcpProvider) -> Option<Arc<AcpCatalog>> {
        self.get(peer)
            .or_else(|| acp::cached(home, peer).map(Arc::new))
    }

    pub(super) fn get(&self, peer: &AcpProvider) -> Option<Arc<AcpCatalog>> {
        self.0
            .lock()
            .ok()?
            .as_ref()
            .filter(|c| c.provider == *peer)
            .cloned()
    }
}

pub(super) fn backend(
    opts: &super::Options,
    peer: &AcpProvider,
    env: &ChildEnv,
) -> Result<ExecutionBackend> {
    opts.check_peer()?;
    // A changed argv must never inherit another agent's private session ID.
    let identity = identity(peer)?;
    let command = peer.clone();
    let env = env.clone();
    // Recheck the shared credential exclusions on every spawn, including reconnects.
    let backend = AcpBackend::with_connector(identity, move |cwd, policy| {
        let mut config = acp::client_config(&command, &env)
            .ok_or(ion_proto::ProtoError::InvalidRequest("missing ACP command"))?;
        config.cwd = Some(cwd.to_path_buf());
        config.permission_policy = policy;
        ion_proto::acp::client::AcpClient::spawn(config)
    });
    let backend = if opts.inbox.is_some() {
        let live = opts.live.clone();
        let peer = peer.clone();
        backend.on_options(move |session| {
            let catalog = session
                .map(|s| acp::live(&peer, s).unwrap_or_else(|| AcpCatalog::empty(peer.clone())));
            if let Ok(mut current) = live.0.lock() {
                *current = catalog.map(Arc::new);
            }
        })
    } else {
        backend
    };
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
