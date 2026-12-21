use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};

use ion_session::{
    Seq, SqliteHistory,
    sqlite::{PAGE_BUDGET, SearchPage, SearchQuery},
};

pub(in crate::app) struct Reader(mpsc::SyncSender<Request>);

struct Request {
    query: String,
    after: Seq,
    through: Seq,
    cancel: Arc<AtomicBool>,
    reply: mpsc::Sender<SearchPage>,
}

impl Reader {
    pub(in crate::app) fn start(history: SqliteHistory) -> Option<Self> {
        // One reader per session, not one thread per keystroke.
        let (tx, rx) = mpsc::sync_channel::<Request>(1);
        std::thread::Builder::new()
            .name("ion-find".into())
            .spawn(move || {
                for req in rx {
                    if req.cancel.load(Ordering::Relaxed) {
                        continue;
                    }
                    if let Ok(page) = history.search(&SearchQuery {
                        text: &req.query,
                        after: req.after,
                        through: req.through,
                        budget: PAGE_BUDGET,
                        cancel: &req.cancel,
                    }) {
                        let _ = req.reply.send(page);
                    }
                }
            })
            .ok()?;
        Some(Self(tx))
    }

    pub(super) fn request(&self, query: &str, after: Seq, through: Seq) -> Option<Pending> {
        let (reply, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let req = Request {
            query: query.into(),
            after,
            through,
            cancel: cancel.clone(),
            reply,
        };
        if matches!(self.0.try_send(req), Err(mpsc::TrySendError::Full(_))) {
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
