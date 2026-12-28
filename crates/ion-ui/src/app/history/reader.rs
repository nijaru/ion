use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};

use ion_session::{
    Seq,
    sqlite::{HistoryBinding, PAGE_BUDGET, SearchPage, SearchQuery},
};

pub(in crate::app) struct Reader {
    binding: HistoryBinding,
    worker: Option<mpsc::SyncSender<Request>>,
}

struct Request {
    query: String,
    after: Seq,
    through: Seq,
    cancel: Arc<AtomicBool>,
    reply: mpsc::Sender<SearchPage>,
}

impl Reader {
    pub(in crate::app) fn new(binding: HistoryBinding) -> Self {
        Self {
            binding,
            worker: None,
        }
    }

    fn start(binding: HistoryBinding) -> mpsc::SyncSender<Request> {
        // One detached reader per session, opened off the UI thread on first search.
        let (tx, rx) = mpsc::sync_channel::<Request>(1);
        let _ = std::thread::Builder::new()
            .name("ion-find".into())
            .spawn(move || {
                let mut history = None;
                for req in rx {
                    if req.cancel.load(Ordering::Relaxed) {
                        continue;
                    }
                    // Dropping this reply marks the scan incomplete. A new query can retry.
                    if history.is_none() {
                        history = binding.open().ok();
                    }
                    if let Some(history) = &history
                        && let Ok(page) = history.search(&SearchQuery {
                            text: &req.query,
                            after: req.after,
                            through: req.through,
                            budget: PAGE_BUDGET,
                            cancel: &req.cancel,
                        })
                    {
                        let _ = req.reply.send(page);
                    }
                }
            });
        tx
    }

    pub(super) fn request(&mut self, query: &str, after: Seq, through: Seq) -> Option<Pending> {
        let (reply, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let req = Request {
            query: query.into(),
            after,
            through,
            cancel: cancel.clone(),
            reply,
        };
        let worker = self
            .worker
            .get_or_insert_with(|| Self::start(self.binding.clone()));
        if matches!(worker.try_send(req), Err(mpsc::TrySendError::Full(_))) {
            return None;
        }
        Some(Pending {
            through,
            rx,
            cancel,
            result: None,
        })
    }
}

pub(super) struct Pending {
    pub through: Seq,
    rx: mpsc::Receiver<SearchPage>,
    cancel: Arc<AtomicBool>,
    pub result: Option<Option<SearchPage>>,
}

impl Pending {
    pub fn ready(&mut self) -> bool {
        if self.result.is_none() {
            self.result = match self.rx.try_recv() {
                Ok(page) => Some(Some(page)),
                Err(mpsc::TryRecvError::Disconnected) => Some(None),
                Err(mpsc::TryRecvError::Empty) => None,
            };
        }
        self.result.is_some()
    }

    #[cfg(test)]
    pub fn wait(&mut self) {
        if self.result.is_none() {
            self.result = Some(
                match self.rx.recv_timeout(std::time::Duration::from_secs(10)) {
                    Ok(page) => Some(page),
                    Err(mpsc::RecvTimeoutError::Disconnected) => None,
                    Err(mpsc::RecvTimeoutError::Timeout) => panic!("history reader stalled"),
                },
            );
        }
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}
