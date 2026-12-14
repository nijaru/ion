mod output;
use crate::{Result, args::AcpConnectArgs, headless, setup::workspace, shutdown};
use base64::{Engine, engine::general_purpose::STANDARD};
use ion_proto::{
    acp::client::{AcpClient, AgentInfo, ClientConfig, PromptBlock},
    stdio,
};
use ion_runtime::CancellationToken;
use output::{Event, OUTPUT_TIMEOUT, Updates};
use serde_json::{Value, json};
use std::{
    io::{self, IsTerminal, Read},
    path::{Path, PathBuf},
};
use tokio::time::timeout;

const MODE: &str = "ACP connect";

// Leave room for stdin and JSON framing in ACP's 4 MiB line after base64 expansion.
const IMAGE_BYTES: usize = 2 * 1024 * 1024;

fn images(paths: &[PathBuf]) -> io::Result<Vec<PromptBlock>> {
    let mut room = IMAGE_BYTES;
    let mut blocks = Vec::new();
    for path in paths {
        if !path.is_file() {
            return Err(io::Error::other(format!(
                "--image {}: expected a regular file",
                path.display()
            )));
        }
        let mut buf = Vec::new();
        std::fs::File::open(path)?
            .take(room as u64 + 1)
            .read_to_end(&mut buf)?;
        if buf.len() > room {
            return Err(io::Error::other("--image exceeds 2 MiB total"));
        }
        room -= buf.len();
        let mime = match buf.as_slice() {
            bytes if bytes.starts_with(b"\x89PNG\r\n\x1a\n") => "image/png",
            [0xff, 0xd8, 0xff, ..] => "image/jpeg",
            bytes if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") => "image/gif",
            bytes if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") => {
                "image/webp"
            }
            _ => {
                return Err(io::Error::other(format!(
                    "--image {}: unsupported image format",
                    path.display()
                )));
            }
        };
        blocks.push(PromptBlock::Image {
            media_type: mime.into(),
            data_b64: STANDARD.encode(&buf),
        });
    }
    Ok(blocks)
}

pub async fn run(mut args: AcpConnectArgs, cwd: Option<PathBuf>, json: bool) -> Result<u8> {
    let stop = shutdown(args.timeout)?;
    tokio::pin!(stop);
    let prompts = tokio::select! {
        biased;
        reason = &mut stop => return reason.exit(MODE, Ok(())),
        res = headless::prompts(std::mem::take(&mut args.prompt), !args.image.is_empty()) => res?,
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
        prompts[0].extend(tokio::task::spawn_blocking(move || images(&paths)).await??);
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
    let client = AcpClient::spawn(cfg)?;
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
            && prompts[0]
                .iter()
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
        if let Some(id) = args.session_id {
            if !load {
                return Err(io::Error::other("ACP peer does not advertise loadSession").into());
            }
            client
                .load_session(&id, cwd, |update| {
                    if json {
                        updates.push(&id, update);
                    }
                })
                .await?;
            Ok(id)
        } else {
            Ok(client.new_session(cwd).await?)
        }
    };
    let id: Option<Result<String>> = tokio::select! {
        biased;
        () = cancel.cancelled() => None,
        res = start => Some(res),
    };
    updates.check()?;
    let Some(id) = id else { return Ok(()) };
    let id = id?;
    if json {
        updates
            .send(Event::Session {
                session_id: id.clone(),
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
