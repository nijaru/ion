use std::io;

use ion_agent::{SessionClient, SessionStatus};
use ion_session::{Record, Seq, SqliteHistory};

use crate::{TuiApp, TuiError, TuiHost};

const PAGE: usize = 256;

enum Source {
    Start,
    Disk(SqliteHistory),
    Memory,
}

pub(super) struct Snapshot {
    source: Source,
    status: SessionStatus,
}

impl Snapshot {
    pub(super) fn new(app: &mut TuiApp, status: SessionStatus) -> Self {
        // Replay may finish after a new admission; the snapshot is authoritative only now.
        app.sync_status(&status);
        app.session.replay_through = status.rev;
        Self {
            source: Source::Start,
            status,
        }
    }
}

pub(super) struct Page {
    records: Vec<Record>,
    snapshot: Snapshot,
}

pub(super) async fn read(
    session: &SessionClient,
    snapshot: Snapshot,
    after: Seq,
) -> Result<Page, TuiError> {
    let Snapshot { source, status } = snapshot;
    if after >= status.rev {
        return page(source, status, after, Vec::new());
    }
    let history = match (source, session.history_binding()) {
        (Source::Start, Some(binding)) => tokio::task::spawn_blocking(move || binding.open())
            .await
            .map_err(io::Error::other)??,
        (Source::Disk(history), _) => history,
        (Source::Start | Source::Memory, _) => {
            let records = session.page(after, PAGE).await?;
            return page(Source::Memory, status, after, records);
        }
    };
    tokio::task::spawn_blocking(move || {
        let records = history.page(after, PAGE)?;
        page(Source::Disk(history), status, after, records)
    })
    .await
    .map_err(io::Error::other)?
}

fn page(
    source: Source,
    status: SessionStatus,
    after: Seq,
    mut records: Vec<Record>,
) -> Result<Page, TuiError> {
    records.truncate(records.partition_point(|rec| rec.seq <= status.rev));
    let mut rev = after;
    for rec in &records {
        if rec.seq.0 != rev.0.saturating_add(1) {
            return Err(io::Error::other("committed history has a revision gap").into());
        }
        rev = rec.seq;
    }
    if rev == after && after < status.rev {
        return Err(io::Error::other("committed history has a revision gap").into());
    }
    Ok(Page {
        records,
        snapshot: Snapshot { source, status },
    })
}

pub(super) fn apply(app: &mut TuiApp, page: Page, host: &impl TuiHost) -> Option<Snapshot> {
    for rec in &page.records {
        app.committed(rec, true, host);
    }
    if app.session.transcript.rev() < page.snapshot.status.rev {
        return Some(page.snapshot);
    }
    let status = page.snapshot.status;
    app.session.observed.turn = status.active_turn();
    app.session.observed.rev = status.rev;
    if let Some(turn) = status.active_turn() {
        app.live(turn, status.rev, status.live);
        app.session.live_dirty = true;
    } else {
        app.clear_live();
    }
    app.session.scheduler.immediate();
    None
}

#[cfg(test)]
mod tests {
    use std::{future::poll_fn, path::PathBuf, sync::mpsc, task::Poll};

    use ion_agent::{ModelId, ModelRef, ProviderId, Runtime, ScriptedProvider};
    use ion_ai::{Response, StopReason, Usage};

    use crate::{ModelMeta, ModelPricing};

    use super::*;

    struct Host;

    impl TuiHost for Host {
        fn model_meta(&self, model: &ModelRef) -> ModelMeta {
            ModelMeta {
                pricing: Some(ModelPricing {
                    input: if model.model.0 == "test" { 1.0 } else { 2.0 },
                    ..Default::default()
                }),
                ..Default::default()
            }
        }
    }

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
            let responses = || {
                (0..50).map(|_| Response {
                    parts: vec![],
                    stop: StopReason::EndTurn,
                    response_id: None,
                    usage: Some(Usage {
                        input: 1000,
                        ..Default::default()
                    }),
                })
            };
            let model = ModelRef {
                provider: ProviderId("test".into()),
                model: ModelId("test".into()),
            };
            let runtime = Runtime::builder(ScriptedProvider::new(responses()), model.clone())
                .build()
                .unwrap();
            let dir =
                Dir(std::env::temp_dir().join(format!("ion-tui-replay-{}", std::process::id())));
            std::fs::create_dir(&dir.0).unwrap();
            let path = dir.0.join("history.db");
            let session = runtime.open_or_create(&path).await.unwrap();
            let mut observer = session.observe();
            let mut app = TuiApp::new(80, 24);
            let empty = Snapshot::new(&mut app, session.status_detail().await.unwrap());
            let page = read(&session, empty, Seq(0)).await.unwrap();
            assert!(matches!(page.snapshot.source, Source::Start));
            assert!(apply(&mut app, page, &Host).is_none());
            app.ui.composer.insert("unsubmitted draft");
            for i in 0..100 {
                if i == 50 {
                    let alt = ModelRef {
                        model: ModelId("alt".into()),
                        ..model.clone()
                    };
                    session
                        .set_model(
                            std::sync::Arc::new(ScriptedProvider::new(responses())),
                            alt,
                            None,
                            None,
                            None,
                        )
                        .await
                        .unwrap();
                }
                session.prompt(format!("saved {i}")).await.unwrap();
            }
            let through = session.status().await.unwrap().0;
            app.notice(observer.recv().await.unwrap()).unwrap();
            session.close().await.unwrap();
            let session = runtime.open_existing(&path).await.unwrap();
            let mut next = Snapshot::new(&mut app, session.status_detail().await.unwrap());
            app.session.recall_through = Some(through);
            app.remember_input("during load".into(), true);
            let mut pages = 0;
            loop {
                let (tx, rx) = mpsc::channel();
                let busy = tokio::task::spawn_blocking(move || rx.recv().unwrap());
                let read = read(&session, next, app.session.transcript.rev());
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
                let Some(snapshot) = apply(&mut app, page, &Host) else {
                    break;
                };
                if pages == 1 {
                    let newest = app.ui.composer.history().next().unwrap();
                    assert_eq!(newest.text(), "during load");
                    assert!(
                        app.ui
                            .composer
                            .history()
                            .nth(1)
                            .unwrap()
                            .text()
                            .starts_with("saved ")
                    );
                    app.clear_input_history();
                    app.remember_input("after clear".into(), true);
                }
                app.copy_answer();
                assert!(app.session.copy.is_none());
                assert_eq!(
                    app.ui.status.as_deref(),
                    Some("Session history is loading · Try again")
                );
                next = snapshot;
            }
            assert!(pages > 1);
            let mut recall = app.ui.composer.history();
            assert_eq!(recall.next().unwrap().text(), "after clear");
            assert!(recall.next().is_none());
            assert_eq!(app.session.transcript.rev(), through);
            assert_eq!(app.session.observed.rev, through);
            assert_eq!(app.ui.composer.text(), "unsubmitted draft");
            assert_eq!(app.session.usage.totals.input, 100_000);
            assert!((app.session.usage.cost_usd - 0.150).abs() < 1e-10);
            session.close().await.unwrap();
        });
    }
}
