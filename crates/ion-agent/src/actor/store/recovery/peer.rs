use super::*;
use crate::{
    AgentBackend, AgentEvent, AgentFuture, AgentPrompt, AgentReview, AgentSession, AgentSetupError,
    AgentStop, CancellationToken, Effort, ExecutionBackend, RuntimeBuilder,
};
use tokio::sync::mpsc;

#[derive(Clone, Default)]
struct Peer {
    block_open: bool,
    invoke: bool,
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

    fn workspace_tools(&self) -> bool {
        self.invoke
    }

    fn open<'a>(
        &'a self,
        _: &'a std::path::Path,
        _: crate::CatalogHandle,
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
        events: mpsc::Sender<AgentEvent>,
    ) -> Result<AgentFuture<'_, AgentStop>, AgentSetupError> {
        Ok(Box::pin(async move {
            if self.invoke {
                let (reply, result) = tokio::sync::oneshot::channel();
                events
                    .send(AgentEvent::Invoke {
                        tool: "write".into(),
                        args: serde_json::json!({}),
                        cancel: prompt.cancel,
                        reply,
                    })
                    .await
                    .unwrap();
                assert!(result.await.is_err());
                return Ok(AgentStop::Cancelled);
            }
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
async fn lost_peer_tool_intent_ack_does_not_release_execution() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("peer-call.db");
    let peer = Peer {
        invoke: true,
        ..Default::default()
    };
    peer.release.cancel();
    let ran = CancellationToken::new();
    let marker = ran.clone();
    let tool = crate::fn_tool(
        ion_ai::ToolSpec {
            name: "write".into(),
            description: "fixture".into(),
            schema: serde_json::json!({"type":"object"}),
        },
        move |_: serde_json::Value, _| {
            marker.cancel();
            async { Ok(crate::ToolOutput::default()) }
        },
    )
    .with_facts(|_| crate::ToolFacts::Change(vec!["x".into()]));
    let rt = RuntimeBuilder::new(ExecutionBackend::Agent(Arc::new(peer)), model())
        .tools(vec![Arc::new(tool)])
        .build()
        .unwrap();
    let session = rt.open_new(&path).await.unwrap();
    session
        .port
        .commit(|s| {
            s.lose_ack = Some("agent_progress");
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
    assert!(!ran.is_cancelled());
    let session = rt.open_existing(path).await.unwrap();
    let proof = session.recovery().await.unwrap().unwrap();
    let run = session
        .resume(proof, Default::default())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        run.wait().await.unwrap().outcome,
        TurnOutcome::Failed(_)
    ));
    let rows = session.page(Seq(0), 64).await.unwrap();
    let calls: Vec<_> = rows
        .iter()
        .filter_map(|r| match &r.entry {
            Entry::AgentProgress {
                update:
                    ion_session::AgentUpdate::Tool {
                        occ,
                        id,
                        tool,
                        facts,
                        status,
                        ..
                    },
                ..
            } => Some(((occ, id, tool, facts), *status)),
            _ => None,
        })
        .collect();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].0, calls[1].0);
    assert_eq!(
        calls[0].0.3.as_deref(),
        Some(&crate::ToolFacts::Change(vec!["x".into()]))
    );
    assert_eq!(calls[0].1, None);
    assert_eq!(calls[1].1, Some(ion_session::ToolStatus::Unknown));
    assert!(!ran.is_cancelled());
    session.close().await.unwrap();
}

#[tokio::test]
async fn lost_peer_result_ack_preserves_publication_without_another_call() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("peer-result.db");
    let peer = Peer {
        invoke: true,
        ..Default::default()
    };
    peer.release.cancel();
    let started = CancellationToken::new();
    let release = CancellationToken::new();
    let tool = crate::fn_tool(
        ion_ai::ToolSpec {
            name: "write".into(),
            description: "fixture".into(),
            schema: serde_json::json!({"type":"object"}),
        },
        {
            let (started, release) = (started.clone(), release.clone());
            move |_: serde_json::Value, _| {
                assert!(!started.is_cancelled(), "repeated effect");
                started.cancel();
                let release = release.clone();
                async move {
                    release.cancelled().await;
                    Ok(crate::ToolOutput {
                        evidence: ion_session::ToolEvidence::publication(vec!["x".into()]),
                        ..Default::default()
                    })
                }
            }
        },
    );
    let rt = RuntimeBuilder::new(ExecutionBackend::Agent(Arc::new(peer)), model())
        .tools(vec![Arc::new(tool)])
        .build()
        .unwrap();
    let session = rt.open_new(&path).await.unwrap();
    let arm = async {
        started.cancelled().await;
        session
            .port
            .commit(|s| {
                s.lose_ack = Some("agent_progress");
                Ok(())
            })
            .await
            .unwrap();
        release.cancel();
    };
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(session.prompt("once"), arm)
    })
    .await
    .unwrap();
    assert!(matches!(
        result,
        Err(RuntimeError::Journal(
            ion_session::JournalError::CommitUncertain(_)
        ))
    ));
    assert!(session.close().await.unwrap_err().writer_fatal());
    let session = rt.open_existing(path).await.unwrap();
    let proof = session.recovery().await.unwrap().unwrap();
    let run = session
        .resume(proof, Default::default())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        run.wait().await.unwrap().outcome,
        TurnOutcome::Failed(_)
    ));
    let mut transcript = ion_session::Transcript::new();
    for row in session.page(Seq(0), 64).await.unwrap().iter() {
        assert!(transcript.apply(row));
    }
    let results: Vec<_> = transcript
        .items()
        .iter()
        .filter(|item| matches!(item.kind, ion_session::ItemKind::Tool { .. }))
        .collect();
    assert_eq!(results.len(), 1);
    assert_eq!(transcript.change_paths(results[0].id).unwrap(), ["x"]);
    session.close().await.unwrap();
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
