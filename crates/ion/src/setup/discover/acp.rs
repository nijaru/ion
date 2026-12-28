use std::{env, path::Path, process::Stdio, time::Duration};

use futures_util::{StreamExt, stream};
use ion_agent::process::Process;
use ion_harness::{
    ChildEnv,
    config::{AcpProvider, Config, IonHome},
    resources::credential_names,
    routes::AcpCatalog,
};
use ion_proto::acp::client::{AcpClient, ClientConfig};
use serde::{Deserialize, Serialize};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

use super::{BODY_LIMIT, disk};

const DEADLINE: Duration = Duration::from_secs(10);

// The cache holds only advertised choices. Never take a command from disk.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Listing {
    option: Option<String>,
    choices: Vec<(String, String)>,
}

impl Listing {
    fn catalog(&self, peer: &AcpProvider) -> Option<AcpCatalog> {
        if self.choices.is_empty() || self.option.is_some() == peer.models_command.is_some() {
            return None;
        }
        AcpCatalog::new(peer.clone(), self.option.clone(), &self.choices)
    }
}

/// Plain listing stays offline, even for explicitly configured commands.
pub(crate) async fn acp_catalogs(home: &IonHome, cfg: &Config, refresh: bool) -> Vec<AcpCatalog> {
    let env = ChildEnv::new(vec![], credential_names(cfg, None).collect());
    stream::iter(cfg.acp_providers())
        .map(|peer| {
            let env = &env;
            async move {
                if refresh {
                    if let Some(listing) = probe(&peer, env).await
                        && let Some(catalog) = listing.catalog(&peer)
                    {
                        if disk::write(home, &peer, &listing).is_err() {
                            eprintln!("ion: could not cache models for {}", peer.id);
                        }
                        return catalog;
                    }
                    eprintln!(
                        "ion: could not refresh {}; showing cached models if available",
                        peer.id
                    );
                }
                disk::read::<Listing>(home, &peer)
                    .and_then(|list| list.catalog(&peer))
                    .unwrap_or_else(|| AcpCatalog::empty(peer))
            }
        })
        .buffered(4)
        .collect()
        .await
}

async fn probe(peer: &AcpProvider, env: &ChildEnv) -> Option<Listing> {
    // A discovery session needs an absolute cwd, not access to workspace setup.
    let dir = tempfile::tempdir().ok()?;
    let cwd = dir.path().canonicalize().ok()?;
    if let Some(argv) = &peer.models_command {
        return command(argv, env, &cwd).await;
    }
    let (program, args) = peer.command.split_first()?;
    let mut cfg = ClientConfig::new(program);
    cfg.args = args.to_vec();
    cfg.cwd = Some(cwd.clone());
    cfg.request_timeout = DEADLINE;
    cfg.env_remove = env::vars_os()
        .map(|(key, _)| key)
        .filter(|key| !env.permits(key))
        .collect();
    let client = AcpClient::spawn(cfg).ok()?;
    let result = async {
        client.initialize().await?;
        client.new_session(&cwd).await
    }
    .await;
    client.close().await.ok()?;
    let session = result.ok()?;
    let model = session.model_select().ok()?;
    let listing = Listing {
        option: Some(model.id.into()),
        choices: model
            .choices
            .into_iter()
            .map(|(value, name)| (value.into(), name.into()))
            .collect(),
    };
    (serde_json::to_vec(&listing).ok()?.len() <= BODY_LIMIT).then_some(listing)
}

async fn command(argv: &[String], env: &ChildEnv, cwd: &Path) -> Option<Listing> {
    let (program, args) = argv.split_first()?;
    let mut cmd = Command::new(program);
    env.apply(cmd.as_std_mut());
    cmd.args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = Process::spawn(&mut cmd).ok()?;
    let mut buf = Vec::new();
    let read = timeout(DEADLINE, async {
        let stdout = child.stdout.take()?;
        stdout
            .take(BODY_LIMIT as u64 + 1)
            .read_to_end(&mut buf)
            .await
            .ok()?;
        if buf.len() > BODY_LIMIT {
            return None;
        }
        child.wait_exit().await.ok()
    })
    .await;
    let settled = child.finish().await;
    settled.cleanup.ok()?;
    read.ok()??;
    if !settled.status.ok()?.success() {
        return None;
    }
    parse_models(std::str::from_utf8(&buf).ok()?)
}

// `agy models` emits ID<TAB>display name. Progress lines are not models.
fn parse_models(output: &str) -> Option<Listing> {
    let choices: Vec<_> = output
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(id, name)| (id.to_owned(), name.to_owned()))
        .collect();
    (!choices.is_empty()).then_some(Listing {
        option: None,
        choices,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ion_ai::Effort::{High, Low, Max, Medium, XHigh};

    #[test]
    fn agy_tsv_groups_only_advertised_efforts_and_keeps_literal_models() {
        let fixture = "Fetching available models...\n\
            gemini-4-neon-high\tGemini Neon (High)\n\
            gemini-4-neon-xhigh\tGemini Neon (XHigh)\n\
            gemini-4-neon-medium\tGemini Neon (Medium)\n\
            gemini-4-neon-low\tGemini Neon (Low)\n\
            gemini-4-carbon-medium\tGemini Carbon (Medium)\n\
            gemini-4-carbon-high\tGemini Carbon (High)\n\
            gemini-4-carbon-low\tGemini Carbon (Low)\n\
            gemini-pro-orchestrator-neon\tOrchestrator (Neon)\n\
            gemini-pro-orchestrator\tOrchestrator (Carbon)\n";
        let listing = parse_models(fixture).unwrap();
        let peer = AcpProvider::antigravity("agy");
        let catalog = listing.catalog(&peer).unwrap();
        let rows: Vec<_> = catalog.routes().collect();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].enabled_efforts, [Low, Medium, High]);
        assert_eq!(rows[1].model_ref().provider.0, "antigravity");
        assert_eq!(rows[1].model, "gemini-4-neon");
        assert_eq!(rows[1].name, "Gemini Neon");
        assert_eq!(rows[1].enabled_efforts, [Low, Medium, High, XHigh]);
        assert_eq!(
            rows[1].peer_value(Some(XHigh)).as_deref(),
            Some("gemini-4-neon-xhigh")
        );
        assert!(rows[1].peer_value(Some(Max)).is_none());
        assert_eq!(
            rows[2].peer_value(None).as_deref(),
            Some("gemini-pro-orchestrator")
        );
        assert_eq!(rows[3].name, "Orchestrator (Neon)");
        assert!(parse_models("not signed in").is_none());
        assert!(parse_models("\tmodel").unwrap().catalog(&peer).is_none());
    }
}
