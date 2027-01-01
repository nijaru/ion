use std::{
    env, io,
    path::Path,
    process::Stdio,
    time::{Duration, SystemTime},
};

use futures_util::{StreamExt, stream};
use ion_agent::process::Process;
use ion_harness::{
    ChildEnv,
    config::{AcpProvider, Config, IonHome},
    resources::credential_names,
    routes::AcpCatalog,
};
use ion_proto::acp::client::{AcpClient, ClientConfig, PeerSession};
use serde::{Deserialize, Serialize};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

use super::{BODY_LIMIT, disk};

const DEADLINE: Duration = Duration::from_secs(10);

// The cache holds only advertised choices. Never take a command from disk.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Listing {
    efforts: Option<(String, Vec<ion_ai::Effort>)>,
    option: Option<String>,
    choices: Vec<(String, String)>,
}

impl Listing {
    fn catalog(&self, peer: &AcpProvider) -> Option<AcpCatalog> {
        if self.choices.is_empty() {
            return None;
        }
        let catalog = AcpCatalog::new(peer.clone(), self.option.clone(), &self.choices)?;
        Some(match &self.efforts {
            Some((current, levels)) => catalog.with_efforts(current, levels),
            None => catalog,
        })
    }
}

#[derive(Serialize, Deserialize)]
struct Snapshot {
    started: SystemTime,
    listing: Listing,
}

pub(crate) fn cached(home: &IonHome, peer: &AcpProvider) -> Option<AcpCatalog> {
    disk::read::<Snapshot>(home, peer)?.listing.catalog(peer)
}

impl Snapshot {
    // Return the winning catalog if a later refresh already published.
    fn publish(self, home: &IonHome, peer: &AcpProvider) -> io::Result<Option<AcpCatalog>> {
        let _lock = disk::publication_lock(home, peer)?;
        if let Some(current) = disk::read::<Self>(home, peer)
            && current.started >= self.started
            && let Some(newer) = current.listing.catalog(peer)
        {
            return Ok(Some(newer));
        }
        disk::write(home, peer, &self)?;
        Ok(None)
    }

    async fn save(self, home: &IonHome, peer: &AcpProvider) -> io::Result<Option<AcpCatalog>> {
        let (home, peer) = (home.clone(), peer.clone());
        tokio::task::spawn_blocking(move || self.publish(&home, &peer)).await?
    }
}

/// Plain listing stays offline, even for explicitly configured commands.
pub(crate) async fn acp_catalogs(home: &IonHome, cfg: &Config, refresh: bool) -> Vec<AcpCatalog> {
    let started = SystemTime::now();
    let env = ChildEnv::new(vec![], credential_names(cfg, None).collect());
    // Publish inside each future. Preserve config order only for rendering,
    // so a stalled peer doesn't delay publication or block the next probe.
    let mut rows: Vec<_> = stream::iter(cfg.acp.iter().enumerate())
        .map(|(index, peer)| {
            let env = &env;
            async move {
                if refresh {
                    if let Some(listing) = probe(peer, env).await
                        && let Some(catalog) = listing.catalog(peer)
                    {
                        let snapshot = Snapshot { started, listing };
                        let winner = match snapshot.save(home, peer).await {
                            Ok(newer) => newer.unwrap_or(catalog),
                            Err(_) => {
                                eprintln!("ion: could not cache models for {}", peer.id);
                                catalog
                            }
                        };
                        return (index, winner);
                    }
                    eprintln!(
                        "ion: could not refresh {}; showing cached models if available",
                        peer.id
                    );
                }
                (
                    index,
                    cached(home, peer).unwrap_or_else(|| AcpCatalog::empty(peer.clone())),
                )
            }
        })
        .buffer_unordered(4)
        .collect()
        .await;
    rows.sort_by_key(|(index, _)| *index);
    rows.into_iter().map(|(_, catalog)| catalog).collect()
}

