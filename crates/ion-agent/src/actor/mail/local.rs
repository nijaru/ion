//! One socket per live run. A name is a rendezvous point, not identity:
//! require the same OS user and call the sender's run back to verify that
//! the kernel sees the same process in both directions.
use std::{
    collections::BTreeMap,
    fs, io,
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
    time::Duration,
};

use futures_util::{StreamExt, stream};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    task::JoinSet,
    time::timeout,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{Mail, MailKind, Peer, Route, ToolError, unknown};

#[cfg(test)]
mod tests;

const HELLO: Duration = Duration::from_secs(1);
const DELIVERY: Duration = Duration::from_secs(5);
const MAX_FRAME: usize = 64 * 1024;
const MAX_PEERS: usize = 256;

pub(super) struct Directory {
    pub name: String,
    path: PathBuf,
}

fn uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

fn private(path: &Path) -> io::Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => (),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => (),
        Err(err) => return Err(err),
    }
    let meta = path.symlink_metadata()?;
    if !meta.is_dir() || meta.uid() != uid() || meta.mode() & 0o077 != 0 {
        return Err(io::Error::other(
            "peer directory must be private and owned by this user",
        ));
    }
    Ok(())
}

impl Directory {
    pub fn open(name: &str) -> io::Result<Self> {
        if name.is_empty()
            || name.len() > 32
            || !name
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'-' | b'_'))
        {
            return Err(io::Error::other(
                "peer group must be 1–32 lowercase ASCII letters, digits, '-' or '_'",
            ));
        }
        // A fixed sticky parent keeps paths within Darwin's sockaddr_un and
        // prevents a workspace or a child environment from routing messages.
        let root = PathBuf::from(format!("/tmp/ion-peers-{}", uid()));
        private(&root)?;
        let path = root.join(name);
        private(&path)?;
        Ok(Self {
            name: name.into(),
            path,
        })
    }

    pub fn publish(&self, route: Route) -> Endpoint {
        let path = socket(&self.path, route.peer.run);
        let bound = Bound::bind(path).map(|(bound, listener)| {
            tokio::spawn(serve(listener, self.path.clone(), route));
            bound
        });
        Endpoint(bound)
    }

    // Never hold the recipient's offer deadline open across a sender
    // journal commit. Probe now, then reconnect to the same activation.
    pub async fn target(&self, id: Uuid) -> io::Result<Destination> {
        let conn = self.connect(id).await?;
        Ok(Destination {
            dir: self.path.clone(),
            id,
            activation: conn.activation,
        })
    }

    async fn connect(&self, id: Uuid) -> io::Result<Connection> {
        connect(&self.path, id).await
    }

    pub async fn discover(&self, own: Uuid, peers: &mut BTreeMap<Uuid, Peer>) -> io::Result<()> {
        let dir = self.path.clone();
        let ids = tokio::task::spawn_blocking(move || {
            let mut ids = Vec::new();
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                let Some(id) = entry
                    .file_name()
                    .to_str()
                    .and_then(|s| Uuid::parse_str(s).ok())
                else {
                    continue;
                };
                if entry.file_name() != id.simple().to_string().as_str() || id == own {
                    continue;
                }
                if ids.len() >= MAX_PEERS {
                    return Err(io::Error::other("too many local peer endpoints"));
                }
                ids.push(id);
            }
            Ok(ids)
        })
        .await??;
        let mut results = stream::iter(
            ids.into_iter()
                .filter(|id| !peers.contains_key(id))
                .collect::<Vec<_>>(),
        )
        .map(|id| self.connect(id))
        .buffer_unordered(32);
        while let Some(result) = results.next().await {
            // A crashed owner can leave a pathname. Never unlink someone
            // else's endpoint or count a directory entry as a live peer.
            if let Ok(conn) = result {
                peers.insert(conn.peer.run, conn.peer);
            }
        }
        Ok(())
    }
}

fn socket(dir: &Path, id: Uuid) -> PathBuf {
    dir.join(id.simple().to_string())
}

pub(super) struct Endpoint(io::Result<Bound>);

impl Endpoint {
    pub fn failure(&self) -> Option<String> {
        self.0
            .as_ref()
            .err()
            .map(|err| format!("could not publish messaging endpoint: {err}"))
    }
}

struct Bound {
    path: PathBuf,
    inode: u64,
    device: u64,
}

impl Bound {
    fn bind(path: PathBuf) -> io::Result<(Self, UnixListener)> {
        let listener = UnixListener::bind(&path)?;
        let meta = path.symlink_metadata()?;
        Ok((
            Self {
                path,
                inode: meta.ino(),
                device: meta.dev(),
            },
            listener,
        ))
    }
}

impl Drop for Bound {
    fn drop(&mut self) {
        if let Ok(meta) = self.path.symlink_metadata()
            && meta.file_type().is_socket()
            && meta.ino() == self.inode
            && meta.dev() == self.device
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn process(stream: &UnixStream) -> io::Result<i32> {
    let cred = stream.peer_cred()?;
    cred.pid()
        .filter(|_| cred.uid() == uid())
        .ok_or_else(|| io::Error::other("unverified local peer"))
}

pub(super) struct Destination {
    dir: PathBuf,
    id: Uuid,
    activation: Uuid,
}

impl Destination {
    pub async fn send(
        self,
        mail: Mail,
        text: String,
        cancel: &CancellationToken,
    ) -> Result<UnixStream, ToolError> {
        let conn = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ToolError::Cancelled),
            result = connect(&self.dir,self.id) => result.map_err(|_|super::unavailable())?,
        };
        if conn.activation != self.activation {
            return Err(super::unavailable());
        }
        conn.send(mail, text, cancel).await
    }
}

