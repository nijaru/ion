use std::{
    io::{self, IsTerminal},
    path::{Path, PathBuf},
    time::Duration,
};

use ion_proto::{
    acp::client::{AcpClient, AgentInfo, ClientConfig, PromptBlock, SessionUpdate},
    stdio,
};
use ion_runtime::CancellationToken;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncWrite, AsyncWriteExt},
    sync::mpsc,
    time::timeout,
};

use crate::{
    Result, args::AcpConnectArgs, headless, setup::workspace, shutdown, terminal_text::Filter,
};

const MODE: &str = "ACP connect";
const OUTPUT_QUEUE: usize = 1024;
const OUTPUT_TIMEOUT: Duration = Duration::from_secs(2);

pub async fn run(mut args: AcpConnectArgs, cwd: Option<PathBuf>, json: bool) -> Result<u8> {
    let stop = shutdown(args.timeout)?;
    tokio::pin!(stop);
    let prompts = tokio::select! {
        biased;
        reason = &mut stop => return reason.exit(MODE, Ok(())),
        res = headless::prompts(std::mem::take(&mut args.prompt), false) => res?,
    };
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
    let client = AcpClient::spawn(cfg)?;
    let cancel = CancellationToken::new();
    let (tx, rx) = mpsc::channel(OUTPUT_QUEUE);
    let work = async {
        let peer = async {
            let res = exchange(&client, args, &cwd, prompts, tx, json, &cancel).await;
            let closed = client.close().await;
            res?;
            closed?;
            Ok(())
        };
        let output = async {
            let drain = write(out, rx, io::stdout().is_terminal());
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
    prompts: Vec<String>,
    tx: mpsc::Sender<Event>,
    json: bool,
    cancel: &CancellationToken,
) -> Result<()> {
    let mut updates = Updates {
        tx,
        cancel,
        json,
        err: None,
    };
    let start = async {
        let agent = client.initialize().await?;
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
    for text in prompts {
        if cancel.is_cancelled() {
            break;
        }
        let res = client
            .prompt(
                &id,
                vec![PromptBlock::Text(text)],
                cancel.clone(),
                |update| {
                    updates.push(&id, update);
                },
            )
            .await;
        updates.check()?;
        if json {
            let end = res?;
            updates
                .send(Event::Done {
                    session_id: id.clone(),
                    stop_reason: end.stop_reason,
                })
                .await?;
        } else {
            updates.send(Event::End).await?;
            res?;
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

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Event {
    Initialized {
        agent: Value,
    },
    Session {
        session_id: String,
    },
    Update {
        session_id: String,
        update: SessionUpdate,
    },
    Done {
        session_id: String,
        stop_reason: String,
    },
    #[serde(skip)]
    Text(String),
    #[serde(skip)]
    End,
}

struct Updates<'a> {
    tx: mpsc::Sender<Event>,
    cancel: &'a CancellationToken,
    json: bool,
    err: Option<io::Error>,
}

impl Updates<'_> {
    async fn send(&self, ev: Event) -> Result<()> {
        self.tx
            .send(ev)
            .await
            .map_err(|_| io::Error::other("ACP output closed"))?;
        Ok(())
    }

    fn check(&mut self) -> io::Result<()> {
        self.err.take().map_or(Ok(()), Err)
    }

    fn push(&mut self, id: &str, update: SessionUpdate) {
        if self.err.is_some() {
            return;
        }
        let ev = if self.json {
            Event::Update {
                session_id: id.to_owned(),
                update,
            }
        } else if let SessionUpdate::AgentMessageChunk(text) = update {
            Event::Text(text)
        } else {
            return;
        };
        // ACP callbacks cannot wait for a slow output reader without blocking cancellation.
        if let Err(err) = self.tx.try_send(ev) {
            let msg = match err {
                mpsc::error::TrySendError::Full(_) => "ACP output fell behind peer updates",
                mpsc::error::TrySendError::Closed(_) => "ACP output closed",
            };
            self.err = Some(io::Error::other(msg));
            self.cancel.cancel();
        }
    }
}

async fn write(
    mut out: impl AsyncWrite + Unpin,
    mut rx: mpsc::Receiver<Event>,
    tty: bool,
) -> Result<()> {
    let mut filter = tty.then(Filter::default);
    let mut newline = false;
    while let Some(ev) = rx.recv().await {
        let buf = match ev {
            Event::Text(text) => {
                let text = match &mut filter {
                    Some(f) => f.strip(&text),
                    None => text,
                };
                if text.is_empty() {
                    continue;
                }
                newline = !text.ends_with('\n');
                text.into_bytes()
            }
            Event::End => {
                if let Some(f) = &mut filter {
                    *f = Filter::default();
                }
                if !std::mem::take(&mut newline) {
                    continue;
                }
                vec![b'\n']
            }
            ev => {
                let mut buf = serde_json::to_vec(&ev)?;
                buf.push(b'\n');
                buf
            }
        };
        timeout(OUTPUT_TIMEOUT, async {
            out.write_all(&buf).await?;
            out.flush().await
        })
        .await??;
    }
    if newline {
        timeout(OUTPUT_TIMEOUT, async {
            out.write_all(b"\n").await?;
            out.flush().await
        })
        .await??;
    }
    Ok(())
}
