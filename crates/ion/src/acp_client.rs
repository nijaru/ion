mod output;
use crate::{Result, args::AcpConnectArgs, headless, setup::workspace, shutdown};
use ion_agent::CancellationToken;
use ion_proto::{
    acp::client::{AcpClient, AgentInfo, ClientConfig, PeerSession, PromptBlock},
    stdio,
};
use output::{Event, OUTPUT_TIMEOUT, Updates};
use serde_json::{Value, json};
use std::{
    io::{self, IsTerminal},
    path::{Path, PathBuf},
};
use tokio::time::timeout;

const MODE: &str = "ACP connect";

fn images(paths: &[PathBuf]) -> io::Result<Vec<PromptBlock>> {
    let mut images = ion_ui::PromptImages::default();
    paths
        .iter()
        .map(|path| {
            let image = images.read(path)?;
            Ok(PromptBlock::Image {
                media_type: image.media_type,
                data_b64: image.data_b64,
            })
        })
        .collect()
}

async fn attach_images(
    first: &mut Vec<PromptBlock>,
    load: impl FnOnce() -> io::Result<Vec<PromptBlock>> + Send + 'static,
    stop: impl Future<Output = crate::Stop>,
) -> Result<Option<crate::Stop>> {
    // Tokio waits for spawn_blocking jobs at runtime shutdown. A stalled
    // filesystem read must not keep this one-shot CLI process alive.
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new().spawn(move || {
        let _ = tx.send(load());
    })?;
    tokio::select! {
        biased;
        reason = stop => Ok(Some(reason)),
        images = rx => {
            first.extend(images??);
            Ok(None)
        }
    }
}

#[tokio::test]
async fn shutdown_does_not_wait_for_a_blocked_image_read() -> Result<()> {
    use crate::Stop;
    use std::time::Duration;
    for reason in [Stop::Timeout(1), Stop::Signal(130)] {
        let (started, reading) = tokio::sync::oneshot::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let mut first = Vec::new();
        let load = move || {
            let _ = started.send(());
            let _ = blocked.recv_timeout(Duration::from_secs(5));
            Ok(vec![PromptBlock::Text("late".into())])
        };
        let stopped = timeout(
            Duration::from_secs(2),
            attach_images(&mut first, load, async {
                let _ = reading.await;
                reason
            }),
        )
        .await??;
        release.send(())?;
        assert!(stopped.is_some());
        assert!(first.is_empty());
    }
    Ok(())
}

pub async fn run(mut args: AcpConnectArgs, cwd: Option<PathBuf>, json: bool) -> Result<u8> {
    let stop = shutdown(args.timeout)?;
    tokio::pin!(stop);
    let prompts = if args.list_options {
        Vec::new()
    } else {
        tokio::select! {
            biased;
            reason = &mut stop => return reason.exit(MODE, Ok(())),
            res = headless::prompts(std::mem::take(&mut args.prompt), !args.image.is_empty()) => res?,
        }
    };
    let mut prompts: Vec<_> = prompts
        .into_iter()
        .map(|s| vec![PromptBlock::Text(s)])
        .collect();
    if !args.image.is_empty() {
        if prompts.is_empty() {
            prompts.push(Vec::new());
        }
        let paths = std::mem::take(&mut args.image);
        if let Some(reason) =
            attach_images(&mut prompts[0], move || images(&paths), &mut stop).await?
        {
            return reason.exit(MODE, Ok(()));
        }
    }
    let cwd = workspace(cwd)?;
    let program = if args.program.is_relative()
        && args
            .program
            .parent()
            .is_some_and(|p| !p.as_os_str().is_empty())
    {
        std::env::current_dir()?.join(&args.program)
    } else {
        args.program.clone()
    };
    let mut cfg = ClientConfig::new(program);
    cfg.args = std::mem::take(&mut args.args);
    cfg.cwd = Some(cwd.clone());
    cfg.permission_policy = args.permission.into();
    let drain_timeout = cfg.cancel_timeout + OUTPUT_TIMEOUT;
    let out = stdio::stdout()?;
    if let Some(reason) = crate::ready_stop(stop.as_mut()).await {
        return reason.exit(MODE, Ok(()));
    }
    for blocks in &prompts {
        AcpClient::validate_prompt(args.session_id.as_deref(), blocks)?;
    }
    let client = AcpClient::spawn(cfg).await?;
    let cancel = CancellationToken::new();
    let (updates, drain) = output::channel(&cancel, json, out, io::stdout().is_terminal());
    let work = async {
        let peer = async {
            let res = exchange(&client, args, &cwd, prompts, updates, json, &cancel).await;
            let closed = client.close().await;
            res?;
            closed?;
            Ok(())
        };
        let output = async {
            tokio::pin!(drain);
            let res = tokio::select! {
                res = &mut drain => res,
                () = cancel.cancelled() => timeout(drain_timeout, drain).await?,
            };
            if res.is_err() {
                cancel.cancel();
            }
            res
        };
        let (peer, output) = tokio::join!(peer, output);
        output.and(peer)
    };
    tokio::pin!(work);
    tokio::select! {
        biased;
        reason = &mut stop => {
            cancel.cancel();
            reason.exit(MODE, work.await)
        }
        res = &mut work => res.map(|()| 0),
    }
}

