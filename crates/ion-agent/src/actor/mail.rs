//! An address grants delivery to one live run, not a session client. Only
//! tools wait for receipts: neither actor calls into another actor's loop.
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use ion_session::{CommitPlan, Entry, Event, Mail, MailKind, SessionId};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{Command, SessionActor};
use crate::{Notice, Observer, RuntimeError, ToolContext, ToolError};

#[cfg(unix)]
mod local;

/// A host-selected set of sessions which can discover and message each other.
/// By default each root opens a private group shared only with its descendants.
#[derive(Clone, Default)]
pub struct AgentGroup {
    routes: Arc<Mutex<BTreeMap<Uuid, Route>>>,
    #[cfg(unix)]
    directory: Option<Arc<local::Directory>>,
}

impl AgentGroup {
    /// Opt in to a named group of trusted processes running as this OS user.
    pub fn local(name: &str) -> std::io::Result<Self> {
        #[cfg(unix)]
        return Ok(Self {
            directory: Some(Arc::new(local::Directory::open(name)?)),
            ..Self::default()
        });
        #[cfg(not(unix))]
        Err(std::io::Error::other(format!(
            "local group {name} requires Unix"
        )))
    }

    pub(crate) fn name(&self) -> Option<&str> {
        #[cfg(unix)]
        return self.directory.as_ref().map(|d| d.name.as_str());
        #[cfg(not(unix))]
        None
    }

    fn routes(&self) -> std::sync::MutexGuard<'_, BTreeMap<Uuid, Route>> {
        self.routes.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Peer {
    pub run: Uuid,
    pub session: SessionId,
    pub parent: Option<Uuid>,
    /// Explicit task label for local siblings only; never an address.
    #[serde(skip)]
    pub label: Option<Arc<str>>,
    pub workspace: PathBuf,
}

#[derive(Clone)]
struct Route {
    peer: Peer,
    tx: mpsc::WeakSender<Command>,
    closed: CancellationToken,
    // A foreground caller cannot process new model input until this run exits.
    blocking: bool,
}

pub(super) struct Origin {
    pub run: Uuid,
    pub parent: Uuid,
    pub label: Option<Arc<str>>,
    pub blocking: bool,
}

pub(super) struct Membership {
    group: AgentGroup,
    child: Option<Origin>,
    run: Option<Uuid>,
    workspace: PathBuf,
    #[cfg(unix)]
    endpoint: Option<local::Endpoint>,
    tx: mpsc::WeakSender<Command>,
}

impl Membership {
    pub fn new(
        group: AgentGroup,
        child: Option<Origin>,
        tx: mpsc::WeakSender<Command>,
        workspace: PathBuf,
    ) -> Self {
        Self {
            group,
            child,
            tx,
            run: None,
            workspace,
            #[cfg(unix)]
            endpoint: None,
        }
    }

    pub fn start(&mut self, session: &SessionId, listen: bool) {
        self.run = Some(self.child.as_ref().map_or_else(Uuid::now_v7, |c| c.run));
        self.listen(session, listen);
    }

    pub fn listen(&mut self, session: &SessionId, enabled: bool) {
        let Some(run) = self.run else { return };
        if enabled {
            if self.group.routes().contains_key(&run) {
                return;
            }
            let route = Route {
                peer: Peer {
                    run,
                    session: session.clone(),
                    workspace: self.workspace.clone(),
                    parent: self.child.as_ref().map(|c| c.parent),
                    label: self.child.as_ref().and_then(|c| c.label.clone()),
                },
                tx: self.tx.clone(),
                closed: CancellationToken::new(),
                blocking: self.child.as_ref().is_some_and(|c| c.blocking),
            };
            #[cfg(unix)]
            if let Some(dir) = &self.group.directory {
                self.endpoint = Some(dir.publish(route.clone()));
            }
            self.group.routes().insert(run, route);
        } else {
            self.remove(run);
        }
    }

    fn remove(&mut self, run: Uuid) {
        #[cfg(unix)]
        self.endpoint.take();
        let old = self.group.routes().remove(&run);
        if let Some(route) = old {
            route.closed.cancel();
        }
    }

    pub fn leave(&mut self) {
        if let Some(run) = self.run.take() {
            self.remove(run);
        }
    }

    pub fn handle(&self, notices: &broadcast::Sender<Notice>) -> Option<Address> {
        Some(Address {
            group: self.group.clone(),
            run: self.run?,
            notices: notices.downgrade(),
            #[cfg(unix)]
            failure: self.endpoint.as_ref().and_then(local::Endpoint::failure),
        })
    }
}

impl Drop for Membership {
    fn drop(&mut self) {
        self.leave();
    }
}

#[derive(Clone)]
pub(super) struct Address {
    pub group: AgentGroup,
    pub run: Uuid,
    notices: broadcast::WeakSender<Notice>,
    #[cfg(unix)]
    failure: Option<String>,
}

impl Address {
    async fn target(&self, id: Uuid, question: bool) -> Result<Target, ToolError> {
        if let Some(route) = self.in_process(id, question)? {
            // Intent consumes an open question. Refuse a full queue before
            // committing it, without waiting for the peer to make progress.
            return Ok(Target::Here(route.reserve()?));
        }
        #[cfg(unix)]
        if let Some(dir) = &self.group.directory {
            if let Some(error) = &self.failure {
                return Err(ToolError::Failed(error.clone()));
            }
            return dir
                .target(id)
                .await
                .map(Target::Local)
                .map_err(|_| unavailable());
        }
        Err(unavailable())
    }

