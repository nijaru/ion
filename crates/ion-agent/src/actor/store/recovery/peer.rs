use super::*;
use crate::{
    AgentBackend, AgentEvent, AgentFuture, AgentPrompt, AgentReview, AgentSession, AgentSetupError,
    AgentStop, CancellationToken, Effort, ExecutionBackend, RuntimeBuilder,
};
use tokio::sync::mpsc;

#[derive(Clone, Default)]
struct Peer {
    block_open: bool,
    opening: CancellationToken,
    closing: CancellationToken,
    release: CancellationToken,
    reviews: Option<mpsc::UnboundedSender<AgentReview>>,
    prompts: usize,
}

impl AgentBackend for Peer {
    fn peer_id(&self) -> &str {
        "test"
    }

    fn open<'a>(
        &'a self,
        _: &'a std::path::Path,
        _: Option<&'a str>,
        cancel: CancellationToken,
    ) -> AgentFuture<'a, Box<dyn AgentSession>, AgentSetupError> {
        Box::pin(async move {
            self.opening.cancel();
            if self.block_open {
                cancel.cancelled().await;
            }
            Ok(Box::new(self.clone()) as Box<dyn AgentSession>)
        })
    }
}

impl AgentSession for Peer {
    fn id(&self) -> &str {
        "external"
    }

    fn configure<'a>(
        &'a mut self,
        _: &'a ModelRef,
        _: Option<Effort>,
    ) -> AgentFuture<'a, (), AgentSetupError> {
        Box::pin(async { Ok(()) })
    }

    fn prepare_prompt(
        &mut self,
        prompt: AgentPrompt,
        _: mpsc::Sender<AgentEvent>,
    ) -> Result<AgentFuture<'_, AgentStop>, AgentSetupError> {
        Ok(Box::pin(async move {
            self.prompts += 1;
            self.reviews.as_ref().unwrap().send(prompt.review).unwrap();
            if self.prompts == 1 {
                return Ok(AgentStop::Completed);
            }
            prompt.cancel.cancelled().await;
            Ok(AgentStop::Cancelled)
        }))
    }

    fn close(self: Box<Self>) -> AgentFuture<'static, ()> {
        Box::pin(async move {
            self.closing.cancel();
            self.release.cancelled().await;
            Err("peer cleanup failed".into())
        })
    }
}

#[tokio::test]
async fn lost_prompt_ack_never_polls_the_prepared_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("intent.db");
    let (tx, mut reviews) = mpsc::unbounded_channel();
    let peer = Peer {
        reviews: Some(tx),
        ..Default::default()
    };
    peer.release.cancel();
    let rt = RuntimeBuilder::new(ExecutionBackend::Agent(Arc::new(peer.clone())), model())
        .build()
        .unwrap();
    let session = rt.open_new(&path).await.unwrap();
    session
        .port
        .commit(|s| {
            s.lose_ack = Some("agent_prompt");
            Ok(())
        })
        .await
        .unwrap();
    let err = session.prompt("once").await.unwrap_err();
    assert!(matches!(
        err,
        RuntimeError::Journal(ion_session::JournalError::CommitUncertain(_))
    ));
    assert!(session.close().await.unwrap_err().writer_fatal());
    assert!(peer.closing.is_cancelled());
    assert!(reviews.try_recv().is_err());
    let head = SqliteJournal::open_existing(path).unwrap().head().unwrap();
    assert!(head.active.unwrap().agent_prompt.is_some());
}

#[tokio::test]
async fn control_failure_joins_setup_and_prompt_peers_under_writer_custody() {
    for block_open in [true, false] {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("peer.db");
            let (tx, mut reviews) = mpsc::unbounded_channel();
            let peer = Peer {
                block_open,
                reviews: Some(tx),
                ..Default::default()
            };
            let rt = RuntimeBuilder::new(ExecutionBackend::Agent(Arc::new(peer.clone())), model())
                .build()
                .unwrap();
            let session = rt.open_new(&path).await.unwrap();
            if !block_open {
                session.prompt("first").await.unwrap();
                // A peer may retain its review even after a successful prompt.
                assert!(reviews.recv().await.unwrap().cancel.is_cancelled());
            }
            session
                .port
                .commit(|s| {
                    s.lose_ack = Some("turn_stop_requested");
                    Ok(())
                })
                .await
                .unwrap();
            let Admission::Started(run) = submit(&session).await else {
                panic!()
            };
            if block_open {
                peer.opening.cancelled().await;
            } else {
                assert!(!reviews.recv().await.unwrap().cancel.is_cancelled());
            }
            assert!(matches!(
                run.request_stop().await,
                Err(RuntimeError::Journal(
                    ion_session::JournalError::CommitUncertain(_)
                ))
            ));
            peer.closing.cancelled().await;
            assert!(matches!(
                SqliteJournal::open_existing(&path),
                Err(ion_session::JournalError::LeaseHeld)
            ));
            peer.release.cancel();
            let err = session.close().await.unwrap_err();
            assert!(matches!(
                err.primary(),
                RuntimeError::Journal(ion_session::JournalError::CommitUncertain(_))
            ));
            assert!(err.to_string().contains("peer cleanup failed"));
            SqliteJournal::open_existing(path).unwrap();
        })
        .await
        .unwrap();
    }
}