struct Connection {
    activation: Uuid,
    stream: UnixStream,
    peer: Peer,
    pid: i32,
}

async fn connect(dir: &Path, id: Uuid) -> io::Result<Connection> {
    timeout(HELLO, async {
        let path = socket(dir, id);
        let meta = path.symlink_metadata()?;
        if !meta.file_type().is_socket() || meta.uid() != uid() {
            return Err(io::Error::other("not a peer socket"));
        }
        let mut stream = UnixStream::connect(path).await?;
        let pid = process(&stream)?;
        let (activation, peer): (Uuid, Peer) = read(&mut stream).await?;
        if peer.run != id {
            return Err(io::Error::other("wrong peer"));
        }
        Ok(Connection {
            activation,
            stream,
            peer,
            pid,
        })
    })
    .await?
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Offer {
    from: Uuid,
    id: Uuid,
    kind: MailKind,
    text: String,
}

#[derive(Serialize, Deserialize)]
enum Ack {
    Accepted,
    Refused,
    Unknown,
}

impl Connection {
    async fn send(
        mut self,
        mail: Mail,
        text: String,
        cancel: &CancellationToken,
    ) -> Result<UnixStream, ToolError> {
        let offer = Offer {
            from: mail.from.parse().map_err(|_| super::unavailable())?,
            id: mail.id.parse().map_err(|_| super::unavailable())?,
            kind: mail.kind,
            text,
        };
        if cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        // Once any bytes can have escaped, loss of the receipt isn't refusal.
        let ack = tokio::select! {
            biased;
            ack = timeout(DELIVERY, async {
                write(&mut self.stream, &offer).await?;
                read::<Ack>(&mut self.stream).await
            }) => ack,
            () = cancel.cancelled() => return Err(unknown(&mail.id)),
        };
        match ack {
            Ok(Ok(Ack::Accepted)) => Ok(self.stream),
            Ok(Ok(Ack::Refused)) => Err(ToolError::Failed("peer did not admit the message".into())),
            _ => Err(unknown(&mail.id)),
        }
    }
}

async fn serve(listener: UnixListener, dir: PathBuf, route: Route) {
    let activation = Uuid::now_v7();
    let mut tasks = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            () = route.closed.cancelled() => break,
            Some(_) = tasks.join_next() => (),
            result = listener.accept() => {
                let Ok((stream,_)) = result else {
                    // A transient accept error (e.g. FD pressure) does not retire the run.
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                };
                if tasks.len() < 64 {
                    tasks.spawn(handle(stream,dir.clone(),route.clone(),activation));
                }
            }
        }
    }
    // Closing membership revokes admission, not a receipt already owed.
    drop(listener);
    while tasks.join_next().await.is_some() {}
}

async fn handle(
    mut stream: UnixStream,
    dir: PathBuf,
    route: Route,
    activation: Uuid,
) -> io::Result<()> {
    let pid = process(&stream)?;
    let offer = tokio::select! {
        biased;
        () = route.closed.cancelled() => return Ok(()),
        offer = timeout(DELIVERY, async {
            write(&mut stream, &(activation,&route.peer)).await?;
            read::<Offer>(&mut stream).await
        }) => offer??,
    };
    if offer.from == route.peer.run
        || offer.text.trim().is_empty()
        || offer.text.len() > Mail::MAX_BYTES
    {
        return write(&mut stream, &Ack::Refused).await;
    }
    let Ok(source) = connect(&dir, offer.from).await else {
        return write(&mut stream, &Ack::Refused).await;
    };
    if source.pid != pid {
        return write(&mut stream, &Ack::Refused).await;
    }
    let question = offer.kind == MailKind::Question;
    let mail = Mail {
        id: offer.id.to_string(),
        from: source.peer.run.to_string(),
        to: route.peer.run.to_string(),
        kind: offer.kind,
    };
    drop(source);
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    let result = tokio::select! {
        biased;
        () = disconnected(&mut stream) => return Ok(()),
        r = async { route.reserve()?.deliver(mail, offer.text, cancel).await } => r,
    };
    let ack = match result {
        Ok(()) => Ack::Accepted,
        Err(ToolError::Unknown(_) | ToolError::Cleanup(_)) => Ack::Unknown,
        Err(_) => Ack::Refused,
    };
    write(&mut stream, &ack).await?;
    if question && matches!(ack, Ack::Accepted) {
        tokio::select! {
            () = route.closed.cancelled() => (),
            () = disconnected(&mut stream) => (),
        }
    }
    Ok(())
}

pub(super) async fn disconnected(stream: &mut UnixStream) {
    let _ = stream.read_u8().await;
}

async fn read<T: DeserializeOwned>(stream: &mut UnixStream) -> io::Result<T> {
    let len = stream.read_u32().await? as usize;
    if len > MAX_FRAME {
        return Err(io::Error::other("oversized peer frame"));
    }
    let mut buf = vec![0; len];
    stream.read_exact(&mut buf).await?;
    Ok(serde_json::from_slice(&buf)?)
}

async fn write(stream: &mut UnixStream, value: &impl Serialize) -> io::Result<()> {
    let buf = serde_json::to_vec(value)?;
    if buf.len() > MAX_FRAME {
        return Err(io::Error::other("oversized peer frame"));
    }
    stream.write_u32(buf.len() as u32).await?;
    stream.write_all(&buf).await
}