/// Setup and explicit refresh require fresh, valid results, never a stale cache hit.
pub(crate) async fn refresh_peer(
    home: &IonHome,
    peer: &AcpProvider,
    env: &ChildEnv,
) -> Result<(), String> {
    let started = SystemTime::now();
    let listing = probe(peer, env)
        .await
        .filter(|l| l.catalog(peer).is_some())
        .ok_or_else(|| {
            if peer.id == ion_harness::config::ANTIGRAVITY {
                "Could not list models. Sign in with agy first, then retry /agent".to_owned()
            } else {
                format!(
                    "Could not refresh {}; check the peer command and sign-in",
                    peer.id
                )
            }
        })?;
    Snapshot { started, listing }
        .save(home, peer)
        .await
        .map(|_| ())
        .map_err(|e| format!("Could not cache models: {e}"))
}

pub(crate) fn client_config(peer: &AcpProvider, env: &ChildEnv) -> Option<ClientConfig> {
    let (program, args) = peer.command.split_first()?;
    let mut cfg = ClientConfig::new(program);
    cfg.args = args.to_vec();
    cfg.env_remove = env::vars_os()
        .map(|(key, _)| key)
        .filter(|key| !env.permits(key))
        .collect();
    Some(cfg)
}

async fn probe(peer: &AcpProvider, env: &ChildEnv) -> Option<Listing> {
    // A discovery session needs an absolute cwd, not access to workspace setup.
    let dir = tempfile::tempdir().ok()?;
    let cwd = dir.path().canonicalize().ok()?;
    if let Some(argv) = &peer.models_command {
        return command(argv, env, &cwd).await;
    }
    let mut cfg = client_config(peer, env)?;
    cfg.cwd = Some(cwd.clone());
    cfg.request_timeout = DEADLINE;
    let client = AcpClient::spawn(cfg).await.ok()?;
    let result = async {
        client.initialize().await?;
        client.new_session(&cwd).await
    }
    .await;
    client.close().await.ok()?;
    from_session(&result.ok()?)
}

pub(crate) fn live(peer: &AcpProvider, session: &PeerSession) -> Option<AcpCatalog> {
    from_session(session)?.catalog(peer)
}

