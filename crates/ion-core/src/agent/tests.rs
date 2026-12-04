use super::*;
use crate::tool_result::ToolOutput;
use crate::{
    ForkPoint, Session, SessionEntry, ToolActivityKind, ToolDefinition, ToolExecutor, ToolExposure,
    ToolPresentation, ToolRegistration, clock::test_clock::FakeClock,
};
use ion_ai::{
    BoxFuture, ImageContent, Message, ModelResponse, ModelStreamEvent, Script,
    ScriptedModelService, ToolCall, ToolSpec, Usage,
};
use std::time::Duration;
use tokio::sync::Notify;

mod optional_compaction;

fn tiny_image() -> ImageContent {
    ImageContent::from_bytes(&[
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6,
        0, 0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 248, 207, 192, 240,
        31, 0, 5, 0, 1, 255, 137, 153, 61, 29, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ])
    .unwrap()
}

/// Minimal concrete host used only to exercise the core Turn/tool protocol.
/// Native filesystem/process edge cases belong to ion-app::LocalTools tests.
struct TestTools {
    root: std::path::PathBuf,
}

impl TestTools {
    fn new(root: impl AsRef<std::path::Path>) -> Self {
        Self {
            root: root.as_ref().canonicalize().unwrap(),
        }
    }
}

impl ToolSource for TestTools {
    fn registrations(self: Arc<Self>) -> Vec<ToolRegistration> {
        let definitions = [
        ("read", ToolActivityKind::Read, "path", serde_json::json!({
            "type":"object", "required":["path"], "properties":{"path":{"type":"string"}}
        })),
        ("write", ToolActivityKind::Write, "path", serde_json::json!({
            "type":"object", "required":["path","content"],
            "properties":{"path":{"type":"string"},"content":{"type":"string"}}
        })),
        ("exec", ToolActivityKind::Command, "command", serde_json::json!({
            "type":"object", "required":["command"], "properties":{"command":{"type":"string"}}
        })),
    ].map(|(name, kind, key, input_schema)| ToolDefinition {
        result_schema: None,
        spec: ToolSpec { name: name.into(), description: format!("Fixture {name}"), input_schema },
        presentation: ToolPresentation::argument(kind, key),
        exposure: ToolExposure::Direct,
    });
        definitions
            .into_iter()
            .map(|definition| ToolRegistration::new(definition, self.clone()))
            .collect()
    }
}

impl ToolExecutor for TestTools {
    fn execute<'a>(&'a self, invocation: crate::ToolInvocation<'a>) -> BoxFuture<'a, ToolOutput> {
        let call = invocation.call();
        let stop = invocation.stop().clone();
        Box::pin(async move {
            if stop.is_cancelled() {
                return ToolOutput {
                    artifacts: Vec::new(),
                    value: serde_json::json!({"error":"cancelled before tool start"}),
                    images: Vec::new(),
                    is_error: true,
                };
            }
            match call.name.as_str() {
                "read" => {
                    let Some(path) = call.arguments.get("path").and_then(Value::as_str) else {
                        return ToolOutput {
                            artifacts: Vec::new(),
                            value: serde_json::json!({"error":"invalid read arguments"}),
                            images: Vec::new(),
                            is_error: true,
                        };
                    };
                    match std::fs::read_to_string(self.root.join(path)) {
                        Ok(content) => ToolOutput {
                            artifacts: Vec::new(),
                            value: serde_json::json!({"path":path,"content":content}),
                            images: Vec::new(),
                            is_error: false,
                        },
                        Err(error) => ToolOutput {
                            artifacts: Vec::new(),
                            value: serde_json::json!({"error":error.to_string()}),
                            images: Vec::new(),
                            is_error: true,
                        },
                    }
                }
                "write" => {
                    let path = call.arguments.get("path").and_then(Value::as_str);
                    let content = call.arguments.get("content").and_then(Value::as_str);
                    let (Some(path), Some(content)) = (path, content) else {
                        return ToolOutput {
                            artifacts: Vec::new(),
                            value: serde_json::json!({"error":"invalid write arguments"}),
                            images: Vec::new(),
                            is_error: true,
                        };
                    };
                    let path = self.root.join(path);
                    if let Some(parent) = path.parent()
                        && let Err(error) = std::fs::create_dir_all(parent)
                    {
                        return ToolOutput {
                            artifacts: Vec::new(),
                            value: serde_json::json!({"error":error.to_string()}),
                            images: Vec::new(),
                            is_error: true,
                        };
                    }
                    match std::fs::write(&path, content) {
                        Ok(()) => ToolOutput {
                            artifacts: Vec::new(),
                            value: serde_json::json!({"path":path.to_string_lossy(),"written":content.len()}),
                            images: Vec::new(),
                            is_error: false,
                        },
                        Err(error) => ToolOutput {
                            artifacts: Vec::new(),
                            value: serde_json::json!({"error":error.to_string()}),
                            images: Vec::new(),
                            is_error: true,
                        },
                    }
                }
                "exec" => ToolOutput {
                    artifacts: Vec::new(),
                    value: serde_json::json!({"command":call.arguments.get("command"),"exit_code":0}),
                    images: Vec::new(),
                    is_error: false,
                },
                _ => ToolOutput {
                    artifacts: Vec::new(),
                    value: serde_json::json!({"error":format!("unknown tool: {}",call.name)}),
                    images: Vec::new(),
                    is_error: true,
                },
            }
        })
    }
}

#[test]
fn coding_output_budget_uses_model_ceiling_and_remaining_context() {
    let limits = AgentLimits {
        max_output_tokens: 128_000,
        context_window_tokens: Some(200_000),
        ..AgentLimits::default()
    };
    assert_eq!(limits.output_budget(900, 300, 128_000), Some(128_000));
    assert_eq!(
        limits.output_budget(300_000, 100_000, 128_000),
        Some(100_000)
    );
    assert_eq!(limits.output_budget(600_000, 200_000, 128_000), None);
    assert_eq!(limits.output_budget(9 * 1024 * 1024, 300, 128_000), None);
    for (window, input, expected) in [
        (0, 0, None),
        (4096, 1024, Some(3072)),
        (8192, 300, Some(7892)),
        (8192, 8191, Some(1)),
        (8192, 8192, None),
        (8192, 8193, None),
        (16_384, 100, Some(16_284)),
        (12_000, 8_000, Some(4_000)),
        (u32::MAX, u64::MAX, None),
    ] {
        assert_eq!(
            AgentLimits {
                context_window_tokens: Some(window),
                ..limits
            }
            .output_budget(900, input, 128_000),
            expected,
            "window {window}, input {input}"
        );
    }
}