    fn in_process(&self, id: Uuid, question: bool) -> Result<Option<Route>, ToolError> {
        let routes = self.group.routes();
        let mut here = routes.get(&self.run).ok_or_else(unavailable)?;
        if id == self.run {
            return Err(ToolError::InvalidArgs("cannot message yourself".into()));
        }
        while question && here.blocking {
            let Some(parent) = here.peer.parent.and_then(|p| routes.get(&p)) else {
                break;
            };
            if parent.peer.run == id {
                return Err(ToolError::InvalidArgs("this agent is waiting for your foreground call to finish; send a note or return your findings".into()));
            }
            here = parent;
        }
        Ok(routes.get(&id).cloned())
    }
}

fn unavailable() -> ToolError {
    ToolError::InvalidArgs("not a live messaging peer".into())
}

enum Target {
    Here(Delivery),
    #[cfg(unix)]
    Local(local::Destination),
}

enum Presence {
    Here(CancellationToken),
    #[cfg(unix)]
    Local(tokio::net::UnixStream),
}

impl Presence {
    async fn left(&mut self) {
        match self {
            Self::Here(closed) => closed.cancelled().await,
            #[cfg(unix)]
            Self::Local(socket) => local::disconnected(socket).await,
        }
    }
}

impl Route {
    fn reserve(&self) -> Result<Delivery, ToolError> {
        let slot = self
            .tx
            .upgrade()
            .ok_or_else(unavailable)?
            .try_reserve_owned()
            .map_err(|_| ToolError::Failed("peer closed or busy; message not admitted".into()))?;
        Ok(Delivery {
            slot,
            closed: self.closed.clone(),
        })
    }
}

struct Delivery {
    slot: mpsc::OwnedPermit<Command>,
    closed: CancellationToken,
}

impl Delivery {
    async fn deliver(
        self,
        mail: Mail,
        text: String,
        cancel: CancellationToken,
    ) -> Result<(), ToolError> {
        let id = mail.id.clone();
        let (tx, rx) = oneshot::channel();
        self.slot.send(Command::Message {
            mail,
            text,
            closed: self.closed,
            cancel,
            tx,
        });
        match rx.await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(RuntimeError::Machine(e))) => Err(ToolError::InvalidArgs(e.to_string())),
            Ok(Err(RuntimeError::Tool(e))) => Err(e),
            Ok(Err(err)) => Err(ToolError::Unknown(format!("message {id}: {err}"))),
            Err(_) => Err(unknown(&id)),
        }
    }
}

fn unknown(id: &str) -> ToolError {
    ToolError::Unknown(format!("message {id}: acceptance unknown"))
}

/// Acceptance is not a read receipt. The response, if any, is a separate
/// attributed input in the sender's journal, not text in a tool result.
pub struct MessageReceipt {
    pub id: String,
    pending: Option<Observer>,
    presence: Presence,
    cancel: CancellationToken,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ReplyWait {
    Answered,
    Interrupted,
    PeerLeft,
    Cancelled,
}

impl MessageReceipt {
    /// Yield to actionable input, including a crossed question. Dropping the
    /// wait does not revoke the question or discard a late reply.
    pub async fn wait(mut self) -> ReplyWait {
        let Some(mut observer) = self.pending.take() else {
            return ReplyWait::Interrupted;
        };
        loop {
            tokio::select! {
                biased;
                () = self.cancel.cancelled() => return ReplyWait::Cancelled,
                notice = observer.recv() => match notice {
                    Some(Notice::Committed(rec)) => match rec.entry {
                        Entry::AgentMessage { mail, .. } if mail.kind.wakes() => {
                            return if matches!(mail.kind, MailKind::Reply { question } if question == self.id) {
                                ReplyWait::Answered
                            } else { ReplyWait::Interrupted };
                        }
                        Entry::SteerAdmitted { .. } | Entry::AgentReport { .. } => return ReplyWait::Interrupted,
                        _ => {}
                    },
                    Some(Notice::Lagged { .. }) | None => return ReplyWait::Interrupted,
                    _ => {}
                },
                () = self.presence.left() => return ReplyWait::PeerLeft,
            }
        }
    }
}

impl ToolContext {
    pub async fn peers(&self) -> Result<Vec<Peer>, ToolError> {
        let scope = self.scope.as_ref().ok_or_else(unavailable)?;
        let _guard = scope.tracker.register()?;
        let addr = scope.address.as_ref().ok_or_else(unavailable)?;
        let mut peers = {
            let routes = addr.group.routes();
            let parent = routes.get(&addr.run).ok_or_else(unavailable)?.peer.parent;
            routes
                .iter()
                .filter(|(id, _)| **id != addr.run)
                .map(|(id, r)| {
                    let mut peer = r.peer.clone();
                    if parent.is_none() || parent != peer.parent {
                        peer.label = None;
                    }
                    (*id, peer)
                })
                .collect::<BTreeMap<_, _>>()
        };
        #[cfg(unix)]
        if let Some(dir) = &addr.group.directory {
            if let Some(error) = &addr.failure {
                return Err(ToolError::Failed(error.clone()));
            }
            tokio::select! {
                () = scope.cancel.cancelled() => return Err(ToolError::Cancelled),
                result = dir.discover(addr.run, &mut peers) => result?,
            }
        }
        Ok(peers.into_values().collect())
    }