fn from_session(session: &PeerSession) -> Option<Listing> {
    let (option, current, choices) = match session.model_select().ok()? {
        Some(model) => {
            let mut choices = model.choices;
            if let Some(id) = model.current
                && !choices.iter().any(|(v, _)| *v == id)
            {
                choices.push((id, id));
            }
            (
                Some(model.id.into()),
                model.current,
                choices
                    .into_iter()
                    .map(|(v, name)| (v.into(), name.into()))
                    .collect(),
            )
        }
        None => (
            None,
            Some(ion_agent::AGENT_DEFAULT_MODEL),
            vec![(ion_agent::AGENT_DEFAULT_MODEL.into(), "Peer default".into())],
        ),
    };
    let listing = Listing {
        efforts: current.map(|id| {
            (
                id.to_owned(),
                ion_ai::Effort::levels()
                    .filter(|&e| session.effort_value(e).is_some())
                    .collect(),
            )
        }),
        option,
        choices,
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
    let mut child = Process::spawn(&mut cmd).await.ok()?;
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
        efforts: None,
        choices,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ion_ai::Effort::{High, Low, Medium, XHigh};

    #[test]
    fn older_refresh_cannot_replace_a_newer_publication() {
        let dir = tempfile::tempdir().unwrap();
        let home = IonHome::new(dir.path().to_owned());
        let peer = AcpProvider::antigravity("agy");
        let snapshot = |secs, listing| Snapshot {
            started: SystemTime::UNIX_EPOCH + Duration::from_secs(secs),
            listing: parse_models(listing).unwrap(),
        };
        let slow = snapshot(1, "old\tOld");
        snapshot(2, "new\tNew").publish(&home, &peer).unwrap();
        let winner = slow.publish(&home, &peer).unwrap().unwrap();
        for catalog in [winner, cached(&home, &peer).unwrap()] {
            assert_eq!(catalog.routes().next().unwrap().model, "new");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fast_peer_publishes_while_older_probe_is_still_in_flight() {
        let dir = tempfile::tempdir().unwrap();
        let home = IonHome::new(dir.path().to_owned());
        let peer = |id: &str, script: &str| AcpProvider {
            id: id.into(),
            tool_bridge: false,
            command: vec!["unused".into()],
            models_command: Some(vec![
                "/bin/sh".into(),
                "-c".into(),
                script.into(),
                dir.path().to_str().unwrap().into(),
            ]),
        };
        let slow = peer(
            "slow",
            r#"
            if mkdir "$0/started" 2>/dev/null; then
                while [ ! -e "$0/release" ]; do sleep 0.02; done
                printf 'old\tOld\n'
            else
                printf 'new\tNew\n'
            fi"#,
        );
        let fast = peer("fast", "printf 'fast\\tFast\\n'");
        let cfg = Config {
            acp: vec![slow.clone(), fast.clone()],
            ..Default::default()
        };
        let race = async {
            while !dir.path().join("started").exists() || cached(&home, &fast).is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(cached(&home, &slow).is_none());
            refresh_peer(&home, &slow, &ChildEnv::default())
                .await
                .unwrap();
            std::fs::write(dir.path().join("release"), "").unwrap();
        };
        let (rows, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(acp_catalogs(&home, &cfg, true), race)
        })
        .await
        .unwrap();
        assert_eq!(rows[0].routes().next().unwrap().model, "new");
        assert_eq!(rows[1].routes().next().unwrap().model, "fast");
        assert_eq!(
            cached(&home, &slow).unwrap().routes().next().unwrap().model,
            "new"
        );
    }

    #[test]
    fn session_efforts_describe_only_the_current_model() {
        use serde_json::json;
        let peer = AcpProvider::antigravity("agy");
        let mut session = PeerSession {
            id: "s".into(),
            config_options: vec![json!({
                "type":"select", "id":"model", "currentValue":"a", "options":[{"value":"a"},{"value":"b"}]
            })],
        };
        for expected in [vec![], vec![High]] {
            let catalog = live(&peer, &session).unwrap();
            assert_eq!(catalog.efforts("default"), Some(expected.as_slice()));
            assert_eq!(catalog.efforts("b"), None);
            let mut routes = catalog.routes();
            assert_eq!(
                routes.next().unwrap().enabled_efforts,
                Some(expected.as_slice())
            );
            assert_eq!(routes.next().unwrap().enabled_efforts, None);
            session
                .config_options
                .push(json!({"type":"select", "id":"effort", "currentValue":"high"}));
        }
    }

    #[test]
    fn literal_default_does_not_inherit_the_current_models_effort() {
        let peer = AcpProvider::antigravity("agy");
        let catalog = parse_models("a\tCurrent\ndefault\tLiteral")
            .unwrap()
            .catalog(&peer)
            .unwrap()
            .with_efforts("a", &[High]);
        assert_eq!(catalog.efforts("default"), None);
        assert_eq!(catalog.efforts("a"), Some([High].as_slice()));
    }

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
        assert_eq!(rows[0].enabled_efforts.unwrap(), [Low, Medium, High]);
        assert_eq!(rows[1].provider.id, "antigravity");
        assert_eq!(rows[1].model, "gemini-4-neon");
        assert_eq!(rows[1].name, "Gemini Neon");
        assert_eq!(rows[1].enabled_efforts.unwrap(), [Low, Medium, High, XHigh]);
        assert_eq!(rows[2].model, "gemini-pro-orchestrator");
        assert_eq!(rows[2].enabled_efforts, None);
        assert_eq!(rows[3].name, "Orchestrator (Neon)");
        assert!(parse_models("not signed in").is_none());
        assert!(parse_models("\tmodel").unwrap().catalog(&peer).is_none());
    }
}
