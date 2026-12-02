use super::*;
use crate::{ChatGptModel, ChatGptPlan, Host, HttpWire, Selection, catalog::ModelCapabilities};
use ion_ai::{
    BoxFuture, Content, GenerationControls, Message, ModelRef, ModelRequest, ModelRoute,
    ModelRouteReason, PromptCacheIntent, ProviderErrorKind, Reasoning, Role, ToolChoice, ToolSpec,
};
use ion_core::{
    ToolActivityKind, ToolDefinition, ToolExecutor, ToolExposure, ToolInvocation, ToolOutput,
    ToolPresentation, ToolRegistration, ToolSet, ToolSource,
};
use tokio::io::AsyncWriteExt;

const MODEL: &str = "account-one-model";
const OTHER_MODEL: &str = "account-two-model";

fn controls() -> GenerationControls {
    GenerationControls {
        max_output_tokens: 1024,
        temperature: None,
        top_p: None,
        reasoning: Reasoning::ProviderDefault,
        tool_choice: ToolChoice::Auto,
        parallel_tool_calls: true,
    }
}

fn plan(fixture: &Fixture, profile: &ProfileId, peer: &Loopback) -> ChatGptPlan {
    let base = format!("http://{}", peer.listener.local_addr().unwrap());
    ChatGptPlan::for_fixture(fixture.store.clone(), profile.clone(), &base)
}

async fn authorized_request(
    peer: &Loopback,
    line: &str,
    profile: &ProfileId,
) -> (tokio::net::TcpStream, String) {
    let (socket, head, body) = read_request(&peer.listener).await;
    assert_eq!(head.lines().next(), Some(line));
    let headers: BTreeMap<_, _> = head
        .lines()
        .skip(1)
        .filter_map(|line| line.split_once(':'))
        .map(|(key, value)| (key.to_ascii_lowercase(), value.trim()))
        .collect();
    assert_eq!(
        headers.get("authorization").copied(),
        Some(format!("Bearer access:{profile}").as_str())
    );
    assert!(
        !headers.contains_key("x-api-key")
            && !headers.contains_key("openai-organization")
            && !headers.contains_key("openai-project")
    );
    (socket, body)
}

async fn list(peer: &Loopback, profile: &ProfileId, value: Value) {
    let (mut socket, body) = authorized_request(peer, "GET /v1/models HTTP/1.1", profile).await;
    assert!(body.is_empty());
    reply(&mut socket, "200 OK", "", &value.to_string()).await;
}

fn listed(slug: &str, display_name: &str) -> Value {
    json!({"visibility":"list","slug":slug,"display_name":display_name})
}

async fn write_sse(socket: &mut tokio::net::TcpStream, event: &Value) {
    let body = format!("data: {event}\n\n");
    let header = format!(
        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: text/event-stream\r\nx-request-id: req_fixture\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    socket.write_all(header.as_bytes()).await.unwrap();
    socket.write_all(body.as_bytes()).await.unwrap();
}

fn complete(id: &str, item: Value) -> Value {
    json!({"type":"response.completed","response":{"id":id,"model":MODEL,"status":"completed","output":[item]}})
}

struct Echo;

impl ToolExecutor for Echo {
    fn execute<'a>(&'a self, invocation: ToolInvocation<'a>) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move { ToolOutput::success(invocation.call().arguments.clone()) })
    }
}

