use futures_util::future::BoxFuture;
use ion_ai::{
    Content, Message, ModelRef, ModelResponse, ModelStreamEvent, Reasoning, ResponseTermination,
    Role, Script, ScriptedModelService, ToolCall, ToolSpec, Usage,
};
use ion_core::{
    Agent, AgentError, OperationError, RequestKey, Session, SessionEntry, SessionError,
    SubmissionRequest, ToolDefinition, ToolExecutor, ToolExposure, ToolInvocation, ToolOutput,
    ToolPresentation, ToolRegistration, ToolSelection, ToolSource, TurnEndReason,
};
use serde_json::json;
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct Orders(AtomicUsize);

impl ToolSource for Orders {
    fn registrations(self: Arc<Self>) -> Vec<ToolRegistration> {
        vec![ToolRegistration::new(
            ToolDefinition {
                spec: ToolSpec {
                    name: "order_status".into(),
                    description: "Look up an order's current status".into(),
                    input_schema: json!({
                        "type": "object",
                        "properties": {"order_id": {"type": "integer"}},
                        "required": ["order_id"],
                        "additionalProperties": false,
                    }),
                },
                result_schema: None,
                presentation: ToolPresentation::external(),
                exposure: ToolExposure::Direct,
            },
            self,
        )]
    }
}

impl ToolExecutor for Orders {
    fn execute<'a>(&'a self, invocation: ToolInvocation<'a>) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            assert!(invocation.origin().is_some());
            assert_eq!(invocation.call().arguments, json!({"order_id":42}));
            self.0.fetch_add(1, Ordering::SeqCst);
            ToolOutput::success(json!({"order_id":42,"status":"shipped"}))
        })
    }
}

fn response(content: Content) -> Script {
    Script::Stream(vec![ModelStreamEvent::Completed(ModelResponse {
        message: Message {
            role: Role::Assistant,
            content: vec![content],
            provider_replay: None,
        },
        usage: Usage::unknown(),
        termination: ResponseTermination::Completed,
        returned_model: None,
    })])
}

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn domain_tools_work_without_a_coding_workspace_and_reopen_passively() {
    let root = Scratch(std::env::temp_dir().join(format!("ion-domain-{}", uuid::Uuid::now_v7())));
    std::fs::create_dir(&root.0).unwrap();
    let path = root.0.join("orders.sqlite");
    let session = Arc::new(Session::create(&path, None).unwrap());
    assert!(session.is_persisted());
    let orders = Arc::new(Orders::default());
    let service = Arc::new(ScriptedModelService::new([
        response(Content::ToolCall(ToolCall {
            id: "lookup".into(),
            name: "order_status".into(),
            arguments: json!({"order_id":42}),
            raw_arguments: None,
        })),
        response(Content::Text("Order 42 has shipped.".into())),
        response(Content::Text(
            "It has shipped, as previously observed.".into(),
        )),
    ]));
    let agent = Agent::new(
        service.clone(),
        orders.clone(),
        ModelRef {
            provider: "test".into(),
            model: "orders".into(),
        },
    );
    for (prompt, expected) in [
        ("Check order 42", "Order 42 has shipped."),
        (
            "Restate the observed status",
            "It has shipped, as previously observed.",
        ),
    ] {
        assert_eq!(
            agent
                .submit(
                    session.clone(),
                    prompt.into(),
                    "Use the order tools.".into(),
                    CancellationToken::new(),
                    |_| {}
                )
                .await
                .unwrap(),
            expected
        );
    }
    assert_eq!(orders.0.load(Ordering::SeqCst), 1);
    let requests = service.requests();
    assert_eq!(requests.len(), 3);
    assert!(
        requests[0]
            .tools
            .iter()
            .any(|spec| spec.name == "order_status")
    );
    for request in &requests[1..] {
        assert!(
            request.messages.iter().flat_map(|message| &message.content).any(|content| {
                matches!(content, Content::ToolResult(result)
                    if result.result == json!({"order_id":42,"status":"shipped"}) && !result.is_error)
            })
        );
    }
    let before = session.view().unwrap();
    assert!(before.cwd.is_none());
    assert_eq!(
        before
            .entries
            .iter()
            .filter(|entry| matches!(
                entry,
                SessionEntry::TurnEnded {
                    reason: TurnEndReason::Completed,
                    ..
                }
            ))
            .count(),
        2
    );
    session.shutdown().await.unwrap();
    drop(session);
    let reopened = Session::open(&path).unwrap();
    let after = reopened.view().unwrap();
    assert!(after.cwd.is_none());
    assert_eq!(
        serde_json::to_value(&after.entries).unwrap(),
        serde_json::to_value(&before.entries).unwrap()
    );
    assert_eq!(orders.0.load(Ordering::SeqCst), 1);
    assert_eq!(service.requests().len(), 3);
    reopened.shutdown().await.unwrap();
}

