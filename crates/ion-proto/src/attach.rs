//! Optional, same-user, read-only follow of one open owner. The socket
//! accepts no requests: granting observation never grants session control.
use std::{
    fs, io,
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt},
    path::PathBuf,
    sync::{Arc, Weak},
};

use ion_agent::{Entry, Notice, Seq, SessionClient, TurnOutcome};
use nix::unistd::Uid;
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncReadExt, BufReader},
    net::{UnixListener, UnixStream},
    task::{JoinHandle, JoinSet},
    time::timeout,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{ProtoError, framing};

const READERS: usize = 8;
const TEXT: usize = 64 * 1024;

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Update {
    Attached {
        id: String,
        session: String,
        after: Seq,
    },
    Committed {
        seq: Seq,
        summary: String,
    },
    Live {
        rev: Seq,
        tools: usize,
        text: String,
    },
}

fn path(id: Uuid) -> io::Result<PathBuf> {
    let uid = Uid::effective().as_raw();
    // Use a sticky parent independent of cwd, HOME and TMPDIR. Refuse
    // symlinked or shared directories before binding or connecting.
    let dir = PathBuf::from(format!("/tmp/ion-views-{uid}"));
    match fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => (),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e),
    }
    let meta = dir.symlink_metadata()?;
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
        return Err(io::Error::other(
            "expected a private view directory owned by this user",
        ));
    }
    Ok(dir.join(id.simple().to_string()))
}

fn verify(socket: &UnixStream) -> io::Result<()> {
    if socket.peer_cred()?.uid() != Uid::effective().as_raw() {
        return Err(io::Error::other("local view belongs to another user"));
    }
    Ok(())
}

struct Endpoint {
    path: PathBuf,
    file: fs::Metadata,
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        if let Ok(now) = self.path.symlink_metadata()
            && now.file_type().is_socket()
            && now.dev() == self.file.dev()
            && now.ino() == self.file.ino()
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[must_use]
pub struct Share {
    id: Uuid,
    cancel: CancellationToken,
    worker: JoinHandle<io::Result<()>>,
}

impl Share {
    /// A fresh address and starting cut for every opt-in. A reattachment
    /// replays only commits since that cut, then follows the live tail.
    pub async fn start(session: &Arc<SessionClient>) -> Result<Self, ProtoError> {
        let after = session.revision().await?;
        let id = Uuid::now_v7();
        let path = path(id)?;
        let socket = UnixListener::bind(&path)?;
        let endpoint = Endpoint {
            file: path.symlink_metadata()?,
            path,
        };
        let cancel = CancellationToken::new();
        let worker = tokio::spawn(serve(
            endpoint,
            socket,
            Arc::downgrade(session),
            id,
            after,
            cancel.clone(),
        ));
        Ok(Self { id, cancel, worker })
    }

    pub fn id(&self) -> Uuid {
        self.id
    }

    pub async fn close(mut self) -> io::Result<()> {
        self.cancel.cancel();
        (&mut self.worker).await.map_err(io::Error::other)?
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

async fn serve(
    _endpoint: Endpoint,
    socket: UnixListener,
    owner: Weak<SessionClient>,
    id: Uuid,
    after: Seq,
    cancel: CancellationToken,
) -> io::Result<()> {
    let mut readers = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            () = cancel.cancelled() => break,
            Some(_) = readers.join_next(), if !readers.is_empty() => {}
            result = socket.accept() => {
                let (stream, _) = result?;
                if readers.len() >= READERS || verify(&stream).is_err() { continue; }
                let Some(session) = owner.upgrade() else { break };
                let hello = Update::Attached { id: id.to_string(), session: session.id().0.clone(), after };
                readers.spawn(publish(stream, hello, session.follow(after)));
            }
        }
    }
    readers.shutdown().await;
    Ok(())
}

// The only projection that crosses the socket. Do not serialize records
// (operator inputs, tool arguments, reasoning, provider metadata or images).
fn project(notice: Notice) -> Option<Update> {
    match notice {
        Notice::Live { rev, tail, .. } => Some(Update::Live {
            rev,
            tools: tail.active_tools.len(),
            text: snippet([tail.text.as_str()]),
        }),
        Notice::Committed(record) => {
            let summary = match record.entry {
                Entry::TurnStarted { turn, .. } => format!("turn {} started", turn.0),
                Entry::OperatorStarted { .. } => "operator command".into(),
                Entry::AssistantCommitted { msg, .. } => {
                    let text = snippet(msg.parts.iter().filter_map(ion_ai::ContentPart::text));
                    if text.is_empty() {
                        return None;
                    }
                    format!("assistant: {text}")
                }
                Entry::ToolIntent { tool, .. } => format!("{tool} requested"),
                Entry::ToolResult { tool, status, .. } => format!("{tool}: {status:?}"),
                Entry::TurnEnded { turn, outcome, .. } => {
                    let result = match outcome {
                        TurnOutcome::Completed => "completed",
                        TurnOutcome::Failed(_) => "failed",
                        TurnOutcome::Stopped => "stopped",
                        TurnOutcome::MaxTokens => "output limit",
                    };
                    format!("turn {} {result}", turn.0)
                }
                _ => return None,
            };
            Some(Update::Committed {
                seq: record.seq,
                summary,
            })
        }
        _ => None,
    }
}

fn snippet<'a>(parts: impl IntoIterator<Item = &'a str>) -> String {
    let mut out = String::new();
    for part in parts {
        let room = TEXT - out.len();
        if part.len() > room {
            out.push_str(&part[..part.floor_char_boundary(room)]);
            out.push_str("… [clipped]");
            break;
        }
        out.push_str(part);
    }
    out
}

async fn publish(
    mut stream: UnixStream,
    hello: Update,
    mut feed: ion_agent::Feed,
) -> Result<(), ProtoError> {
    let (mut read, mut write) = stream.split();
    let send = async {
        framing::write_json_line(&mut write, &hello).await?;
        loop {
            if let Some(update) = project(feed.next().await?) {
                timeout(
                    framing::OUTPUT_TIMEOUT,
                    framing::write_json_line(&mut write, &update),
                )
                .await
                .map_err(|_| ProtoError::Backpressure)??;
            }
        }
    };
    // Retire even a quiet reader immediately on EOF or unexpected input.
    tokio::select! {
        _ = read.read_u8() => Ok(()),
        result = send => result,
    }
}

pub struct Attachment {
    stream: BufReader<UnixStream>,
    buf: Vec<u8>,
}

impl Attachment {
    pub async fn open(id: Uuid) -> Result<(Self, Update), ProtoError> {
        let stream = UnixStream::connect(path(id)?).await?;
        verify(&stream)?;
        let mut view = Self {
            stream: BufReader::new(stream),
            buf: Vec::new(),
        };
        let hello = timeout(framing::OUTPUT_TIMEOUT, view.next())
            .await
            .map_err(|_| ProtoError::Timeout("local attachment"))??;
        if matches!(&hello, Some(Update::Attached { id: actual, .. }) if *actual == id.to_string())
            && let Some(update) = hello
        {
            return Ok((view, update));
        }
        Err(ProtoError::InvalidRequest(
            "view unavailable or wrong attachment ID",
        ))
    }

    pub async fn next(&mut self) -> Result<Option<Update>, ProtoError> {
        if framing::read_peer_line(&mut self.stream, &mut self.buf)
            .await?
            .is_none()
        {
            return Ok(None);
        }
        Ok(Some(serde_json::from_slice(&self.buf)?))
    }
}
