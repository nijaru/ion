use std::{
    io::{self, IsTerminal, Read},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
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
const OUTPUT_BYTES: usize = 8 * 1024 * 1024;
const OUTPUT_TIMEOUT: Duration = Duration::from_secs(2);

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
            data_b64: base64(&buf),
        });
    }
    Ok(blocks)
}

fn base64(bytes: &[u8]) -> String {
    const DIGITS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let mut buf = [0; 4];
        buf[1..=chunk.len()].copy_from_slice(chunk);
        let n = u32::from_be_bytes(buf);
        for i in 0..4 {
            out.push(if i > chunk.len() {
                '='
            } else {
                DIGITS[((n >> (18 - i * 6)) & 63) as usize] as char
            });
        }
    }
    out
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
    let (tx, rx) = mpsc::channel(OUTPUT_QUEUE);
    let queued_bytes = Arc::new(AtomicUsize::new(0));
    let peer_bytes = queued_bytes.clone();
    let work = async {
        let peer = async {
            let res = exchange(&client, args, &cwd, prompts, tx, peer_bytes, json, &cancel).await;
            let closed = client.close().await;
            res?;
            closed?;
            Ok(())
        };
        let output = async {
            let drain = write(out, rx, queued_bytes, io::stdout().is_terminal());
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

#[allow(clippy::too_many_arguments)]
async fn exchange(
    client: &AcpClient,
    args: AcpConnectArgs,
    cwd: &Path,
    prompts: Vec<Vec<PromptBlock>>,
    tx: mpsc::Sender<Queued>,
    queued_bytes: Arc<AtomicUsize>,
    json: bool,
    cancel: &CancellationToken,
) -> Result<()> {
    let mut updates = Updates::new(tx, queued_bytes, OUTPUT_BYTES, cancel, json);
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
    End,
}

enum Queued {
    Json(Vec<u8>),
    Text(String),
    End,
}

impl Queued {
    fn bytes(&self) -> usize {
        match self {
            Self::Json(buf) => buf.len(),
            Self::Text(text) => text.len(),
            Self::End => 0,
        }
    }
}

struct Updates<'a> {
    tx: mpsc::Sender<Queued>,
    queued_bytes: Arc<AtomicUsize>,
    max_bytes: usize,
    cancel: &'a CancellationToken,
    json: bool,
    err: Option<io::Error>,
}

impl<'a> Updates<'a> {
    fn new(
        tx: mpsc::Sender<Queued>,
        queued_bytes: Arc<AtomicUsize>,
        max_bytes: usize,
        cancel: &'a CancellationToken,
        json: bool,
    ) -> Self {
        Self {
            tx,
            queued_bytes,
            max_bytes,
            cancel,
            json,
            err: None,
        }
    }

    async fn send(&self, ev: Event) -> Result<()> {
        let item = match ev {
            Event::End => Queued::End,
            ev => {
                let mut buf = serde_json::to_vec(&ev)?;
                buf.push(b'\n');
                Queued::Json(buf)
            }
        };
        let bytes = item.bytes();
        self.queued_bytes.fetch_add(bytes, Ordering::AcqRel);
        if self.tx.send(item).await.is_err() {
            self.queued_bytes.fetch_sub(bytes, Ordering::AcqRel);
            return Err(io::Error::other("ACP output closed").into());
        }
        Ok(())
    }

    fn check(&mut self) -> io::Result<()> {
        self.err.take().map_or(Ok(()), Err)
    }

    fn push(&mut self, id: &str, update: SessionUpdate) {
        if self.err.is_some() {
            return;
        }
        let item = if self.json {
            let Ok(mut buf) = serde_json::to_vec(&Event::Update {
                session_id: id.to_owned(),
                update,
            }) else {
                self.err = Some(io::Error::other("failed to encode ACP update"));
                self.cancel.cancel();
                return;
            };
            buf.push(b'\n');
            Queued::Json(buf)
        } else {
            match update {
                SessionUpdate::AgentMessageChunk(text) => Queued::Text(text),
                // Separate text across tool steps without adding blank lines before the first chunk.
                SessionUpdate::ToolCall { .. } => Queued::End,
                _ => return,
            }
        };
        let bytes = item.bytes();
        // ACP callbacks cannot wait for a slow output reader without blocking cancellation.
        if !reserve_bytes(&self.queued_bytes, bytes, self.max_bytes) {
            self.err = Some(io::Error::other("ACP output fell behind peer updates"));
            self.cancel.cancel();
            return;
        }
        if let Err(err) = self.tx.try_send(item) {
            self.queued_bytes.fetch_sub(bytes, Ordering::AcqRel);
            let msg = match err {
                mpsc::error::TrySendError::Full(_) => "ACP output fell behind peer updates",
                mpsc::error::TrySendError::Closed(_) => "ACP output closed",
            };
            self.err = Some(io::Error::other(msg));
            self.cancel.cancel();
        }
    }
}

fn reserve_bytes(queued: &AtomicUsize, bytes: usize, limit: usize) -> bool {
    let mut cur = queued.load(Ordering::Relaxed);
    loop {
        let Some(next) = cur.checked_add(bytes) else {
            return false;
        };
        if next > limit {
            return false;
        }
        match queued.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Relaxed) {
            Ok(_) => return true,
            Err(actual) => cur = actual,
        }
    }
}

async fn write(
    mut out: impl AsyncWrite + Unpin,
    mut rx: mpsc::Receiver<Queued>,
    queued_bytes: Arc<AtomicUsize>,
    tty: bool,
) -> Result<()> {
    let mut filter = tty.then(Filter::default);
    let mut newline = false;
    while let Some(ev) = rx.recv().await {
        let bytes = ev.bytes();
        let res: Result<()> = async {
            let buf = match ev {
                Queued::Text(text) => {
                    let text = match &mut filter {
                        Some(f) => f.strip(&text),
                        None => text,
                    };
                    if text.is_empty() {
                        return Ok(());
                    }
                    newline = !text.ends_with('\n');
                    text.into_bytes()
                }
                Queued::End => {
                    if let Some(f) = &mut filter {
                        *f = Filter::default();
                    }
                    if !std::mem::take(&mut newline) {
                        return Ok(());
                    }
                    vec![b'\n']
                }
                Queued::Json(buf) => buf,
            };
            timeout(OUTPUT_TIMEOUT, async {
                out.write_all(&buf).await?;
                out.flush().await
            })
            .await??;
            Ok(())
        }
        .await;
        queued_bytes.fetch_sub(bytes, Ordering::AcqRel);
        res?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregate_byte_budget_bounds_queued_updates_and_cancels() {
        let (tx, _rx) = mpsc::channel(OUTPUT_QUEUE);
        let queued = Arc::new(AtomicUsize::new(0));
        let cancel = CancellationToken::new();
        let mut updates = Updates::new(tx, queued.clone(), 64, &cancel, false);
        updates.push("s", SessionUpdate::AgentMessageChunk("a".repeat(40)));
        assert!(!cancel.is_cancelled());
        assert_eq!(queued.load(Ordering::Acquire), 40);
        updates.push("s", SessionUpdate::AgentMessageChunk("b".repeat(40)));
        assert!(cancel.is_cancelled());
        assert_eq!(queued.load(Ordering::Acquire), 40);
        let err = updates.check().unwrap_err();
        assert!(err.to_string().contains("fell behind"));
    }
}