async fn exchange(
    client: &AcpClient,
    args: AcpConnectArgs,
    cwd: &Path,
    prompts: Vec<Vec<PromptBlock>>,
    mut updates: Updates<'_>,
    json: bool,
    cancel: &CancellationToken,
) -> Result<()> {
    let start = async {
        let agent = client.initialize().await?;
        if !agent.prompt_image
            && prompts
                .first()
                .into_iter()
                .flatten()
                .any(|b| matches!(b, PromptBlock::Image { .. }))
        {
            return Err(io::Error::other("ACP peer does not advertise image prompts").into());
        }
        let load = agent.load_session;
        if json {
            updates
                .send(Event::Initialized {
                    agent: agent_info(agent),
                })
                .await?;
        }
        if let Some(method) = args.auth {
            client.authenticate(&method).await?;
        }
        let mut session = if let Some(id) = args.session_id {
            if !load {
                return Err(io::Error::other("ACP peer does not advertise loadSession").into());
            }
            client
                .load_session(&id, cwd, |update| {
                    if json {
                        updates.push(&id, update);
                    }
                })
                .await?
        } else {
            client.new_session(cwd).await?
        };
        client.configure(&mut session, &args.set).await?;
        Ok(session)
    };
    let session: Option<Result<PeerSession>> = tokio::select! {
        biased;
        () = cancel.cancelled() => None,
        res = start => Some(res),
    };
    updates.check()?;
    let Some(session) = session else {
        return Ok(());
    };
    let session = session?;
    let id = session.id;
    if json || args.list_options {
        updates
            .send(Event::Session {
                session_id: id.clone(),
                config_options: args.list_options.then_some(session.config_options),
            })
            .await?;
    }
    for blocks in prompts {
        if cancel.is_cancelled() {
            break;
        }
        let res = client
            .prompt(&id, blocks, cancel.clone(), |update| {
                updates.push(&id, update);
            })
            .await;
        updates.check()?;
        let end = if json {
            let end = res?;
            updates
                .send(Event::Done {
                    session_id: id.clone(),
                    stop_reason: end.stop_reason.clone(),
                })
                .await?;
            end
        } else {
            updates.send(Event::End).await?;
            res?
        };
        if end.stop_reason != "end_turn" {
            if cancel.is_cancelled() {
                break;
            }
            return Err(
                io::Error::other(format!("ACP prompt stopped with {}", end.stop_reason)).into(),
            );
        }
    }
    Ok(())
}

fn agent_info(agent: AgentInfo) -> Value {
    let methods: Vec<_> = agent
        .auth_methods
        .into_iter()
        .map(|m| json!({"id": m.id, "name": m.name, "description": m.description}))
        .collect();
    json!({
        "name": agent.name,
        "version": agent.version,
        "protocol_version": agent.protocol_version,
        "load_session": agent.load_session,
        "prompt_image": agent.prompt_image,
        "auth_methods": methods,
    })
}