#[tokio::test]
async fn in_memory_bound_admits_and_reconciles_a_keyed_turn_without_a_journal_file() {
    let root = Scratch(std::env::temp_dir().join(format!("ion-memory-{}", uuid::Uuid::new_v4())));
    let cwd = root.0.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let alias = cwd.join("..");
    assert!(matches!(
        Session::in_memory(Some(&std::env::current_exe().unwrap())),
        Err(SessionError::InvalidWorkingDirectory)
    ));

    let model = ModelRef {
        provider: "test".into(),
        model: "orders".into(),
    };
    let selection = ToolSelection::include(["order_status".into()]);
    let session = Arc::new(
        Session::in_memory_bound(
            Some(&alias),
            selection.clone(),
            model.clone(),
            Reasoning::Low,
        )
        .unwrap(),
    );
    assert_eq!(
        session.cwd(),
        Some(root.0.canonicalize().unwrap().as_path())
    );
    assert!(!session.is_persisted());
    assert!(matches!(
        session.file_path(),
        Err(SessionError::FileLocationRequired)
    ));
    let before = session.view().unwrap();
    assert_eq!(before.last_model.as_ref(), Some(&model));
    assert_eq!(before.reasoning, Reasoning::Low);
    assert_eq!(session.tool_selection(), Some(&selection));
    assert!(matches!(before.entries.as_slice(), [
        SessionEntry::ToolSelection { selection: stored },
        SessionEntry::ModelSelected { model: chosen },
        SessionEntry::ReasoningSelected { reasoning: Reasoning::Low },
    ] if stored == &selection && chosen == &model));

    let service = Arc::new(ScriptedModelService::new([
        response(Content::ToolCall(ToolCall {
            id: "lookup".into(),
            name: "order_status".into(),
            arguments: json!({"order_id":42}),
            raw_arguments: None,
        })),
        response(Content::Text("Order 42 has shipped.".into())),
    ]));
    let orders = Arc::new(Orders::default());
    let request = SubmissionRequest {
        key: RequestKey::new("orders".into(), "one".into()).unwrap(),
        input: Message::user_input("Check order 42".into(), []),
    };
    let agent = Agent::new(service.clone(), orders.clone(), model);
    // This scripted adapter has no explicit reasoning controls. The saved
    // preference above is observable until selecting the supported default.
    agent
        .select_reasoning(&session, Reasoning::ProviderDefault)
        .unwrap();
    let submit = async |request| {
        agent
            .submit_request::<_, ()>(
                session.clone(),
                request,
                "Use the order tools.".into(),
                CancellationToken::new(),
                None,
                |_| {},
            )
            .await
    };
    let admitted = submit(request.clone()).await.unwrap();
    assert_eq!(admitted.receipt.session, session.id());
    assert_eq!(
        admitted.operation.unwrap().await.unwrap(),
        "Order 42 has shipped."
    );
    let requests = service.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].controls.reasoning, Reasoning::ProviderDefault);
    assert_eq!(
        requests[0].provider_session_id,
        Some(session.provider_session_id().to_string())
    );
    assert_eq!(requests[0].tools[0].name, "order_status");
    assert!(requests[1].messages.iter().flat_map(|m| &m.content).any(|part|
        matches!(part, Content::ToolResult(result) if !result.is_error && result.result == json!({"order_id":42,"status":"shipped"}))
    ));

    let reader = session.reader().unwrap();
    let retirement = session.retirement();
    session.shutdown().await.unwrap();
    assert!(matches!(
        session.io(),
        Err(SessionError::Operation(OperationError::Closed))
    ));
    let duplicate = submit(request.clone()).await.unwrap();
    assert!(duplicate.operation.is_none());
    assert_eq!(duplicate.receipt.turn, admitted.receipt.turn);
    assert_eq!(duplicate.receipt.end, Some(TurnEndReason::Completed));
    let mut conflict = request.clone();
    conflict.input = Message::user_input("different".into(), []);
    assert!(matches!(
        submit(conflict).await,
        Err(AgentError::Session(SessionError::RequestConflict))
    ));
    assert_eq!(orders.0.load(Ordering::SeqCst), 1);
    assert_eq!(service.requests().len(), 2);
    let final_view = reader.view().await.unwrap();
    assert_eq!(
        final_view.last_end,
        Some((admitted.receipt.turn, TurnEndReason::Completed))
    );
    assert_eq!(final_view.last_context.unwrap().tools, requests[1].tools);
    assert_eq!(
        reader.last_completed_answer().await.unwrap().as_deref(),
        Some("Order 42 has shipped.")
    );
    assert_eq!(
        reader
            .reconcile_request(&request.key, &request.input)
            .await
            .unwrap(),
        Some(duplicate.receipt)
    );

    let prior_ids = (session.id(), session.provider_session_id());
    drop(reader);
    drop(session);
    retirement.join().await.unwrap();
    let fresh = Session::in_memory(Some(&alias)).unwrap();
    assert_ne!(fresh.id(), prior_ids.0);
    assert_ne!(fresh.provider_session_id(), prior_ids.1);
    assert!(fresh.request_receipt(&request.key).unwrap().is_none());
    assert_eq!(std::fs::read_dir(&root.0).unwrap().count(), 1);
    assert_eq!(std::fs::read_dir(&cwd).unwrap().count(), 0);
}
