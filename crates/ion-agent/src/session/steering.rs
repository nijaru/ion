//! Retractable input is not an admission. The editor and actor compete for
//! the same entry; neither holds the queue lock during a journal operation.
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use ion_ai::Message;
use ion_session::TurnId;
use tokio::sync::{Notify, oneshot};

use crate::{RuntimeError, SessionClient};

type Key = (TurnId, u64);
type Receipt = Result<(), RuntimeError>;

pub(crate) struct Offer {
    pub input: Message,
    pub reply: oneshot::Sender<Receipt>,
}

#[derive(Default)]
struct Drafts {
    serial: u64,
    pending: BTreeMap<Key, Offer>,
}

#[derive(Default)]
pub(crate) struct Steering {
    drafts: Mutex<Drafts>,
    pub ready: Notify,
}

/// A turn-scoped offer. Dropping it withdraws unclaimed input only. If the
/// turn ends without claiming it, the editor still owns the draft.
#[must_use = "dropping the ticket withdraws unclaimed steering"]
pub struct SteeringDraft {
    queue: Arc<Steering>,
    key: Key,
    receipt: oneshot::Receiver<Receipt>,
}

impl SessionClient {
    /// Offer steering for the next execution boundary, without admitting it.
    /// Keep the ticket until withdrawal or receipt. For immediate admission
    /// use [`Self::steer`] instead.
    pub fn queue_steer(&self, turn: TurnId, input: Message) -> SteeringDraft {
        let (reply, receipt) = oneshot::channel();
        let mut drafts = self.steering.lock();
        drafts.serial += 1;
        let key = (turn, drafts.serial);
        drafts.pending.insert(key, Offer { input, reply });
        drop(drafts);
        self.steering.ready.notify_one();
        SteeringDraft {
            queue: self.steering.clone(),
            key,
            receipt,
        }
    }
}

impl SteeringDraft {
    pub fn pending(&self) -> bool {
        self.queue.lock().pending.contains_key(&self.key)
    }

    /// True only if this call won ownership. Otherwise check the receipt;
    /// a missing acknowledgement is not permission to resubmit.
    pub fn withdraw(&mut self) -> bool {
        self.queue.lock().pending.remove(&self.key).is_some()
    }

    /// Take the admission result once. Success implies a committed steer.
    pub fn try_result(&mut self) -> Option<Receipt> {
        match self.receipt.try_recv() {
            Ok(result) => Some(result),
            Err(oneshot::error::TryRecvError::Empty) => None,
            Err(oneshot::error::TryRecvError::Closed) => Some(Err(RuntimeError::Closed)),
        }
    }
}

impl Drop for SteeringDraft {
    fn drop(&mut self) {
        self.withdraw();
    }
}

impl Steering {
    fn lock(&self) -> std::sync::MutexGuard<'_, Drafts> {
        self.drafts.lock().unwrap_or_else(|e| e.into_inner())
    }

    // Bound a pass to the drafts present at the cut. Claim one at a time so
    // a fenced writer leaves the untouched suffix in the editor's custody.
    pub fn cutoff(&self) -> u64 {
        self.lock().serial
    }

    pub fn claim(&self, turn: TurnId, cutoff: u64) -> Option<Offer> {
        let mut drafts = self.lock();
        let (&key, _) = drafts.pending.range((turn, 0)..=(turn, cutoff)).next()?;
        drafts.pending.remove(&key)
    }
}
