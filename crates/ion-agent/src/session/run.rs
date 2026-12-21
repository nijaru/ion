use super::{RuntimeError, TurnSummary};
use crate::actor::command::{Reply, Settlement};
use ion_session::TurnId;

/// An accepted execution. The actor attaches this receipt before answering the
/// caller, so a later admission cannot replace its completion or diagnostics.
/// Clones share the result. Dropping every handle neither cancels the run nor
/// keeps its session or journal open.
#[derive(Clone)]
pub struct Run {
    turn: TurnId,
    joined: Settlement,
    stop: tokio::sync::mpsc::Sender<Reply<bool>>,
}

impl Run {
    pub(crate) fn new(
        turn: TurnId,
        joined: Settlement,
        stop: tokio::sync::mpsc::Sender<Reply<bool>>,
    ) -> Self {
        Self { turn, joined, stop }
    }

    /// The physical turn at admission, not necessarily the final continuation.
    pub fn turn(&self) -> TurnId {
        self.turn
    }

    /// Ask the actor to stop only this run. False means no new request was
    /// accepted (already stopping or finished). Always join separately.
    pub async fn request_stop(&self) -> Result<bool, RuntimeError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        if self.stop.send(tx).await.is_err() {
            return Ok(false);
        }
        rx.await.unwrap_or(Ok(false))
    }

    /// Wait through continuations and cleanup. A cancelled wait can be retried.
    /// The summary describes the final physical turn, including that turn's usage.
    pub fn wait(&self) -> impl Future<Output = Result<TurnSummary, RuntimeError>> + Send + use<> {
        let mut joined = self.joined.clone();
        async move {
            let result = joined
                .wait_for(Option::is_some)
                .await
                .map_err(|_| RuntimeError::Closed)?;
            match result.as_ref() {
                Some(out) => out.as_deref().cloned().map_err(Clone::clone),
                None => Err(RuntimeError::Closed),
            }
        }
    }
}

impl PartialEq for Run {
    fn eq(&self, other: &Self) -> bool {
        self.joined.same_channel(&other.joined)
    }
}

impl Eq for Run {}

impl std::fmt::Debug for Run {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Run")
            .field("turn", &self.turn)
            .finish_non_exhaustive()
    }
}
