//! Bind a trusted command from configuration, never from discovery or history.
use ion_agent::ExecutionBackend;
use ion_ai::{Effort, ModelId, ModelRef, ProviderId};
use ion_harness::routes::ModelMeta;
use ion_harness::{
    ChildEnv,
    config::{AcpProvider, Config, IonHome},
    routes::{AcpCatalog, ModelQuery},
};
use ion_proto::acp::{AcpBackend, PeerOptions};
use sha2::{Digest, Sha256};
use std::sync::Arc;

use super::{discover::acp, input, prepare::Selection};
use crate::Result;

pub(super) fn provider(cfg: &Config, id: &str) -> Option<AcpProvider> {
    cfg.acp.iter().find(|p| p.id == id).cloned()
}

pub(super) fn identity(peer: &AcpProvider) -> Result<String> {
    Ok(format!(
        "acp{}:{:x}",
        if peer.tool_bridge { "+tools" } else { "" },
        Sha256::digest(serde_json::to_vec(&(&peer.id, &peer.command))?)
    ))
}

#[test]
fn bridge_toggle_changes_session_identity() -> Result<()> {
    let mut peer = AcpProvider::antigravity("agy");
    let plain = identity(&peer)?;
    peer.tool_bridge = true;
    assert_ne!(plain, identity(&peer)?);
    peer.tool_bridge = false;
    assert_eq!(plain, identity(&peer)?);
    Ok(())
}

/// An owner constraint is independent of an explicit model query.
pub(super) enum Agent<'a> {
    Native(&'a Config),
    Peer(&'a AcpProvider),
}

impl<'a> Agent<'a> {
    pub fn lookup(cfg: &'a Config, id: &str) -> Result<Self> {
        if id == "ion" {
            return Ok(Self::Native(cfg));
        }
        let peer = cfg
            .acp
            .iter()
            .find(|p| p.id == id)
            .ok_or_else(|| input(format!("Unknown agent {id}; configure it with /agent")))?;
        Ok(Self::Peer(peer))
    }

    fn owns(&self, provider: &str) -> bool {
        match self {
            Self::Native(cfg) => !cfg.acp.iter().any(|p| p.id == provider),
            Self::Peer(peer) => peer.id == provider,
        }
    }

    pub fn accepts(&self, saved: &ion_session::sqlite::ReopenIdentity) -> Result<bool> {
        if !saved
            .model
            .as_ref()
            .is_some_and(|m| self.owns(&m.provider.0))
        {
            return Ok(false);
        }
        Ok(match (&saved.agent, self) {
            (None, _) => true,
            (Some(binding), Self::Peer(peer)) => binding.peer_id == identity(peer)?,
            (Some(_), Self::Native(_)) => false,
        })
    }

    pub fn qualify(&self, spec: &str) -> Result<String> {
        match self {
            Self::Native(_) if spec.split_once('/').is_some_and(|(p, _)| !self.owns(p)) => {
                Err(input("--agent ion requires a native model").into())
            }
            Self::Peer(peer) if !spec.starts_with(&format!("{}/", peer.id)) => {
                Ok(format!("{}/{spec}", peer.id))
            }
            _ => Ok(spec.to_owned()),
        }
    }

    pub fn default_model(&self, cfg: &Config) -> Option<String> {
        cfg.default_model
            .iter()
            .chain(&cfg.last_model)
            .find(|id| id.split_once('/').is_some_and(|(p, _)| self.owns(p)))
            .cloned()
            .or_else(|| match self {
                Self::Native(cfg) => cfg
                    .routes()
                    .next()
                    .map(|r| format!("{}/{}", r.provider, r.model)),
                Self::Peer(peer) => Some(format!("{}/{}", peer.id, ion_agent::AGENT_DEFAULT_MODEL)),
            })
    }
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
    opts.check_peer(peer)?;
    // A changed argv must never inherit another agent's private session ID.
    let identity = identity(peer)?;
    let command = peer.clone();
    let env = env.clone();
    // Recheck the shared credential exclusions on every spawn, including reconnects.
    let backend = AcpBackend::with_connector(identity, move |cwd, policy, server| {
        let config = acp::client_config(&command, &env);
        let cwd = cwd.to_path_buf();
        Box::pin(async move {
            let mut config =
                config.ok_or(ion_proto::ProtoError::InvalidRequest("missing ACP command"))?;
            config.cwd = Some(cwd);
            config.permission_policy = policy;
            config.mcp_servers.extend(server);
            ion_proto::acp::client::AcpClient::spawn(config).await
        })
    });
    let backend = if peer.tool_bridge {
        backend.with_tool_bridge()
    } else {
        backend
    };
    let backend = if opts.inbox.is_some() {
        let live = opts.live.clone();
        let peer = peer.clone();
        backend.on_options(move |update| {
            let snapshot =
                |s| acp::live(&peer, s).unwrap_or_else(|| AcpCatalog::empty(peer.clone()));
            let catalog = match update {
                PeerOptions::Current(session) => Some(snapshot(session)),
                PeerOptions::Rejected {
                    session,
                    model,
                    effort,
                } => {
                    let mut catalog = snapshot(session);
                    catalog.reject_effort(&model.model.0, effort);
                    Some(catalog)
                }
                PeerOptions::Closed => None,
            };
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
    let levels = catalog.and_then(|c| c.efforts(id.split_once('/')?.1));
    controls(cfg, id, levels)
}

pub(super) fn controls(cfg: &Config, id: &str, levels: Option<&[Effort]>) -> ModelMeta {
    ModelMeta {
        default_effort: cfg.acp_effort(id),
        // An unprobed peer has no confirmed choices beyond its own default.
        efforts: levels.unwrap_or_default().iter().copied().collect(),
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
) -> Result<Option<Selection>> {
    let Some((provider_id, model_id)) = spec.split_once('/') else {
        return Ok(None);
    };
    // A configured peer reserves its namespace even before discovery. Never
    // reinterpret a mistyped command owner as a native proxy's literal ID.
    let Some(peer) = cfg
        .acp
        .iter()
        .find(|p| p.id == provider_id || (!literal && p.id.eq_ignore_ascii_case(provider_id)))
    else {
        return Ok(None);
    };
    if provider_id != peer.id {
        return Err(input(format!(
            "ACP agent IDs are case-sensitive; use {}/{model_id}",
            peer.id
        ))
        .into());
    }
    let (id, suffix) = if literal {
        (spec, None)
    } else {
        let ids: Vec<_> = acp::cached(home, peer)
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
    let model = ModelRef {
        provider: ProviderId(peer.id.clone()),
        model: ModelId(model.into()),
    };
    Ok(Some(Selection::agent(peer.clone(), model, suffix)))
}
