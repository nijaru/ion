use std::io;

use ion_core::{Record, Seq, SqliteHistory};
use ion_runtime::Session;

use crate::{TuiApp, TuiError};

const PAGE: usize = 256;

pub(super) enum Snapshot {
    Disk(SqliteHistory, Seq),
    Memory(Seq),
}

pub(super) struct Page {
    pub(super) records: Vec<Record>,
    pub(super) next: Option<Snapshot>,
}

pub(super) async fn read(
    session: &Session,
    snapshot: Option<Snapshot>,
    after: Seq,
) -> Result<Page, TuiError> {
    match snapshot {
        Some(Snapshot::Memory(through)) => {
            let records = session.page(after, PAGE).await?;
            page(Snapshot::Memory(through), through, after, records)
        }
        snapshot => {
            let path = session.history_path().map(std::path::Path::to_path_buf);
            if snapshot.is_none() && path.is_none() {
                let (through, _) = session.status().await?;
                let records = session.page(after, PAGE).await?;
                return page(Snapshot::Memory(through), through, after, records);
            }
            tokio::task::spawn_blocking(move || {
                let (history, through) = match snapshot {
                    Some(Snapshot::Disk(history, through)) => (history, through),
                    _ => {
                        let path = path.ok_or_else(|| io::Error::other("missing history path"))?;
                        let history = SqliteHistory::open(path)?;
                        let through = history.rev()?;
                        (history, through)
                    }
                };
                let records = if after < through {
                    history.page(after, PAGE)?
                } else {
                    Vec::new()
                };
                page(Snapshot::Disk(history, through), through, after, records)
            })
            .await
            .map_err(io::Error::other)?
        }
    }
}

fn page(
    snapshot: Snapshot,
    through: Seq,
    after: Seq,
    mut records: Vec<Record>,
) -> Result<Page, TuiError> {
    records.truncate(records.partition_point(|rec| rec.seq <= through));
    let mut rev = after;
    for rec in &records {
        if rec.seq.0 != rev.0.saturating_add(1) {
            return Err(io::Error::other("committed history has a revision gap").into());
        }
        rev = rec.seq;
    }
    if rev == after && after < through {
        return Err(io::Error::other("committed history has a revision gap").into());
    }
    Ok(Page {
        records,
        next: (rev < through).then_some(snapshot),
    })
}

pub(super) fn apply(app: &mut TuiApp, page: Page) -> Option<Snapshot> {
    for rec in &page.records {
        app.committed(rec, true);
    }
    if page.next.is_none() {
        app.observed.turn = app.active;
        app.observed.rev = app.transcript.rev();
    }
    page.next
}

#[cfg(test)]
mod tests {
    use std::{future::poll_fn, path::PathBuf, sync::mpsc, task::Poll};

    use ion_runtime::{ModelId, ModelRef, ProviderId, Runtime, ScriptedProvider};
    use ion_wire::{Response, StopReason};

    use super::*;

    struct Dir(PathBuf);

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn detached_open_and_lag_pages_yield_to_async_work() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let responses = (0..100).map(|_| Response {
                parts: vec![],
                stop: StopReason::EndTurn,
                response_id: None,
                usage: None,
            });
            let runtime = Runtime::builder(
                ScriptedProvider::new(responses),
                ModelRef {
                    provider: ProviderId("test".into()),
                    model: ModelId("test".into()),
                },
            )
            .build()
            .unwrap();
            let dir =
                Dir(std::env::temp_dir().join(format!("ion-tui-replay-{}", std::process::id())));
            std::fs::create_dir(&dir.0).unwrap();
            let session = runtime
                .open_or_create(dir.0.join("history.db"))
                .await
                .unwrap();
            let mut observer = session.observe();
            let mut app = TuiApp::new(80, 24);
            app.composer.insert("unsubmitted draft");
            for i in 0..100 {
                session.prompt(format!("saved {i}")).await.unwrap();
            }
            let through = session.status().await.unwrap().0;
            app.notice(observer.recv().await.unwrap()).unwrap();
            let mut next = None;
            let mut pages = 0;
            loop {
                let (tx, rx) = mpsc::channel();
                let busy = tokio::task::spawn_blocking(move || rx.recv().unwrap());
                let read = read(&session, next, app.transcript.rev());
                tokio::pin!(read);
                poll_fn(|cx| {
                    assert!(read.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
                tx.send(()).unwrap();
                busy.await.unwrap();

                let page = read.await.unwrap();
                assert!(page.records.len() <= PAGE);
                pages += 1;
                next = apply(&mut app, page);
                if next.is_none() {
                    break;
                }
            }
            assert!(pages > 1);
            assert_eq!(app.transcript.rev(), through);
            assert_eq!(app.observed.rev, through);
            assert_eq!(app.composer.text(), "unsubmitted draft");
            session.close().await.unwrap();
        });
    }
}
