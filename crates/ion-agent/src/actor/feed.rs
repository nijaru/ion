use super::store::Port;
use crate::{Notice, Observer, Record, RuntimeError, Seq, SessionClient};
use tokio::sync::watch;

fn closed(error: &watch::Receiver<Option<RuntimeError>>) -> RuntimeError {
    error.borrow().clone().unwrap_or(RuntimeError::Closed)
}

/// Committed records through a fixed revision. Like Feed, this does not
/// keep the session or its writer lease alive.
pub struct Replay {
    port: Port,
    after: Seq,
    through: Seq,
    page: std::vec::IntoIter<Record>,
}

impl Replay {
    /// Cancellation leaves the next record unread. Exhaustion is permanent.
    pub async fn next(&mut self) -> Result<Option<Record>, RuntimeError> {
        if self.after >= self.through {
            return Ok(None);
        }
        let after = self.after;
        if self.page.len() == 0 {
            let through = self.through;
            self.page = self
                .port
                .call(move |s| s.replay_page(after, through, 8))
                .await?
                .into_iter();
        }
        let rec = self
            .page
            .next()
            .ok_or(RuntimeError::HistoryGap(after.0 + 1))?;
        self.after = rec.seq;
        Ok(Some(rec))
    }
}

/// A disposable cursor. On attach or lag, replay commits, then replace the
/// active turn's provisional state with a Live snapshot. Only commits advance
/// the cursor. Only Committed and Live are returned: transient observer
/// notices cannot be reconstructed after lag. A slow reader owns no lease.
pub struct Feed {
    port: Port,
    observer: Option<Observer>,
    error: watch::Receiver<Option<RuntimeError>>,
    after: Seq,
    page: std::collections::VecDeque<Notice>,
}

impl Feed {
    pub fn revision(&self) -> Seq {
        self.after
    }

    pub async fn next(&mut self) -> Result<Notice, RuntimeError> {
        loop {
            if let Some(note) = self.page.pop_front() {
                if let Notice::Committed(rec) = &note {
                    self.after = rec.seq;
                }
                return Ok(note);
            }
            let Some(observer) = &mut self.observer else {
                let after = self.after;
                (self.page, self.observer) = self
                    .port
                    .call(move |s| s.feed_page(after))
                    .await
                    .map_err(|err| match err {
                        RuntimeError::Closed => closed(&self.error),
                        other => other,
                    })?;
                continue;
            };
            match observer.recv().await.ok_or_else(|| closed(&self.error))? {
                Notice::Committed(rec) if rec.seq <= self.after => {}
                Notice::Committed(rec) if rec.seq.0 == self.after.0.saturating_add(1) => {
                    self.after = rec.seq;
                    return Ok(Notice::Committed(rec));
                }
                Notice::Lagged { .. } | Notice::Committed(_) => self.observer = None,
                note @ Notice::Live { rev, .. } if rev == self.after => return Ok(note),
                Notice::Live { .. }
                | Notice::Compacting(_)
                | Notice::CompactionFailed(_)
                | Notice::StreamTiming { .. }
                | Notice::ContextTokens(_)
                | Notice::TurnSettled { .. } => {}
            }
        }
    }
}

impl SessionClient {
    pub async fn revision(&self) -> Result<Seq, RuntimeError> {
        self.port.call(|s| Ok(s.revision())).await
    }

    /// Replay public records strictly after `after` through the current head.
    pub async fn replay(&self, after: Seq) -> Result<Replay, RuntimeError> {
        Ok(Replay {
            port: self.port.clone(),
            after,
            through: self.revision().await?,
            page: Default::default(),
        })
    }

    pub fn follow(&self, after: Seq) -> Feed {
        Feed {
            port: self.port.clone(),
            observer: None,
            error: self.error.clone(),
            after,
            page: Default::default(),
        }
    }
}
