//! Provider capacity, not just local estimates, bounds a summary prefix.
use super::*;
use crate::SessionEntry;
use futures_util::stream;
use ion_ai::{BoxFuture, ModelStream, ModelStreamEvent, ToolChoice, Usage};

#[derive(Clone, Copy, Debug)]
enum Rejection {
    Open,
    Completed,
    Observed,
}

struct CapacityService {
    rejection: Rejection,
    max_records: usize,
    max_answer_messages: usize,
    requests: Mutex<Vec<ModelRequest>>,
}

fn history_records(request: &ModelRequest) -> usize {
    request.messages[0]
        .content
        .iter()
        .filter(
            |part| matches!(part, Content::Text(text) if text.starts_with("Historical record:\n")),
        )
        .count()
}

impl ModelService for CapacityService {
    fn stream<'a>(
        &'a self,
        request: &'a ModelRequest,
    ) -> BoxFuture<'a, Result<ModelStream, ProviderError>> {
        Box::pin(async move {
            let summary = request.route.reason == ModelRouteReason::Auxiliary;
            let rejected = if summary {
                history_records(request) > self.max_records
            } else {
                request.messages.len() > self.max_answer_messages
            };
            self.requests.lock().unwrap().push(request.clone());
            let capacity = || ProviderError {
                kind: ProviderErrorKind::ContextLength,
                message: "fixture provider capacity exceeded".into(),
                retry_after_ms: None,
            };
            if rejected {
                match self.rejection {
                    Rejection::Open => return Err(capacity()),
                    Rejection::Observed => {
                        let events = [Ok(ModelStreamEvent::OutputObserved), Err(capacity())];
                        return Ok(Box::pin(stream::iter(events)) as ModelStream);
                    }
                    Rejection::Completed => {}
                }
            }
            let response = ModelResponse {
                message: Message {
                    role: Role::Assistant,
                    content: if rejected {
                        Vec::new()
                    } else {
                        vec![Content::Text(if summary {
                            "Settled history retained.".into()
                        } else {
                            "continued".into()
                        })]
                    },
                    provider_replay: None,
                },
                usage: Usage::unknown(),
                termination: if rejected {
                    ResponseTermination::Incomplete(IncompleteReason::ContextLength)
                } else {
                    ResponseTermination::Completed
                },
                returned_model: None,
            };
            Ok(Box::pin(stream::iter([Ok(ModelStreamEvent::Completed(response))])) as ModelStream)
        })
    }
}

fn model() -> ModelRef {
    ModelRef {
        provider: "test".into(),
        model: "test".into(),
    }
}