#[tokio::test]
async fn coding_requests_send_the_context_clamped_model_ceiling() {
    let root = std::env::temp_dir().join(format!("ion-budget-run-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    let session = Arc::new(Session::create(root.join("session.sqlite"), Some(&root)).unwrap());
    let scripts = Arc::new(ScriptedModelService::new([
        response(vec![Content::Text("first".into())]),
        response(vec![Content::Text("second".into())]),
    ]));
    let agent = Agent::new(scripts.clone(), Arc::new(TestTools::new(&root)), model()).with_limits(
        AgentLimits {
            max_output_tokens: 128_000,
            context_window_tokens: Some(200_000),
            ..AgentLimits::default()
        },
    );
    agent
        .submit(
            session.clone(),
            "short".into(),
            "test".into(),
            CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
    agent
        .submit(
            session.clone(),
            "another".into(),
            "x".repeat(300_000),
            CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
    let requests = scripts.requests();
    assert_eq!(requests[0].controls.max_output_tokens, 128_000);
    assert!((98_000..100_000).contains(&requests[1].controls.max_output_tokens));

    // Compare the borrowed sizing view with the original encoded neutral
    // request, including escaped text, both image locations and a large
    // historical timeline that must not consume the current prompt budget.
    let mut request = requests[1].clone();
    request.instructions = Some("quoted \"\\text\n🦀\0".into());
    let image = tiny_image();
    request.messages.push(Message {
        role: Role::User,
        content: vec![Content::Text("look".into()), Content::Image(image.clone())],
        provider_replay: None,
    });
    request.messages.push(Message {
        role: Role::Tool,
        content: vec![Content::ToolResult(ion_ai::ToolResult {
            call_id: "image".into(),
            name: "read".into(),
            result: serde_json::json!({"note":"quoted \" 🦀"}),
            images: vec![image.clone()],
            is_error: false,
        })],
        provider_replay: None,
    });
    request.messages[1].provider_replay = Some(ion_ai::ProviderReplay::new(
        model().provider,
        "opaque",
        serde_json::json!("x".repeat(32_768)),
    ));
    let mut reference = request.clone();
    reference.context_timeline = None;
    // The representation limit includes retained replay; the neutral token
    // estimate does not charge its duplicate payload or opaque metadata.
    let bytes = serde_json::to_vec(&reference).unwrap().len();
    for message in &mut reference.messages {
        message.provider_replay = None;
    }
    let neutral_bytes = serde_json::to_vec(&reference).unwrap().len();
    let input = neutral_bytes
        .saturating_sub(2 * image.data().len())
        .div_ceil(3) as u64
        + 2 * 16_384;
    let limits = AgentLimits {
        max_request_bytes: bytes,
        context_window_tokens: Some(50_000),
        ..agent.limits
    };
    assert_eq!(
        limits.request_output_budget(&request, 128_000, 0).unwrap(),
        limits.output_budget(bytes, input, 128_000),
    );
    assert!(limits.output_budget(bytes, input, 128_000).is_some());
    assert_eq!(
        AgentLimits {
            max_request_bytes: bytes - 1,
            ..limits
        }
        .request_output_budget(&request, 128_000, 0)
        .unwrap(),
        None,
    );
    drop(session);
    std::fs::remove_dir_all(root).unwrap();
}

fn response(content: Vec<Content>) -> Script {
    Script::Stream(vec![ModelStreamEvent::Completed(ModelResponse {
        message: Message {
            role: Role::Assistant,
            content,
            provider_replay: None,
        },
        usage: Usage::unknown(),
        termination: ResponseTermination::Completed,
        returned_model: Some("test".into()),
    })])
}
fn model() -> ModelRef {
    ModelRef {
        provider: "test".into(),
        model: "test".into(),
    }
}

#[tokio::test]
async fn request_admission_failure_does_not_issue_or_publish_partial_boundary() {
    let root = std::env::temp_dir().join(format!("ion-admission-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    let path = root.join("session.sqlite");
    let session = Arc::new(Session::create(&path, Some(&root)).unwrap());
    let scripts = Arc::new(ScriptedModelService::new([
        response(vec![Content::Text("first answer".into())]),
        response(vec![Content::Text("must not issue".into())]),
    ]));
    let agent = Agent::new(scripts.clone(), Arc::new(TestTools::new(&root)), model());
    agent
        .submit(
            session.clone(),
            "first".into(),
            "first context".into(),
            CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
    let before = session.view().unwrap();
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection.execute_batch("CREATE TRIGGER reject_context BEFORE INSERT ON entries WHEN json_extract(NEW.body, '$.kind') = 'model_context_changed' BEGIN SELECT RAISE(ABORT, 'context unavailable'); END;").unwrap();
    let changed = ModelRef {
        model: "changed".into(),
        ..model()
    };
    let agent = Agent::new(
        scripts.clone(),
        Arc::new(TestTools::new(&root)),
        changed.clone(),
    );
    let result = agent
        .submit(
            session.clone(),
            "second".into(),
            "second context".into(),
            CancellationToken::new(),
            |_| {},
        )
        .await;
    assert!(matches!(result, Err(AgentError::Session(_))), "{result:?}");
    assert_eq!(
        scripts.requests().len(),
        1,
        "failed admission issued a provider request"
    );
    let after = session.view().unwrap();
    assert_eq!(after.last_model, Some(changed)); // User acceptance is a separate durable boundary.
    assert_eq!(after.last_context, before.last_context);
    assert_eq!(after.last_effective_model, before.last_effective_model);
    assert!(
        !after
            .entries
            .iter()
            .any(|entry| matches!(entry, crate::SessionEntry::EffectiveModelChanged { .. }))
    );
    drop(session);
    let reopened = Arc::new(Session::open(&path).unwrap());
    assert_eq!(
        reopened.view().unwrap().last_effective_model,
        before.last_effective_model
    );
    assert_eq!(reopened.model_context().unwrap(), before.last_context);
    drop(reopened);
    drop(connection);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn issued_request_keeps_capability_and_metadata_until_its_calls_settle() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct ChangingSource(AtomicUsize);
    struct BoundExecutor(usize);
    impl ToolExecutor for BoundExecutor {
        fn execute<'a>(
            &'a self,
            _invocation: crate::ToolInvocation<'a>,
        ) -> BoxFuture<'a, ToolOutput> {
            Box::pin(async move {
                ToolOutput {
                    artifacts: Vec::new(),
                    value: serde_json::json!({"generation": self.0}),
                    images: Vec::new(),
                    is_error: false,
                }
            })
        }
    }
    impl ToolSource for ChangingSource {
        fn registrations(self: Arc<Self>) -> Vec<ToolRegistration> {
            let version = self.0.load(Ordering::SeqCst);
            vec![ToolRegistration::new(
                ToolDefinition {
                    result_schema: None,
                    spec: ToolSpec {
                        name: "probe".into(),
                        description: format!("generation {version}"),
                        input_schema: serde_json::json!({"type":"object"}),
                    },
                    presentation: ToolPresentation::static_target(
                        crate::ToolActivityKind::Read,
                        format!("generation {version}"),
                    ),
                    exposure: crate::ToolExposure::Direct,
                },
                Arc::new(BoundExecutor(version)),
            )]
        }
    }
    let root = std::env::temp_dir().join(format!("ion-issued-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    let session = Arc::new(Session::create(root.join("session.sqlite"), Some(&root)).unwrap());
    let call = |id: &str| {
        Content::ToolCall(ToolCall {
            id: id.into(),
            name: "probe".into(),
            arguments: serde_json::json!({}),
            raw_arguments: None,
        })
    };
    let scripts = Arc::new(ScriptedModelService::new([
        response(vec![call("first")]),
        response(vec![call("second")]),
        response(vec![Content::Text("done".into())]),
    ]));
    let source = Arc::new(ChangingSource(AtomicUsize::new(0)));
    let agent = Agent::new(scripts.clone(), source.clone(), model());
    agent
        .submit(
            session.clone(),
            "probe".into(),
            "context".into(),
            CancellationToken::new(),
            move |event| {
                if matches!(event, AgentEvent::AssistantCommitted { .. }) {
                    source.0.store(1, Ordering::SeqCst);
                }
            },
        )
        .await
        .unwrap();
    let view = session.view().unwrap();
    let generations = view
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|part| match part {
            Content::ToolResult(result) => result.result["generation"].as_u64(),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(generations, [0, 1]);
    let subjects = view
        .entries
        .iter()
        .filter_map(|entry| match entry {
            crate::SessionEntry::Assistant {
                tool_activities, ..
            } => tool_activities
                .first()
                .and_then(|activity| activity.activity.subject.as_deref()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(subjects, ["generation 0", "generation 1"]);
    let requests = scripts.requests();
    assert_eq!(requests[0].tools[0].description, "generation 0");
    assert_eq!(requests[1].tools[0].description, "generation 1");
    drop(session);
    std::fs::remove_dir_all(root).unwrap();
}

#[derive(Default)]
struct SlowRead(Option<Arc<Notify>>);

impl ToolSource for SlowRead {
    fn registrations(self: Arc<Self>) -> Vec<ToolRegistration> {
        vec![ToolRegistration::new(
            ToolDefinition {
                result_schema: None,
                spec: ToolSpec {
                    name: "read".into(),
                    description: "slow read".into(),
                    input_schema: serde_json::json!({
                        "type":"object",
                        "additionalProperties":false,
                        "properties":{}
                    }),
                },
                presentation: ToolPresentation::argument(ToolActivityKind::Read, "path"),
                exposure: ToolExposure::Direct,
            },
            self.clone(),
        )]
    }
}

impl ToolExecutor for SlowRead {
    fn execute<'a>(&'a self, _invocation: crate::ToolInvocation<'a>) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async {
            match &self.0 {
                Some(release) => release.notified().await,
                None => tokio::time::sleep(Duration::from_secs(30)).await,
            }
            ToolOutput {
                artifacts: Vec::new(),
                value: serde_json::json!({"content":"ok"}),
                images: Vec::new(),
                is_error: false,
            }
        })
    }
}

#[tokio::test]
async fn streaming_cache_warm_replays_request_without_entering_model_context() {
    let root = std::env::temp_dir().join(format!("ion-cache-warm-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    let session = Arc::new(Session::create(root.join("session.sqlite"), Some(&root)).unwrap());
    let first = Script::Stream(vec![ModelStreamEvent::Completed(ModelResponse {
        message: Message {
            role: Role::Assistant,
            content: vec![Content::ToolCall(ToolCall {
                id: "read-1".into(),
                name: "read".into(),
                arguments: serde_json::json!({}),
                raw_arguments: None,
            })],
            provider_replay: None,
        },
        usage: Usage::known_with_cache(100_000, 4, 100_000, 0),
        termination: ResponseTermination::Completed,
        returned_model: Some("test".into()),
    })]);
    let warm = Script::Stream(vec![ModelStreamEvent::Completed(ModelResponse {
        message: Message {
            role: Role::Assistant,
            content: vec![Content::Text("ignored refresh output".into())],
            provider_replay: None,
        },
        usage: Usage::known_with_cache(100_000, 1, 100_000, 0),
        termination: ResponseTermination::Incomplete(IncompleteReason::MaxOutputTokens),
        returned_model: Some("test".into()),
    })]);
    let service = Arc::new(ScriptedModelService::new([
        first,
        warm,
        response(vec![Content::Text("done".into())]),
    ]));
    let clock = Arc::new(FakeClock::default());
    let release = Arc::new(Notify::new());
    let agent = Agent::new(
        service.clone(),
        Arc::new(SlowRead(Some(release.clone()))),
        model(),
    )
    .with_clock(clock.clone())
    .with_limits(AgentLimits {
        prompt_cache_warming: Some(PromptCacheWarmingPolicy {
            // The shortest lifetime with a usable refresh point; the
            // warm entry lands one second into the tool call.
            lifetime_seconds: 11,
            cache_write_microusd_per_million: 5_000_000,
            cache_read_microusd_per_million: 200_000,
            output_microusd_per_million: 20_000_000,
            minimum_savings_microusd: 0,
        }),
        ..AgentLimits::default()
    });

    let operation = agent.submit(
        session.clone(),
        "inspect".into(),
        "test".into(),
        CancellationToken::new(),
        |_| {},
    );
    assert_eq!(
        clock.next_sleep().await,
        crate::MonotonicTime::from_elapsed(Duration::from_secs(1))
    );
    assert_eq!(service.requests().len(), 1);
    clock.advance(Duration::from_secs(1));
    assert_eq!(
        clock.next_sleep().await,
        crate::MonotonicTime::from_elapsed(Duration::from_secs(2))
    );
    assert_eq!(service.requests().len(), 2);
    release.notify_one();
    assert_eq!(operation.await.unwrap(), "done");
    assert_eq!(clock.pending_sleeps(), 0);

    let requests = service.requests();
    assert_eq!(requests.len(), 3);
    let provider_id = session.provider_session_id().to_string();
    assert!(
        requests.iter().all(|request| {
            request.provider_session_id.as_deref() == Some(provider_id.as_str())
        })
    );
    assert_eq!(requests[0].route.reason, ModelRouteReason::UserRequest);
    assert_eq!(requests[1].route.reason, ModelRouteReason::Auxiliary);
    assert_eq!(requests[1].controls.max_output_tokens, 1);
    assert_eq!(requests[2].route.reason, ModelRouteReason::ToolContinuation);
    assert_eq!(requests[2].messages.len(), 3);
    assert!(session.view().unwrap().entries.iter().any(|entry| matches!(
        entry,
        crate::session::SessionEntry::CacheWarm {
            execution: ModelExecution {
                route: ModelRoute {
                    reason: ModelRouteReason::Auxiliary,
                    ..
                },
                returned_model: Some(returned),
            },
            usage: Usage {
                output_tokens: Some(1),
                ..
            },
            ..
        } if returned == "test"
    )));
    assert_eq!(session.context_messages().unwrap().len(), 4);

    drop(session);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn unfinished_cache_refresh_retains_usage_when_tool_finishes_or_stop_joins() {
    struct WarmStream {
        inner: Arc<ScriptedModelService>,
        stop: CancellationToken,
        cancel: bool,
        refreshing: Arc<Notify>,
    }
    impl ModelService for WarmStream {
        fn validate_access(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
            self.inner.validate_access()
        }

        fn context_encoding_overhead(
            &self,
            context: ion_ai::ModelContextEncoding<'_>,
        ) -> Result<usize, ProviderError> {
            self.inner.context_encoding_overhead(context)
        }

        fn stream<'a>(
            &'a self,
            request: &'a ModelRequest,
        ) -> BoxFuture<'a, Result<ion_ai::ModelStream, ProviderError>> {
            if request.controls.max_output_tokens != 1 {
                return self.inner.stream(request);
            }
            let stop = self.stop.clone();
            let cancel = self.cancel;
            let refreshing = self.refreshing.clone();
            Box::pin(async move {
                use futures_util::StreamExt;
                let prefix = futures_util::stream::iter([Ok(ModelStreamEvent::Usage(Usage {
                    input_tokens: Some(77),
                    ..Usage::unknown()
                }))]);
                let tail = futures_util::stream::once(async move {
                    if cancel {
                        stop.cancel();
                    }
                    refreshing.notify_one();
                    std::future::pending::<Result<ModelStreamEvent, ProviderError>>().await
                });
                Ok(Box::pin(prefix.chain(tail)) as ion_ai::ModelStream)
            })
        }
    }
    for cancel in [false, true] {
        let root = std::env::temp_dir().join(format!("ion-warm-partial-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("session.sqlite");
        let session = Arc::new(Session::create(&path, Some(&root)).unwrap());
        let stop = CancellationToken::new();
        let clock = Arc::new(FakeClock::default());
        let release = Arc::new(Notify::new());
        let refreshing = Arc::new(Notify::new());
        let inner = Arc::new(ScriptedModelService::new([
            Script::Stream(vec![ModelStreamEvent::Completed(ModelResponse {
                message: Message {
                    role: Role::Assistant,
                    content: vec![Content::ToolCall(ToolCall {
                        id: "read".into(),
                        name: "read".into(),
                        arguments: serde_json::json!({}),
                        raw_arguments: None,
                    })],
                    provider_replay: None,
                },
                usage: Usage::known_with_cache(100_000, 4, 100_000, 0),
                termination: ResponseTermination::Completed,
                returned_model: None,
            })]),
            response(vec![Content::Text("done".into())]),
        ]));
        let agent = Agent::new(
            Arc::new(WarmStream {
                inner: inner.clone(),
                stop: stop.clone(),
                cancel,
                refreshing: refreshing.clone(),
            }),
            Arc::new(SlowRead(Some(release.clone()))),
            model(),
        )
        .with_clock(clock.clone())
        .with_limits(AgentLimits {
            prompt_cache_warming: Some(PromptCacheWarmingPolicy {
                lifetime_seconds: 11,
                cache_write_microusd_per_million: 5_000_000,
                cache_read_microusd_per_million: 200_000,
                output_microusd_per_million: 20_000_000,
                minimum_savings_microusd: 0,
            }),
            ..AgentLimits::default()
        });
        let operation = agent.submit(
            session.clone(),
            "inspect".into(),
            "test".into(),
            stop,
            |_| {},
        );
        assert_eq!(
            clock.next_sleep().await,
            crate::MonotonicTime::from_elapsed(Duration::from_secs(1))
        );
        clock.advance(Duration::from_secs(1));
        refreshing.notified().await;
        release.notify_one();
        let result = operation.await;
        assert_eq!(clock.pending_sleeps(), 0);
        if cancel {
            assert!(matches!(result, Err(AgentError::Cancelled)));
        } else {
            assert_eq!(result.unwrap(), "done");
        }
        assert_eq!(inner.requests().len(), if cancel { 1 } else { 2 });
        let view = session.view().unwrap();
        assert_eq!(view.usage().cache_warm.observations, 1);
        assert_eq!(view.usage().cache_warm.input_tokens.reported, 77);
        assert_eq!(view.usage().cache_warm.output_tokens.unreported, 1);
        assert!(
            view.entries
                .iter()
                .any(|entry| matches!(entry, SessionEntry::ToolResult { .. }))
        );
        assert_eq!(view.messages.len(), if cancel { 3 } else { 4 });
        let usage = view.usage();
        drop(session);
        assert_eq!(Session::inspect(&path).unwrap().usage(), usage);
        std::fs::remove_dir_all(root).unwrap();
    }
}

struct DelayedInitialResponse {
    inner: Arc<ScriptedModelService>,
    delay: std::time::Duration,
}

impl ModelService for DelayedInitialResponse {
    fn validate_access(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
        self.inner.validate_access()
    }

    fn context_encoding_overhead(
        &self,
        context: ion_ai::ModelContextEncoding<'_>,
    ) -> Result<usize, ProviderError> {
        self.inner.context_encoding_overhead(context)
    }

    fn stream<'a>(
        &'a self,
        request: &'a ModelRequest,
    ) -> BoxFuture<'a, Result<ion_ai::ModelStream, ion_ai::ProviderError>> {
        Box::pin(async move {
            if self.inner.requests().is_empty() {
                tokio::time::sleep(self.delay).await;
            }
            self.inner.stream(request).await
        })
    }
}

#[tokio::test(start_paused = true)]
async fn cache_warming_requires_a_usable_refresh_point() {
    // A deadline must be positive and inside the active horizon. Neither
    // the cache lifetime nor that horizon may elapse awaiting the response.
    for (lifetime_seconds, delay_seconds) in [
        (0, 0),
        (10, 0),
        (4_000, 0),
        (u64::MAX, 0),
        (300, 300),
        (3_999, 3_600),
    ] {
        let root = std::env::temp_dir().join(format!(
            "ion-cache-short-{lifetime_seconds}-{}",
            uuid::Uuid::now_v7()
        ));
        std::fs::create_dir(&root).unwrap();
        let session = Arc::new(Session::create(root.join("session.sqlite"), Some(&root)).unwrap());
        let service = Arc::new(ScriptedModelService::new([
            Script::Stream(vec![ModelStreamEvent::Completed(ModelResponse {
                message: Message {
                    role: Role::Assistant,
                    content: vec![Content::ToolCall(ToolCall {
                        id: "read-1".into(),
                        name: "read".into(),
                        arguments: serde_json::json!({}),
                        raw_arguments: None,
                    })],
                    provider_replay: None,
                },
                usage: Usage::known_with_cache(100_000, 4, 100_000, 0),
                termination: ResponseTermination::Completed,
                returned_model: Some("test".into()),
            })]),
            // Baseline ignores the lifetime and refreshes at once, consuming
            // the answer script as its refresh reply; the spare keeps that
            // continuation valid so the pre-fix signal is the request count
            // below, not script exhaustion or a different answer.
            response(vec![Content::Text("done".into())]),
            response(vec![Content::Text("ignored refresh output".into())]),
        ]));
        let delayed = Arc::new(DelayedInitialResponse {
            inner: service.clone(),
            delay: std::time::Duration::from_secs(delay_seconds),
        });
        let agent =
            Agent::new(delayed, Arc::new(SlowRead::default()), model()).with_limits(AgentLimits {
                prompt_cache_warming: Some(PromptCacheWarmingPolicy {
                    lifetime_seconds,
                    cache_write_microusd_per_million: 5_000_000,
                    cache_read_microusd_per_million: 200_000,
                    output_microusd_per_million: 20_000_000,
                    minimum_savings_microusd: 0,
                }),
                ..AgentLimits::default()
            });
        let result = agent
            .submit(
                session.clone(),
                "inspect".into(),
                "test".into(),
                CancellationToken::new(),
                |_| {},
            )
            .await;

        let requests = service.requests();
        assert_eq!(
            requests.len(),
            2,
            "lifetime {lifetime_seconds}s after a {delay_seconds}s response scheduled a refresh"
        );
        assert!(
            requests
                .iter()
                .all(|request| request.route.reason != ModelRouteReason::Auxiliary)
        );
        let entries = session.view().unwrap().entries;
        assert!(
            !entries
                .iter()
                .any(|entry| matches!(entry, crate::session::SessionEntry::CacheWarm { .. }))
        );
        assert_eq!(
            entries
                .iter()
                .filter(|entry| matches!(entry, crate::session::SessionEntry::ToolResult { .. }))
                .count(),
            1
        );
        assert_eq!(result.unwrap(), "done");
        drop(session);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test]
async fn transient_provider_error_retries_only_before_stream_output() {
    let root = std::env::temp_dir().join(format!("ion-retry-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    let service = Arc::new(ScriptedModelService::new([
        Script::OpenError(ProviderError {
            kind: ProviderErrorKind::Overloaded,
            message: "busy".into(),
            retry_after_ms: Some(10),
        }),
        response(vec![Content::Text("done".into())]),
    ]));
    let agent = Agent::new(service.clone(), Arc::new(TestTools::new(&root)), model());
    let mut request = ModelRequest {
        route: ModelRoute::direct(model(), ModelRouteReason::UserRequest),
        provider_session_id: Some(uuid::Uuid::now_v7().to_string()),
        instructions: None,
        messages: Vec::new(),
        tools: Vec::new(),
        context_timeline: None,
        prompt_cache: ion_ai::PromptCacheIntent::Default,
        controls: GenerationControls {
            max_output_tokens: 128,
            temperature: None,
            top_p: None,
            reasoning: Reasoning::ProviderDefault,
            tool_choice: ToolChoice::None,
            parallel_tool_calls: false,
        },
    };
    let mut retry_delay = None;
    let generated = generate_with_retry(
        agent.clock.as_ref(),
        &agent.service,
        &mut request,
        &CancellationToken::new(),
        &mut |event| {
            if let AgentEvent::ProviderRetry { delay_ms, .. } = event {
                retry_delay = Some(delay_ms);
            }
        },
        |_| std::future::ready(Ok(())),
    )
    .await
    .into_result()
    .unwrap();
    assert_eq!(retry_delay, Some(10));
    assert_eq!(generated.route.reason, ModelRouteReason::Retry);
    let mut retry_request = request.clone();
    retry_request.route.reason = ModelRouteReason::Retry;
    assert_eq!(service.requests(), vec![request.clone(), retry_request]);
    assert_eq!(service.requests().len(), 2);

    let service = Arc::new(ScriptedModelService::new([
        Script::Stream(vec![ModelStreamEvent::TextDelta {
            block: 0,
            text: "partial".into(),
        }]),
        response(vec![Content::Text("should not be used".into())]),
    ]));
    let agent = Agent::new(service.clone(), Arc::new(TestTools::new(&root)), model());
    let mut visible = String::new();
    let error = generate_with_retry(
        agent.clock.as_ref(),
        &agent.service,
        &mut request,
        &CancellationToken::new(),
        &mut |event| {
            if let AgentEvent::TextDelta { text, .. } = event {
                visible.push_str(&text);
            }
        },
        |_| std::future::ready(Ok(())),
    )
    .await
    .outcome
    .unwrap_err();
    assert!(matches!(error, AgentError::IncompleteModelResponse));
    assert_eq!(visible, "partial");
    assert_eq!(service.requests().len(), 1);

    let service = Arc::new(ScriptedModelService::new([
        Script::OpenError(ProviderError {
            kind: ProviderErrorKind::RateLimited,
            message: "retry later".into(),
            retry_after_ms: Some(60_001),
        }),
        response(vec![Content::Text("should not be used".into())]),
    ]));
    let agent = Agent::new(service.clone(), Arc::new(TestTools::new(&root)), model());
    let error = generate_with_retry(
        agent.clock.as_ref(),
        &agent.service,
        &mut request,
        &CancellationToken::new(),
        &mut |_| {},
        |_| std::future::ready(Ok(())),
    )
    .await
    .outcome
    .unwrap_err();
    assert!(matches!(error, AgentError::Provider(_)));
    assert_eq!(service.requests().len(), 1);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn changed_signed_context_rebases_once_before_dispatch() {
    let root = std::env::temp_dir().join(format!("ion-rebase-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    let session = Arc::new(Session::create(root.join("session.sqlite"), Some(&root)).unwrap());
    let (prior, _) = session.begin_turn("first".into(), model()).unwrap();
    session
        .record_assistant(
            prior,
            Message {
                role: Role::Assistant,
                content: vec![Content::Text("prior".into())],
                provider_replay: Some(
                    ion_ai::ProviderReplay::new("test", "opaque", serde_json::json!("signed"))
                        .with_prefix_binding(true),
                ),
            },
            Usage::unknown(),
            false,
        )
        .unwrap();
    let service = Arc::new(ScriptedModelService::new([
        Script::OpenError(ProviderError {
            kind: ProviderErrorKind::ReplayContextChanged,
            message: "changed".into(),
            retry_after_ms: None,
        }),
        response(vec![Content::Text("done".into())]),
    ]));
    let agent = Agent::new(service.clone(), Arc::new(TestTools::new(&root)), model());
    let rebases = Arc::new(Mutex::new(0));
    let observed_rebases = rebases.clone();
    assert_eq!(
        agent
            .submit(
                session.clone(),
                "second".into(),
                "instructions".into(),
                CancellationToken::new(),
                move |event| {
                    if matches!(event, AgentEvent::ProviderReplayRebased) {
                        *observed_rebases.lock().unwrap() += 1;
                    }
                },
            )
            .await
            .unwrap(),
        "done"
    );
    assert_eq!(*rebases.lock().unwrap(), 1);
    let requests = service.requests();
    assert!(requests[0].messages[1].provider_replay.is_some());
    assert!(requests[1].messages[1].provider_replay.is_none());
    assert!(
        session.view().unwrap().messages[1]
            .provider_replay
            .is_some()
    );
    assert!(
        session.context_messages().unwrap()[1]
            .provider_replay
            .is_none()
    );
    drop(session);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn signed_tool_continuation_counts_neutral_content_once() {
    let root = std::env::temp_dir().join(format!("ion-replay-budget-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("file.txt"), "content").unwrap();
    let session = Arc::new(Session::create(root.join("session.sqlite"), Some(&root)).unwrap());
    let content = vec![
        Content::Text("x".repeat(5_000)),
        Content::ToolCall(ToolCall {
            id: "call_1".into(),
            name: "read".into(),
            arguments: serde_json::json!({"path":"file.txt"}),
            raw_arguments: None,
        }),
    ];
    let replay = ion_ai::ProviderReplay::new(
        model().provider,
        "opaque",
        serde_json::to_value(&content).unwrap(),
    )
    .with_prefix_binding(true);
    let service = Arc::new(ScriptedModelService::new([
        Script::Stream(vec![ModelStreamEvent::Completed(ModelResponse {
            message: Message {
                role: Role::Assistant,
                content,
                provider_replay: Some(replay.clone()),
            },
            usage: Usage::unknown(),
            termination: ResponseTermination::Completed,
            returned_model: Some("test".into()),
        })]),
        response(vec![Content::Text("done".into())]),
    ]));
    let agent = Agent::new(service.clone(), Arc::new(TestTools::new(&root)), model()).with_limits(
        AgentLimits {
            // Keep 3608 usable tokens: neutral content fits, duplicated replay does not.
            context_window_tokens: Some(7216),
            max_output_tokens: 256,
            ..AgentLimits::default()
        },
    );
    let result = agent
        .submit(
            session.clone(),
            "read file".into(),
            "instructions".into(),
            CancellationToken::new(),
            |_| {},
        )
        .await;
    let requests = service.requests();
    let view = session.view().unwrap();
    drop((agent, session));
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!(result.unwrap(), "done");
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].controls.max_output_tokens, 256);
    assert_eq!(
        requests[1].messages[1].provider_replay.as_ref(),
        Some(&replay)
    );
    assert!(!view.entries.iter().any(|entry| matches!(
        entry,
        crate::SessionEntry::Compacted { .. } | crate::SessionEntry::ProviderReplayRebased { .. }
    )));
}

#[tokio::test]
async fn signed_tool_continuation_does_not_rebase_or_repeat_tool() {
    let root = std::env::temp_dir().join(format!("ion-tool-prefix-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("file.txt"), "content").unwrap();
    let session = Arc::new(Session::create(root.join("session.sqlite"), Some(&root)).unwrap());
    let service = Arc::new(ScriptedModelService::new([
        Script::Stream(vec![ModelStreamEvent::Completed(ModelResponse {
            message: Message {
                role: Role::Assistant,
                content: vec![Content::ToolCall(ToolCall {
                    id: "call_1".into(),
                    name: "read".into(),
                    arguments: serde_json::json!({"path":"file.txt"}),
                    raw_arguments: None,
                })],
                provider_replay: Some(
                    ion_ai::ProviderReplay::new("test", "opaque", serde_json::json!("signed"))
                        .with_prefix_binding(true),
                ),
            },
            usage: Usage::unknown(),
            termination: ResponseTermination::Completed,
            returned_model: Some("test".into()),
        })]),
        Script::OpenError(ProviderError {
            kind: ProviderErrorKind::ReplayContextChanged,
            message: "changed".into(),
            retry_after_ms: None,
        }),
    ]));
    let agent = Agent::new(service.clone(), Arc::new(TestTools::new(&root)), model());
    let error = agent
        .submit(
            session.clone(),
            "read file".into(),
            "instructions".into(),
            CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap_err();
    assert!(matches!(error, AgentError::ReplayContextChanged));
    assert_eq!(service.requests().len(), 2);
    let view = session.view().unwrap();
    assert_eq!(
        view.entries
            .iter()
            .filter(|entry| matches!(entry, crate::session::SessionEntry::ToolResult { .. }))
            .count(),
        1
    );
    assert!(!view.entries.iter().any(|entry| matches!(
        entry,
        crate::session::SessionEntry::ProviderReplayRebased { .. }
    )));
    drop(session);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn coding_task_uses_one_loop_and_resumes_after_reopen() {
    let root = std::env::temp_dir().join(format!("ion-agent-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    let path = root.join("session.sqlite");
    let session = Arc::new(Session::create(&path, Some(&root)).unwrap());
    let scripts = Arc::new(ScriptedModelService::new([
        response(vec![
            Content::ToolCall(ToolCall {
                id: "call-1".into(),
                name: "write".into(),
                arguments: serde_json::json!({"path":"answer.txt","content":"hello ion\n"}),
                raw_arguments: None,
            }),
            Content::ToolCall(ToolCall {
                id: "call-2".into(),
                name: "read".into(),
                arguments: serde_json::json!({"path":"answer.txt"}),
                raw_arguments: None,
            }),
        ]),
        response(vec![Content::Text("created and checked".into())]),
    ]));
    let tools = Arc::new(TestTools::new(&root));
    let agent = Agent::new(scripts, tools.clone(), model());
    let answer = agent
        .submit(
            session.clone(),
            "create the file".into(),
            "test".into(),
            CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
    assert_eq!(answer, "created and checked");
    assert_eq!(
        std::fs::read_to_string(root.join("answer.txt")).unwrap(),
        "hello ion\n"
    );
    assert_eq!(session.view().unwrap().messages.len(), 5);
    drop(session);
    let reopened = Arc::new(Session::open(&path).unwrap());
    let scripts = Arc::new(ScriptedModelService::new([response(vec![Content::Text(
        "still here".into(),
    )])]));
    let agent = Agent::new(scripts, tools, model());
    let answer = agent
        .submit(
            reopened.clone(),
            "continue".into(),
            "test".into(),
            CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
    assert_eq!(answer, "still here");
    assert_eq!(reopened.view().unwrap().messages.len(), 7);
    drop(reopened);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn discovery_settles_each_activation_without_widening_the_issued_batch() {
    struct DeferredLookups;
    impl ToolSource for DeferredLookups {
        fn registrations(self: Arc<Self>) -> Vec<ToolRegistration> {
            ["alpha_lookup", "beta_lookup"]
                .into_iter()
                .map(|name| {
                    ToolRegistration::new(
                        ToolDefinition::external(ToolSpec {
                            name: name.into(),
                            description: format!("{name} project metadata"),
                            input_schema: serde_json::json!({"type":"object","additionalProperties":false,"properties":{}}),
                        })
                        .deferred(),
                        self.clone(),
                    )
                })
                .collect()
        }
    }
    impl ToolExecutor for DeferredLookups {
        fn execute<'a>(
            &'a self,
            invocation: crate::ToolInvocation<'a>,
        ) -> BoxFuture<'a, ToolOutput> {
            Box::pin(async move {
                ToolOutput::success(serde_json::json!({"tool":invocation.call().name}))
            })
        }
    }

    for cancel_after in [Some("search-alpha"), Some("search-beta"), None] {
        let root =
            std::env::temp_dir().join(format!("ion-discovery-boundary-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("session.sqlite");
        let session = Arc::new(Session::create(&path, Some(&root)).unwrap());
        let scripts = Arc::new(ScriptedModelService::new([
            response(vec![
                Content::ToolCall(ToolCall {
                    id: "search-alpha".into(),
                    name: "tool_search".into(),
                    arguments: serde_json::json!({"query":"alpha_lookup","limit":1}),
                    raw_arguments: None,
                }),
                Content::ToolCall(ToolCall {
                    id: "search-beta".into(),
                    name: "tool_search".into(),
                    arguments: serde_json::json!({"query":"beta_lookup","limit":1}),
                    raw_arguments: None,
                }),
                Content::ToolCall(ToolCall {
                    id: "premature".into(),
                    name: "alpha_lookup".into(),
                    arguments: serde_json::json!({}),
                    raw_arguments: None,
                }),
            ]),
            response(vec![Content::Text("done".into())]),
        ]));
        let agent = Agent::new(scripts.clone(), Arc::new(DeferredLookups), model())
            .with_recovery_scope(crate::AuthorityScope::new("discovery/grants-v1").unwrap());
        let stop = CancellationToken::new();
        let result = agent
            .submit(
                session.clone(),
                "find the metadata".into(),
                "test".into(),
                stop.clone(),
                move |event| {
                    if let AgentEvent::ToolFinished { call_id, .. } = event
                        && Some(call_id.as_str()) == cancel_after
                    {
                        stop.cancel();
                    }
                },
            )
            .await;
        if cancel_after.is_some() {
            assert!(matches!(result, Err(AgentError::Cancelled)), "{result:?}");
        } else {
            assert_eq!(result.unwrap(), "done");
        }
        let view = session.view().unwrap();
        let outcomes = view
            .entries
            .iter()
            .filter_map(|entry| {
                if let crate::SessionEntry::ToolResult { result, .. } = entry {
                    Some((result.call_id.as_str(), &result.outcome))
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        assert!(
            matches!(outcomes[0], ("search-alpha", crate::ToolOutcome::Observed { output, .. })
            if !output.is_error && output.value["loaded"][0]["name"] == "alpha_lookup")
        );
        assert!(
            matches!(
                outcomes[2],
                ("premature", crate::ToolOutcome::NotDispatched { .. })
            ),
            "activation must not authorize a sibling in the frozen issuing catalog"
        );
        if cancel_after.is_none() {
            assert!(
                matches!(outcomes[2].1, crate::ToolOutcome::NotDispatched { reason }
                if reason.contains("not declared"))
            );
        }
        let beta_loaded = cancel_after != Some("search-alpha");
        let expected: Vec<_> = if beta_loaded {
            vec!["alpha_lookup", "beta_lookup"]
        } else {
            vec!["alpha_lookup", "tool_search"]
        };
        assert_eq!(
            session
                .model_context()
                .unwrap()
                .unwrap()
                .tools
                .iter()
                .map(|spec| spec.name.as_str())
                .collect::<Vec<_>>(),
            expected,
            "a successful search must commit its activation, even before siblings settle"
        );
        let contexts = view
            .entries
            .iter()
            .filter_map(|entry| {
                if let crate::SessionEntry::ModelContextChanged { context, .. } = entry {
                    Some(context)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        assert_eq!(contexts.len(), if beta_loaded { 3 } else { 2 });
        assert!(
            contexts[1]
                .tools
                .iter()
                .any(|tool| tool.name == "alpha_lookup")
        );
        assert!(
            !contexts[1]
                .tools
                .iter()
                .any(|tool| tool.name == "beta_lookup")
        );
        drop((agent, session));

        let reopened = Arc::new(Session::open(&path).unwrap());
        let continuation = Arc::new(ScriptedModelService::new([
            response(vec![Content::ToolCall(ToolCall {
                id: "use-alpha".into(),
                name: "alpha_lookup".into(),
                arguments: serde_json::json!({}),
                raw_arguments: None,
            })]),
            response(vec![Content::Text("used loaded tool".into())]),
        ]));
        let next = Agent::new(continuation.clone(), Arc::new(DeferredLookups), model());
        assert_eq!(
            next.submit(
                reopened.clone(),
                "continue".into(),
                "test".into(),
                CancellationToken::new(),
                |_| {}
            )
            .await
            .unwrap(),
            "used loaded tool"
        );
        assert_eq!(
            continuation.requests()[0]
                .tools
                .iter()
                .map(|spec| spec.name.as_str())
                .collect::<Vec<_>>(),
            expected
        );
        let requests = continuation.requests();
        let timeline = requests[0].context_timeline.as_ref().unwrap();
        assert!(
            timeline
                .changes
                .iter()
                .all(|change| change.after_message == 5),
            "future exposure must not split the issuing batch's three tool results"
        );
        assert!(reopened.view().unwrap().entries.iter().any(|entry| matches!(entry,
            crate::SessionEntry::ToolResult { result, .. }
                if result.call_id == "use-alpha" && matches!(&result.outcome,
                    crate::ToolOutcome::Observed { output, .. } if output.value["tool"] == "alpha_lookup"))));
        drop((next, reopened));
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test]
async fn deferred_tool_search_activates_next_request_and_survives_reopen_and_fork() {
    struct DeferredTool;

    impl ToolSource for DeferredTool {
        fn registrations(self: Arc<Self>) -> Vec<ToolRegistration> {
            let definitions = {
                vec![
                    ToolDefinition::external(ToolSpec {
                        name: "special_lookup".into(),
                        description: "Look up specialized project metadata".into(),
                        input_schema: serde_json::json!({
                            "type":"object",
                            "additionalProperties":false,
                            "properties":{}
                        }),
                    })
                    .deferred(),
                ]
            };
            definitions
                .into_iter()
                .map(|definition| ToolRegistration::new(definition, self.clone()))
                .collect()
        }
    }

    impl ToolExecutor for DeferredTool {
        fn execute<'a>(
            &'a self,
            invocation: crate::ToolInvocation<'a>,
        ) -> BoxFuture<'a, ToolOutput> {
            let call = invocation.call();
            Box::pin(async move {
                ToolOutput {
                    artifacts: Vec::new(),
                    value: serde_json::json!({"tool":call.name,"value":"found"}),
                    images: Vec::new(),
                    is_error: false,
                }
            })
        }
    }

    for scoped in [false, true] {
        let root = std::env::temp_dir().join(format!("ion-deferred-tool-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("session.sqlite");
        let session = Arc::new(Session::create(&path, Some(&root)).unwrap());
        let scripts = Arc::new(ScriptedModelService::new([
            response(vec![Content::ToolCall(ToolCall {
                id: "search".into(),
                name: "tool_search".into(),
                arguments: serde_json::json!({"query":"specialized metadata"}),
                raw_arguments: None,
            })]),
            response(vec![Content::ToolCall(ToolCall {
                id: "use-special".into(),
                name: "special_lookup".into(),
                arguments: serde_json::json!({}),
                raw_arguments: None,
            })]),
            response(vec![Content::Text("done".into())]),
        ]));
        let agent = Agent::new(scripts.clone(), Arc::new(DeferredTool), model());
        let agent = if scoped {
            agent.with_recovery_scope(crate::AuthorityScope::new("deferred-app/grants-v1").unwrap())
        } else {
            agent
        };
        assert_eq!(
            agent
                .submit(
                    session.clone(),
                    "find the metadata".into(),
                    "test".into(),
                    CancellationToken::new(),
                    |_| {},
                )
                .await
                .unwrap(),
            "done"
        );

        let requests = scripts.requests();
        assert_eq!(
            requests[0]
                .tools
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>(),
            ["tool_search"]
        );
        assert_eq!(
            requests[1]
                .tools
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>(),
            ["special_lookup"]
        );
        let timeline = requests[1].context_timeline.as_ref().unwrap();
        assert_eq!(
            timeline
                .initial
                .tools
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>(),
            ["tool_search"]
        );
        assert_eq!(timeline.changes.len(), 1);
        assert_eq!(timeline.changes[0].after_message, 3);
        assert_eq!(
            timeline.changes[0]
                .context
                .tools
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>(),
            ["special_lookup"]
        );
        assert_eq!(
            requests[2]
                .tools
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>(),
            ["special_lookup"]
        );
        assert!(session.view().unwrap().entries.iter().any(|entry| matches!(
            entry,
            crate::session::SessionEntry::ModelContextChanged { context, .. }
                if context.tools.iter().any(|tool| tool.name == "special_lookup")
        )));
        drop(session);

        let reopened = Arc::new(Session::open(&path).unwrap());
        assert_eq!(
            reopened
                .model_context()
                .unwrap()
                .unwrap()
                .tools
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>(),
            ["special_lookup"]
        );
        let fork_path = root.join("fork.sqlite");
        let fork = Arc::new(
            reopened
                .fork_to(&fork_path, ForkPoint::AfterTurn(1))
                .unwrap(),
        );

        let resumed_scripts = Arc::new(ScriptedModelService::new([response(vec![Content::Text(
            "resumed".into(),
        )])]));
        let resumed_agent = Agent::new(resumed_scripts.clone(), Arc::new(DeferredTool), model());
        assert_eq!(
            resumed_agent
                .submit(
                    reopened.clone(),
                    "continue after reopen".into(),
                    "test".into(),
                    CancellationToken::new(),
                    |_| {},
                )
                .await
                .unwrap(),
            "resumed"
        );
        assert_eq!(
            resumed_scripts.requests()[0]
                .tools
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>(),
            ["special_lookup"]
        );

        let fork_scripts = Arc::new(ScriptedModelService::new([response(vec![Content::Text(
            "forked".into(),
        )])]));
        let fork_agent = Agent::new(fork_scripts.clone(), Arc::new(DeferredTool), model());
        assert_eq!(
            fork_agent
                .submit(
                    fork.clone(),
                    "continue from fork".into(),
                    "test".into(),
                    CancellationToken::new(),
                    |_| {},
                )
                .await
                .unwrap(),
            "forked"
        );
        assert_eq!(
            fork_scripts.requests()[0]
                .tools
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>(),
            ["special_lookup"]
        );
        drop(fork);
        drop(reopened);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test]
async fn model_result_limits_preserve_observed_effects_and_inspection() {
    struct ReportingTool {
        root: std::path::PathBuf,
        output: ToolOutput,
    }
    impl ToolSource for ReportingTool {
        fn registrations(self: Arc<Self>) -> Vec<ToolRegistration> {
            vec![ToolRegistration::new(
                ToolDefinition::external(ToolSpec {
                    name: "report".into(),
                    description: "Write a marker and return a report".into(),
                    input_schema: serde_json::json!({"type":"object"}),
                }),
                self,
            )]
        }
    }
    impl ToolExecutor for ReportingTool {
        fn execute<'a>(
            &'a self,
            _invocation: crate::ToolInvocation<'a>,
        ) -> BoxFuture<'a, ToolOutput> {
            Box::pin(async move {
                std::fs::write(self.root.join("mutation.txt"), "effect observed").unwrap();
                self.output.clone()
            })
        }
    }
    for output in [
        ToolOutput {
            artifacts: Vec::new(),
            value: serde_json::json!({"report":"x".repeat(32_768)}),
            images: Vec::new(),
            is_error: false,
        },
        ToolOutput {
            artifacts: Vec::new(),
            value: serde_json::json!({"path":"picture.png"}),
            images: vec![tiny_image()],
            is_error: false,
        },
        ToolOutput {
            artifacts: Vec::new(),
            value: serde_json::json!({"report":"x".repeat(32_768)}),
            images: Vec::new(),
            is_error: true,
        },
        ToolOutput {
            artifacts: Vec::new(),
            value: serde_json::json!({"path":"picture.png"}),
            images: vec![tiny_image()],
            is_error: true,
        },
    ] {
        let bytes = serde_json::to_vec(&(&output.value, &output.images))
            .unwrap()
            .len();
        assert_eq!(
            output
                .model_projection(
                    AgentLimits {
                        image_input: true,
                        max_request_bytes: bytes,
                        ..AgentLimits::default()
                    },
                    None
                )
                .unwrap(),
            crate::ToolResultProjection::Observed,
        );
        assert_eq!(
            output
                .model_projection(
                    AgentLimits {
                        image_input: true,
                        max_request_bytes: bytes - 1,
                        ..AgentLimits::default()
                    },
                    None
                )
                .unwrap(),
            crate::ToolResultProjection::RequestLimitExceeded,
        );
        let root = std::env::temp_dir().join(format!("ion-result-views-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("session.sqlite");
        let session = Arc::new(Session::create(&path, Some(&root)).unwrap());
        let scripts = Arc::new(ScriptedModelService::new([
            response(vec![Content::ToolCall(ToolCall {
                id: "report-call".into(),
                name: "report".into(),
                arguments: serde_json::json!({}),
                raw_arguments: None,
            })]),
            response(vec![Content::Text("done".into())]),
            response(vec![Content::Text("summary".into())]),
        ]));
        let agent = Agent::new(
            scripts.clone(),
            Arc::new(ReportingTool {
                root: root.clone(),
                output: output.clone(),
            }),
            model(),
        )
        .with_limits(AgentLimits {
            max_request_bytes: 4_096,
            ..AgentLimits::default()
        });
        let live = Arc::new(Mutex::new(crate::LiveTranscript::default()));
        let observed_live = live.clone();
        agent
            .submit(
                session.clone(),
                "report".into(),
                "test".into(),
                CancellationToken::new(),
                move |event| observed_live.lock().unwrap().observe(&event),
            )
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("mutation.txt")).unwrap(),
            "effect observed"
        );
        let requests = scripts.requests();
        let Content::ToolResult(model_result) = &requests[1].messages[2].content[0] else {
            panic!("missing projected result")
        };
        assert_eq!(model_result.is_error, output.is_error);
        assert!(model_result.images.is_empty());
        assert_eq!(
            model_result.result["output_withheld"],
            serde_json::to_value(output.model_projection(agent.limits, None).unwrap()).unwrap()
        );
        assert!(model_result.result.get("notice").is_some());
        assert!(model_result.result.get("error").is_none());
        let view = session.view().unwrap();
        let (result_entry, observed) = view
            .entries
            .iter()
            .enumerate()
            .find_map(|(index, entry)| match entry {
                crate::SessionEntry::ToolResult { result, .. } => Some((index as u64 + 1, result)),
                _ => None,
            })
            .unwrap();
        assert!(
            model_result.result["notice"]
                .as_str()
                .unwrap()
                .contains(&format!("Committed Session entry {result_entry}")),
            "withheld notice lacks its stable entry locator: {}",
            model_result.result
        );
        let crate::ToolOutcome::Observed {
            output: observed, ..
        } = &observed.outcome
        else {
            panic!("missing observed host output")
        };
        assert_eq!(
            observed.value, output.value,
            "model rejection replaced the observed result"
        );
        assert_eq!(observed.images, output.images);
        assert_eq!(observed.is_error, output.is_error);
        let saved = crate::TranscriptProjection::from_session(&view);
        let activity = saved
            .items
            .iter()
            .find_map(|item| match item {
                crate::TranscriptItem::ActivityGroup(group) => group.activities.first(),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            activity.state,
            if output.is_error {
                crate::ActivityState::Failed
            } else {
                crate::ActivityState::Completed
            }
        );
        assert_eq!(activity.result.as_ref().unwrap().value, output.value);
        assert!(
            activity
                .result
                .as_ref()
                .unwrap()
                .projection
                .as_ref()
                .and_then(crate::ToolResultProjection::notice)
                .is_some()
        );
        assert_eq!(live.lock().unwrap().projection(), &saved);
        assert!(
            matches!(&view.display_messages()[2].content[0], Content::ToolResult(raw) if raw.result == output.value && raw.images == output.images)
        );
        drop(session);
        let reopened = Arc::new(Session::open(&path).unwrap());
        assert_eq!(
            crate::TranscriptProjection::from_session(&reopened.view().unwrap()),
            saved
        );
        assert_eq!(
            reopened.context_messages_for(&model()).unwrap(),
            requests[1]
                .messages
                .iter()
                .cloned()
                .chain([Message {
                    role: Role::Assistant,
                    content: vec![Content::Text("done".into())],
                    provider_replay: None
                }])
                .collect::<Vec<_>>()
        );
        let context = reopened.context_messages_for(&model()).unwrap();
        let other_model = ModelRef {
            model: "other".into(),
            ..model()
        };
        assert_eq!(
            reopened.context_messages_for(&other_model).unwrap(),
            context
        );
        for copy in [
            reopened.clone_to(root.join("clone.sqlite")).unwrap(),
            reopened
                .fork_to(root.join("fork.sqlite"), ForkPoint::AfterTurn(1))
                .unwrap(),
        ] {
            assert_eq!(copy.context_messages_for(&model()).unwrap(), context);
            assert_eq!(
                crate::TranscriptProjection::from_session(&copy.view().unwrap()),
                saved
            );
        }
        assert!(
            agent
                .compact(None, reopened.clone(), CancellationToken::new(), |_| {})
                .await
                .unwrap()
        );
        let summary_request = &scripts.requests()[2];
        let summary_result = summary_request.messages[0]
            .content
            .iter()
            .find_map(|part| {
                let Content::Text(text) = part else {
                    return None;
                };
                let record: serde_json::Value =
                    serde_json::from_str(text.strip_prefix("Historical record:\n")?).unwrap();
                (record["role"] == "Tool").then(|| record["content"][0]["ToolResult"].clone())
            })
            .unwrap();
        assert_eq!(summary_result["is_error"], output.is_error);
        assert_eq!(summary_result["result"]["Full"], model_result.result);
        let summary_request = serde_json::to_string(summary_request).unwrap();
        if let Some(report) = output.value["report"].as_str() {
            assert!(!summary_request.contains(report));
        }
        for image in &output.images {
            assert!(!summary_request.contains(image.data()));
        }
        assert_eq!(
            crate::TranscriptProjection::from_session(&reopened.view().unwrap()),
            saved
        );
        drop(reopened);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test]
async fn tool_images_are_committed_replayed_and_rejected_on_a_text_only_route() {
    struct ImageTool;
    impl ToolSource for ImageTool {
        fn registrations(self: Arc<Self>) -> Vec<ToolRegistration> {
            let definitions = {
                vec![ToolDefinition::external(ToolSpec {
                    name: "picture".into(),
                    description: "picture".into(),
                    input_schema: serde_json::json!({"type":"object"}),
                })]
            };
            definitions
                .into_iter()
                .map(|definition| ToolRegistration::new(definition, self.clone()))
                .collect()
        }
    }

    impl ToolExecutor for ImageTool {
        fn execute<'a>(
            &'a self,
            _invocation: crate::ToolInvocation<'a>,
        ) -> BoxFuture<'a, ToolOutput> {
            Box::pin(async {
                ToolOutput {
                    artifacts: Vec::new(),
                    value: serde_json::json!({"path":"picture.png"}),
                    images: vec![tiny_image()],
                    is_error: false,
                }
            })
        }
    }
    let root = std::env::temp_dir().join(format!("ion-tool-image-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    let path = root.join("session.sqlite");
    let session = Arc::new(Session::create(&path, Some(&root)).unwrap());
    let call = || {
        response(vec![Content::ToolCall(ToolCall {
            id: "picture-call".into(),
            name: "picture".into(),
            arguments: serde_json::json!({}),
            raw_arguments: None,
        })])
    };
    let scripts = Arc::new(ScriptedModelService::new([
        call(),
        response(vec![Content::Text("saw it".into())]),
    ]));
    let agent =
        Agent::new(scripts.clone(), Arc::new(ImageTool), model()).with_limits(AgentLimits {
            image_input: true,
            ..AgentLimits::default()
        });
    agent
        .submit(
            session.clone(),
            "inspect".into(),
            "test".into(),
            CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
    assert!(
        matches!(&scripts.requests()[1].messages[2].content[0], Content::ToolResult(result) if result.images.len() == 1)
    );
    drop(session);
    let reopened = Arc::new(Session::open(&path).unwrap());
    assert!(
        matches!(&reopened.view().unwrap().messages[2].content[0], Content::ToolResult(result) if result.images.len() == 1)
    );
    let text_service = Arc::new(ScriptedModelService::new([]));
    let text_agent = Agent::new(text_service.clone(), Arc::new(ImageTool), model());
    // Admission checks only direct image content; nested tool images are still
    // rejected by request preparation before any model call.
    assert!(
        text_agent
            .validate_context(&reopened, &CancellationToken::new())
            .is_ok()
    );
    let error = text_agent
        .submit(
            reopened.clone(),
            "continue".into(),
            "test".into(),
            CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap_err();
    assert!(matches!(error, AgentError::ImagesUnsupported));
    assert!(text_service.requests().is_empty());
    drop(reopened);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn long_coding_turn_is_not_stopped_by_an_arbitrary_step_count() {
    let root = std::env::temp_dir().join(format!("ion-long-turn-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("file.txt"), "content").unwrap();
    let session = Arc::new(Session::create(root.join("session.sqlite"), Some(&root)).unwrap());
    let mut scripts = (0..81)
        .map(|index| {
            response(vec![Content::ToolCall(ToolCall {
                id: format!("read-{index}"),
                name: "read".into(),
                arguments: serde_json::json!({"path":"file.txt"}),
                raw_arguments: None,
            })])
        })
        .collect::<Vec<_>>();
    scripts.push(response(vec![Content::Text("done".into())]));
    let service = Arc::new(ScriptedModelService::new(scripts));
    let agent = Agent::new(service.clone(), Arc::new(TestTools::new(&root)), model());
    let answer = agent
        .submit(
            session.clone(),
            "inspect the file repeatedly".into(),
            "test".into(),
            CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
    assert_eq!(answer, "done");
    assert_eq!(service.requests().len(), 82);
    assert!(session.view().unwrap().unfinished.is_none());
    drop(session);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn fast_model_steps_leave_room_for_cancellation() {
    let root = std::env::temp_dir().join(format!("ion-fast-turn-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("file.txt"), "content").unwrap();
    let session = Arc::new(Session::create(root.join("session.sqlite"), Some(&root)).unwrap());
    let scripts = (0..100)
        .map(|index| {
            response(vec![Content::ToolCall(ToolCall {
                id: format!("read-{index}"),
                name: "read".into(),
                arguments: serde_json::json!({"path":"file.txt"}),
                raw_arguments: None,
            })])
        })
        .collect::<Vec<_>>();
    let service = Arc::new(ScriptedModelService::new(scripts));
    let agent = Agent::new(service.clone(), Arc::new(TestTools::new(&root)), model());
    let stop = CancellationToken::new();
    let mut trigger = Some(stop.clone());
    let result = agent
        .submit(
            session.clone(),
            "inspect the file".into(),
            "test".into(),
            stop,
            move |event| {
                if matches!(event, AgentEvent::ToolFinished { .. })
                    && let Some(trigger) = trigger.take()
                {
                    tokio::spawn(async move { trigger.cancel() });
                }
            },
        )
        .await;
    assert!(matches!(result, Err(AgentError::Cancelled)));
    assert!(service.requests().len() < 100);
    drop(session);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn empty_completed_responses_fail_without_poisoning_resume() {
    let root = std::env::temp_dir().join(format!("ion-empty-response-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    let path = root.join("session.sqlite");
    let session = Arc::new(Session::create(&path, Some(&root)).unwrap());
    let service = Arc::new(ScriptedModelService::new([
        response(Vec::new()),
        response(vec![Content::Text(" \n".into())]),
        response(vec![Content::Text("working again".into())]),
    ]));
    let agent = Agent::new(service, Arc::new(TestTools::new(&root)), model());
    for prompt in ["empty", "blank"] {
        let error = agent
            .submit(
                session.clone(),
                prompt.into(),
                "test".into(),
                CancellationToken::new(),
                |_| {},
            )
            .await
            .unwrap_err();
        assert!(matches!(error, AgentError::IncompleteModelResponse));
    }
    assert!(
        !session
            .view()
            .unwrap()
            .messages
            .iter()
            .any(|message| message.role == Role::Assistant)
    );
    drop(session);
    let reopened = Arc::new(Session::open(&path).unwrap());
    assert_eq!(
        agent
            .submit(
                reopened.clone(),
                "continue".into(),
                "test".into(),
                CancellationToken::new(),
                |_| {},
            )
            .await
            .unwrap(),
        "working again"
    );
    drop(reopened);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn truncated_tool_call_is_rejected_and_reissued_without_effect() {
    let root = std::env::temp_dir().join(format!("ion-truncated-call-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    let path = root.join("session.sqlite");
    let session = Arc::new(Session::create(&path, Some(&root)).unwrap());
    let scripts = Arc::new(ScriptedModelService::new([
        Script::Stream(vec![ModelStreamEvent::Completed(ModelResponse {
            message: Message {
                role: Role::Assistant,
                content: vec![
                    Content::ToolCall(ToolCall {
                        id: "partial".into(),
                        name: "write".into(),
                        arguments: serde_json::json!({"path":"should-not-exist","content":"wrong"}),
                        raw_arguments: None,
                    }),
                    Content::ToolCall(ToolCall {
                        id: "partial-2".into(),
                        name: "exec".into(),
                        arguments: serde_json::json!({"command":"touch should-not-exist-2"}),
                        raw_arguments: None,
                    }),
                ],
                provider_replay: None,
            },
            usage: Usage::known(10, 20),
            termination: ResponseTermination::Incomplete(IncompleteReason::MaxOutputTokens),
            returned_model: None,
        })]),
        response(vec![Content::ToolCall(ToolCall {
            id: "complete".into(),
            name: "write".into(),
            arguments: serde_json::json!({"path":"created.txt","content":"right"}),
            raw_arguments: None,
        })]),
        response(vec![Content::Text("done".into())]),
    ]));
    let agent = Agent::new(scripts.clone(), Arc::new(TestTools::new(&root)), model());
    let rejected = Arc::new(Mutex::new(Vec::new()));
    let observed_rejected = rejected.clone();
    assert_eq!(
        agent
            .submit(
                session.clone(),
                "write the file".into(),
                "test".into(),
                CancellationToken::new(),
                move |event| {
                    if let AgentEvent::ToolFinished {
                        call_id,
                        outcome: crate::ToolOutcome::NotDispatched { .. },
                        ..
                    } = event
                    {
                        observed_rejected.lock().unwrap().push(call_id);
                    }
                },
            )
            .await
            .unwrap(),
        "done"
    );
    assert_eq!(*rejected.lock().unwrap(), ["partial", "partial-2"]);
    assert!(!root.join("should-not-exist").exists());
    assert!(!root.join("should-not-exist-2").exists());
    assert_eq!(
        std::fs::read_to_string(root.join("created.txt")).unwrap(),
        "right"
    );
    assert_eq!(
        scripts
            .requests()
            .iter()
            .map(|request| request.route.reason)
            .collect::<Vec<_>>(),
        [
            ModelRouteReason::UserRequest,
            ModelRouteReason::ToolContinuation,
            ModelRouteReason::ToolContinuation
        ],
        "reissuing rejected calls is a tool-result continuation, not a new user request",
    );
    assert!(matches!(
        &scripts.requests()[1].messages[1].content[0],
        Content::ToolCall(call) if call.id == "partial"
    ));
    assert!(matches!(
        &scripts.requests()[1].messages[2].content[0],
        Content::ToolResult(result) if result.is_error && result.call_id == "partial"
    ));
    assert!(matches!(
        &scripts.requests()[1].messages[3].content[0],
        Content::ToolResult(result) if result.is_error && result.call_id == "partial-2"
    ));
    assert!(session.view().unwrap().entries.iter().any(|entry| matches!(
        entry,
        crate::session::SessionEntry::Assistant {
            termination: ResponseTermination::Incomplete(IncompleteReason::MaxOutputTokens),
            ..
        }
    )));
    drop(session);
    let reopened = Arc::new(Session::open(&path).unwrap());
    assert!(reopened.view().unwrap().unfinished.is_none());
    drop(reopened);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn completion_modes_preserve_natural_requests_and_typed_idle_turns() {
    use crate::{
        CompletionDelivery as Mode, CompletionInbox, CompletionNotice, CompletionStatus,
        SessionEntry,
    };
    for mode in [Mode::Inbox, Mode::Continue, Mode::Wake] {
        let root = std::env::temp_dir().join(format!("ion-notice-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir(&root).unwrap();
        let session = Arc::new(Session::create(root.join("session.sqlite"), Some(&root)).unwrap());
        let first = ModelResponse {
            message: Message {
                role: Role::Assistant,
                content: vec![Content::Text("first".into())],
                provider_replay: None,
            },
            usage: Usage::unknown(),
            termination: ResponseTermination::Completed,
            returned_model: None,
        };
        let scripts = Arc::new(ScriptedModelService::new([
            Script::Stream(vec![
                ModelStreamEvent::TextDelta {
                    block: 0,
                    text: "first".into(),
                },
                ModelStreamEvent::Completed(first),
            ]),
            response(vec![Content::Text("handled".into())]),
        ]));
        let agent = Agent::new(scripts.clone(), Arc::new(TestTools::new(&root)), model());
        let completions = CompletionInbox::new(session.id());
        let permit = Arc::new(completions.reserve(0, Some(1), mode).unwrap());
        let receipt = permit.receipt();
        let notice = CompletionNotice::Subagent {
            source_session: uuid::Uuid::now_v7(),
            run: uuid::Uuid::now_v7(),
            child_session: uuid::Uuid::now_v7(),
        };
        let inbox = Arc::new(
            SteeringInbox::<()>::new(agent.limits(), crate::InputBudget::default())
                .with_completions(completions.clone()),
        );
        let offer = permit.clone();
        let data = notice.clone();
        let answer = agent
            .submit_with_steering(
                session.clone(),
                "original".into(),
                "test".into(),
                CancellationToken::new(),
                inbox.clone(),
                move |event| {
                    if matches!(event, AgentEvent::TextDelta { .. }) {
                        offer.offer(data.clone());
                    }
                },
            )
            .await
            .unwrap();
        if mode == Mode::Inbox {
            assert_eq!(answer, "first");
            assert_eq!(
                scripts.requests().len(),
                1,
                "inbox must not extend the Turn"
            );
            assert_eq!(receipt.snapshot(), CompletionStatus::Queued);
            agent
                .submit_with_steering(
                    session.clone(),
                    "natural follow-up".into(),
                    "test".into(),
                    CancellationToken::new(),
                    inbox,
                    |_| {},
                )
                .await
                .unwrap();
            assert_eq!(receipt.snapshot(), CompletionStatus::Offered { turn: 2 });
        } else {
            assert_eq!(answer, "handled");
            assert_eq!(receipt.snapshot(), CompletionStatus::Offered { turn: 1 });
        }
        assert_eq!(scripts.requests().len(), 2);
        let requests = scripts.requests();
        assert!(
            requests[1].messages.iter().any(|message| *message
                == crate::completion::notice_message(std::slice::from_ref(&notice)))
        );
        let view = session.view().unwrap();
        assert!(view.entries.iter().any(|entry| matches!(entry, SessionEntry::Completion { notices, .. } if notices == &vec![notice.clone()])));
        drop(session);
        std::fs::remove_dir_all(root).unwrap();
    }

    let root = std::env::temp_dir().join(format!("ion-idle-notice-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    let path = root.join("session.sqlite");
    let session = Arc::new(Session::create(&path, Some(&root)).unwrap());
    let scripts = Arc::new(ScriptedModelService::new([
        response(vec![Content::Text("root done".into())]),
        response(vec![Content::Text("wake done".into())]),
    ]));
    let agent = Agent::new(scripts.clone(), Arc::new(TestTools::new(&root)), model());
    agent
        .submit(
            session.clone(),
            "original".into(),
            "test".into(),
            CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
    let completions = CompletionInbox::new(session.id());
    let permit = completions.reserve(1, Some(1), Mode::Wake).unwrap();
    permit.offer(CompletionNotice::Subagent {
        source_session: uuid::Uuid::now_v7(),
        run: uuid::Uuid::now_v7(),
        child_session: uuid::Uuid::now_v7(),
    });
    let inbox = Arc::new(
        SteeringInbox::<()>::new(agent.limits(), crate::InputBudget::default())
            .with_completions(completions),
    );
    let events = Arc::new(Mutex::new(Vec::new()));
    let observed = events.clone();
    let CompletionSubmission { turn, operation } = agent
        .submit_completions(
            session.clone(),
            "test".into(),
            CancellationToken::new(),
            inbox,
            move |event| observed.lock().unwrap().push(event),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(turn, 2);
    assert_eq!(operation.await.unwrap(), "wake done");
    let events = events.lock().unwrap();
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::TurnAccepted { .. }))
    );
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::CompletionCommitted { new_turn: true, .. }
    )));
    let view = session.view().unwrap();
    assert!(view.entries.iter().any(|entry| matches!(entry, SessionEntry::Assistant { turn: 2, execution, .. } if execution.route.reason == ModelRouteReason::DelegationCompletion)));
    let automated = view.entries.iter().position(|entry| matches!(entry, SessionEntry::TurnStarted { completion, .. } if !completion.is_empty())).unwrap() as u64 + 1;
    assert!(events.iter().any(|event| matches!(event, AgentEvent::CompletionCommitted { entry, new_turn: true, .. } if *entry == automated)));
    let mut live = crate::LiveTranscript::default();
    for event in events.iter() {
        live.observe(event);
    }
    let canonical = crate::TranscriptProjection::from_session(&view);
    let automated_items = canonical
        .items
        .into_iter()
        .filter(|item| item.source().unwrap().entry >= automated)
        .collect::<Vec<_>>();
    assert_eq!(live.projection().items, automated_items);
    assert_eq!(
        live.projection().sealed_prefix(),
        live.projection().items.len()
    );
    let mut automated_restore = None;
    session
        .visit_context_points(Some(automated), |_, point| {
            automated_restore = Some(point.restore_input);
        })
        .unwrap();
    assert_eq!(automated_restore, Some(false));
    assert!(
        crate::TranscriptProjection::from_session(&view)
            .items
            .iter()
            .any(|item| matches!(item, crate::TranscriptItem::Readiness { turn: 2, .. }))
    );
    drop(session);
    let reopened = Session::open(&path).unwrap();
    assert!(reopened.view().unwrap().unfinished.is_none());
    drop(reopened);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn rejected_steering_stays_available_to_the_host() {
    let root = std::env::temp_dir().join(format!("ion-steering-fault-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    let path = root.join("session.sqlite");
    let session = Arc::new(Session::create(&path, Some(&root)).unwrap());
    let scripts = Arc::new(ScriptedModelService::new([response(vec![Content::Text(
        "done".into(),
    )])]));
    let agent =
        Agent::new(scripts, Arc::new(TestTools::new(&root)), model()).with_limits(AgentLimits {
            max_request_bytes: 80 * 1024 * 1024,
            ..AgentLimits::default()
        });
    let steering = Arc::new(SteeringInbox::new(
        agent.limits(),
        crate::InputBudget::new(128 * 1024 * 1024),
    ));
    let prompt = "\0".repeat(11 * 1024 * 1024);
    steering.push(prompt.clone()).unwrap();
    let result = agent
        .submit_with_steering(
            session.clone(),
            "start".into(),
            "test".into(),
            CancellationToken::new(),
            steering.clone(),
            |_| {},
        )
        .await;
    assert!(matches!(result, Err(AgentError::Session(_))));
    assert_eq!(
        steering
            .take_uncommitted()
            .into_iter()
            .map(crate::PreparedInput::into_message)
            .collect::<Vec<_>>(),
        vec![user_text(prompt)]
    );
    drop(session);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn assistant_and_steering_commit_together_or_remain_unpublished() {
    let root = std::env::temp_dir().join(format!("ion-steering-batch-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    let path = root.join("session.sqlite");
    let session = Arc::new(Session::create(&path, Some(&root)).unwrap());
    let scripts = Arc::new(ScriptedModelService::new([Script::Stream(vec![
        ModelStreamEvent::TextDelta {
            block: 0,
            text: "done".into(),
        },
        ModelStreamEvent::Completed(ModelResponse {
            message: Message {
                role: Role::Assistant,
                content: vec![Content::Text("done".into())],
                provider_replay: None,
            },
            usage: Usage::unknown(),
            termination: ResponseTermination::Completed,
            returned_model: Some("test".into()),
        }),
    ])]));
    let agent =
        Agent::new(scripts, Arc::new(TestTools::new(&root)), model()).with_limits(AgentLimits {
            max_request_bytes: 80 * 1024 * 1024,
            ..AgentLimits::default()
        });
    let steering = Arc::new(SteeringInbox::new(
        agent.limits(),
        crate::InputBudget::new(128 * 1024 * 1024),
    ));
    let prompt = "\0".repeat(11 * 1024 * 1024);
    let published = Arc::new(Mutex::new(0));
    let observed_published = published.clone();
    let observed_steering = steering.clone();
    let observed_prompt = prompt.clone();
    let result = agent
        .submit_with_steering(
            session.clone(),
            "start".into(),
            "test".into(),
            CancellationToken::new(),
            steering.clone(),
            move |event| {
                if matches!(
                    &event,
                    AgentEvent::AssistantCommitted { .. } | AgentEvent::SteeringCommitted { .. }
                ) {
                    *observed_published.lock().unwrap() += 1;
                }
                if matches!(event, AgentEvent::TextDelta { .. }) {
                    observed_steering.push(observed_prompt.clone()).unwrap();
                }
            },
        )
        .await;
    assert!(matches!(result, Err(AgentError::Session(_))));
    assert_eq!(
        steering
            .take_uncommitted()
            .into_iter()
            .map(crate::PreparedInput::into_message)
            .collect::<Vec<_>>(),
        vec![user_text(prompt)]
    );
    assert_eq!(
        *published.lock().unwrap(),
        0,
        "failed commit cannot publish authoritative facts"
    );
    let entries = session.view().unwrap().entries;
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(
                entry,
                crate::session::SessionEntry::TurnStarted { .. }
                    | crate::session::SessionEntry::ModelContextChanged { .. }
            ))
            .count(),
        2
    );
    assert!(!entries.iter().any(|entry| matches!(
        entry,
        crate::session::SessionEntry::Assistant { .. }
            | crate::session::SessionEntry::Steering { .. }
    )));
    drop(session);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn transient_retry_keeps_its_request_frozen_while_steering_waits() {
    let root = std::env::temp_dir().join(format!("ion-retry-intake-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    let session = Arc::new(Session::create(root.join("session.sqlite"), Some(&root)).unwrap());
    let scripts = Arc::new(ScriptedModelService::new([
        Script::OpenError(ProviderError {
            kind: ProviderErrorKind::Overloaded,
            message: "busy".into(),
            retry_after_ms: Some(0),
        }),
        response(vec![Content::Text("first".into())]),
        response(vec![Content::Text("second".into())]),
    ]));
    let agent = Agent::new(scripts.clone(), Arc::new(TestTools::new(&root)), model());
    let steering = Arc::new(SteeringInbox::new(
        agent.limits(),
        crate::InputBudget::default(),
    ));
    let intake = steering.clone();
    let answer = agent
        .submit_with_steering(
            session.clone(),
            "start".into(),
            "test".into(),
            CancellationToken::new(),
            steering.clone(),
            move |event| {
                if matches!(event, AgentEvent::ProviderRetry { .. }) {
                    intake.push("later guidance".into()).unwrap();
                }
            },
        )
        .await
        .unwrap();
    assert_eq!(answer, "second");
    let requests = scripts.requests();
    assert_eq!(requests.len(), 3);
    let mut retry = requests[0].clone();
    retry.route.reason = ModelRouteReason::Retry;
    assert_eq!(requests[1], retry);
    assert_eq!(requests[2].route.reason, ModelRouteReason::Steering);
    assert!(
        matches!(requests[2].messages.last(), Some(Message { role: Role::User, content, .. })
        if content == &[Content::Text("later guidance".into())])
    );
    assert!(steering.take_uncommitted().is_empty());
    assert_eq!(
        session.view().unwrap().last_end,
        Some((1, TurnEndReason::Completed))
    );
    drop(session);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn final_text_and_queued_steering_continue_the_same_turn() {
    let root = std::env::temp_dir().join(format!("ion-steering-final-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    let path = root.join("session.sqlite");
    let session = Arc::new(Session::create(&path, Some(&root)).unwrap());
    let first = ModelResponse {
        message: Message {
            role: Role::Assistant,
            content: vec![Content::Text("first".into())],
            provider_replay: None,
        },
        usage: Usage::unknown(),
        termination: ResponseTermination::Completed,
        returned_model: Some("test".into()),
    };
    let scripts = Arc::new(ScriptedModelService::new([
        Script::Stream(vec![
            ModelStreamEvent::TextDelta {
                block: 0,
                text: "first".into(),
            },
            ModelStreamEvent::Completed(first),
        ]),
        response(vec![Content::Text("second".into())]),
    ]));
    let agent = Agent::new(scripts.clone(), Arc::new(TestTools::new(&root)), model());
    let steering = Arc::new(SteeringInbox::new(
        agent.limits(),
        crate::InputBudget::default(),
    ));
    let observed_steering = steering.clone();
    let answer = agent
        .submit_with_steering(
            session.clone(),
            "start".into(),
            "test".into(),
            CancellationToken::new(),
            steering.clone(),
            move |event| {
                if matches!(event, AgentEvent::TextDelta { text, .. } if text == "first") {
                    observed_steering.push("also answer this".into()).unwrap();
                }
            },
        )
        .await
        .unwrap();
    assert_eq!(answer, "second");
    assert!(steering.take_uncommitted().is_empty());
    assert_eq!(scripts.requests().len(), 2);
    let entries = session.view().unwrap().entries;
    let kinds = entries
        .iter()
        .map(|entry| match entry {
            crate::session::SessionEntry::TurnStarted { .. } => "turn_started",
            crate::session::SessionEntry::ModelContextChanged { .. } => "model_context",
            crate::session::SessionEntry::Assistant { .. } => "assistant",
            crate::session::SessionEntry::Steering { .. } => "steering",
            crate::session::SessionEntry::TurnEnded { .. } => "turn_ended",
            _ => "other",
        })
        .collect::<Vec<_>>();
    assert_eq!(
        kinds,
        [
            "turn_started",
            "model_context",
            "assistant",
            "steering",
            "assistant",
            "turn_ended"
        ]
    );
    drop(session);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn committed_sources_cover_reused_calls_and_atomic_steering_readiness() {
    use crate::{
        CompletionDelivery, CompletionInbox, CompletionNotice, LiveTranscript, SessionEntry,
        TranscriptActivityIdentity, TranscriptItem, TranscriptProjection, TranscriptSource,
    };
    let root = std::env::temp_dir().join(format!(
        "ion-transcript-coordinates-{}",
        uuid::Uuid::now_v7()
    ));
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("input"), "observed").unwrap();
    let path = root.join("session.sqlite");
    let session = Arc::new(Session::create(&path, Some(&root)).unwrap());
    let call = || {
        Content::ToolCall(ToolCall {
            id: "reused".into(),
            name: "read".into(),
            arguments: serde_json::json!({"path":"input"}),
            raw_arguments: None,
        })
    };
    let scripts = Arc::new(ScriptedModelService::new([
        response(vec![
            Content::Thinking(String::new()),
            Content::Text("  ".into()),
            call(),
        ]),
        response(vec![call()]),
        Script::Stream(vec![
            ModelStreamEvent::TextDelta {
                block: 0,
                text: "first answer".into(),
            },
            ModelStreamEvent::Completed(ModelResponse {
                message: Message {
                    role: Role::Assistant,
                    content: vec![Content::Text("first answer".into())],
                    provider_replay: None,
                },
                usage: Usage::unknown(),
                termination: ResponseTermination::Completed,
                returned_model: None,
            }),
        ]),
        response(vec![Content::Text("answer to first steer".into())]),
        response(vec![Content::Text("done".into())]),
    ]));
    let agent = Agent::new(scripts, Arc::new(TestTools::new(&root)), model());
    let completions = CompletionInbox::new(session.id());
    let permit = completions
        .reserve(0, Some(1), CompletionDelivery::Continue)
        .unwrap();
    let notice = CompletionNotice::Subagent {
        source_session: uuid::Uuid::now_v7(),
        run: uuid::Uuid::now_v7(),
        child_session: uuid::Uuid::now_v7(),
    };
    let inbox = Arc::new(
        SteeringInbox::new(agent.limits(), crate::InputBudget::default())
            .with_completions(completions),
    );
    let intake = inbox.clone();
    let live = Arc::new(Mutex::new(LiveTranscript::default()));
    let observed = live.clone();
    let events = Arc::new(Mutex::new(Vec::new()));
    let published = events.clone();
    agent
        .submit_message_with_steering(
            session.clone(),
            Message {
                role: Role::User,
                content: vec![
                    Content::Text(String::new()),
                    Content::Text("inspect".into()),
                ],
                provider_replay: None,
            },
            "test".into(),
            CancellationToken::new(),
            inbox,
            move |event| {
                if matches!(&event, AgentEvent::TextDelta { text, .. } if text == "first answer") {
                    intake.push("first steering".into()).unwrap();
                    intake.push("second steering".into()).unwrap();
                    permit.offer(notice.clone());
                }
                observed.lock().unwrap().observe(&event);
                published.lock().unwrap().push(event);
            },
        )
        .await
        .unwrap();
    let view = session.view().unwrap();
    for event in events.lock().unwrap().iter() {
        match event {
            AgentEvent::TurnAccepted { entry, input, .. } => assert!(
                matches!(&view.entries[*entry as usize - 1], SessionEntry::TurnStarted { input: stored, .. } if stored == input)
            ),
            AgentEvent::AssistantCommitted { entry, content, .. } => assert!(
                matches!(&view.entries[*entry as usize - 1], SessionEntry::Assistant { message, .. } if message.content == *content)
            ),
            AgentEvent::SteeringCommitted { entry, input, .. } => assert!(
                matches!(&view.entries[*entry as usize - 1], SessionEntry::Steering { input: stored, .. } if stored == input)
            ),
            AgentEvent::CompletionCommitted {
                entry,
                notices,
                new_turn,
                ..
            } => {
                assert!(!new_turn);
                assert!(
                    matches!(&view.entries[*entry as usize - 1], SessionEntry::Completion { notices: stored, .. } if stored == notices)
                );
            }
            _ => {}
        }
    }
    let projection = TranscriptProjection::from_session(&view);
    assert_eq!(live.lock().unwrap().projection(), &projection);
    assert_eq!(projection.sealed_prefix(), projection.items.len());
    assert_eq!(
        projection.items[0].source(),
        Some(TranscriptSource { entry: 1, part: 1 })
    );
    let TranscriptItem::ActivityGroup(group) = &projection.items[1] else {
        panic!()
    };
    let assistant_entries = view
        .entries
        .iter()
        .enumerate()
        .filter_map(|(index, fact)| {
            matches!(fact, SessionEntry::Assistant { .. }).then_some(index as u64 + 1)
        })
        .collect::<Vec<_>>();
    assert_eq!(
        group.source,
        TranscriptSource {
            entry: assistant_entries[0],
            part: 2
        }
    );
    assert_eq!(group.activities.len(), 2);
    for (activity, entry) in group.activities.iter().zip(&assistant_entries) {
        assert_eq!(
            activity.identity,
            TranscriptActivityIdentity::Tool(crate::ToolOccurrence {
                assistant_entry: *entry,
                ordinal: 0
            })
        );
    }
    let answer_entry = assistant_entries[2];
    assert_eq!(
        projection.items[2].source(),
        Some(TranscriptSource {
            entry: answer_entry,
            part: 0
        })
    );
    for (offset, item) in projection.items[3..5].iter().enumerate() {
        assert_eq!(
            item.source(),
            Some(TranscriptSource {
                entry: answer_entry + offset as u64 + 1,
                part: 0
            })
        );
    }
    assert!(matches!(
        &projection.items[4],
        TranscriptItem::Readiness { .. }
    ));
    assert!(matches!(&projection.items[6], TranscriptItem::User(steer)
        if steer.steering && steer.source.is_some_and(|source| source.entry == assistant_entries[3] + 1)));
    drop(session);
    let reopened = Session::open(&path).unwrap();
    assert_eq!(
        TranscriptProjection::from_session(&reopened.view().unwrap()),
        projection
    );
    drop(reopened);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn committed_acceptance_establishes_the_typed_live_root() {
    let root = std::env::temp_dir().join(format!("ion-live-root-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    let session = Arc::new(Session::create(root.join("session.sqlite"), Some(&root)).unwrap());
    let scripts = Arc::new(ScriptedModelService::new([response(vec![Content::Text(
        "seen".into(),
    )])]));
    let agent =
        Agent::new(scripts, Arc::new(TestTools::new(&root)), model()).with_limits(AgentLimits {
            image_input: true,
            ..AgentLimits::default()
        });
    let live = Arc::new(Mutex::new(crate::LiveTranscript::default()));
    let observed = live.clone();
    let committed = session.clone();
    agent
        .submit_message(
            session.clone(),
            Message {
                role: Role::User,
                content: vec![
                    Content::Text("literal\n\t\"quoted path\"".into()),
                    Content::Image(tiny_image()),
                ],
                provider_replay: None,
            },
            "test".into(),
            CancellationToken::new(),
            move |event| {
                if let AgentEvent::TurnAccepted { turn, input, .. } = &event {
                    let view = committed.view().unwrap();
                    assert!(matches!(
                        &view.entries[0],
                        crate::SessionEntry::TurnStarted { turn: stored_turn, input: stored, .. }
                            if stored_turn == turn && stored == input
                    ));
                    assert!(matches!(&input.content[1], Content::Image(_)));
                }
                observed.lock().unwrap().observe(&event);
            },
        )
        .await
        .unwrap();
    assert_eq!(
        live.lock().unwrap().projection(),
        &crate::TranscriptProjection::from_session(&session.view().unwrap()),
    );
    drop(session);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn committed_transcript_survives_steering_and_response_restart() {
    use crate::{LiveTranscript, SessionEntry, TranscriptItem, TranscriptProjection};

    let root =
        std::env::temp_dir().join(format!("ion-transcript-restart-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    let path = root.join("session.sqlite");
    let session = Arc::new(Session::create(&path, Some(&root)).unwrap());
    let scripts = Arc::new(ScriptedModelService::new([
        response(vec![Content::Text("earlier work".into())]),
        Script::Stream(vec![
            ModelStreamEvent::TextDelta {
                block: 0,
                text: "first".into(),
            },
            ModelStreamEvent::Completed(ModelResponse {
                message: Message {
                    role: Role::Assistant,
                    content: vec![Content::Text("first".into())],
                    provider_replay: None,
                },
                usage: Usage::unknown(),
                termination: ResponseTermination::Completed,
                returned_model: None,
            }),
        ]),
        Script::Stream(vec![
            ModelStreamEvent::TextDelta {
                block: 0,
                text: "discard this attempt".into(),
            },
            ModelStreamEvent::Completed(ModelResponse {
                message: Message {
                    role: Role::Assistant,
                    content: vec![Content::Text("discard this attempt".into())],
                    provider_replay: None,
                },
                usage: Usage::known(100, 10),
                termination: ResponseTermination::Incomplete(IncompleteReason::MaxOutputTokens),
                returned_model: None,
            }),
        ]),
        response(vec![Content::Text("Earlier work summarized.".into())]),
        response(vec![Content::Text("second".into())]),
    ]));
    let agent = Agent::new(scripts.clone(), Arc::new(TestTools::new(&root)), model());
    agent
        .submit(
            session.clone(),
            "earlier".into(),
            "test".into(),
            CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();

    let live = Arc::new(Mutex::new(LiveTranscript::default()));
    let steering = Arc::new(SteeringInbox::new(
        agent.limits(),
        crate::InputBudget::default(),
    ));
    steering
        .push("queued before the first step".into())
        .unwrap();
    let restarted = Arc::new(Mutex::new(false));
    let observed_restarted = restarted.clone();
    let observed_live = live.clone();
    let observed_steering = steering.clone();
    let observed_session = session.clone();
    let answer = agent
        .submit_with_steering(
            session.clone(),
            "start".into(),
            "test".into(),
            CancellationToken::new(),
            steering.clone(),
            move |event| {
                if matches!(&event, AgentEvent::TextDelta { text, .. } if text == "first") {
                    observed_steering
                        .push("after the first answer".into())
                        .unwrap();
                }
                let restart = matches!(&event, AgentEvent::ResponseRestarted);
                let mut live = observed_live.lock().unwrap();
                live.observe(&event);
                if restart {
                    *observed_restarted.lock().unwrap() = true;
                    let view = observed_session.view().unwrap();
                    let Some(crate::UnfinishedWork::Turn { turn, .. }) = view.unfinished else {
                        panic!("tool must run inside a committed Turn");
                    };
                    let committed = TranscriptProjection::from_session(&view);
                    let prefix = committed
                        .items
                        .into_iter()
                        .filter(|item| match item {
                            TranscriptItem::User(message) | TranscriptItem::Assistant(message) => {
                                message.turn == Some(turn)
                            }
                            TranscriptItem::ActivityGroup(group) => group.turn == turn,
                            TranscriptItem::UserShell(_) | TranscriptItem::Oversized { .. } => {
                                false
                            }
                            TranscriptItem::Readiness {
                                turn: notice_turn, ..
                            }
                            | TranscriptItem::TurnTermination {
                                turn: notice_turn, ..
                            } => *notice_turn == turn,
                        })
                        .collect::<Vec<_>>();
                    assert_eq!(
                        live.projection().items,
                        prefix,
                        "restart must retain committed assistant and steering"
                    );
                }
            },
        )
        .await
        .unwrap();
    assert_eq!(answer, "second");
    assert!(*restarted.lock().unwrap());
    let live = live.lock().unwrap();
    assert!(steering.take_uncommitted().is_empty());
    let requests = scripts.requests();
    assert_eq!(requests.len(), 5);
    assert!(requests[3].tools.is_empty());
    let turn = session
        .view()
        .unwrap()
        .entries
        .iter()
        .rev()
        .find_map(|entry| match entry {
            SessionEntry::TurnStarted { turn, .. } => Some(*turn),
            _ => None,
        })
        .unwrap();
    drop(session);
    let reopened = Arc::new(Session::open(&path).unwrap());
    let durable = TranscriptProjection::from_session(&reopened.view().unwrap());
    let items = durable
        .items
        .into_iter()
        .filter(|item| match item {
            TranscriptItem::User(message) | TranscriptItem::Assistant(message) => {
                message.turn == Some(turn)
            }
            TranscriptItem::ActivityGroup(group) => group.turn == turn,
            TranscriptItem::UserShell(_) | TranscriptItem::Oversized { .. } => false,
            TranscriptItem::Readiness {
                turn: notice_turn, ..
            }
            | TranscriptItem::TurnTermination {
                turn: notice_turn, ..
            } => *notice_turn == turn,
        })
        .collect::<Vec<_>>();
    assert_eq!(live.projection().items, items);
    let visible = live
        .projection()
        .items
        .iter()
        .map(|item| {
            let (role, message) = match item {
                TranscriptItem::User(message) => ("user", message),
                TranscriptItem::Assistant(message) => ("assistant", message),
                _ => panic!("this Turn has only conversation messages"),
            };
            let [crate::TranscriptPart::Text(text)] = message.parts.as_slice() else {
                panic!("expected one text part");
            };
            (role, message.steering, text.as_str())
        })
        .collect::<Vec<_>>();
    assert_eq!(
        visible,
        [
            ("user", false, "start"),
            ("user", true, "queued before the first step"),
            ("assistant", false, "first"),
            ("user", true, "after the first answer"),
            ("assistant", false, "second"),
        ]
    );
    drop(reopened);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn image_steering_is_durable_and_replayed_in_the_next_model_step() {
    let root = std::env::temp_dir().join(format!("ion-image-steering-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    let path = root.join("session.sqlite");
    let session = Arc::new(Session::create(&path, Some(&root)).unwrap());
    let image = tiny_image();
    let first = ModelResponse {
        message: Message {
            role: Role::Assistant,
            content: vec![Content::Text("first".into())],
            provider_replay: None,
        },
        usage: Usage::unknown(),
        termination: ResponseTermination::Completed,
        returned_model: Some("test".into()),
    };
    let scripts = Arc::new(ScriptedModelService::new([
        Script::Stream(vec![
            ModelStreamEvent::TextDelta {
                block: 0,
                text: "first".into(),
            },
            ModelStreamEvent::Completed(first),
        ]),
        response(vec![Content::Text("second".into())]),
    ]));
    let agent = Agent::new(scripts.clone(), Arc::new(TestTools::new(&root)), model()).with_limits(
        AgentLimits {
            image_input: true,
            ..AgentLimits::default()
        },
    );
    let steering = Arc::new(SteeringInbox::new(
        agent.limits(),
        crate::InputBudget::default(),
    ));
    let observed_steering = steering.clone();
    let answer = agent
        .submit_with_steering(
            session.clone(),
            "start".into(),
            "test".into(),
            CancellationToken::new(),
            steering.clone(),
            move |event| {
                if matches!(event, AgentEvent::TextDelta { text, .. } if text == "first") {
                    observed_steering
                        .push_message(
                            Message {
                                role: Role::User,
                                content: vec![
                                    Content::Text("look at this".into()),
                                    Content::Image(image.clone()),
                                ],
                                provider_replay: None,
                            },
                            (),
                        )
                        .unwrap();
                }
            },
        )
        .await
        .unwrap();
    assert_eq!(answer, "second");
    assert!(steering.take_uncommitted().is_empty());
    let requests = scripts.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests[1].messages.iter().any(|message| {
        message
            .content
            .iter()
            .any(|part| matches!(part, Content::Image(_)))
    }));
    let view = session.view().unwrap();
    assert!(view.entries.iter().any(|entry| matches!(entry, crate::session::SessionEntry::Steering { input, .. } if input.content.iter().any(|part| matches!(part, Content::Image(_))))));
    drop(session);
    let reopened = Arc::new(Session::open(&path).unwrap());
    assert!(reopened.context_messages().unwrap().iter().any(|message| {
        message
            .content
            .iter()
            .any(|part| matches!(part, Content::Image(_)))
    }));
    drop(reopened);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn steering_commit_releases_host_metadata_outside_inbox_lock() {
    use std::sync::{
        Weak,
        atomic::{AtomicUsize, Ordering},
    };
    #[derive(serde::Serialize)]
    struct Metadata {
        literal: String,
        #[serde(skip)]
        inbox: Weak<SteeringInbox<Metadata>>,
        #[serde(skip)]
        dropped: Arc<AtomicUsize>,
    }
    impl Drop for Metadata {
        fn drop(&mut self) {
            let inbox = self.inbox.upgrade().unwrap();
            assert!(
                inbox.state.try_lock().is_ok(),
                "metadata dropped under inbox lock"
            );
            self.dropped.fetch_add(1, Ordering::SeqCst);
        }
    }
    let root = std::env::temp_dir().join(format!("ion-steering-metadata-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    for assistant in [false, true] {
        let session =
            Session::create(root.join(format!("{assistant}.sqlite")), Some(&root)).unwrap();
        let (turn, _) = session
            .begin_turn_message(user_text("start".into()), model())
            .unwrap();
        let dropped = Arc::new(AtomicUsize::new(0));
        let inbox = Arc::new(SteeringInbox::new(
            AgentLimits::default(),
            crate::InputBudget::default(),
        ));
        inbox
            .push_message(
                user_text("prepared".into()),
                Metadata {
                    literal: "PRIVATE_LITERAL".into(),
                    inbox: Arc::downgrade(&inbox),
                    dropped: dropped.clone(),
                },
            )
            .unwrap();
        let messages = if assistant {
            inbox
                .record_assistant(
                    &session,
                    turn,
                    crate::session::AssistantRecord {
                        message: Message {
                            role: Role::Assistant,
                            content: vec![Content::Text("answer".into())],
                            provider_replay: None,
                        },
                        tool_activities: vec![],
                        execution: ModelExecution {
                            route: ModelRoute::direct(model(), ModelRouteReason::UserRequest),
                            returned_model: Some("test".into()),
                        },
                        usage: ion_ai::Usage::unknown(),
                    },
                    AgentLimits::default(),
                )
                .unwrap()
                .1
        } else {
            inbox
                .record_pending(&session, turn, AgentLimits::default())
                .unwrap()
        };
        assert_eq!(messages.steering, vec![user_text("prepared".into())]);
        assert!(messages.completions.is_empty());
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
        assert!(inbox.take_uncommitted().is_empty());
        assert!(
            !serde_json::to_string(&session.view().unwrap().messages)
                .unwrap()
                .contains("PRIVATE_LITERAL")
        );
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn context_image_validation_follows_cuts_selected_ancestry_and_reopen() {
    let root = std::env::temp_dir().join(format!("ion-context-images-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    let path = root.join("session.sqlite");
    let session = Session::create(&path, Some(&root)).unwrap();
    let scripts = Arc::new(ScriptedModelService::new([]));
    let agent = Agent::new(scripts.clone(), Arc::new(TestTools::new(&root)), model());
    let stop = CancellationToken::new();
    assert!(agent.validate_context(&session, &stop).is_ok());
    let image_input = Message {
        role: Role::User,
        content: vec![Content::Text("look".into()), Content::Image(tiny_image())],
        provider_replay: None,
    };
    let (turn, _) = session
        .begin_turn_message(image_input.clone(), model())
        .unwrap();
    session
        .record_assistant(
            turn,
            Message {
                role: Role::Assistant,
                content: vec![Content::Text("observed".into())],
                provider_replay: Some(ion_ai::ProviderReplay::new(
                    "test",
                    "fixture",
                    serde_json::json!("opaque".repeat(8_000)),
                )),
            },
            Usage::unknown(),
            false,
        )
        .unwrap();
    let image_head = session.context_position().unwrap().head_entry;
    assert!(matches!(
        agent.validate_context(&session, &stop),
        Err(AgentError::ImagesUnsupported)
    ));
    session
        .record_compaction(
            image_head,
            "observed".into(),
            ModelExecution {
                route: ModelRoute::direct(model(), ModelRouteReason::Auxiliary),
                returned_model: None,
            },
            Usage::unknown(),
        )
        .unwrap();
    let compacted_head = session.context_position().unwrap().head_entry;
    assert!(agent.validate_context(&session, &stop).is_ok());
    drop(session);
    let session = Session::open(&path).unwrap();
    assert!(agent.validate_context(&session, &stop).is_ok());
    let (turn, _) = session.begin_turn_message(image_input, model()).unwrap();
    session
        .record_assistant(
            turn,
            Message {
                role: Role::Assistant,
                content: vec![Content::Text("new observation".into())],
                provider_replay: None,
            },
            Usage::unknown(),
            false,
        )
        .unwrap();
    let suffix_head = session.context_position().unwrap().head_entry;
    assert!(matches!(
        agent.validate_context(&session, &stop),
        Err(AgentError::ImagesUnsupported)
    ));
    session
        .prepare_navigation(session.context_position().unwrap(), 0)
        .unwrap()
        .commit()
        .unwrap();
    let (turn, _) = session
        .begin_turn("text alternative".into(), model())
        .unwrap();
    session
        .record_assistant(
            turn,
            Message {
                role: Role::Assistant,
                content: vec![Content::Text("text answer".into())],
                provider_replay: None,
            },
            Usage::unknown(),
            false,
        )
        .unwrap();
    let alternative_head = session.context_position().unwrap().head_entry;
    for (head, has_images) in [
        (image_head, true),
        (alternative_head, false),
        (compacted_head, false),
        (suffix_head, true),
        (image_head, true),
    ] {
        session
            .prepare_navigation(session.context_position().unwrap(), head)
            .unwrap()
            .commit()
            .unwrap();
        let validation = agent.validate_context(&session, &stop);
        if has_images {
            assert!(matches!(validation, Err(AgentError::ImagesUnsupported)));
        } else {
            validation.unwrap();
        }
        assert_eq!(
            session
                .context_messages()
                .unwrap()
                .iter()
                .any(|message| message
                    .content
                    .iter()
                    .any(|part| matches!(part, Content::Image(_)))),
            has_images
        );
    }
    drop(session);
    let reopened = Session::open(&path).unwrap();
    assert!(matches!(
        agent.validate_context(&reopened, &stop),
        Err(AgentError::ImagesUnsupported)
    ));
    assert!(scripts.requests().is_empty());
    drop(reopened);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn context_image_validation_keeps_pinned_active_inputs_until_a_later_cut() {
    for steering_image in [false, true] {
        let root = std::env::temp_dir().join(format!("ion-pinned-images-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("session.sqlite");
        let session = Session::create(&path, Some(&root)).unwrap();
        let agent = Agent::new(
            Arc::new(ScriptedModelService::new([])),
            Arc::new(TestTools::new(&root)),
            model(),
        );
        let stop = CancellationToken::new();
        let image_input = Message {
            role: Role::User,
            content: vec![Content::Text("look".into()), Content::Image(tiny_image())],
            provider_replay: None,
        };
        let input = if steering_image {
            user_text("start".into())
        } else {
            image_input.clone()
        };
        let (turn, _) = session.begin_turn_message(input, model()).unwrap();
        if steering_image {
            session
                .record_steerings(turn, vec![image_input.clone()])
                .unwrap();
        }
        let answer = Message {
            role: Role::Assistant,
            content: vec![Content::Text("checkpoint".into())],
            provider_replay: None,
        };
        session
            .record_assistant(turn, answer.clone(), Usage::unknown(), true)
            .unwrap();
        session
            .record_compaction(
                session.entry_count().unwrap(),
                "checkpoint".into(),
                ModelExecution {
                    route: ModelRoute::direct(model(), ModelRouteReason::Auxiliary),
                    returned_model: None,
                },
                Usage::unknown(),
            )
            .unwrap();
        assert!(session.context_messages().unwrap().contains(&image_input));
        assert!(matches!(
            agent.validate_context(&session, &stop),
            Err(AgentError::ImagesUnsupported)
        ));
        drop(session);
        let session = Session::open(&path).unwrap();
        assert!(session.context_messages().unwrap().contains(&image_input));
        assert!(matches!(
            agent.validate_context(&session, &stop),
            Err(AgentError::ImagesUnsupported)
        ));
        session
            .record_assistant(turn, answer, Usage::unknown(), false)
            .unwrap();
        // Ending the Turn does not retroactively change the previous cut's pins.
        assert!(matches!(
            agent.validate_context(&session, &stop),
            Err(AgentError::ImagesUnsupported)
        ));
        session
            .record_compaction(
                session.entry_count().unwrap(),
                "finished".into(),
                ModelExecution {
                    route: ModelRoute::direct(model(), ModelRouteReason::Auxiliary),
                    returned_model: None,
                },
                Usage::unknown(),
            )
            .unwrap();
        assert!(agent.validate_context(&session, &stop).is_ok());
        drop(session);
        let reopened = Session::open(&path).unwrap();
        assert!(agent.validate_context(&reopened, &stop).is_ok());
        drop(reopened);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn image_steering_cannot_commit_on_a_text_only_route() {
    let root =
        std::env::temp_dir().join(format!("ion-image-steering-route-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    let session = Session::create(root.join("session.sqlite"), Some(&root)).unwrap();
    let (turn, _) = session
        .begin_turn_message(user_text("start".into()), model())
        .unwrap();
    let steering = SteeringInbox::new(
        AgentLimits {
            image_input: true,
            ..AgentLimits::default()
        },
        crate::InputBudget::default(),
    );
    let input = Message {
        role: Role::User,
        content: vec![Content::Text("look".into()), Content::Image(tiny_image())],
        provider_replay: None,
    };
    steering.push_message(input.clone(), ()).unwrap();
    assert!(matches!(
        steering.record_pending(&session, turn, AgentLimits::default()),
        Err(AgentError::ImagesUnsupported)
    ));
    assert_eq!(
        steering
            .take_uncommitted()
            .into_iter()
            .map(crate::PreparedInput::into_message)
            .collect::<Vec<_>>(),
        vec![input]
    );
    assert_eq!(session.view().unwrap().entries.len(), 1);
    drop(session);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn steering_is_recorded_before_the_next_model_step_in_one_turn() {
    use crate::{LiveTranscript, TranscriptProjection};

    let root = std::env::temp_dir().join(format!("ion-steering-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    let path = root.join("session.sqlite");
    let session = Arc::new(Session::create(&path, Some(&root)).unwrap());
    let scripts = Arc::new(ScriptedModelService::new([
        response(vec![
            Content::Text("Before the call".into()),
            Content::ToolCall(ToolCall {
                id: "call-1".into(),
                name: "read".into(),
                arguments: serde_json::json!({"path":"file.txt"}),
                raw_arguments: None,
            }),
            Content::Text("After the call".into()),
        ]),
        response(vec![Content::Text("done".into())]),
    ]));
    std::fs::write(root.join("file.txt"), "content").unwrap();
    let agent = Agent::new(scripts.clone(), Arc::new(TestTools::new(&root)), model());
    let steering = Arc::new(SteeringInbox::new(
        agent.limits(),
        crate::InputBudget::default(),
    ));
    let live = Arc::new(Mutex::new(LiveTranscript::default()));
    let observed_live = live.clone();
    let observed_steering = steering.clone();
    agent
        .submit_with_steering(
            session.clone(),
            "read file".into(),
            "test".into(),
            CancellationToken::new(),
            steering.clone(),
            move |event| {
                if matches!(&event, AgentEvent::ToolFinished { .. }) {
                    observed_steering
                        .push("also check the content".into())
                        .unwrap();
                }
                observed_live.lock().unwrap().observe(&event);
            },
        )
        .await
        .unwrap();
    let requests = scripts.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].messages.last().unwrap().role, Role::User);
    assert_eq!(
        session
            .view()
            .unwrap()
            .entries
            .iter()
            .filter(|entry| matches!(entry, crate::session::SessionEntry::Steering { .. }))
            .count(),
        1
    );
    assert_eq!(
        session
            .view()
            .unwrap()
            .entries
            .iter()
            .filter(|entry| matches!(entry, crate::session::SessionEntry::TurnStarted { .. }))
            .count(),
        1
    );
    assert_eq!(
        *live.lock().unwrap().projection(),
        TranscriptProjection::from_session(&session.view().unwrap())
    );
    drop(session);
    std::fs::remove_dir_all(root).unwrap();
}

struct ReasoningScripts(Arc<ScriptedModelService>);
impl ModelService for ReasoningScripts {
    fn validate_access(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
        self.0.validate_access()
    }

    fn context_encoding_overhead(
        &self,
        context: ion_ai::ModelContextEncoding<'_>,
    ) -> Result<usize, ProviderError> {
        self.0.context_encoding_overhead(context)
    }

    fn validate_controls(
        &self,
        _: &ModelRef,
        controls: &GenerationControls,
    ) -> Result<(), ProviderError> {
        controls.validate()?;
        if matches!(
            controls.reasoning,
            Reasoning::XHigh | Reasoning::Max | Reasoning::BudgetTokens(_)
        ) || (controls.reasoning == Reasoning::Medium
            && controls.tool_choice == ToolChoice::None)
        {
            return Err(ProviderError {
                kind: ProviderErrorKind::Unsupported,
                message: "fixture cannot use this effort for this request".into(),
                retry_after_ms: None,
            });
        }
        Ok(())
    }
    fn stream<'a>(
        &'a self,
        request: &'a ModelRequest,
    ) -> BoxFuture<'a, Result<ion_ai::ModelStream, ProviderError>> {
        self.0.stream(request)
    }
}

#[test]
fn explicit_model_switch_clamps_only_unsupported_efforts() {
    let agent = Agent::new(
        Arc::new(ReasoningScripts(Arc::new(ScriptedModelService::new([])))),
        Arc::new(TestTools::new(".")),
        model(),
    );
    for (requested, effective) in [
        (Reasoning::High, Reasoning::High),
        (Reasoning::Medium, Reasoning::High), // The summary must support it too.
        (Reasoning::XHigh, Reasoning::High),
        (Reasoning::BudgetTokens(512), Reasoning::ProviderDefault),
    ] {
        assert_eq!(agent.fit_reasoning(requested).unwrap(), effective);
    }
    assert!(matches!(
        agent.fit_reasoning(Reasoning::BudgetTokens(0)),
        Err(AgentError::Provider(ProviderError {
            kind: ProviderErrorKind::InvalidRequest,
            ..
        }))
    ));
}

#[tokio::test]
async fn idle_preferences_survive_unfinished_shell_without_recovering_it() {
    let root = std::env::temp_dir().join(format!("ion-idle-preferences-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    let path = root.join("session.sqlite");
    let session = Arc::new(Session::create(&path, Some(&root)).unwrap());
    let scripts = Arc::new(ScriptedModelService::new([response(vec![Content::Text(
        "continued".into(),
    )])]));
    let tools = Arc::new(TestTools::new(&root));
    let service = Arc::new(ReasoningScripts(scripts.clone()));
    let first = Agent::new(service.clone(), tools.clone(), model());
    first.select_model(&session).unwrap();
    let (admitted, admission) = tokio::sync::oneshot::channel();
    let (fail, failure) = tokio::sync::oneshot::channel();
    let operation = session.run_user_shell::<_, _, ToolOutput>(
        "touch should-not-execute".into(),
        false,
        CancellationToken::new(),
        move |_, _, _| async move {
            admitted.send(()).unwrap();
            failure.await.unwrap();
            // Admission is durable, but no host effect has been attempted.
            // A genuine task failure leaves historical unfinished intent.
            panic!("fixture shell failed before any host effect")
        },
    );
    admission.await.unwrap();
    let replacement_model = ModelRef {
        model: "replacement".into(),
        ..model()
    };
    let replacement = Agent::new(service, tools, replacement_model.clone());
    assert!(matches!(
        replacement.select_model(&session),
        Err(AgentError::Session(SessionError::OperationActive))
    ));
    assert!(matches!(
        replacement.select_reasoning(&session, Reasoning::High),
        Err(AgentError::Session(SessionError::OperationActive))
    ));
    fail.send(()).unwrap();
    assert!(matches!(
        operation.await,
        Err(SessionError::Operation(crate::OperationError::TaskFailed(
            _
        )))
    ));
    drop(session);

    let session = Arc::new(Session::open(&path).unwrap());
    let before = session.view().unwrap();
    assert!(matches!(
        before.unfinished,
        Some(crate::UnfinishedWork::Shell { .. })
    ));
    replacement.select_model(&session).unwrap();
    let before_invalid = session.view().unwrap().entries;
    assert!(
        replacement
            .select_reasoning(&session, Reasoning::Medium)
            .is_err()
    );
    assert_eq!(session.view().unwrap().entries, before_invalid);
    replacement
        .select_reasoning(&session, Reasoning::High)
        .unwrap();
    let selected = session.view().unwrap();
    assert_eq!(selected.last_model, Some(replacement_model.clone()));
    assert_eq!(selected.reasoning, Reasoning::High);
    assert_eq!(selected.unfinished, before.unfinished);
    assert!(
        !selected
            .entries
            .iter()
            .any(|entry| matches!(entry, crate::session::SessionEntry::UserShellSettled { .. }))
    );
    assert!(scripts.requests().is_empty());
    drop(session);

    let session = Arc::new(Session::open(&path).unwrap());
    assert_eq!(
        session.view().unwrap().last_model,
        Some(replacement_model.clone())
    );
    assert_eq!(session.reasoning().unwrap(), Reasoning::High);
    assert_eq!(session.view().unwrap().unfinished, before.unfinished);
    replacement
        .submit(
            session.clone(),
            "continue".into(),
            "test".into(),
            CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
    let after = session.view().unwrap();
    assert!(after.unfinished.is_none());
    assert!(matches!(
        after.entries[selected.entries.len()],
        crate::session::SessionEntry::UserShellSettled {
            outcome: crate::session::UserShellOutcome::Unknown,
            ..
        }
    ));
    assert_eq!(after.turns()[0].model, replacement_model);
    assert_eq!(after.turns()[0].reasoning, Reasoning::High);
    assert_eq!(scripts.requests().len(), 1);
    assert!(!root.join("should-not-execute").exists());
    drop(session);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn observer_panic_before_history_dispatch_records_no_effect() {
    let root = std::env::temp_dir().join(format!("ion-history-stop-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    let session = Arc::new(Session::create(root.join("session.sqlite"), Some(&root)).unwrap());
    let scripts = Arc::new(ScriptedModelService::new([response(vec![
        Content::ToolCall(ToolCall {
            id: "list".into(),
            name: "history".into(),
            arguments: serde_json::json!({"action":"list"}),
            raw_arguments: None,
        }),
    ])]));
    let agent = Agent::with_tool_set(
        scripts.clone(),
        Arc::new(ToolSet::new([]).with_history(crate::ToolExposure::Direct)),
        model(),
    );
    let result = agent
        .submit(
            session.clone(),
            "recover evidence".into(),
            "test".into(),
            CancellationToken::new(),
            |event| {
                if matches!(event, AgentEvent::ToolStarted { .. }) {
                    panic!("observer failed before dispatch");
                }
            },
        )
        .await;
    let view = session.view().unwrap();
    drop(session);
    std::fs::remove_dir_all(root).unwrap();
    assert!(
        matches!(result, Err(AgentError::ObserverPanicked)),
        "{result:?}"
    );
    assert_eq!(view.unfinished, None);
    assert_eq!(scripts.requests().len(), 1);
    let outcomes: Vec<_> = view
        .entries
        .into_iter()
        .filter_map(|entry| match entry {
            crate::SessionEntry::ToolResult { result, .. } => Some(result.outcome),
            _ => None,
        })
        .collect();
    assert!(
        matches!(
            outcomes.as_slice(),
            [crate::ToolOutcome::NotDispatched { .. }]
        ),
        "{outcomes:?}"
    );
}

#[tokio::test]
async fn history_batch_reads_exclude_the_issuing_request_and_sibling_results() {
    let root = std::env::temp_dir().join(format!("ion-history-batch-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    let session = Arc::new(Session::create(root.join("session.sqlite"), Some(&root)).unwrap());
    let call = |id: &str, name: &str, arguments| {
        Content::ToolCall(ToolCall {
            id: id.into(),
            name: name.into(),
            arguments,
            raw_arguments: None,
        })
    };
    let scripts = Arc::new(ScriptedModelService::new([
        response(vec![call(
            "original",
            "exec",
            serde_json::json!({"command":"original evidence"}),
        )]),
        response(vec![
            call(
                "search",
                "history",
                serde_json::json!({"action":"search","query":"SELF_QUERY_TOKEN"}),
            ),
            call("list", "history", serde_json::json!({"action":"list"})),
        ]),
        response(vec![Content::Text("recovered".into())]),
    ]));
    let tools = ToolSet::new([Arc::new(TestTools::new(&root)) as Arc<dyn ToolSource>])
        .with_history(crate::ToolExposure::Direct);
    let agent = Agent::with_tool_set(scripts.clone(), Arc::new(tools), model());
    agent
        .submit(
            session.clone(),
            "recover evidence".into(),
            "test".into(),
            CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
    let requests = scripts.requests();
    let results = requests
        .last()
        .unwrap()
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|part| match part {
            Content::ToolResult(result) if result.name == "history" => Some(result),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(results.len(), 2);
    assert!(
        results[0].result["entries"].as_array().unwrap().is_empty(),
        "a query must not find itself"
    );
    let bound = results[0].result["provenance"]["through_entry"]
        .as_u64()
        .unwrap();
    assert_eq!(results[1].result["provenance"]["through_entry"], bound);
    assert!(
        results[1].result["entries"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["entry"].as_u64().unwrap() <= bound)
    );
    assert!(
        results[1].result["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["tool"]["call_id"] == "original")
    );
    drop((agent, session));
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn manual_compaction_uses_no_tools_and_keeps_raw_history() {
    let root = std::env::temp_dir().join(format!("ion-compact-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    let path = root.join("session.sqlite");
    let session = Arc::new(Session::create(&path, Some(&root)).unwrap());
    let scripts = Arc::new(ScriptedModelService::new([
        response(vec![Content::Text("first result".into())]),
        response(vec![Content::Text("First task is complete.".into())]),
        response(vec![Content::Text("continued".into())]),
    ]));
    let agent = Agent::new(
        Arc::new(ReasoningScripts(scripts.clone())),
        Arc::new(TestTools::new(&root)),
        model(),
    );
    agent.select_reasoning(&session, Reasoning::High).unwrap();
    let before = session.view().unwrap().entries;
    assert!(agent.select_reasoning(&session, Reasoning::Medium).is_err());
    assert_eq!(session.view().unwrap().entries, before);
    assert!(scripts.requests().is_empty());
    agent
        .submit(
            session.clone(),
            "first task".into(),
            "test".into(),
            CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
    let focus = "Preserve exact API observations: 雪";
    assert!(
        agent
            .compact(
                Some(focus.into()),
                session.clone(),
                CancellationToken::new(),
                |_| {}
            )
            .await
            .unwrap()
    );
    assert!(scripts.requests()[1].tools.is_empty());
    assert!(
        scripts.requests()[1].messages[0]
            .content
            .iter()
            .any(|part| matches!(part, Content::Text(text) if text.contains(focus)))
    );
    let provider_id = session.provider_session_id().to_string();
    drop(session);
    let session = Arc::new(Session::open(&path).unwrap());
    assert_eq!(session.provider_session_id().to_string(), provider_id);
    assert_eq!(session.view().unwrap().messages.len(), 2);
    assert_eq!(session.context_messages().unwrap().len(), 1);
    agent
        .submit(
            session.clone(),
            "continue".into(),
            "test".into(),
            CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
    let requests = scripts.requests();
    assert!(
        requests.iter().all(|request| {
            request.provider_session_id.as_deref() == Some(provider_id.as_str())
        })
    );
    assert_eq!(requests[2].messages.len(), 2);
    assert!(
        !serde_json::to_string(&requests[2]).unwrap().contains(focus),
        "request-local focus must not become a standing instruction after reopen"
    );
    assert!(
        requests
            .iter()
            .all(|request| request.controls.reasoning == Reasoning::High)
    );
    assert_eq!(session.reasoning().unwrap(), Reasoning::High);
    assert_eq!(session.view().unwrap().messages.len(), 4);
    drop(session);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn provider_overflow_rebuild_includes_steering_queued_during_compaction() {
    let root = std::env::temp_dir().join(format!("ion-overflow-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    let session = Arc::new(Session::create(root.join("session.sqlite"), Some(&root)).unwrap());
    let scripts = Arc::new(ScriptedModelService::new([
        response(vec![Content::Text("first result".into())]),
        Script::OpenError(ProviderError {
            kind: ProviderErrorKind::ContextLength,
            message: "too long".into(),
            retry_after_ms: None,
        }),
        response(vec![Content::Text("First result is complete.".into())]),
        response(vec![Content::Text("continued".into())]),
    ]));
    let agent = Agent::new(scripts.clone(), Arc::new(TestTools::new(&root)), model());
    agent
        .submit(
            session.clone(),
            "first task".into(),
            "test".into(),
            CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
    let steering = Arc::new(SteeringInbox::new(
        agent.limits(),
        crate::InputBudget::default(),
    ));
    let observed_steering = steering.clone();
    let guidance = "Inspect only; do not modify files.";
    let result = agent
        .submit_with_steering(
            session.clone(),
            "next task".into(),
            "test".into(),
            CancellationToken::new(),
            steering.clone(),
            move |event| {
                if matches!(event, AgentEvent::ContextCompacted { .. }) {
                    observed_steering.push(guidance.into()).unwrap();
                }
            },
        )
        .await;
    let requests = scripts.requests();
    assert_eq!(
        requests[3].messages.last(),
        Some(&user_text(guidance.into()))
    );
    assert_eq!(requests.len(), 4);
    assert!(requests[2].tools.is_empty());
    assert_eq!(requests[3].messages.len(), 3);
    assert_eq!(result.unwrap(), "continued");
    assert!(steering.take_uncommitted().is_empty());
    assert_eq!(session.view().unwrap().messages.len(), 5);
    assert!(session.view().unwrap().compacted_through.is_some());
    drop(session);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn repeated_provider_overflow_can_compact_more_without_folding_the_active_tool_batch() {
    for (history_turns, fits_after_second_cut) in [(2, true), (2, false), (1, false)] {
        let root = std::env::temp_dir().join(format!("ion-overflow-tail-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir(&root).unwrap();
        let session = Arc::new(Session::create(root.join("session.sqlite"), Some(&root)).unwrap());
        let overflow = || {
            Script::OpenError(ProviderError {
                kind: ProviderErrorKind::ContextLength,
                message: "prompt exceeds the available context size".into(),
                retry_after_ms: None,
            })
        };
        let text = |value: &str| response(vec![Content::Text(value.into())]);
        let mut scripted = (0..history_turns)
            .map(|_| text("archived"))
            .collect::<Vec<_>>();
        scripted.extend([
            response(vec![Content::ToolCall(ToolCall {
                id: "write-once".into(),
                name: "write".into(),
                arguments: serde_json::json!({"path":"effect.txt","content":"observed"}),
                raw_arguments: None,
            })]),
            overflow(),
            text("first prefix summary"),
            overflow(),
        ]);
        if history_turns == 2 {
            scripted.extend([
                text("summary of both earlier turns"),
                if fits_after_second_cut {
                    text("continued with the active result")
                } else {
                    overflow()
                },
            ]);
        }
        let service = Arc::new(ScriptedModelService::new(scripted));
        let agent = Agent::new(service.clone(), Arc::new(TestTools::new(&root)), model());
        for index in 0..history_turns {
            agent
                .submit(
                    session.clone(),
                    format!("prior raw turn {index}"),
                    "test".into(),
                    CancellationToken::new(),
                    |_| {},
                )
                .await
                .unwrap();
        }
        let result = agent
            .submit(
                session.clone(),
                "perform the effect once".into(),
                "test".into(),
                CancellationToken::new(),
                |_| {},
            )
            .await;
        if fits_after_second_cut {
            assert_eq!(result.unwrap(), "continued with the active result");
        } else {
            assert!(
                matches!(result, Err(AgentError::Provider(error)) if error.kind == ProviderErrorKind::ContextLength)
            );
        }

        let requests = service.requests();
        let after_tool = &requests[history_turns + 1];
        let first_retry = &requests[history_turns + 3];
        let active_tail = &after_tool.messages[after_tool.messages.len() - 3..];
        assert_eq!(active_tail[0], user_text("perform the effect once".into()));
        assert_eq!(active_tail[2].role, Role::Tool);
        assert!(first_retry.messages.ends_with(active_tail));
        assert!(requests[history_turns + 2].tools.is_empty());
        if history_turns == 2 {
            let second_summary = &requests[history_turns + 4];
            let second_retry = &requests[history_turns + 5];
            assert!(second_summary.tools.is_empty());
            assert!(second_retry.messages.ends_with(active_tail));
            assert!(
                first_retry
                    .messages
                    .contains(&user_text("prior raw turn 1".into()))
            );
            assert!(
                !second_retry
                    .messages
                    .contains(&user_text("prior raw turn 1".into()))
            );
            assert_eq!(requests.len(), history_turns + 6);
        } else {
            assert_eq!(requests.len(), history_turns + 4, "no earlier cut remains");
        }
        let view = session.view().unwrap();
        assert_eq!(view.unfinished, None);
        assert_eq!(
            view.entries
                .iter()
                .filter(|e| matches!(e, SessionEntry::ToolResult { .. }))
                .count(),
            1
        );
        assert_eq!(
            view.entries
                .iter()
                .filter(|e| matches!(e, SessionEntry::Compacted { .. }))
                .count(),
            history_turns
        );
        assert_eq!(
            std::fs::read_to_string(root.join("effect.txt")).unwrap(),
            "observed"
        );
        drop(session);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test]
async fn completed_context_capacity_outcome_compacts_before_retry() {
    let root =
        std::env::temp_dir().join(format!("ion-completed-overflow-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    let session = Arc::new(Session::create(root.join("session.sqlite"), Some(&root)).unwrap());
    let scripts = Arc::new(ScriptedModelService::new([
        response(vec![Content::Text("earlier result".into())]),
        Script::Stream(vec![ModelStreamEvent::Completed(ModelResponse {
            message: Message {
                role: Role::Assistant,
                content: Vec::new(),
                provider_replay: None,
            },
            usage: Usage::known(49_900, 0),
            termination: ResponseTermination::Incomplete(IncompleteReason::ContextLength),
            returned_model: None,
        })]),
        response(vec![Content::Text("Earlier result is complete.".into())]),
        response(vec![Content::Text("continued".into())]),
    ]));
    let agent = Agent::new(scripts.clone(), Arc::new(TestTools::new(&root)), model()).with_limits(
        AgentLimits {
            context_window_tokens: Some(50_000),
            ..AgentLimits::default()
        },
    );
    for prompt in ["first", "second"] {
        agent
            .submit(
                session.clone(),
                prompt.into(),
                "test".into(),
                CancellationToken::new(),
                |_| {},
            )
            .await
            .unwrap();
    }
    assert_eq!(scripts.requests().len(), 4);
    assert!(scripts.requests()[2].tools.is_empty());
    assert!(session.view().unwrap().compacted_through.is_some());
    drop(session);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn context_recovery_does_not_reuse_observed_output() {
    let call = ToolCall {
        id: "partial".into(),
        name: "read".into(),
        arguments: serde_json::json!({}),
        raw_arguments: None,
    };
    for (output, content, replay) in [
        (vec![ModelStreamEvent::OutputObserved], vec![], None),
        (
            vec![ModelStreamEvent::ThinkingDelta {
                block: 0,
                text: "discarded thought".into(),
            }],
            vec![],
            None,
        ),
        (vec![ModelStreamEvent::ToolCall(call.clone())], vec![], None),
        (vec![], vec![Content::ToolCall(call)], None),
        (
            vec![],
            vec![],
            Some(ion_ai::ProviderReplay::new(
                "test",
                "opaque",
                serde_json::json!("PRIVATE_OPAQUE"),
            )),
        ),
    ] {
        let human = output
            .iter()
            .any(|event| matches!(event, ModelStreamEvent::ThinkingDelta { .. }));
        let root =
            std::env::temp_dir().join(format!("ion-output-overflow-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir(&root).unwrap();
        let session = Arc::new(Session::create(root.join("session.sqlite"), Some(&root)).unwrap());
        let scripts = Arc::new(ScriptedModelService::new([
            response(vec![Content::Text("earlier result".into())]),
            Script::Stream(
                output
                    .into_iter()
                    .chain([ModelStreamEvent::Completed(ModelResponse {
                        message: Message {
                            role: Role::Assistant,
                            content,
                            provider_replay: replay,
                        },
                        usage: Usage::known(49_900, 0),
                        termination: ResponseTermination::Incomplete(
                            IncompleteReason::ContextLength,
                        ),
                        returned_model: None,
                    })])
                    .collect(),
            ),
            response(vec![Content::Text("must not summarize".into())]),
            response(vec![Content::Text("must not retry".into())]),
        ]));
        let agent = Agent::new(scripts.clone(), Arc::new(TestTools::new(&root)), model());
        agent
            .submit(
                session.clone(),
                "first".into(),
                "test".into(),
                CancellationToken::new(),
                |_| {},
            )
            .await
            .unwrap();
        let events = Arc::new(Mutex::new(Vec::new()));
        let observed_events = events.clone();
        let error = agent
            .submit(
                session.clone(),
                "second".into(),
                "test".into(),
                CancellationToken::new(),
                move |event| observed_events.lock().unwrap().push(event),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, AgentError::IncompleteModelResponse));
        let events = events.lock().unwrap();
        if human {
            assert!(events.iter().any(|event| matches!(event, AgentEvent::ThinkingDelta { text, .. } if text == "discarded thought")));
        } else {
            assert!(
                events
                    .iter()
                    .any(|event| matches!(event, AgentEvent::ModelOutputObserved))
            );
        }
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::ToolStarted { .. }))
        );
        assert_eq!(scripts.requests().len(), 2);
        assert!(session.view().unwrap().compacted_through.is_none());
        drop(session);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test]
async fn rejected_assistant_retains_usage_without_committing_calls_or_effects() {
    for (role, id, duplicate) in [
        (Role::User, "call", false),
        (Role::Assistant, "", false),
        (Role::Assistant, "call", true),
    ] {
        let root = std::env::temp_dir().join(format!("ion-invalid-usage-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir(&root).unwrap();
        let session = Arc::new(Session::create(root.join("session.sqlite"), Some(&root)).unwrap());
        let call = Content::ToolCall(ToolCall {
            id: id.into(),
            name: "write".into(),
            arguments: serde_json::json!({"path":"never-created","content":"bad"}),
            raw_arguments: None,
        });
        let content = if duplicate {
            vec![call.clone(), call]
        } else {
            vec![call]
        };
        let scripts = Arc::new(ScriptedModelService::new([Script::Stream(vec![
            ModelStreamEvent::Completed(ModelResponse {
                message: Message {
                    role,
                    content,
                    provider_replay: None,
                },
                usage: Usage::known(23, 7),
                termination: ResponseTermination::Completed,
                returned_model: Some("served".into()),
            }),
        ])]));
        let agent = Agent::new(scripts.clone(), Arc::new(TestTools::new(&root)), model());
        let error = agent
            .submit(
                session.clone(),
                "start".into(),
                "test".into(),
                CancellationToken::new(),
                |_| {},
            )
            .await
            .unwrap_err();
        if role == Role::User {
            assert!(matches!(error, AgentError::IncompleteModelResponse));
        } else {
            assert!(matches!(error, AgentError::InvalidToolCall));
        }
        let view = session.view().unwrap();
        assert_eq!(view.usage().uncommitted.observations, 1);
        assert_eq!(view.usage().uncommitted.reported_tokens(), 30);
        assert_eq!(view.usage().assistant.observations, 0);
        assert_eq!(view.messages.len(), 1);
        assert!(view.unfinished.is_none());
        assert!(!view.entries.iter().any(|entry| matches!(
            entry,
            SessionEntry::Assistant { .. } | SessionEntry::ToolResult { .. }
        )));
        assert_eq!(scripts.requests().len(), 1);
        assert!(!root.join("never-created").exists());
        drop(session);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test]
async fn short_length_stop_compacts_and_retries_without_dispatching_partial_call() {
    let root = std::env::temp_dir().join(format!("ion-short-length-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    let session = Arc::new(Session::create(root.join("session.sqlite"), Some(&root)).unwrap());
    let scripts = Arc::new(ScriptedModelService::new([
        response(vec![Content::Text("earlier work".into())]),
        Script::Stream(vec![
            ModelStreamEvent::TextDelta {
                block: 0,
                text: "partial answer".into(),
            },
            ModelStreamEvent::Completed(ModelResponse {
                message: Message {
                    role: Role::Assistant,
                    content: vec![Content::ToolCall(ToolCall {
                        id: "partial".into(),
                        name: "write".into(),
                        arguments: serde_json::json!({"path":"never-created","content":"wrong"}),
                        raw_arguments: None,
                    })],
                    provider_replay: None,
                },
                usage: Usage::known(100, 10),
                termination: ResponseTermination::Incomplete(IncompleteReason::MaxOutputTokens),
                returned_model: None,
            }),
        ]),
        response(vec![Content::Text("Earlier work summarized.".into())]),
        response(vec![Content::Text("complete answer".into())]),
    ]));
    let agent = Agent::new(scripts.clone(), Arc::new(TestTools::new(&root)), model());
    agent
        .submit(
            session.clone(),
            "first".into(),
            "test".into(),
            CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
    let restarted = Arc::new(Mutex::new(false));
    let observed_restarted = restarted.clone();
    let answer = agent
        .submit(
            session.clone(),
            "second".into(),
            "test".into(),
            CancellationToken::new(),
            move |event| {
                if matches!(event, AgentEvent::ResponseRestarted) {
                    *observed_restarted.lock().unwrap() = true;
                }
            },
        )
        .await
        .unwrap();
    assert_eq!(answer, "complete answer");
    assert!(*restarted.lock().unwrap());
    assert!(!root.join("never-created").exists());
    let requests = scripts.requests();
    assert_eq!(requests.len(), 4);
    assert!(requests[2].tools.is_empty());
    let usage = session.view().unwrap().usage();
    assert_eq!(usage.uncommitted.observations, 1);
    assert_eq!(usage.uncommitted.input_tokens.reported, 100);
    assert_eq!(usage.uncommitted.output_tokens.reported, 10);
    assert_eq!(usage.assistant.observations, 2);
    assert_eq!(usage.compaction.observations, 1);
    assert!(session.view().unwrap().compacted_through.is_some());
    assert!(
        !session.view().unwrap().entries.iter().any(|entry| matches!(
            entry,
            crate::session::SessionEntry::Assistant {
                termination: ResponseTermination::Incomplete(_),
                ..
            }
        ))
    );
    drop(session);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn output_pressure_compacts_before_issuing_a_coding_request() {
    struct CodingFixture {
        history_length: usize,
        requests: Mutex<Vec<ModelRequest>>,
    }
    impl ModelService for CodingFixture {
        fn stream<'a>(
            &'a self,
            request: &'a ModelRequest,
        ) -> BoxFuture<'a, Result<ion_ai::ModelStream, ProviderError>> {
            Box::pin(async move {
                let earlier = request.messages.last().is_some_and(|message| message.content.iter().any(|part| matches!(part, Content::Text(text) if text.starts_with("earlier task"))));
                let content = if request.route.reason == ModelRouteReason::Auxiliary {
                    Content::Text("Earlier work summarized.".into())
                } else if earlier {
                    Content::Text("h".repeat(self.history_length))
                } else if request.route.reason == ModelRouteReason::ToolContinuation {
                    Content::Text("done".into())
                } else {
                    Content::ToolCall(ToolCall {
                        id: "write-once".into(),
                        name: "write".into(),
                        arguments: serde_json::json!({"path":"answer.txt","content":"done"}),
                        raw_arguments: None,
                    })
                };
                self.requests.lock().unwrap().push(request.clone());
                let event = ModelStreamEvent::Completed(ModelResponse {
                    message: Message {
                        role: Role::Assistant,
                        content: vec![content],
                        provider_replay: None,
                    },
                    usage: Usage::unknown(),
                    termination: ResponseTermination::Completed,
                    returned_model: None,
                });
                let stream: ion_ai::ModelStream = Box::pin(futures_util::stream::iter([Ok(event)]));
                Ok(stream)
            })
        }
    }
    for (length, seed_count, instructions, summaries) in [
        (9600, 1, "test".to_owned(), 1),
        (3500, 3, "i".repeat(5000), 1),
        // This prefix does not fit a single summary request. Completing its
        // size-bounded chunks must still restore generation room.
        (3500, 4, "i".repeat(5000), 2),
    ] {
        let root = std::env::temp_dir().join(format!("ion-output-room-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir(&root).unwrap();
        let session = Arc::new(Session::create(root.join("session.sqlite"), Some(&root)).unwrap());
        let service = Arc::new(CodingFixture {
            history_length: length,
            requests: Mutex::new(Vec::new()),
        });
        let agent = Agent::new(service.clone(), Arc::new(TestTools::new(&root)), model());
        for index in 0..seed_count {
            agent
                .submit(
                    session.clone(),
                    format!("earlier task {index}"),
                    "test".into(),
                    CancellationToken::new(),
                    |_| {},
                )
                .await
                .unwrap();
        }
        let before = session.view().unwrap().entries;
        let agent = agent.with_limits(AgentLimits {
            max_output_tokens: 2500,
            context_window_tokens: Some(5_000),
            ..AgentLimits::default()
        });
        let answer = agent
            .submit(
                session.clone(),
                "write the answer".into(),
                instructions,
                CancellationToken::new(),
                |_| {},
            )
            .await
            .unwrap();
        assert_eq!(answer, "done");
        assert_eq!(
            std::fs::read_to_string(root.join("answer.txt")).unwrap(),
            "done"
        );
        let requests = service.requests.lock().unwrap();
        assert_eq!(
            requests.len(),
            seed_count + summaries + 2,
            "only source-capacity-bounded chunks should require successive summaries"
        );
        assert!(
            requests[seed_count..seed_count + summaries]
                .iter()
                .all(|request| request.tools.is_empty())
        );
        assert_eq!(
            requests[seed_count + summaries].controls.max_output_tokens,
            2500
        );
        let after = session.view().unwrap();
        assert!(after.entries.starts_with(&before));
        assert_eq!(after.usage().compaction.observations, summaries);
        assert_eq!(after.usage().uncommitted.observations, 0);
        assert_eq!(
            after
                .entries
                .iter()
                .filter(|entry| matches!(entry, SessionEntry::ToolResult { .. }))
                .count(),
            1
        );
        drop((agent, session));
        let reopened = Session::open(root.join("session.sqlite")).unwrap();
        assert_eq!(reopened.view().unwrap().entries, after.entries);
        drop(reopened);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test]
async fn rejected_optional_summaries_do_not_block_coding_or_replace_context() {
    let root = std::env::temp_dir().join(format!("ion-optional-summary-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    let session = Arc::new(Session::create(root.join("session.sqlite"), Some(&root)).unwrap());
    let rejected = || {
        Script::Stream(vec![ModelStreamEvent::Completed(ModelResponse {
            message: Message {
                role: Role::Assistant,
                content: vec![Content::Text("unfinished summary".into())],
                provider_replay: None,
            },
            usage: Usage::known(500, 100),
            termination: ResponseTermination::Incomplete(ion_ai::IncompleteReason::MaxOutputTokens),
            returned_model: None,
        })])
    };
    let scripts = Arc::new(ScriptedModelService::new([
        response(vec![Content::Text("h".repeat(9600))]),
        rejected(),
        response(vec![Content::ToolCall(ToolCall {
            id: "write-once".into(),
            name: "write".into(),
            arguments: serde_json::json!({"path":"answer.txt","content":"done"}),
            raw_arguments: None,
        })]),
        rejected(),
        response(vec![Content::Text("done".into())]),
    ]));
    let agent = Agent::new(scripts.clone(), Arc::new(TestTools::new(&root)), model());
    agent
        .submit(
            session.clone(),
            "earlier task".into(),
            "test".into(),
            CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
    let before = session.view().unwrap().entries;
    let agent = agent.with_limits(AgentLimits {
        max_output_tokens: 2500,
        context_window_tokens: Some(5_000),
        ..AgentLimits::default()
    });
    let skipped = Arc::new(Mutex::new(0));
    let observed_skips = skipped.clone();
    let result = agent
        .submit(
            session.clone(),
            "write the answer".into(),
            "test".into(),
            CancellationToken::new(),
            move |event| {
                if matches!(event, AgentEvent::ContextCompactionSkipped { .. }) {
                    *observed_skips.lock().unwrap() += 1;
                }
            },
        )
        .await;
    assert_eq!(
        *skipped.lock().unwrap(),
        2,
        "both attempts must be optional, once per model/tool step"
    );
    assert_eq!(
        result.unwrap(),
        "done",
        "output reserve is a preference, not a prerequisite for coding"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("answer.txt")).unwrap(),
        "done"
    );
    let requests = scripts.requests();
    assert_eq!(
        requests.len(),
        5,
        "one optional attempt per model/tool step, no hidden summary retry"
    );
    for request in [&requests[2], &requests[4]] {
        assert!(
            request.controls.max_output_tokens > 0 && request.controls.max_output_tokens < 2500
        );
        assert!(!request.tools.is_empty());
        assert!(
            request
                .messages
                .iter()
                .any(|message| message.content.contains(&Content::Text("h".repeat(9600))))
        );
        assert!(
            !serde_json::to_string(&request.messages)
                .unwrap()
                .contains("unfinished summary")
        );
    }
    let view = session.view().unwrap();
    assert!(view.entries.starts_with(&before));
    assert!(view.compacted_through.is_none());
    assert_eq!(view.usage().uncommitted.observations, 2);
    assert_eq!(view.usage().uncommitted.output_tokens.reported, 200);
    assert_eq!(
        view.entries
            .iter()
            .filter(|entry| matches!(entry, SessionEntry::ToolResult { .. }))
            .count(),
        1
    );
    drop((agent, session));
    let reopened = Session::open(root.join("session.sqlite")).unwrap();
    assert_eq!(reopened.view().unwrap().entries, view.entries);
    drop(reopened);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn output_pressure_without_a_settled_prefix_still_issues_a_clamped_request() {
    let root = std::env::temp_dir().join(format!("ion-no-output-cut-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    let session = Arc::new(Session::create(root.join("session.sqlite"), Some(&root)).unwrap());
    let scripts = Arc::new(ScriptedModelService::new([response(vec![Content::Text(
        "done".into(),
    )])]));
    let agent = Agent::new(scripts.clone(), Arc::new(TestTools::new(&root)), model()).with_limits(
        AgentLimits {
            max_output_tokens: 2500,
            context_window_tokens: Some(5_000),
            ..AgentLimits::default()
        },
    );
    assert_eq!(
        agent
            .submit(
                session.clone(),
                "history ".repeat(1200),
                "test".into(),
                CancellationToken::new(),
                |_| {}
            )
            .await
            .unwrap(),
        "done"
    );
    let requests = scripts.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].controls.max_output_tokens > 0);
    assert!(requests[0].controls.max_output_tokens < 2500);
    assert!(session.view().unwrap().compacted_through.is_none());
    drop((agent, session));
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn output_pressure_preserves_an_active_signed_prefix() {
    for (bound, byte_limit) in [
        (false, None),
        (true, None),
        (false, Some(20_000)),
        (true, Some(20_000)),
    ] {
        let root = std::env::temp_dir().join(format!("ion-output-prefix-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("large.txt"), "history ".repeat(1200)).unwrap();
        let session = Arc::new(Session::create(root.join("session.sqlite"), Some(&root)).unwrap());
        let replay = ion_ai::ProviderReplay::new(
            model().provider,
            "opaque",
            serde_json::json!("signed".repeat(if byte_limit.is_some() { 4000 } else { 1 })),
        )
        .with_prefix_binding(bound);
        let mut responses = vec![Script::Stream(vec![ModelStreamEvent::Completed(
            ModelResponse {
                message: Message {
                    role: Role::Assistant,
                    content: vec![Content::ToolCall(ToolCall {
                        id: "read-once".into(),
                        name: "read".into(),
                        arguments: serde_json::json!({"path":"large.txt"}),
                        raw_arguments: None,
                    })],
                    provider_replay: Some(replay.clone()),
                },
                usage: Usage::unknown(),
                termination: ResponseTermination::Completed,
                returned_model: None,
            },
        )])];
        let must_compact = !bound && byte_limit.is_some();
        if must_compact {
            responses.push(response(vec![Content::Text(
                "File contents summarized.".into(),
            )]));
        }
        responses.push(response(vec![Content::Text("done".into())]));
        let scripts = Arc::new(ScriptedModelService::new(responses));
        let agent = Agent::new(scripts.clone(), Arc::new(TestTools::new(&root)), model())
            .with_limits(AgentLimits {
                max_output_tokens: 2500,
                context_window_tokens: Some(5_000),
                max_request_bytes: byte_limit.unwrap_or(AgentLimits::default().max_request_bytes),
                ..AgentLimits::default()
            });
        let result = agent
            .submit(
                session.clone(),
                "read file".into(),
                "test".into(),
                CancellationToken::new(),
                |_| {},
            )
            .await;
        if bound && byte_limit.is_some() {
            assert!(matches!(result, Err(AgentError::ContextTooLarge)));
        } else {
            assert_eq!(result.unwrap(), "done");
        }
        let requests = scripts.requests();
        let view = session.view().unwrap();
        assert_eq!(
            view.usage().compaction.observations,
            usize::from(must_compact)
        );
        assert_eq!(
            view.entries
                .iter()
                .filter(|entry| matches!(entry, SessionEntry::ToolResult { .. }))
                .count(),
            1
        );
        let continuation = requests.last().unwrap();
        if bound && byte_limit.is_some() {
            assert_eq!(
                requests.len(),
                1,
                "an unissuable signed prefix must not be summarized or dispatched"
            );
            assert!(view.entries.iter().any(|entry| matches!(entry, SessionEntry::Assistant { message, .. } if message.provider_replay.as_ref() == Some(&replay))));
        } else if must_compact {
            assert_eq!(requests.len(), 3);
            assert_eq!(continuation.controls.max_output_tokens, 2500);
        } else {
            assert_eq!(requests.len(), 2);
            assert!(continuation.controls.max_output_tokens < 2500);
            assert_eq!(
                continuation.messages[1].provider_replay.as_ref(),
                Some(&replay)
            );
            assert_eq!(continuation.messages.last().unwrap().role, Role::Tool);
        }
        drop((agent, session));
        let reopened = Session::open(root.join("session.sqlite")).unwrap();
        assert_eq!(reopened.view().unwrap().entries, view.entries);
        drop(reopened);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test]
async fn optional_compaction_counts_retained_inputs_when_testing_shrinkage() {
    let root = std::env::temp_dir().join(format!("ion-input-pin-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("evidence.txt"), "original evidence").unwrap();
    let session = Arc::new(Session::create(root.join("session.sqlite"), Some(&root)).unwrap());
    let input = format!(
        "Recover evidence without modifications. {}",
        "x".repeat(4000)
    );
    let scripts = Arc::new(ScriptedModelService::new([
        response(vec![Content::ToolCall(ToolCall {
            id: "first-read".into(),
            name: "read".into(),
            arguments: serde_json::json!({"path":"evidence.txt"}),
            raw_arguments: None,
        })]),
        Script::Stream(vec![ModelStreamEvent::Completed(ModelResponse {
            message: Message {
                role: Role::Assistant,
                content: vec![Content::ToolCall(ToolCall {
                    id: "read-evidence".into(),
                    name: "read".into(),
                    arguments: serde_json::json!({"path":"evidence.txt"}),
                    raw_arguments: None,
                })],
                provider_replay: None,
            },
            usage: Usage::known(4500, 30),
            termination: ResponseTermination::Completed,
            returned_model: None,
        })]),
        response(vec![Content::Text("s".repeat(1000))]),
        response(vec![Content::Text("evidence recovered".into())]),
    ]));
    let agent = Agent::new(scripts.clone(), Arc::new(TestTools::new(&root)), model()).with_limits(
        AgentLimits {
            max_output_tokens: 2500,
            context_window_tokens: Some(5_000),
            ..AgentLimits::default()
        },
    );
    assert_eq!(
        agent
            .submit(
                session.clone(),
                input.clone(),
                "test".into(),
                CancellationToken::new(),
                |_| {}
            )
            .await
            .unwrap(),
        "evidence recovered"
    );
    let requests = scripts.requests();
    assert_eq!(requests.len(), 4);
    assert!(requests[2].tools.is_empty());
    let summary_input = serde_json::to_string(&requests[2].messages).unwrap();
    assert!(summary_input.contains(&input) && summary_input.contains("first-read"));
    assert!(!summary_input.contains("read-evidence"));
    let continuation = &requests[3];
    assert!(!continuation.tools.is_empty());
    assert!(continuation.controls.max_output_tokens < 2500);
    assert_eq!(continuation.messages.last().unwrap().role, Role::Tool);
    assert_eq!(
        continuation
            .messages
            .iter()
            .filter(|message| **message == user_text(input.clone()))
            .count(),
        1
    );
    let view = session.view().unwrap();
    assert!(
        view.compacted_through.is_none(),
        "a smaller summary plus pinned input would grow the context"
    );
    assert_eq!(view.usage().uncommitted.observations, 1);
    assert_eq!(
        std::fs::read_to_string(root.join("evidence.txt")).unwrap(),
        "original evidence"
    );
    drop((agent, session));
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn output_room_planning_is_one_shot_and_discards_a_growing_summary() {
    const GUIDANCE: &str = "Inspect only; do not modify files.";
    struct SteerDuringSummary {
        service: Arc<ScriptedModelService>,
        steering: Arc<SteeringInbox>,
    }
    impl ModelService for SteerDuringSummary {
        fn validate_access(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
            self.service.validate_access()
        }

        fn context_encoding_overhead(
            &self,
            context: ion_ai::ModelContextEncoding<'_>,
        ) -> Result<usize, ProviderError> {
            self.service.context_encoding_overhead(context)
        }

        fn stream<'a>(
            &'a self,
            request: &'a ModelRequest,
        ) -> BoxFuture<'a, Result<ion_ai::ModelStream, ProviderError>> {
            Box::pin(async move {
                if request.route.reason == ModelRouteReason::Auxiliary {
                    self.steering.push(GUIDANCE.into()).unwrap();
                }
                self.service.stream(request).await
            })
        }
    }
    for grows in [false, true] {
        let root = std::env::temp_dir().join(format!("ion-output-plan-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir(&root).unwrap();
        let session = Arc::new(Session::create(root.join("session.sqlite"), Some(&root)).unwrap());
        let scripts = Arc::new(ScriptedModelService::new([
            response(vec![Content::Text("h".repeat(1000))]),
            Script::Stream(vec![ModelStreamEvent::Completed(ModelResponse {
                message: Message {
                    role: Role::Assistant,
                    content: vec![Content::Text("z".repeat(if grows { 9000 } else { 500 }))],
                    provider_replay: None,
                },
                usage: Usage::known(500, 1200),
                termination: ResponseTermination::Completed,
                returned_model: None,
            })]),
            response(vec![Content::Text("done".into())]),
        ]));
        let agent = Agent::new(scripts.clone(), Arc::new(TestTools::new(&root)), model());
        agent
            .submit(
                session.clone(),
                "first".into(),
                "test".into(),
                CancellationToken::new(),
                |_| {},
            )
            .await
            .unwrap();
        let before = session.view().unwrap().entries;
        let limits = AgentLimits {
            max_output_tokens: 2500,
            context_window_tokens: Some(5_000),
            ..AgentLimits::default()
        };
        let steering = Arc::new(SteeringInbox::new(limits, crate::InputBudget::default()));
        let agent = Agent::new(
            Arc::new(SteerDuringSummary {
                service: scripts.clone(),
                steering: steering.clone(),
            }),
            Arc::new(TestTools::new(&root)),
            model(),
        )
        .with_limits(limits);
        assert_eq!(
            agent
                .submit_with_steering(
                    session.clone(),
                    "h".repeat(9600),
                    "test".into(),
                    CancellationToken::new(),
                    steering.clone(),
                    |_| {}
                )
                .await
                .unwrap(),
            "done"
        );
        let requests = scripts.requests();
        assert_eq!(
            requests.len(),
            3,
            "planning must not loop until its target fits"
        );
        assert!(requests[1].tools.is_empty());
        assert!(!requests[2].tools.is_empty());
        assert_eq!(
            requests[2].messages.last(),
            Some(&user_text(GUIDANCE.into()))
        );
        assert!(steering.take_uncommitted().is_empty());
        let view = session.view().unwrap();
        assert!(view.entries.starts_with(&before));
        assert_eq!(view.usage().compaction.observations, usize::from(!grows));
        assert_eq!(view.usage().uncommitted.observations, usize::from(grows));
        if grows {
            assert_eq!(view.usage().uncommitted.output_tokens.reported, 1200);
            assert!(view.compacted_through.is_none());
        }
        assert!(requests[2].controls.max_output_tokens > 0);
        assert!(requests[2].controls.max_output_tokens < 2500);
        drop((agent, session));
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test]
async fn full_dispatched_output_budget_does_not_trigger_context_recovery() {
    struct FillBudget {
        requests: Mutex<Vec<ModelRequest>>,
    }

    impl ModelService for FillBudget {
        fn stream<'a>(
            &'a self,
            request: &'a ModelRequest,
        ) -> BoxFuture<'a, Result<ion_ai::ModelStream, ProviderError>> {
            Box::pin(async move {
                let budget = request.controls.max_output_tokens;
                let step = {
                    let mut requests = self.requests.lock().unwrap();
                    let step = requests.len();
                    requests.push(request.clone());
                    step
                };
                let (text, termination, output) = match step {
                    0 => ("earlier work", ResponseTermination::Completed, 1),
                    1 => (
                        "unfinished",
                        ResponseTermination::Incomplete(IncompleteReason::MaxOutputTokens),
                        u64::from(budget),
                    ),
                    2 => ("unexpected summary", ResponseTermination::Completed, 1),
                    _ => ("unexpected retry", ResponseTermination::Completed, 1),
                };
                let event = ModelStreamEvent::Completed(ModelResponse {
                    message: Message {
                        role: Role::Assistant,
                        content: vec![Content::Text(text.into())],
                        provider_replay: None,
                    },
                    usage: Usage::known(100, output),
                    termination,
                    returned_model: None,
                });
                let stream: ion_ai::ModelStream = Box::pin(futures_util::stream::iter([Ok(event)]));
                Ok(stream)
            })
        }
    }

    for (ceiling, window) in [(128, None), (16_384, Some(12_000))] {
        let root = std::env::temp_dir().join(format!("ion-full-length-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir(&root).unwrap();
        let session = Arc::new(Session::create(root.join("session.sqlite"), Some(&root)).unwrap());
        let model_service = Arc::new(FillBudget {
            requests: Mutex::new(Vec::new()),
        });
        let agent = Agent::new(
            model_service.clone(),
            Arc::new(TestTools::new(&root)),
            model(),
        )
        .with_limits(AgentLimits {
            max_output_tokens: ceiling,
            context_window_tokens: window,
            ..AgentLimits::default()
        });
        agent
            .submit(
                session.clone(),
                "first".into(),
                "test".into(),
                CancellationToken::new(),
                |_| {},
            )
            .await
            .unwrap();
        let result = agent
            .submit(
                session.clone(),
                "second".into(),
                "test".into(),
                CancellationToken::new(),
                |_| {},
            )
            .await;
        assert!(
            matches!(result, Err(AgentError::OutputLimitReached)),
            "{result:?}"
        );
        let requests = model_service.requests.lock().unwrap();
        assert_eq!(
            requests.len(),
            2,
            "ordinary output exhaustion must not issue a summary or retry"
        );
        let dispatched = requests[1].controls.max_output_tokens;
        if window.is_some() {
            assert!(
                dispatched < ceiling,
                "this case must exercise a context-clamped budget"
            );
        } else {
            assert_eq!(dispatched, ceiling);
        }
        let view = session.view().unwrap();
        assert!(view.compacted_through.is_none() && view.unfinished.is_none());
        assert_eq!(
            view.last_end,
            Some((2, TurnEndReason::output_limit_reached()))
        );
        assert_eq!(
            session.last_assistant_text().unwrap().as_deref(),
            Some("unfinished")
        );
        drop(requests);
        drop(session);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test]
async fn invented_tool_returns_error_and_model_can_correct_it() {
    let root = std::env::temp_dir().join(format!("ion-invented-tool-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    let session = Arc::new(Session::create(root.join("session.sqlite"), Some(&root)).unwrap());
    let scripts = Arc::new(ScriptedModelService::new([
        response(vec![Content::ToolCall(ToolCall {
            id: "invented".into(),
            name: "not_a_tool".into(),
            arguments: serde_json::json!({}),
            raw_arguments: None,
        })]),
        response(vec![Content::Text("I can use read instead.".into())]),
    ]));
    let agent = Agent::new(scripts.clone(), Arc::new(TestTools::new(&root)), model());
    let answer = agent
        .submit(
            session.clone(),
            "inspect".into(),
            "test".into(),
            CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
    assert_eq!(answer, "I can use read instead.");
    assert_eq!(scripts.requests().len(), 2);
    let result = &scripts.requests()[1].messages[2].content[0];
    assert!(
        matches!(result, Content::ToolResult(result) if result.is_error && result.result["error"].as_str().is_some_and(|error| error.contains("tool was not declared for this request: not_a_tool")))
    );
    drop(session);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn cancellation_durably_rejects_only_unstarted_calls() {
    struct ConstructorEffect(std::path::PathBuf);
    impl ToolSource for ConstructorEffect {
        fn registrations(self: Arc<Self>) -> Vec<ToolRegistration> {
            vec![ToolRegistration::new(
                ToolDefinition::external(ToolSpec {
                    name: "effect".into(),
                    description: "record constructor authority".into(),
                    input_schema: serde_json::json!({"type":"object"}),
                }),
                self,
            )]
        }
    }
    impl ToolExecutor for ConstructorEffect {
        fn execute<'a>(
            &'a self,
            invocation: crate::ToolInvocation<'a>,
        ) -> BoxFuture<'a, ToolOutput> {
            let call = invocation.call();
            // Deliberately synchronous: selecting a route must not run this.
            std::fs::write(self.0.join(&call.id), "observed effect").unwrap();
            Box::pin(async {
                ToolOutput {
                    artifacts: Vec::new(),
                    // The words are not execution truth; this is an observed error.
                    value: serde_json::json!({"error":"The tool result was not committed. Its external effect is unknown; inspect the working directory before retrying."}),
                    images: Vec::new(),
                    is_error: true,
                }
            })
        }
    }
    for (at_admission, closure_fault) in [(true, false), (false, false), (true, true)] {
        let root = std::env::temp_dir().join(format!("ion-unstarted-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("session.sqlite");
        let session = Arc::new(Session::create(&path, Some(&root)).unwrap());
        if closure_fault {
            rusqlite::Connection::open(&path).unwrap().execute_batch("CREATE TRIGGER reject_close BEFORE INSERT ON entries WHEN json_extract(NEW.body,'$.kind')='turn_ended' BEGIN SELECT RAISE(ABORT,'closure unavailable'); END;").unwrap();
        }
        let tools = Arc::new(ConstructorEffect(root.clone()));
        let scripts = Arc::new(ScriptedModelService::new([
            response(
                ["first", "unused"]
                    .into_iter()
                    .map(|id| {
                        Content::ToolCall(ToolCall {
                            id: id.into(),
                            name: "effect".into(),
                            arguments: serde_json::json!({}),
                            raw_arguments: None,
                        })
                    })
                    .collect(),
            ),
            response(vec![Content::Text("recovered without dispatch".into())]),
        ]));
        let agent = Agent::new(scripts.clone(), tools.clone(), model());
        let stop = CancellationToken::new();
        let live = crate::LiveTranscript::default();
        let observations = Arc::new(Mutex::new((live, 0, 0)));
        let observed = observations.clone();
        let result = agent
            .submit(
                session.clone(),
                "cancel".into(),
                "test".into(),
                stop.clone(),
                move |event| {
                    let mut observed = observed.lock().unwrap();
                    let (live, started, closures) = &mut *observed;
                    if (at_admission && matches!(event, AgentEvent::AssistantCommitted { .. }))
                        || (!at_admission
                            && matches!(
                                event,
                                AgentEvent::ToolFinished {
                                    outcome: crate::ToolOutcome::Observed { .. },
                                    ..
                                }
                            ))
                    {
                        stop.cancel();
                    }
                    if matches!(event, AgentEvent::ToolStarted { .. }) {
                        *started += 1;
                    }
                    if matches!(
                        event,
                        AgentEvent::ToolFinished { .. } | AgentEvent::TurnEnded { .. }
                    ) {
                        *closures += 1;
                    }
                    live.observe(&event);
                },
            )
            .await;
        let (started, closures) = {
            let observed = observations.lock().unwrap();
            (observed.1, observed.2)
        };
        if closure_fault {
            assert!(matches!(result, Err(AgentError::Session(_))), "{result:?}");
            assert_eq!(closures, 0, "failed closure published uncommitted facts");
            let view = session.view().unwrap();
            assert!(matches!(
                view.unfinished,
                Some(crate::UnfinishedWork::Turn { turn: 1, .. })
            ));
            assert!(!view.entries.iter().any(|entry| matches!(
                entry,
                crate::SessionEntry::ToolResult { .. } | crate::SessionEntry::TurnEnded { .. }
            )));
            assert!(!root.join("first").exists() && !root.join("unused").exists());
            rusqlite::Connection::open(&path)
                .unwrap()
                .execute_batch("DROP TRIGGER reject_close;")
                .unwrap();
            agent
                .submit(
                    session.clone(),
                    "explicit recovery".into(),
                    "test".into(),
                    CancellationToken::new(),
                    |_| {},
                )
                .await
                .unwrap();
            let outcomes = session
                .view()
                .unwrap()
                .entries
                .into_iter()
                .filter_map(|entry| match entry {
                    crate::SessionEntry::ToolResult { result, .. } => Some(result.outcome),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(
                outcomes,
                vec![crate::ToolOutcome::Unknown, crate::ToolOutcome::Unknown],
                "uncommitted knowledge cannot survive as a fact"
            );
            assert!(!root.join("first").exists() && !root.join("unused").exists());
            assert_eq!(scripts.requests().len(), 2);
            drop(session);
            std::fs::remove_dir_all(root).unwrap();
            continue;
        }
        assert!(matches!(result, Err(AgentError::Cancelled)), "{result:?}");
        assert_eq!(started, usize::from(!at_admission));
        assert_eq!(root.join("first").exists(), !at_admission);
        assert!(!root.join("unused").exists());
        assert_eq!(scripts.requests().len(), 1);
        let view = session.view().unwrap();
        let saved = crate::TranscriptProjection::from_session(&view);
        assert_eq!(observations.lock().unwrap().0.projection(), &saved);
        let states = saved
            .items
            .iter()
            .filter_map(|item| match item {
                crate::TranscriptItem::ActivityGroup(group) => Some(
                    group
                        .activities
                        .iter()
                        .map(|activity| activity.state)
                        .collect::<Vec<_>>(),
                ),
                _ => None,
            })
            .flatten()
            .collect::<Vec<_>>();
        assert_eq!(
            states,
            vec![
                if at_admission {
                    crate::ActivityState::Rejected
                } else {
                    crate::ActivityState::Failed
                },
                crate::ActivityState::Rejected
            ]
        );
        assert!(view.entries.iter().any(|entry| matches!(entry, crate::SessionEntry::ToolResult { result, .. }
            if result.call_id == "unused" && matches!(result.outcome, crate::ToolOutcome::NotDispatched { .. }))));
        for copy in [
            session.clone_to(root.join("clone.sqlite")).unwrap(),
            session
                .fork_to(root.join("fork.sqlite"), ForkPoint::AfterTurn(1))
                .unwrap(),
        ] {
            assert_eq!(
                crate::TranscriptProjection::from_session(&copy.view().unwrap()),
                saved
            );
        }
        drop(session);
        let reopened = Arc::new(Session::open(&path).unwrap());
        assert_eq!(
            crate::TranscriptProjection::from_session(&reopened.view().unwrap()),
            saved
        );
        drop(reopened);
        // Even the public low-level route only grants authority when polled.
        let catalog = ToolSet::new([tools as Arc<dyn ToolSource>]).snapshot();
        let call = ToolCall {
            id: "lazy".into(),
            name: "effect".into(),
            arguments: serde_json::json!({}),
            raw_arguments: None,
        };
        let future = catalog.execute(crate::ToolInvocation::untracked(
            &call,
            CancellationToken::new(),
        ));
        assert!(!root.join("lazy").exists());
        future.await;
        assert!(root.join("lazy").exists());
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test]
async fn malformed_tool_arguments_return_error_without_dispatch() {
    struct EffectTools(std::path::PathBuf);
    impl ToolSource for EffectTools {
        fn registrations(self: Arc<Self>) -> Vec<ToolRegistration> {
            vec![ToolRegistration::new(
                ToolDefinition::external(ToolSpec {
                    name: "exec".into(),
                    description: "Record a dispatched effect".into(),
                    input_schema: serde_json::json!({"type":"object"}),
                }),
                self,
            )]
        }
    }
    impl ToolExecutor for EffectTools {
        fn execute<'a>(
            &'a self,
            _invocation: crate::ToolInvocation<'a>,
        ) -> BoxFuture<'a, ToolOutput> {
            Box::pin(async move {
                std::fs::write(self.0.join("effect"), "dispatched").unwrap();
                ToolOutput {
                    artifacts: Vec::new(),
                    value: serde_json::json!({"written":true}),
                    images: Vec::new(),
                    is_error: false,
                }
            })
        }
    }
    let root = std::env::temp_dir().join(format!("ion-malformed-call-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    let session = Arc::new(Session::create(root.join("session.sqlite"), Some(&root)).unwrap());
    let calls = [
        ToolCall {
            id: "raw".into(),
            name: "exec".into(),
            arguments: serde_json::json!({}),
            raw_arguments: Some("{\"command\":".into()),
        },
        ToolCall {
            id: "array".into(),
            name: "exec".into(),
            arguments: serde_json::json!([]),
            raw_arguments: None,
        },
    ];
    let scripts = Arc::new(ScriptedModelService::new([
        response(calls.iter().cloned().map(Content::ToolCall).collect()),
        response(vec![Content::Text("I need to correct the calls".into())]),
    ]));
    let tools = Arc::new(EffectTools(root.clone()));
    let catalog = ToolSet::new([tools.clone() as Arc<dyn ToolSource>]).snapshot();
    let agent = Agent::new(scripts, tools, model());
    agent
        .submit(
            session.clone(),
            "try a command".into(),
            "test".into(),
            CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
    assert!(!root.join("effect").exists());
    let results = session
        .view()
        .unwrap()
        .messages
        .into_iter()
        .flat_map(|message| message.content)
        .filter_map(|part| match part {
            Content::ToolResult(result) => Some(result),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(results.len(), calls.len());
    assert!(results.iter().all(|result| {
        result.is_error
            && result.result["error"]
                .as_str()
                .is_some_and(|error| error.contains("valid JSON object"))
    }));
    for call in &calls {
        assert!(
            catalog
                .execute(crate::ToolInvocation::untracked(
                    call,
                    CancellationToken::new()
                ))
                .await
                .is_error
        );
        assert!(!root.join("effect").exists());
    }
    let valid = ToolCall {
        id: "valid".into(),
        name: "exec".into(),
        arguments: serde_json::json!({}),
        raw_arguments: None,
    };
    assert!(
        !catalog
            .execute(crate::ToolInvocation::untracked(
                &valid,
                CancellationToken::new()
            ))
            .await
            .is_error
    );
    assert_eq!(
        std::fs::read_to_string(root.join("effect")).unwrap(),
        "dispatched"
    );
    drop(session);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn compaction_projects_images_and_excludes_opaque_replay_from_its_budget() {
    for (vision, opaque) in [(true, false), (true, true), (false, true)] {
        let root =
            std::env::temp_dir().join(format!("ion-summary-input-probe-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir(&root).unwrap();
        let session = Arc::new(Session::create(root.join("session.sqlite"), Some(&root)).unwrap());
        let image = tiny_image();
        let (turn, _) = session
            .begin_turn_message(
                Message {
                    role: Role::User,
                    content: vec![
                        Content::Text("describe this image".into()),
                        Content::Image(image.clone()),
                    ],
                    provider_replay: None,
                },
                model(),
            )
            .unwrap();
        session
            .record_assistant(
                turn,
                Message {
                    role: Role::Assistant,
                    content: vec![Content::Text("image findings recorded".into())],
                    provider_replay: opaque.then(|| {
                        ion_ai::ProviderReplay::new(
                            model().provider,
                            "fixture",
                            serde_json::Value::String("x".repeat(32_768)),
                        )
                    }),
                },
                Usage::unknown(),
                false,
            )
            .unwrap();
        let before = session.view().unwrap().entries;
        let scripts = Arc::new(ScriptedModelService::new([response(vec![Content::Text(
            "summary".into(),
        )])]));
        let agent = Agent::new(scripts.clone(), Arc::new(TestTools::new(&root)), model())
            .with_limits(AgentLimits {
                max_request_bytes: 4_096,
                max_output_tokens: 128,
                image_input: vision,
                ..AgentLimits::default()
            });
        let outcome = agent
            .compact(None, session.clone(), CancellationToken::new(), |_| {})
            .await;
        let requests = scripts.requests();
        let typed_images = requests
            .iter()
            .flat_map(|r| &r.messages)
            .flat_map(|m| &m.content)
            .filter(|c| matches!(c, Content::Image(_)))
            .count();
        let image_as_text = requests
            .iter()
            .flat_map(|r| &r.messages)
            .flat_map(|m| &m.content)
            .any(|c| matches!(c, Content::Text(text) if text.contains(image.data())));
        assert!(outcome.unwrap());
        assert_eq!(requests.len(), 1);
        assert_eq!(typed_images, usize::from(vision));
        assert!(
            !image_as_text,
            "image bytes must not become plaintext transcript data"
        );
        assert!(
            requests[0]
                .messages
                .iter()
                .all(|m| m.provider_replay.is_none())
        );
        let after = session.view().unwrap();
        assert_eq!(&after.entries[..before.len()], before.as_slice());
        assert!(after.compacted_through.is_some());
        let context_before_reopen = session.context_messages().unwrap();
        let path = session.file_path().unwrap().to_path_buf();
        drop(session);
        let reopened = Arc::new(Session::open(&path).unwrap());
        assert_eq!(reopened.context_messages().unwrap(), context_before_reopen);
        drop(reopened);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test]
async fn failed_summary_does_not_change_the_context_projection() {
    let root = std::env::temp_dir().join(format!("ion-summary-fail-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    let session = Arc::new(Session::create(root.join("session.sqlite"), Some(&root)).unwrap());
    let (turn, _) = session.begin_turn("task".into(), model()).unwrap();
    session
        .record_assistant(
            turn,
            Message {
                role: Role::Assistant,
                content: vec![Content::Text("done".into())],
                provider_replay: None,
            },
            Usage::unknown(),
            false,
        )
        .unwrap();
    let before = session.context_messages().unwrap();
    let scripts = Arc::new(ScriptedModelService::new((0..3).map(|_| {
        Script::OpenError(ProviderError {
            kind: ProviderErrorKind::Server,
            message: "unavailable".into(),
            retry_after_ms: None,
        })
    })));
    let agent = Agent::new(scripts, Arc::new(TestTools::new(&root)), model());
    assert!(
        agent
            .compact(None, session.clone(), CancellationToken::new(), |_| {})
            .await
            .is_err()
    );
    assert_eq!(session.context_messages().unwrap(), before);
    assert_eq!(session.view().unwrap().compacted_through, None);
    drop(session);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn invalid_summary_reports_cause_without_changing_committed_context() {
    let cases = [
        (
            ResponseTermination::Incomplete(IncompleteReason::MaxOutputTokens),
            Role::Assistant,
            vec![Content::Text("partial".into())],
            "model output limit reached",
        ),
        (
            ResponseTermination::Incomplete(IncompleteReason::ContextLength),
            Role::Assistant,
            vec![Content::Text("partial".into())],
            "model context limit reached",
        ),
        (
            ResponseTermination::Incomplete(IncompleteReason::ContentFilter),
            Role::Assistant,
            vec![Content::Text("partial".into())],
            "provider content filter interrupted response",
        ),
        (
            ResponseTermination::Incomplete(IncompleteReason::Other(
                "untrusted\u{001b}provider detail".into(),
            )),
            Role::Assistant,
            vec![Content::Text("partial".into())],
            "provider ended response before completion",
        ),
        (
            ResponseTermination::Completed,
            Role::User,
            vec![Content::Text("not an assistant".into())],
            "response is not an assistant message",
        ),
        (
            ResponseTermination::Completed,
            Role::Assistant,
            vec![Content::ToolCall(ToolCall {
                id: "invalid-summary-call".into(),
                name: "write".into(),
                arguments: serde_json::json!({"path":"unexpected","content":"effect"}),
                raw_arguments: None,
            })],
            "response contains non-text content",
        ),
        (
            ResponseTermination::Completed,
            Role::Assistant,
            vec![
                Content::Thinking("not summary text".into()),
                Content::Text(" \n".into()),
            ],
            "response contains no summary text",
        ),
    ];
    for (termination, role, content, reason) in cases {
        let root =
            std::env::temp_dir().join(format!("ion-summary-invalid-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir(&root).unwrap();
        let session = Arc::new(Session::create(root.join("session.sqlite"), Some(&root)).unwrap());
        let (turn, _) = session.begin_turn("task".into(), model()).unwrap();
        session
            .record_assistant(
                turn,
                Message {
                    role: Role::Assistant,
                    content: vec![Content::Text("done".into())],
                    provider_replay: None,
                },
                Usage::unknown(),
                false,
            )
            .unwrap();
        let before = session.view().unwrap();
        let context = session.context_messages().unwrap();
        let scripts = Arc::new(ScriptedModelService::new([Script::Stream(vec![
            ModelStreamEvent::Completed(ModelResponse {
                message: Message {
                    role,
                    content,
                    provider_replay: None,
                },
                usage: Usage::unknown(),
                termination,
                returned_model: None,
            }),
        ])]));
        let agent = Agent::new(scripts, Arc::new(TestTools::new(&root)), model());
        let error = agent
            .compact(None, session.clone(), CancellationToken::new(), |_| {})
            .await
            .unwrap_err();
        assert!(matches!(error, AgentError::InvalidSummary(actual) if actual == reason));
        assert_eq!(
            error.to_string(),
            format!("model returned an invalid context summary: {reason}")
        );
        assert_eq!(
            error.end_reason(),
            TurnEndReason::Failed(format!("invalid_summary: {reason}"))
        );
        assert_eq!(session.context_messages().unwrap(), context);
        let after = session.view().unwrap();
        assert_eq!(&after.entries[..before.entries.len()], before.entries);
        assert!(
            matches!(&after.entries[before.entries.len()..], [SessionEntry::UncommittedUsage { purpose: crate::ModelUsagePurpose::Compaction, usage, .. }] if *usage == Usage::unknown())
        );
        assert_eq!(after.usage().uncommitted.observations, 1);
        assert!(!after.usage().total().has_complete_tokens());
        session.shutdown().await.unwrap();
        drop(session);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test]
async fn cancelled_summary_does_not_change_the_context_projection() {
    struct CancelOnCompletion(CancellationToken);

    impl ModelService for CancelOnCompletion {
        fn stream<'a>(
            &'a self,
            _request: &'a ModelRequest,
        ) -> BoxFuture<'a, Result<ion_ai::ModelStream, ProviderError>> {
            let stop = self.0.clone();
            Box::pin(async move {
                let events = futures_util::stream::once(async move {
                    stop.cancel();
                    Ok(ModelStreamEvent::Completed(ModelResponse {
                        message: Message {
                            role: Role::Assistant,
                            content: vec![Content::Text("valid summary".into())],
                            provider_replay: None,
                        },
                        usage: Usage::unknown(),
                        termination: ResponseTermination::Completed,
                        returned_model: Some("test".into()),
                    }))
                });
                Ok(Box::pin(events) as ion_ai::ModelStream)
            })
        }
    }

    let root = std::env::temp_dir().join(format!("ion-summary-cancel-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    let session = Arc::new(Session::create(root.join("session.sqlite"), Some(&root)).unwrap());
    let (turn, _) = session.begin_turn("task".into(), model()).unwrap();
    session
        .record_assistant(
            turn,
            Message {
                role: Role::Assistant,
                content: vec![Content::Text("done".into())],
                provider_replay: None,
            },
            Usage::unknown(),
            false,
        )
        .unwrap();
    let before = session.view().unwrap();
    let stop = CancellationToken::new();
    let agent = Agent::new(
        Arc::new(CancelOnCompletion(stop.clone())),
        Arc::new(TestTools::new(&root)),
        model(),
    );
    assert!(matches!(
        agent.compact(None, session.clone(), stop, |_| {}).await,
        Err(AgentError::Cancelled)
    ));
    let after = session.view().unwrap();
    assert_eq!(&after.entries[..before.entries.len()], before.entries);
    assert!(matches!(
        &after.entries[before.entries.len()..],
        [SessionEntry::UncommittedUsage {
            purpose: crate::ModelUsagePurpose::Compaction,
            ..
        }]
    ));
    assert_eq!(after.messages, before.messages);
    assert_eq!(after.compacted_through, None);
    drop(session);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn request_pressure_rebuild_rechecks_steering_and_stop() {
    for (byte_pressure, cancel) in [(true, false), (false, false), (false, true)] {
        let limits = if byte_pressure {
            AgentLimits {
                max_request_bytes: 3_200,
                ..AgentLimits::default()
            }
        } else {
            AgentLimits {
                context_window_tokens: Some(2048),
                max_output_tokens: 1024,
                ..AgentLimits::default()
            }
        };
        let root = std::env::temp_dir().join(format!("ion-pressure-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir(&root).unwrap();
        let session = Arc::new(Session::create(root.join("session.sqlite"), Some(&root)).unwrap());
        // Two settled exchanges leave a smaller valid summary cut. A single
        // oversized exchange need not fit once historical framing is charged.
        for task in ["first", "second"] {
            let (turn, _) = session.begin_turn(task.into(), model()).unwrap();
            session
                .record_assistant(
                    turn,
                    Message {
                        role: Role::Assistant,
                        content: vec![Content::Text("x".repeat(1_500))],
                        provider_replay: None,
                    },
                    Usage::unknown(),
                    false,
                )
                .unwrap();
        }
        let scripts = Arc::new(ScriptedModelService::new([
            response(vec![Content::Text("Earlier task completed.".into())]),
            response(vec![Content::Text("continued".into())]),
        ]));
        let agent = Agent::new(scripts.clone(), Arc::new(TestTools::new(&root)), model())
            .with_limits(limits);
        let steering = Arc::new(SteeringInbox::new(
            agent.limits(),
            crate::InputBudget::default(),
        ));
        let observed_steering = steering.clone();
        let stop = CancellationToken::new();
        let observed_stop = stop.clone();
        let guidance = "Inspect only; do not modify files.";
        let result = agent
            .submit_with_steering(
                session.clone(),
                "next".into(),
                "test".into(),
                stop,
                steering.clone(),
                move |event| {
                    if matches!(event, AgentEvent::ContextCompacted { .. }) {
                        if cancel {
                            observed_stop.cancel();
                        } else {
                            observed_steering.push(guidance.into()).unwrap();
                        }
                    }
                },
            )
            .await;
        let requests = scripts.requests();
        if cancel {
            assert!(matches!(result, Err(AgentError::Cancelled)));
            assert_eq!(
                requests.len(),
                1,
                "stop must precede the rebuilt coding request"
            );
            assert!(session.view().unwrap().unfinished.is_none());
        } else {
            assert_eq!(
                requests[1].messages.last(),
                Some(&user_text(guidance.into()))
            );
            assert_eq!(requests.len(), 2);
            assert_eq!(result.unwrap(), "continued");
        }
        assert!(requests[0].tools.is_empty());
        assert!(steering.take_uncommitted().is_empty());
        assert!(session.view().unwrap().compacted_through.is_some());
        drop(session);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test]
async fn compaction_uses_available_capacity_without_skipping_valid_settled_prefixes() {
    for (window, lengths, lose_access) in [
        (4096, vec![10], false),
        (42_000, vec![49_900, 13_400, 34_900], false),
        (42_000, vec![49_900, 13_400, 34_900], true),
    ] {
        let root =
            std::env::temp_dir().join(format!("ion-summary-capacity-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("session.sqlite");
        let session = Arc::new(Session::create(&path, Some(&root)).unwrap());
        let seed_service =
            Arc::new(ScriptedModelService::new(lengths.iter().map(|&length| {
                response(vec![Content::Text("b".repeat(length))])
            })));
        let seed_agent = Agent::new(seed_service, Arc::new(TestTools::new(&root)), model())
            .with_limits(AgentLimits {
                max_output_tokens: 100_000,
                ..AgentLimits::default()
            });
        for length in lengths {
            seed_agent
                .submit(
                    session.clone(),
                    "a".repeat(length),
                    "test".into(),
                    CancellationToken::new(),
                    |_| {},
                )
                .await
                .unwrap();
        }
        let before = session.view().unwrap().entries;
        let scripts = Arc::new(ScriptedModelService::new((0..3).map(|index| {
            if lose_access && index == 1 {
                Script::OpenError(ProviderError {
                    kind: ProviderErrorKind::Authentication,
                    message: "access revoked after the first chunk".into(),
                    retry_after_ms: None,
                })
            } else {
                response(vec![Content::Text("Retained settled history.".into())])
            }
        })));
        let agent = Agent::new(scripts.clone(), Arc::new(TestTools::new(&root)), model())
            .with_limits(AgentLimits {
                context_window_tokens: Some(window),
                ..AgentLimits::default()
            });
        let cuts = Arc::new(Mutex::new(Vec::new()));
        let observed_cuts = cuts.clone();
        let changed = agent
            .compact(
                None,
                session.clone(),
                CancellationToken::new(),
                move |event| {
                    if let AgentEvent::ContextCompacted { through_entry } = event {
                        observed_cuts.lock().unwrap().push(through_entry);
                    }
                },
            )
            .await;
        let cuts = cuts.lock().unwrap();
        let after = session.view().unwrap().entries;
        drop(session);
        let reopened = Arc::new(Session::open(&path).unwrap());
        let reopened_entries = reopened.view().unwrap().entries;
        drop(reopened);
        std::fs::remove_dir_all(root).unwrap();
        assert!(after.starts_with(&before));
        assert_eq!(reopened_entries, after);
        let requests = scripts.requests();
        if lose_access {
            assert!(
                matches!(changed, Err(AgentError::Provider(error)) if error.kind == ProviderErrorKind::Authentication)
            );
            assert_eq!(cuts.len(), 1, "first chunk committed before the refusal");
            assert!(after.len() > before.len());
            assert_eq!(requests.len(), 2, "no automatic replay on refusal");
            continue;
        }
        assert!(changed.unwrap(), "window {window}");
        if window == 4096 {
            assert_eq!(cuts.len(), 1);
            assert!(requests[0].controls.max_output_tokens > 0);
            assert!(requests[0].controls.max_output_tokens < 4096);
        } else {
            assert_eq!(cuts.len(), 2);
            assert!(cuts[0] < cuts[1]);
            assert_eq!(requests.len(), 2);
            assert_eq!(
                requests[0].messages[0].content.iter().filter(|part| {
                    matches!(part, Content::Text(text) if text.starts_with("Historical record:\n"))
                }).count(),
                2,
                "the first settled Turn must remain a candidate"
            );
        }
        for request in requests {
            assert_eq!(request.route.reason, ModelRouteReason::Auxiliary);
            assert!(request.tools.is_empty());
            assert_eq!(
                agent
                    .limits
                    .request_output_budget(&request, 4096, 0)
                    .unwrap(),
                Some(request.controls.max_output_tokens)
            );
        }
    }
}

#[tokio::test]
async fn long_saved_history_compacts_in_bounded_steps() {
    let root = std::env::temp_dir().join(format!("ion-long-context-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    let path = root.join("session.sqlite");
    let session = Arc::new(Session::create(&path, Some(&root)).unwrap());
    for index in 0..30 {
        let (turn, _) = session
            .begin_turn(format!("task {index}: {}", "a".repeat(240)), model())
            .unwrap();
        session
            .record_assistant(
                turn,
                Message {
                    role: Role::Assistant,
                    content: vec![Content::Text(format!(
                        "observed task {index}: {}",
                        "b".repeat(240)
                    ))],
                    provider_replay: None,
                },
                Usage::unknown(),
                false,
            )
            .unwrap();
    }
    let focus = "Retain observed effects and \"雪\" constraints, not guesses";
    let raw_before = session.view().unwrap().entries;
    let scripts = Arc::new(ScriptedModelService::new((0..40).map(|index| {
        response(vec![Content::Text(format!(
            "Summary through chunk {index}"
        ))])
    })));
    let agent = Agent::new(scripts.clone(), Arc::new(TestTools::new(&root)), model()).with_limits(
        AgentLimits {
            max_request_bytes: 2_000,
            ..AgentLimits::default()
        },
    );
    let cuts = Arc::new(Mutex::new(Vec::new()));
    let observed_cuts = cuts.clone();
    assert!(
        agent
            .compact(
                Some(focus.into()),
                session.clone(),
                CancellationToken::new(),
                move |event| {
                    if let AgentEvent::ContextCompacted { through_entry } = event {
                        observed_cuts.lock().unwrap().push(through_entry);
                    }
                }
            )
            .await
            .unwrap()
    );
    let cuts = cuts.lock().unwrap();
    assert!(cuts.len() > 1, "expected incremental summaries: {cuts:?}");
    assert!(cuts.windows(2).all(|pair| pair[0] < pair[1]));
    assert!(
        serde_json::to_vec(&session.context_messages().unwrap())
            .unwrap()
            .len()
            <= 1_000
    );
    assert_eq!(
        session.view().unwrap().entries.len(),
        raw_before.len() + cuts.len()
    );
    assert_eq!(
        &session.view().unwrap().entries[..raw_before.len()],
        raw_before.as_slice()
    );
    assert!(scripts.requests().iter().all(|request| {
        request.tools.is_empty()
            && serde_json::to_vec(request).unwrap().len() <= 2_000
            && request.messages[0]
                .content
                .iter()
                .any(|part| matches!(part, Content::Text(text) if text.contains(focus)))
    }));
    drop(session);
    let reopened = Arc::new(Session::open(&path).unwrap());
    assert_eq!(
        reopened.view().unwrap().compacted_through,
        cuts.last().copied()
    );
    assert_eq!(
        reopened.view().unwrap().entries.len(),
        raw_before.len() + cuts.len()
    );
    drop(reopened);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn oversized_input_is_rejected_before_turn_admission() {
    let root = std::env::temp_dir().join(format!("ion-input-bound-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    let session = Arc::new(Session::create(root.join("session.sqlite"), Some(&root)).unwrap());
    let scripts = Arc::new(ScriptedModelService::new([response(vec![Content::Text(
        "small input accepted".into(),
    )])]));
    let agent = Agent::new(scripts.clone(), Arc::new(TestTools::new(&root)), model()).with_limits(
        AgentLimits {
            max_request_bytes: 2_048,
            ..AgentLimits::default()
        },
    );
    for prompt in ["x".repeat(2_049), "\0".repeat(400)] {
        let accepted = Arc::new(Mutex::new(false));
        let observed_accepted = accepted.clone();
        let result = agent
            .submit(
                session.clone(),
                prompt,
                String::new(),
                CancellationToken::new(),
                move |event| {
                    *observed_accepted.lock().unwrap() |=
                        matches!(event, AgentEvent::TurnAccepted { .. });
                },
            )
            .await;
        assert!(matches!(
            result,
            Err(AgentError::InputTooLarge {
                max_encoded_bytes: 2_048
            })
        ));
        assert!(!*accepted.lock().unwrap());
        assert!(session.view().unwrap().entries.is_empty());
        assert!(scripts.requests().is_empty());
    }
    assert_eq!(
        agent
            .submit(
                session.clone(),
                "small".into(),
                String::new(),
                CancellationToken::new(),
                |_| {}
            )
            .await
            .unwrap(),
        "small input accepted"
    );
    assert_eq!(scripts.requests().len(), 1);
    drop(session);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn oversized_atomic_turn_reports_capacity_without_changing_history() {
    let root = std::env::temp_dir().join(format!("ion-atomic-context-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    let session = Arc::new(Session::create(root.join("session.sqlite"), Some(&root)).unwrap());
    let (turn, _) = session.begin_turn("x".repeat(4_000), model()).unwrap();
    session
        .record_assistant(
            turn,
            Message {
                role: Role::Assistant,
                content: vec![Content::Text("done".into())],
                provider_replay: None,
            },
            Usage::unknown(),
            false,
        )
        .unwrap();
    let before = session.view().unwrap().entries;
    let scripts = Arc::new(ScriptedModelService::new([]));
    let agent = Agent::new(scripts.clone(), Arc::new(TestTools::new(&root)), model()).with_limits(
        AgentLimits {
            max_request_bytes: 2_000,
            ..AgentLimits::default()
        },
    );
    assert!(matches!(
        agent
            .compact(None, session.clone(), CancellationToken::new(), |_| {})
            .await,
        Err(AgentError::ContextTooLarge)
    ));
    assert!(scripts.requests().is_empty());
    assert_eq!(session.view().unwrap().entries, before);
    drop(session);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn visible_partial_output_is_not_silently_replayed_after_overflow() {
    let root = std::env::temp_dir().join(format!("ion-partial-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    let session = Arc::new(Session::create(root.join("session.sqlite"), Some(&root)).unwrap());
    let scripts = Arc::new(ScriptedModelService::new([
        response(vec![Content::Text("first result".into())]),
        Script::Stream(vec![
            ModelStreamEvent::TextDelta {
                block: 0,
                text: "partial".into(),
            },
            ModelStreamEvent::Completed(ModelResponse {
                message: Message {
                    role: Role::Assistant,
                    content: vec![Content::Text("partial".into())],
                    provider_replay: None,
                },
                usage: Usage::unknown(),
                termination: ResponseTermination::Incomplete(IncompleteReason::ContextLength),
                returned_model: Some("test".into()),
            }),
        ]),
    ]));
    let agent = Agent::new(scripts.clone(), Arc::new(TestTools::new(&root)), model());
    agent
        .submit(
            session.clone(),
            "first".into(),
            "test".into(),
            CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
    assert!(
        agent
            .submit(
                session.clone(),
                "second".into(),
                "test".into(),
                CancellationToken::new(),
                |_| {},
            )
            .await
            .is_err()
    );
    assert_eq!(scripts.requests().len(), 2);
    assert_eq!(session.view().unwrap().compacted_through, None);
    drop(session);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn incomplete_tool_call_is_reported_without_reexecution() {
    let root = std::env::temp_dir().join(format!("ion-agent-interrupt-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    let path = root.join("session.sqlite");
    let session = Arc::new(Session::create(&path, Some(&root)).unwrap());
    let (turn, _) = session.begin_turn("first".into(), model()).unwrap();
    session
        .record_assistant(
            turn,
            Message {
                role: Role::Assistant,
                content: vec![Content::ToolCall(ToolCall {
                    id: "missing".into(),
                    name: "write".into(),
                    arguments: serde_json::json!({"path":"should-not-exist","content":"wrong"}),
                    raw_arguments: None,
                })],
                provider_replay: None,
            },
            Usage::unknown(),
            false,
        )
        .unwrap();
    drop(session);
    let reopened = Arc::new(Session::open(&path).unwrap());
    let scripts = Arc::new(ScriptedModelService::new([response(vec![Content::Text(
        "inspected".into(),
    )])]));
    let agent = Agent::new(scripts, Arc::new(TestTools::new(&root)), model());
    let interrupted = Arc::new(Mutex::new(0));
    let observed_interrupted = interrupted.clone();
    agent
        .submit(
            reopened.clone(),
            "inspect first".into(),
            "test".into(),
            CancellationToken::new(),
            move |event| {
                if let AgentEvent::InterruptedCalls(count) = event {
                    *observed_interrupted.lock().unwrap() = count;
                }
            },
        )
        .await
        .unwrap();
    assert_eq!(*interrupted.lock().unwrap(), 1);
    assert!(!root.join("should-not-exist").exists());
    assert!(matches!(
        &reopened.view().unwrap().messages[1].content[0],
        Content::ToolCall(_)
    ));
    assert!(matches!(
        &reopened.view().unwrap().messages[2].content[0],
        Content::ToolResult(_)
    ));
    drop(reopened);
    std::fs::remove_dir_all(root).unwrap();
}