impl ToolSource for Echo {
    fn registrations(self: Arc<Self>) -> Vec<ToolRegistration> {
        vec![ToolRegistration::new(
            ToolDefinition {
                spec: ToolSpec {
                    name: "echo".into(),
                    description: "Return the given text".into(),
                    input_schema: json!({"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}),
                },
                result_schema: None,
                presentation: ToolPresentation::argument(ToolActivityKind::Read, "text"),
                exposure: ToolExposure::Direct,
            },
            self,
        )]
    }
}

#[tokio::test]
async fn saved_binding_checks_the_exact_account_and_model_only_on_access() {
    let fixture = Fixture::new().await;
    let peer = Loopback::new().await;
    let profile = fixture.install(CLIENT, 3600, None).await;
    let other = fixture.install("oaiapp_ion_unrelated", 3600, None).await;
    let base = format!("http://{}", peer.listener.local_addr().unwrap());
    let model = ModelRef {
        provider: fixture.store.plan_provider(&profile),
        model: MODEL.into(),
    };
    let saved = ChatGptModel::saved_for_fixture(fixture.root(), model.clone(), &base);
    let missing_root = fixture.dir.join("missing");
    let missing = ChatGptModel::saved_for_fixture(missing_root.clone(), model.clone(), &base);
    assert_eq!(saved.identity(), &model);
    assert!(saved.profile().is_none());
    assert!(!missing_root.exists());
    assert_eq!(
        missing.service().validate_access().await.unwrap_err().kind,
        ProviderErrorKind::Authentication
    );
    assert!(!missing_root.exists());
    let service = saved.service();
    let (result, ()) = tokio::join!(
        service.validate_access(),
        list(
            &peer,
            &profile,
            json!({"models": [listed(OTHER_MODEL, "Other model")]})
        )
    );
    assert!(result.unwrap_err().message.contains("not listed"));
    assert!(saved.profile().is_none());
    let (result, ()) = tokio::join!(
        service.validate_access(),
        list(
            &peer,
            &profile,
            json!({"models": [listed(MODEL, "Plan model")]})
        )
    );
    result.unwrap();
    assert_eq!(saved.profile(), Some(&profile));
    assert_ne!(saved.profile(), Some(&other));
    // No repeat catalog lookup during ordinary valid access checks.
    timeout(Duration::from_millis(500), service.validate_access())
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn account_catalog_owns_binding_and_coding_turn_stops_after_sign_out() {
    let fixture = Fixture::new().await;
    let stop = &fixture.stop;
    let peer = Loopback::new().await;
    let first = fixture.install(CLIENT, 3600, None).await;
    let second = fixture
        .install("oaiapp_ion_fixture_second", 3600, None)
        .await;
    assert_ne!(first, second);
    let plan_a = plan(&fixture, &first, &peer);
    let plan_b = plan(&fixture, &second, &peer);
    let (a, ()) = tokio::join!(
        plan_a.models(stop),
        list(
            &peer,
            &first,
            json!({"models":[
                listed(MODEL, "Plan model"), {"visibility":"hidden","slug":"hidden"}, listed("alpha", "Alpha")
            ]})
        )
    );
    let a = a.unwrap();
    assert_eq!(
        a.entries()
            .iter()
            .map(|model| model.slug())
            .collect::<Vec<_>>(),
        [MODEL, "alpha"]
    );
    assert_eq!(a.entries()[0].display_name(), "Plan model");
    assert!(a.bind("hidden").is_err());
    assert!(a.bind(OTHER_MODEL).is_err());
    let (b, ()) = tokio::join!(
        plan_b.models(stop),
        list(
            &peer,
            &second,
            json!({"models":[listed(OTHER_MODEL, "Other model"), listed(MODEL, "Same slug")]})
        )
    );
    let b = b.unwrap();
    let bound = a.bind(MODEL).unwrap();
    let identity = bound.identity();
    assert_ne!(b.bind(MODEL).unwrap().identity(), identity);
    assert!(!identity.provider.contains(CLIENT));
    assert!(
        bound
            .service()
            .validate_controls(
                &ModelRef {
                    provider: "openai".into(),
                    model: MODEL.into()
                },
                &controls()
            )
            .is_err()
    );
    let host = Host::new(fixture.dir.clone(), fixture.dir.clone());
    assert!(
        host.agent(
            &Selection {
                provider: identity.provider.clone(),
                model: MODEL.into(),
                endpoint: "http://127.0.0.1:1/v1/responses".into(),
                wire: HttpWire::OpenAiResponses,
                api_key_env: None,
                gateway: Default::default(),
                max_output_tokens: 1024,
                context_window_tokens: None,
                requires_key: true,
                image_input: false,
                capabilities: ModelCapabilities::conservative(),
            },
            Arc::new(ToolSet::new([]))
        )
        .is_err()
    );

    use crate::{
        Application, BindingChange, CodingApplication, CodingModel, SessionOptions, SessionTarget,
    };
    let host = Arc::new(host);
    let application = CodingApplication::new(host.clone(), Some(Arc::new(Echo)))
        .with_tool_selection(ion_core::ToolSelection::include(["echo".to_owned()]));
    let second_plan = b.bind(MODEL).unwrap();
    let cwd = fixture.dir.canonicalize().unwrap();
    let mut startup = application.open_session(
        SessionTarget::Create(cwd.join("turn.sqlite")),
        cwd.clone(),
        CodingModel::ChatGpt(second_plan.clone()),
        SessionOptions::default(),
        host.resources(&cwd).unwrap(),
        stop.clone(),
    );
    let setup = startup.join().await.unwrap();
    let session = setup.session().clone();
    assert_eq!(setup.agent().model(), second_plan.identity());
    assert_eq!(
        session.model_preference().unwrap().as_ref(),
        Some(second_plan.identity())
    );
    assert_ne!(setup.agent().model(), identity);
    let mut control = setup.into_control::<()>();
    let switch = control
        .start_binding(BindingChange::SelectPlanModel(bound.clone()))
        .unwrap();
    control.join_binding(switch).await.unwrap().result.unwrap();
    let agent = control.agent().clone();
    assert_eq!(agent.model(), identity);
    assert_eq!(session.model_preference().unwrap().as_ref(), Some(identity));
    host.models()
        .save_default_identity(agent.model().clone())
        .unwrap();
    let default = host.models().choose_default(host.credentials()).unwrap();
    assert!(matches!(&default, CodingModel::ChatGpt(saved) if saved.profile().is_none()));
    assert_eq!(&default.identity(), identity);
    assert!(!host.config_root().join("chatgpt").exists());
    let from_default = application.runtime(Some(&fixture.dir), None, None).unwrap();
    assert_eq!(from_default.agent.model(), identity);
    let (answer, ()) = tokio::join!(
        agent.submit(
            session.clone(),
            "Use the tool".into(),
            "Use local tools".into(),
            stop.clone(),
            |_| {}
        ),
        async {
            let (mut socket, request) =
                authorized_request(&peer, "POST /v1/responses HTTP/1.1", &first).await;
            let body: Value = serde_json::from_str(&request).unwrap();
            assert_eq!(body["model"], MODEL);
            assert_eq!(body["stream"], true);
            assert_eq!(body["store"], false);
            assert!(body["input"].is_array());
            for field in [
                "max_output_tokens",
                "previous_response_id",
                "temperature",
                "top_p",
                "service_tier",
            ] {
                assert!(body.get(field).is_none(), "unsupported field {field}");
            }
            assert_eq!(body["tools"][0]["type"], "namespace");
            assert_eq!(body["tools"][0]["name"], "ion");
            assert!(
                body["tools"][0]["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|tool| tool["name"] == "echo")
            );
            let call = json!({"type":"function_call","namespace":"ion","name":"echo","id":"fc_1","call_id":"call_1","status":"completed","arguments":"{\"text\":\"plan-tool\"}"});
            write_sse(&mut socket, &complete("resp_tool", call.clone())).await;
            drop(socket);
            let (mut socket, request) =
                authorized_request(&peer, "POST /v1/responses HTTP/1.1", &first).await;
            let body: Value = serde_json::from_str(&request).unwrap();
            let input = body["input"].as_array().unwrap();
            assert!(input.contains(&call));
            let result = input
                .iter()
                .find(|item| item["type"] == "function_call_output")
                .unwrap();
            assert_eq!(result["call_id"], "call_1");
            assert!(result["output"].as_str().unwrap().contains("plan-tool"));
            write_sse(&mut socket, &complete("resp_text", json!({"type":"message","id":"msg_1","role":"assistant","status":"completed","content":[{"type":"output_text","text":"answer"}]}))).await;
        }
    );
    assert_eq!(answer.unwrap(), "answer");
    assert_eq!(session.model_preference().unwrap().as_ref(), Some(identity));

    let provider = peer.provider();
    let (outcome, ()) = tokio::join!(
        fixture.store.disconnect_at(&first, &provider, stop),
        async {
            let (mut socket, _) = peer.request("GET /discovery HTTP/1.1").await;
            reply(&mut socket, "503 Service Unavailable", "", "").await;
        }
    );
    assert_eq!(outcome.unwrap(), Disconnect::RemoteUnconfirmed);
    let before = session.view().unwrap().entries;
    assert!(agent.context_report(&session, "inspect only").is_ok());
    let failure = bound.service().validate_access().await.unwrap_err();
    assert_eq!(failure.kind, ProviderErrorKind::Authentication);
    assert!(
        failure
            .message
            .contains(&format!("`ion chatgpt login {first}`"))
    );
    assert!(failure.message.contains("`ion inspect` works offline"));
    assert!(
        agent
            .submit(
                session.clone(),
                "Do not accept".into(),
                String::new(),
                stop.clone(),
                |_| {}
            )
            .await
            .is_err()
    );
    assert_eq!(session.view().unwrap().entries, before);
    let switch = control
        .start_binding(BindingChange::SelectPlanModel(b.bind(MODEL).unwrap()))
        .unwrap();
    control.join_binding(switch).await.unwrap().result.unwrap();
    let selected = control.agent().model().clone();
    assert_ne!(&selected, identity);
    let before = session.view().unwrap().entries;
    let failed = control
        .start_binding(BindingChange::SelectPlanModel(bound.clone()))
        .unwrap();
    assert!(control.join_binding(failed).await.unwrap().result.is_err());
    assert_eq!(control.agent().model(), &selected);
    assert_eq!(session.view().unwrap().entries, before);
    // The exact saved default cannot drift to the other signed-in account,
    // even when it exposes the same slug and was selected in this Session.
    let saved = host.models().choose_default(host.credentials()).unwrap();
    assert_eq!(&saved.identity(), identity);
    let base = format!("http://{}", peer.listener.local_addr().unwrap());
    let restored = ChatGptModel::saved_for_fixture(fixture.root(), saved.identity(), &base);
    assert_eq!(
        restored.validate_access(stop).await.unwrap_err().kind,
        ProviderErrorKind::Authentication
    );
    peer.none().await;
    assert!(control.shutdown().await.cleanup_errors.is_empty());
    session.shutdown().await.unwrap();
    application.owner().unwrap().join_shutdown().await.unwrap();
}

#[tokio::test]
async fn discovery_rejects_redirects_and_unexpected_catalogs() {
    let fixture = Fixture::new().await;
    let stop = &fixture.stop;
    let peer = Loopback::new().await;
    let sink = Loopback::new().await;
    let profile = fixture.install(CLIENT, 3600, None).await;
    let plan = plan(&fixture, &profile, &peer);
    let (result, ()) = tokio::join!(plan.models(stop), async {
        let (mut socket, _) = authorized_request(&peer, "GET /v1/models HTTP/1.1", &profile).await;
        reply(
            &mut socket,
            "307 Temporary Redirect",
            &format!("Location: {}\r\nx-request-id: req_redirect\r\n", sink.token),
            "",
        )
        .await;
    });
    let failure = result.err().unwrap();
    assert!(failure.message.contains("HTTP 307") && failure.message.contains("req_redirect"));
    sink.none().await;
    peer.none().await;
    for invalid in [
        json!({"data":[]}),
        json!({"models":[listed(MODEL, "One"), listed(MODEL, "Ambiguous")]}),
    ] {
        let (result, ()) = tokio::join!(plan.models(stop), list(&peer, &profile, invalid));
        assert_eq!(
            result.err().unwrap().kind,
            ProviderErrorKind::InvalidRequest
        );
    }
}

#[tokio::test]
async fn plan_failures_preserve_admission_status_and_streamed_usage_limits() {
    use futures_util::StreamExt;

    let fixture = Fixture::new().await;
    let stop = &fixture.stop;
    let peer = Loopback::new().await;
    let profile = fixture.install(CLIENT, 3600, None).await;
    let plan = plan(&fixture, &profile, &peer);
    let (models, ()) = tokio::join!(
        plan.models(stop),
        list(
            &peer,
            &profile,
            json!({"models":[listed(MODEL, "Plan model")]})
        )
    );
    let bound = models.unwrap().bind(MODEL).unwrap();
    let identity = bound.identity();
    let service = bound.service();
    let mut request = ModelRequest {
        route: ModelRoute::direct(identity.clone(), ModelRouteReason::UserRequest),
        provider_session_id: None,
        instructions: None,
        messages: vec![Message {
            role: Role::User,
            content: vec![Content::Text("hello".into())],
            provider_replay: None,
        }],
        tools: Vec::new(),
        context_timeline: None,
        prompt_cache: PromptCacheIntent::Reusable,
        controls: controls(),
    };
    request.controls.temperature = Some(0.5);
    assert_eq!(
        service
            .validate_controls(identity, &request.controls)
            .unwrap_err()
            .kind,
        ProviderErrorKind::Unsupported
    );
    assert_eq!(
        service.stream(&request).await.err().unwrap().kind,
        ProviderErrorKind::Unsupported
    );
    request.controls.temperature = None;

    request.route.effective.provider = "openai".into();
    assert_eq!(
        service.stream(&request).await.err().unwrap().kind,
        ProviderErrorKind::InvalidRequest
    );
    request.route.effective = identity.clone();
    peer.none().await;

    let (status, ()) = tokio::join!(service.stream(&request), async {
        let (mut socket, _) =
            authorized_request(&peer, "POST /v1/responses HTTP/1.1", &profile).await;
        reply(
            &mut socket,
            "401 Unauthorized",
            "x-request-id: req_401\r\n",
            &json!({"detail": format!("The signed permission was not accepted (access:{profile})")})
                .to_string(),
        )
        .await;
    });
    let error = status.err().unwrap();
    assert_eq!(error.kind, ProviderErrorKind::Authentication);
    for field in [
        "HTTP 401",
        "The signed permission was not accepted",
        "req_401",
        "[redacted]",
    ] {
        assert!(error.message.contains(field));
    }
    assert!(
        error
            .message
            .contains(&format!("`ion chatgpt login {profile}`"))
    );
    assert!(!error.message.contains(&format!("access:{profile}")));

    let (stream, ()) = tokio::join!(service.stream(&request), async {
        let (mut socket, _) =
            authorized_request(&peer, "POST /v1/responses HTTP/1.1", &profile).await;
        write_sse(&mut socket, &json!({"type":"response.failed","response":{"id":"resp_limited","model":MODEL,
            "error":{"code":"subscription_sharing_usage_limit_exceeded","message":"Usage limited"}
        }})).await;
    });
    let error = stream.unwrap().next().await.unwrap().unwrap_err();
    assert_eq!(error.kind, ProviderErrorKind::Quota);
    for field in [
        "subscription_sharing_usage_limit_exceeded",
        "req_fixture",
        "https://chatgpt.com/settings/usage",
    ] {
        assert!(error.message.contains(field));
    }
    peer.none().await;
}