    pub fn parent_run(&self) -> Option<Uuid> {
        let addr = self.scope.as_ref()?.address.as_ref()?;
        addr.group.routes().get(&addr.run)?.peer.parent
    }

    pub async fn send_message(
        &self,
        to: Uuid,
        kind: MailKind,
        text: String,
    ) -> Result<MessageReceipt, ToolError> {
        if text.trim().is_empty() || text.len() > Mail::MAX_BYTES {
            return Err(ToolError::InvalidArgs(
                "provide a nonempty message of at most 8 KiB".into(),
            ));
        }
        let scope = self.scope.as_ref().ok_or_else(unavailable)?.clone();
        let guard = scope.tracker.register()?;
        let addr = scope.address.as_ref().ok_or_else(unavailable)?;
        // A launch receipt precedes fresh admission. Wait in the sending
        // tool, never in the actor (a fork needs the parent actor to open).
        // A recovery question, however, needs its reply *before* admission.
        if !matches!(kind, MailKind::Reply { .. })
            && let Some(mut child) = scope.roster.get(to)
        {
            tokio::select! {
                biased;
                () = scope.cancel.cancelled() => return Err(ToolError::Cancelled),
                () = child.cancel.cancelled() => return Err(unavailable()),
                result = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    child.client.wait_for(Option::is_some),
                ) => match result {
                    Ok(Ok(_)) => (),
                    Ok(Err(_)) => return Err(unavailable()),
                    Err(_) => return Err(ToolError::Failed("agent still starting; message not sent".into())),
                }
            }
        }
        let question = kind == MailKind::Question;
        let target = tokio::select! {
            () = scope.cancel.cancelled() => return Err(ToolError::Cancelled),
            target = addr.target(to, question) => target?,
        };
        let observer = Observer(addr.notices.upgrade().ok_or_else(unavailable)?.subscribe());
        let mail = Mail {
            id: Uuid::now_v7().to_string(),
            from: addr.run.to_string(),
            to: to.to_string(),
            kind,
        };
        // A dropped SDK future must not detach delivery from the tool's effect
        // lease or abandon a commit acknowledgment in the sender's store.
        tokio::spawn(async move {
            let _guard = guard;
            let outgoing = mail.clone();
            let cancel = scope.cancel.clone();
            let result = scope
                .port
                .commit(move |s| {
                    let head = s.journal().head()?;
                    let active = head.active.as_ref().ok_or(ToolError::Cancelled)?;
                    if active.stopping || cancel.is_cancelled() {
                        return Err(ToolError::Cancelled.into());
                    }
                    let pending = active.steer_pending;
                    active
                        .check_message(&outgoing)
                        .map_err(|reason| ToolError::InvalidArgs(reason.into()))?;
                    let intent = Entry::MessageIntent {
                        turn: scope.turn,
                        occ: scope.occ,
                        mail: outgoing,
                    };
                    s.commit(CommitPlan::new(&head, vec![intent]))?;
                    Ok(pending)
                })
                .await;
            let pending = scope.custody(result)?;
            let id = mail.id.clone();
            let presence = match target {
                Target::Here(delivery) => {
                    let closed = delivery.closed.clone();
                    delivery.deliver(mail, text, scope.cancel.clone()).await?;
                    Presence::Here(closed)
                }
                #[cfg(unix)]
                Target::Local(conn) => Presence::Local(conn.send(mail, text, &scope.cancel).await?),
            };
            Ok(MessageReceipt {
                id,
                pending: (question && !pending).then_some(observer),
                presence,
                cancel: scope.cancel,
            })
        })
        .await
        .map_err(|err| ToolError::Cleanup(err.to_string()))?
    }
}

impl SessionActor {
    pub(super) async fn receive(&mut self, mail: Mail, text: String) -> Result<(), RuntimeError> {
        let turn = self.owner.lifecycle.current().ok_or_else(unavailable)?;
        if self.token()?.is_cancelled()
            || self
                .membership
                .run
                .is_none_or(|id| id.to_string() != mail.to)
        {
            return Err(unavailable().into());
        }
        self.advance(Event::AgentMessage { turn, mail, text }.into())
            .await?
            .require_applied()?;
        Ok(())
    }
}