fn history() -> (std::path::PathBuf, Arc<Session>) {
    let root = std::env::temp_dir().join(format!("ion-summary-capacity-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    let session = Arc::new(Session::create(root.join("session.sqlite"), Some(&root)).unwrap());
    for index in 0..6 {
        let (turn, _) = session
            .begin_turn(format!("task {index}: {}", "a".repeat(300)), model())
            .unwrap();
        session
            .record_assistant(
                turn,
                Message {
                    role: Role::Assistant,
                    content: vec![Content::Text("b".repeat(300))],
                    provider_replay: None,
                },
                Usage::unknown(),
                false,
            )
            .unwrap();
    }
    (root, session)
}

#[tokio::test]
async fn optional_compaction_continues_after_a_partial_cut_if_output_room_is_still_low() {
    let (root, session) = history();
    let before = session.view().unwrap().entries;
    let service = Arc::new(CapacityService {
        rejection: Rejection::Open,
        max_records: 3,
        max_answer_messages: usize::MAX,
        requests: Mutex::new(Vec::new()),
    });
    let agent = Agent::with_tool_set(service.clone(), Arc::new(ToolSet::new(Vec::new())), model())
        .with_limits(AgentLimits {
            context_window_tokens: Some(1_800),
            ..AgentLimits::default()
        });
    let result = agent
        .submit(
            session.clone(),
            "continue".into(),
            "test".into(),
            CancellationToken::new(),
            |_| {},
        )
        .await;
    let after = session.view().unwrap();
    drop(session);
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!(result.unwrap(), "continued");
    assert!(after.entries.starts_with(&before));
    let cuts: Vec<_> = after.entries[before.len()..]
        .iter()
        .filter_map(|entry| match entry {
            SessionEntry::Compacted { through_entry, .. } => Some(*through_entry),
            _ => None,
        })
        .collect();
    assert!(
        cuts.len() > 1,
        "expected multiple committed cuts, got {cuts:?}"
    );
    assert!(cuts.windows(2).all(|pair| pair[0] < pair[1]));
    let requests = service.requests.lock().unwrap();
    let (answer, summaries) = requests.split_last().unwrap();
    assert!(
        summaries
            .iter()
            .all(|request| request.route.reason == ModelRouteReason::Auxiliary)
    );
    assert_ne!(answer.route.reason, ModelRouteReason::Auxiliary);
    assert!(answer.controls.max_output_tokens >= 850);
}

#[tokio::test]
async fn provider_overflow_finishes_partial_cuts_before_each_retry() {
    for max_answer_messages in [9, 0] {
        let (root, session) = history();
        let before = session.view().unwrap().entries;
        let service = Arc::new(CapacityService {
            rejection: Rejection::Open,
            max_records: 3,
            max_answer_messages,
            requests: Mutex::new(Vec::new()),
        });
        let agent =
            Agent::with_tool_set(service.clone(), Arc::new(ToolSet::new(Vec::new())), model())
                .with_limits(AgentLimits {
                    max_request_bytes: 5_200,
                    ..AgentLimits::default()
                });
        let result = agent
            .submit(
                session.clone(),
                "continue".into(),
                "test".into(),
                CancellationToken::new(),
                |_| {},
            )
            .await;
        let after = session.view().unwrap();
        drop(session);
        std::fs::remove_dir_all(root).unwrap();
        assert!(after.entries.starts_with(&before));
        assert!(
            after.entries[before.len()..]
                .iter()
                .filter(|entry| matches!(entry, SessionEntry::Compacted { .. }))
                .count()
                > 1
        );
        let requests = service.requests.lock().unwrap();
        let answers: Vec<_> = requests
            .iter()
            .enumerate()
            .filter_map(|(index, request)| {
                (request.route.reason != ModelRouteReason::Auxiliary).then_some(index)
            })
            .collect();
        assert_eq!(answers.len(), if max_answer_messages == 0 { 3 } else { 2 });
        assert_eq!(answers.first(), Some(&0));
        assert_eq!(answers.last(), Some(&(requests.len() - 1)));
        for pair in answers.windows(2) {
            let [start, end] = [pair[0], pair[1]];
            assert!(end > start + 1, "every retry needs a summary pass");
            assert!(requests[end].messages.len() < requests[start].messages.len());
        }
        if max_answer_messages == 0 {
            assert!(matches!(
                result,
                Err(AgentError::Provider(ProviderError {
                    kind: ProviderErrorKind::ContextLength,
                    ..
                }))
            ));
        } else {
            assert_eq!(result.unwrap(), "continued");
            assert!(requests.last().unwrap().messages.len() <= max_answer_messages);
        }
    }
}

#[tokio::test]
async fn automatic_compaction_shrinks_provider_rejected_summary_prefixes() {
    for rejection in [Rejection::Open, Rejection::Completed] {
        let (root, session) = history();
        let before = session.view().unwrap().entries;
        let service = Arc::new(CapacityService {
            rejection,
            max_records: 3,
            max_answer_messages: usize::MAX,
            requests: Mutex::new(Vec::new()),
        });
        let agent =
            Agent::with_tool_set(service.clone(), Arc::new(ToolSet::new(Vec::new())), model())
                .with_limits(AgentLimits {
                    max_request_bytes: 3_200,
                    ..AgentLimits::default()
                });
        let events = Arc::new(Mutex::new(Vec::new()));
        let observed_events = events.clone();
        let result = agent
            .submit(
                session.clone(),
                "continue".into(),
                "test".into(),
                CancellationToken::new(),
                move |event| observed_events.lock().unwrap().push(event),
            )
            .await;
        let after = session.view().unwrap();
        drop(session);
        std::fs::remove_dir_all(root).unwrap();
        let requests = service.requests.lock().unwrap();
        let summaries = requests
            .iter()
            .filter(|request| request.route.reason == ModelRouteReason::Auxiliary)
            .collect::<Vec<_>>();
        assert!(history_records(summaries[0]) > 3);
        assert_eq!(result.unwrap(), "continued", "{rejection:?}");
        assert!(after.entries.starts_with(&before));
        assert!(after.compacted_through.is_some());
        assert_eq!(requests.len(), summaries.len() + 1);
        for pair in summaries.windows(2) {
            if history_records(pair[0]) > 3 {
                assert!(history_records(pair[1]) < history_records(pair[0]));
            }
        }
        for request in summaries {
            assert_eq!(request.route.effective, model());
            assert!(request.tools.is_empty());
            assert_eq!(request.controls.tool_choice, ToolChoice::None);
        }
        let retries = events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|event| match event {
                AgentEvent::ContextCompactionRetry {
                    through_entry,
                    next_through_entry,
                } => Some((*through_entry, *next_through_entry)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(!retries.is_empty());
        assert!(retries.iter().all(|(from, to)| to < from));
    }
}

#[tokio::test]
async fn summary_recovery_stops_without_replacing_context_on_refusal_output_or_cancellation() {
    for (rejection, cancel) in [
        (Rejection::Open, false),
        (Rejection::Observed, false),
        (Rejection::Open, true),
    ] {
        let (root, session) = history();
        let before = session.view().unwrap().entries;
        let service = Arc::new(CapacityService {
            rejection,
            max_records: 0,
            max_answer_messages: usize::MAX,
            requests: Mutex::new(Vec::new()),
        });
        let agent =
            Agent::with_tool_set(service.clone(), Arc::new(ToolSet::new(Vec::new())), model());
        let stop = CancellationToken::new();
        let observed_stop = stop.clone();
        let result = agent
            .compact(None, session.clone(), stop, move |event| {
                if cancel && matches!(event, AgentEvent::ContextCompactionRetry { .. }) {
                    observed_stop.cancel();
                }
            })
            .await;
        let after = session.view().unwrap();
        drop(session);
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(after.entries, before);
        assert!(after.compacted_through.is_none());
        let requests = service.requests.lock().unwrap();
        if cancel {
            assert!(matches!(result, Err(AgentError::Cancelled)));
            assert_eq!(requests.len(), 1);
        } else {
            assert!(matches!(
                result,
                Err(AgentError::Provider(ProviderError {
                    kind: ProviderErrorKind::ContextLength,
                    ..
                }))
            ));
            if matches!(rejection, Rejection::Observed) {
                assert_eq!(
                    requests.len(),
                    1,
                    "generated output bars smaller-prefix retry"
                );
            } else {
                assert!(requests.len() > 1);
                assert!(
                    requests
                        .windows(2)
                        .all(|pair| { history_records(&pair[1]) < history_records(&pair[0]) })
                );
                // The smallest settled prefix is one complete user/assistant exchange.
                assert_eq!(history_records(requests.last().unwrap()), 2);
            }
        }
    }
}
