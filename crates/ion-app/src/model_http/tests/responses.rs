use super::super::responses_request::{RESPONSES_REPLAY, project_output};
use super::*;

fn encode(request: &ModelRequest, endpoint: &Url) -> Result<Value, ProviderError> {
    super::super::responses_request::responses_body(request, endpoint, ResponsesMode::Api)
}

fn responses_body(request: &ModelRequest) -> Result<Value, ProviderError> {
    encode(
        request,
        &Url::parse("http://localhost/v1/responses").unwrap(),
    )
}

#[test]
fn native_gpt_62_instructions_stay_at_the_front_of_growing_input() {
    let native = reqwest::Url::parse("https://api.openai.com/v1/responses").unwrap();
    let proxy = reqwest::Url::parse("https://api.openai.com.example/v1/responses").unwrap();
    let leading = json!({"type":"message","role":"developer","content":[{"type":"input_text","text":"instructions"}]});
    for model in ["gpt-6.2-sol", "gpt-6.2-astra"] {
        let mut r = request();
        r.route.effective.model = model.into();
        let first = encode(&r, &native).unwrap();
        assert!(first.get("instructions").is_none());
        assert_eq!(first["input"][0], leading);
        assert_eq!(first["input"][1]["role"], "user");
        r.messages
            .push(Message::user_input("next request".into(), []));
        let next = encode(&r, &native).unwrap();
        assert!(
            next["input"]
                .as_array()
                .unwrap()
                .starts_with(first["input"].as_array().unwrap())
        );
        assert_eq!(encode(&r, &proxy).unwrap()["instructions"], "instructions");
    }
    let r = request();
    let other_model = encode(&r, &native).unwrap();
    assert_eq!(other_model["instructions"], "instructions");
    assert_eq!(other_model["input"][0]["role"], "user");
}

#[test]
fn native_catalog_efforts_have_the_same_preflight_and_wire_shape() {
    use Reasoning::{Max, Off, ProviderDefault, XHigh};
    let endpoint = reqwest::Url::parse("https://api.openai.com/v1/responses").unwrap();
    let service = HttpModelService::new(
        endpoint.as_str(),
        HttpWire::OpenAiResponses,
        Arc::new(|| None),
    )
    .unwrap();
    for (model, off, xhigh, max) in [
        ("gpt-6.2-astra", false, true, true),
        ("gpt-6.2-sol", false, true, true),
        ("gpt-6.1-terra", true, true, true),
        ("gpt-6-luna", true, true, true),
        ("gpt-5.6-sol", true, true, true),
        ("gpt-5.5", true, true, false),
        ("gpt-5.4", true, true, false),
        ("gpt-5.4-mini", true, true, false),
        ("gpt-6.2-sol-proxy", true, false, false),
    ] {
        let mut request = request();
        request.route.effective.model = model.into();
        for (effort, supported) in [
            (ProviderDefault, true),
            (Off, off),
            (XHigh, xhigh),
            (Max, max),
        ] {
            request.controls.reasoning = effort;
            let result = encode(&request, &endpoint);
            let preflight = service.validate_controls(&request.route.effective, &request.controls);
            if supported {
                preflight.unwrap();
                let body = result.unwrap();
                match effort {
                    ProviderDefault => assert!(body.get("reasoning").is_none()),
                    Off => assert_eq!(body["reasoning"], json!({"effort":"none"})),
                    _ => assert_eq!(
                        body["reasoning"],
                        json!({"effort":effort.to_string(),"summary":"auto"})
                    ),
                }
                assert_eq!(body["store"], false);
                assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
            } else {
                assert_eq!(preflight.unwrap_err().kind, ProviderErrorKind::Unsupported);
                assert_eq!(result.unwrap_err().kind, ProviderErrorKind::Unsupported);
            }
        }
    }
}

#[test]
fn sampling_uses_the_exact_responses_model_default_and_effort() {
    let mut request = request();
    request.controls.temperature = Some(0.5);
    for (model, reasoning, allowed) in [
        ("gpt-5.4", Reasoning::ProviderDefault, true),
        ("gpt-5.5", Reasoning::ProviderDefault, false),
        ("gpt-5.5", Reasoning::Off, true),
        ("gpt-5.4", Reasoning::XHigh, false),
        ("gpt-6.2-sol", Reasoning::ProviderDefault, false),
        ("gpt-6.2-sol", Reasoning::Max, false),
        ("compatible", Reasoning::ProviderDefault, true),
    ] {
        request.route.effective.model = model.into();
        request.controls.reasoning = reasoning;
        if allowed {
            assert_eq!(responses_body(&request).unwrap()["temperature"], 0.5);
        } else {
            assert_eq!(
                responses_body(&request).unwrap_err().kind,
                ProviderErrorKind::Unsupported
            );
        }
    }
}

fn text_item(text: &str) -> Value {
    json!({"id":"msg_1","type":"message","role":"assistant","status":"completed","phase":"final_answer",
        "content":[{"type":"output_text","text":text,"annotations":[]}]})
}
fn call_item(id: &str, args: &str) -> Value {
    json!({"id":format!("fc_{id}"),"type":"function_call","call_id":id,"name":"read","arguments":args,"status":"completed"})
}
fn terminal(output: Vec<Value>) -> Value {
    json!({"type":"response.completed","response":{"id":"resp_1","model":"test-model","status":"completed","output":output,
        "usage":{"input_tokens":10,"output_tokens":8,"total_tokens":18,"input_tokens_details":{"cached_tokens":6},"output_tokens_details":{"reasoning_tokens":3}}}})
}
fn added(i: usize, item: Value) -> Value {
    json!({"type":"response.output_item.added","output_index":i,"item":item})
}
fn event(value: &Value) -> String {
    format!(
        "event: {}\ndata: {value}\n\n",
        value["type"].as_str().unwrap()
    )
}
fn completed(events: Vec<ModelStreamEvent>) -> ModelResponse {
    events
        .into_iter()
        .find_map(|e| match e {
            ModelStreamEvent::Completed(r) => Some(r),
            _ => None,
        })
        .unwrap()
}

#[test]
fn text_and_refusal_blocks_retain_identity_across_items_snapshots_and_interleaving() {
    let r = request();
    let mut state = ResponsesState::default();
    let mut first = text_item("");
    first["content"] = json!([]);
    let reasoning = json!({"type":"reasoning","id":"rs_1","summary":[]});
    let second = json!({"type":"message","id":"msg_2","role":"assistant","status":"completed","phase":"final_answer","content":[]});
    for (index, item) in [first, reasoning, second].into_iter().enumerate() {
        state
            .accept(&added(index, item), &OutputContract::from(&r))
            .unwrap();
    }
    let mut observed = Vec::new();
    for (kind, output_index, item_id, part_index, delta) in [
        ("response.output_text.delta", 0, "msg_1", 1, "A"),
        ("response.reasoning_summary_text.delta", 1, "rs_1", 0, "T"),
        ("response.refusal.delta", 2, "msg_2", 0, "B"),
        ("response.output_text.delta", 0, "msg_1", 1, "a"),
    ] {
        let mut frame =
            json!({"type":kind,"output_index":output_index,"item_id":item_id,"delta":delta});
        frame[if output_index == 1 {
            "summary_index"
        } else {
            "content_index"
        }] = json!(part_index);
        observed.extend(state.accept(&frame, &OutputContract::from(&r)).unwrap());
    }
    assert_eq!(
        observed,
        vec![
            ModelStreamEvent::TextDelta {
                block: 0,
                text: "A".into()
            },
            ModelStreamEvent::ThinkingDelta {
                block: 0,
                text: "T".into()
            },
            ModelStreamEvent::TextDelta {
                block: 1,
                text: "B".into()
            },
            ModelStreamEvent::TextDelta {
                block: 0,
                text: "a".into()
            },
        ]
    );
    let mut first = text_item("");
    first["content"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type":"output_text","text":"Aa","annotations":[]}));
    let reasoning = json!({"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"T"}],"encrypted_content":"PRIVATE_CIPHER"});
    let second = json!({"type":"message","id":"msg_2","role":"assistant","status":"completed","phase":"final_answer","content":[{"type":"refusal","refusal":"B"}]});
    for (index, item) in [first.clone(), reasoning.clone(), second.clone()]
        .into_iter()
        .enumerate()
    {
        assert!(
            state
                .accept(
                    &json!({"type":"response.output_item.done","output_index":index,"item":item}),
                    &OutputContract::from(&r)
                )
                .unwrap()
                .iter()
                .all(|event| !matches!(
                    event,
                    ModelStreamEvent::TextDelta { .. } | ModelStreamEvent::ThinkingDelta { .. }
                ))
        );
    }
    let response = completed(
        state
            .accept(
                &terminal(vec![first, reasoning, second]),
                &OutputContract::from(&r),
            )
            .unwrap(),
    );
    assert_eq!(
        response.message.content,
        vec![
            Content::Text("".into()),
            Content::Text("Aa".into()),
            Content::Thinking("T".into()),
            Content::Text("B".into()),
        ]
    );
}

#[test]
fn message_phase_can_refine_before_finalization_and_retains_its_final_value_in_replay() {
    // A streamed message may be classified as commentary only once a following
    // tool call is known. Its ID, role and observed text have not changed.
    for item_done in [false, true] {
        let mut r = request();
        let mut state = ResponsesState::default();
        let mut initial = text_item("");
        initial["status"] = json!("in_progress");
        initial["content"] = json!([]);
        state
            .accept(&added(0, initial), &OutputContract::from(&r))
            .unwrap();
        let observed = state
            .accept(
                &json!({"type":"response.output_text.delta","output_index":0,"item_id":"msg_1","content_index":0,"delta":"Reading."}),
                &OutputContract::from(&r),
            )
            .unwrap();
        assert_eq!(
            observed,
            vec![ModelStreamEvent::TextDelta {
                block: 0,
                text: "Reading.".into()
            }]
        );
        let mut commentary = text_item("Reading.");
        commentary["phase"] = json!("commentary");
        if item_done {
            let observed = state
                .accept(
                    &json!({"type":"response.output_item.done","output_index":0,"item":commentary}),
                    &OutputContract::from(&r),
                )
                .unwrap();
            assert_eq!(observed, vec![ModelStreamEvent::OutputObserved]);
        }
        let call = call_item("call_1", "{\"path\":\"a\"}");
        state
            .accept(&added(1, call.clone()), &OutputContract::from(&r))
            .unwrap();
        let output = vec![commentary, call];
        let response = completed(
            state
                .accept(&terminal(output.clone()), &OutputContract::from(&r))
                .unwrap(),
        );
        assert_eq!(
            response.message.content[0],
            Content::Text("Reading.".into())
        );
        assert!(
            matches!(&response.message.content[1], Content::ToolCall(call) if call.name == "read")
        );
        r.messages.push(response.message);
        r.messages.push(Message {
            role: Role::Tool,
            content: vec![Content::ToolResult(ToolResult {
                call_id: "call_1".into(),
                name: "read".into(),
                result: json!("contents"),
                is_error: false,
                images: vec![],
            })],
            provider_replay: None,
        });
        assert_eq!(responses_body(&r).unwrap()["input"][1], output[0]);
    }
}

#[test]
fn phase_refinement_does_not_allow_rewriting_final_phase_identity_or_observed_text() {
    let r = request();
    for (field, replacement, finalize) in [
        ("phase", Some(json!("final_answer")), true),
        ("phase", None, true),
        ("id", Some(json!("different")), false),
        ("role", Some(json!("user")), false),
        ("phase", Some(json!("unknown")), false),
        (
            "content",
            Some(json!([{"type":"output_text","text":"changed","annotations":[]}])),
            false,
        ),
    ] {
        let mut state = ResponsesState::default();
        let mut initial = text_item("");
        initial["content"] = json!([]);
        state
            .accept(&added(0, initial), &OutputContract::from(&r))
            .unwrap();
        state.accept(&json!({"type":"response.output_text.delta","output_index":0,"item_id":"msg_1","content_index":0,"delta":"Reading."}), &OutputContract::from(&r)).unwrap();
        let mut final_item = text_item("Reading.");
        final_item["phase"] = json!("commentary");
        if finalize {
            state
                .accept(
                    &json!({"type":"response.output_item.done","output_index":0,"item":final_item}),
                    &OutputContract::from(&r),
                )
                .unwrap();
        }
        match replacement {
            Some(value) => final_item[field] = value,
            None => {
                final_item.as_object_mut().unwrap().remove(field);
            }
        }
        assert!(
            state
                .accept(&terminal(vec![final_item]), &OutputContract::from(&r))
                .is_err(),
            "{field}, finalized: {finalize}"
        );
    }
}

#[test]
fn plain_chat_history_migrates_but_native_chat_replay_is_rejected() {
    let mut r = request();
    r.route = ModelRoute::direct(
        ModelRef {
            provider: "openai".into(),
            model: "gpt-5.5".into(),
        },
        ModelRouteReason::UserRequest,
    );
    r.messages.extend([
        Message {
            role: Role::Assistant,
            content: vec![
                Content::Text("Reading.".into()),
                Content::ToolCall(ToolCall {
                    id: "call_1".into(),
                    name: "read".into(),
                    arguments: json!({"path":"a"}),
                    raw_arguments: None,
                }),
            ],
            provider_replay: None,
        },
        Message {
            role: Role::Tool,
            content: vec![Content::ToolResult(ToolResult {
                call_id: "call_1".into(),
                name: "read".into(),
                result: json!("contents"),
                is_error: false,
                images: vec![],
            })],
            provider_replay: None,
        },
        Message::user_input("Continue.".into(), []),
    ]);
    assert_eq!(
        responses_body(&r).unwrap()["input"],
        json!([
            {"type":"message","role":"user","content":[{"type":"input_text","text":"hello"}]},
            {"type":"message","role":"assistant","content":[{"type":"input_text","text":"Reading."}]},
            {"type":"function_call","call_id":"call_1","name":"read","arguments":"{\"path\":\"a\"}"},
            {"type":"function_call_output","call_id":"call_1","output":"{\"is_error\":false,\"result\":\"contents\"}"},
            {"type":"message","role":"user","content":[{"type":"input_text","text":"Continue."}]},
        ])
    );
    r.messages[1].provider_replay = Some(ProviderReplay::new(
        "openai",
        CHAT_REASONING_CONTENT_REPLAY,
        json!("private reasoning"),
    ));
    let error = responses_body(&r).unwrap_err();
    assert_eq!(error.kind, ProviderErrorKind::Unsupported);
    assert!(
        error
            .message
            .contains("explicitly compact or start a new Session")
    );
}

#[test]
fn stateless_request_retains_native_phases_refusals_and_tool_status() {
    let mut request = request();
    let output = vec![
        json!({"id":"rs_1","type":"reasoning","summary":[],"encrypted_content":"CIPHER"}),
        json!({"id":"msg_comment","type":"message","role":"assistant","phase":"commentary","content":[{"type":"refusal","refusal":"No."}]}),
        call_item("call_1", "{\"path\":\"a\"}"),
    ];
    request.messages.push(Message {
        role: Role::Assistant,
        content: project_output(&output, true, ResponsesMode::Api).unwrap(),
        provider_replay: Some(ProviderReplay::new(
            "test",
            RESPONSES_REPLAY,
            json!({"model":"test-model","output":output}),
        )),
    });
    request.messages.push(Message {
        role: Role::Tool,
        content: vec![Content::ToolResult(ToolResult {
            call_id: "call_1".into(),
            name: "read".into(),
            result: json!({"withheld":true}),
            is_error: true,
            images: vec![],
        })],
        provider_replay: None,
    });
    request.controls.tool_choice = ToolChoice::Named("read".into());
    let body = responses_body(&request).unwrap();
    assert_eq!(
        body,
        json!({"model":"test-model","instructions":"instructions","input":[
        {"type":"message","role":"user","content":[{"type":"input_text","text":"hello"}]},
        output[0],output[1],output[2],
        {"type":"function_call_output","call_id":"call_1","output":"{\"is_error\":true,\"result\":{\"withheld\":true}}"}],
        "stream":true,"store":false,"include":["reasoning.encrypted_content"],"max_output_tokens":1024,
        "tools":[{"type":"function","name":"read","description":"read","parameters":{"type":"object"},"strict":false}],
        "tool_choice":{"type":"function","name":"read"},"parallel_tool_calls":false})
    );
    let original = request.messages[1].clone();
    request.messages[1].content[0] = Content::Text("changed".into());
    assert!(responses_body(&request).is_err());
    request.messages[1] = original;
    request.route.effective.model = "different".into();
    assert_eq!(
        responses_body(&request).unwrap_err().kind,
        ProviderErrorKind::Unsupported
    );
    request.route.effective.model = "test-model".into();
    request.route.effective.provider = "other".into();
    assert!(responses_body(&request).is_err());
}

#[test]
fn foreign_namespaces_cannot_dispatch_a_same_named_local_function() {
    let r = request();
    for namespace in [json!("foreign"), json!({"invalid":true})] {
        let mut call = call_item("a", "{}");
        call["namespace"] = namespace;
        assert!(
            ResponsesState::default()
                .accept(&terminal(vec![call.clone()]), &OutputContract::from(&r))
                .is_err()
        );
        let mut state = ResponsesState::default();
        state
            .accept(&added(0, call), &OutputContract::from(&r))
            .unwrap();
        assert!(
            state
                .accept(
                    &terminal(vec![call_item("a", "{}")]),
                    &OutputContract::from(&r)
                )
                .is_err()
        );
    }
}

#[test]
fn controls_do_not_clamp_or_guess_reasoning_capabilities() {
    let mut r = request();
    assert!(responses_body(&r).unwrap().get("reasoning").is_none());
    r.controls.reasoning = Reasoning::High;
    assert_eq!(
        responses_body(&r).unwrap()["reasoning"],
        json!({"effort":"high","summary":"auto"})
    );
    r.controls.max_output_tokens = 15;
    assert!(responses_body(&r).is_err());
    r.controls.max_output_tokens = 16;
    r.controls.reasoning = Reasoning::BudgetTokens(12);
    assert_eq!(
        responses_body(&r).unwrap_err().kind,
        ProviderErrorKind::Unsupported
    );
}

#[test]
fn terminal_snapshot_backfills_reasoning_and_keeps_interleaved_calls_independent() {
    let mut r = request();
    r.controls.parallel_tool_calls = true;
    let mut state = ResponsesState::default();
    let mut first = call_item("a", "");
    first["status"] = json!("in_progress");
    let mut second = call_item("b", "");
    second["status"] = json!("in_progress");
    // A terminal-only reasoning item occupies the missing index zero.
    state
        .accept(&added(1, first), &OutputContract::from(&r))
        .unwrap();
    state
        .accept(&added(2, second), &OutputContract::from(&r))
        .unwrap();
    for (i, id, args) in [(2, "fc_b", "{\"path\":\"b\"}"), (1, "fc_a", "not json")] {
        let events=state.accept(&json!({"type":"response.function_call_arguments.delta","output_index":i,"item_id":id,"delta":args}),&OutputContract::from(&r)).unwrap();
        assert!(matches!(
            events.as_slice(),
            [ModelStreamEvent::OutputObserved]
        ));
    }
    let output = vec![
        json!({"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":"TERMINAL_ONLY"}),
        call_item("a", "not json"),
        call_item("b", "{\"path\":\"b\"}"),
    ];
    let response = completed(
        state
            .accept(&terminal(output.clone()), &OutputContract::from(&r))
            .unwrap(),
    );
    assert_eq!(
        response.usage,
        Usage {
            input_tokens: Some(10),
            output_tokens: Some(8),
            cache_read_input_tokens: Some(6),
            cache_write_input_tokens: None
        }
    );
    assert_eq!(
        response.message.provider_replay.unwrap().data["output"],
        json!(output)
    );
    let Content::ToolCall(first) = &response.message.content[0] else {
        panic!()
    };
    assert_eq!(first.id, "a");
    assert_eq!(first.raw_arguments.as_deref(), Some("not json"));
    let Content::ToolCall(second) = &response.message.content[1] else {
        panic!()
    };
    assert_eq!(second.arguments, json!({"path":"b"}));
}

#[test]
fn summary_is_human_progress_but_ciphertext_is_not() {
    let r = request();
    let mut state = ResponsesState::default();
    state
        .accept(
            &added(0, json!({"id":"rs_1","type":"reasoning","summary":[]})),
            &OutputContract::from(&r),
        )
        .unwrap();
    let events=state.accept(&json!({"type":"response.reasoning_summary_text.delta","output_index":0,"item_id":"rs_1","summary_index":0,"delta":"Checking"}),&OutputContract::from(&r)).unwrap();
    assert!(matches!(&events[0],ModelStreamEvent::ThinkingDelta{block:0,text} if text=="Checking"));
    let item = json!({"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"Checking"}]});
    state
        .accept(
            &json!({"type":"response.output_item.done","output_index":0,"item":item}),
            &OutputContract::from(&r),
        )
        .unwrap();
    let mut final_item = item;
    final_item["encrypted_content"] = json!("NOT_HUMAN");
    let response = completed(
        state
            .accept(
                &terminal(vec![final_item, text_item("Done")]),
                &OutputContract::from(&r),
            )
            .unwrap(),
    );
    assert_eq!(
        response.message.content,
        vec![
            Content::Thinking("Checking".into()),
            Content::Text("Done".into())
        ]
    );
}

#[test]
fn final_snapshots_cannot_rewrite_observed_or_finalized_output() {
    let r = request();
    for (delta, final_text) in [("observed", "different"), ("observed", "obser")] {
        let mut state = ResponsesState::default();
        state
            .accept(
                &added(
                    0,
                    json!({"id":"msg_1","type":"message","role":"assistant","content":[]}),
                ),
                &OutputContract::from(&r),
            )
            .unwrap();
        state.accept(&json!({"type":"response.output_text.delta","output_index":0,"item_id":"msg_1","content_index":0,"delta":delta}),&OutputContract::from(&r)).unwrap();
        assert!(
            state
                .accept(
                    &terminal(vec![text_item(final_text)]),
                    &OutputContract::from(&r)
                )
                .is_err()
        );
    }
    let mut state = ResponsesState::default();
    state
        .accept(&added(0, text_item("initial")), &OutputContract::from(&r))
        .unwrap();
    assert!(
        state
            .accept(
                &terminal(vec![text_item("changed")]),
                &OutputContract::from(&r)
            )
            .is_err()
    );
}

#[test]
fn finalized_parts_reject_late_deltas_and_unfinished_calls_never_handoff() {
    let r = request();
    let mut state = ResponsesState::default();
    state
        .accept(
            &added(
                0,
                json!({"id":"msg_1","type":"message","role":"assistant","content":[]}),
            ),
            &OutputContract::from(&r),
        )
        .unwrap();
    state.accept(&json!({"type":"response.content_part.done","output_index":0,"item_id":"msg_1","content_index":0,"part":{"type":"output_text","text":"done","annotations":[]}}),&OutputContract::from(&r)).unwrap();
    assert!(state.accept(&json!({"type":"response.output_text.delta","output_index":0,"item_id":"msg_1","content_index":0,"delta":"late"}),&OutputContract::from(&r)).is_err());
    let mut call = call_item("a", "{}");
    call["status"] = json!("in_progress");
    assert!(
        ResponsesState::default()
            .accept(&terminal(vec![call]), &OutputContract::from(&r))
            .is_err()
    );
}

#[tokio::test]
async fn responses_failures_retry_only_known_transient_errors_and_keep_accounting() {
    use ion_core::{
        Agent, AgentError, AgentEvent, ModelUsagePurpose, Session, SessionEntry, ToolSet,
    };
    use std::sync::Mutex;
    use tokio_util::sync::CancellationToken;

    for (code, message, kind, attempts) in [
        (
            Some("invalid_prompt"),
            "Request failed",
            ProviderErrorKind::InvalidRequest,
            1,
        ),
        (
            Some("bio_policy"),
            "Request rejected by provider policy",
            ProviderErrorKind::Unknown,
            1,
        ),
        (
            Some("server_error"),
            "Request failed",
            ProviderErrorKind::Server,
            3,
        ),
        (
            Some("upstream_stream_read_error"),
            "Request failed",
            ProviderErrorKind::Transport,
            3,
        ),
        (
            Some("upstream_error"),
            "Upstream request failed",
            ProviderErrorKind::Transport,
            3,
        ),
        (
            None,
            "Unable to forward upstream",
            ProviderErrorKind::Transport,
            3,
        ),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/v1/responses", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = requests.clone();
        let stop = CancellationToken::new();
        let server_stop = stop.clone();
        let error = match code {
            Some(code) => json!({"code":code,"message":message}),
            None => json!({"message":message}),
        };
        let payload = event(&json!({"type":"response.failed","response":{
            "id":"resp_1","status":"failed","output":[],
            "error":error,
            "usage":{"input_tokens":17,"output_tokens":0}
        }}));
        let server = tokio::spawn(async move {
            loop {
                let mut socket = tokio::select! {
                    accepted = listener.accept() => accepted.unwrap().0,
                    () = server_stop.cancelled() => break,
                };
                let body: Value =
                    serde_json::from_slice(&read_request_body(&mut socket).await).unwrap();
                captured.lock().unwrap().push(body);
                socket.write_all(format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}", payload.len()
                ).as_bytes()).await.unwrap();
            }
        });
        let root =
            std::env::temp_dir().join(format!("ion-responses-failure-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("session.sqlite");
        let session = Arc::new(Session::create(&path, Some(&root)).unwrap());
        let events = Arc::new(Mutex::new(Vec::new()));
        let observed = events.clone();
        let service = Arc::new(
            HttpModelService::new(&endpoint, HttpWire::OpenAiResponses, Arc::new(|| None)).unwrap(),
        );
        let agent =
            Agent::with_tool_set(service, Arc::new(ToolSet::new([])), request().route.logical);
        let result = agent
            .submit(
                session.clone(),
                "try the request".into(),
                "fixture".into(),
                CancellationToken::new(),
                move |event| {
                    observed.lock().unwrap().push(event);
                },
            )
            .await;
        stop.cancel();
        server.await.unwrap();
        let facts = session.view().unwrap().entries;
        drop(session);
        let reopened = Session::open(&path).unwrap();
        let durable = reopened.view().unwrap().entries;
        drop(reopened);
        std::fs::remove_dir_all(root).unwrap();

        assert!(
            matches!(&result, Err(AgentError::Provider(error)) if error.kind == kind),
            "{code:?}: {result:?}"
        );
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), attempts, "{code:?}");
        assert!(
            requests.iter().all(|body| body == &requests[0]),
            "retries must retain the frozen wire request"
        );
        assert_eq!(
            events
                .lock()
                .unwrap()
                .iter()
                .filter(|event| matches!(event, AgentEvent::ProviderRetry { .. }))
                .count(),
            attempts - 1
        );
        assert!(!facts.iter().any(|entry| matches!(
            entry,
            SessionEntry::Assistant { .. }
                | SessionEntry::ToolResult { .. }
                | SessionEntry::Compacted { .. }
        )));
        let usage = facts
            .iter()
            .filter_map(|entry| match entry {
                SessionEntry::UncommittedUsage { purpose, usage, .. } => Some((purpose, usage)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(usage.len(), attempts);
        assert!(
            usage
                .iter()
                .all(|(purpose, usage)| **purpose == ModelUsagePurpose::Assistant
                    && **usage == Usage::known(17, 0))
        );
        assert_eq!(durable, facts);
    }
}

#[tokio::test]
async fn http_preserves_failure_evidence_without_authorizing_completion() {
    let r = request();
    for (output, reported) in [
        (vec![], false),
        (vec![], true),
        (vec![call_item("a", "{}")], false),
        (vec![call_item("a", "{}")], true),
    ] {
        let mut value = json!({"type":"response.failed","response":{"id":"resp_1","status":"failed","output":output,"error":{"code":"server_error","message":"failed"}}});
        if reported {
            value["response"]["usage"] = json!({"input_tokens":17,"output_tokens":0,"input_tokens_details":{"cached_tokens":0}});
        }
        let endpoint = serve(event(&value), "200 OK").await;
        let service =
            HttpModelService::new(&endpoint, HttpWire::OpenAiResponses, Arc::new(|| None)).unwrap();
        let events = service.stream(&r).await.unwrap().collect::<Vec<_>>().await;
        assert_eq!(
            events
                .iter()
                .any(|event| matches!(event, Ok(ModelStreamEvent::OutputObserved))),
            !output.is_empty()
        );
        let usage = events
            .iter()
            .filter_map(|event| match event {
                Ok(ModelStreamEvent::Usage(usage)) => Some(*usage),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            usage,
            if reported {
                vec![Usage {
                    input_tokens: Some(17),
                    output_tokens: Some(0),
                    cache_read_input_tokens: Some(0),
                    ..Usage::unknown()
                }]
            } else {
                Vec::new()
            }
        );
        assert!(events.last().unwrap().is_err());
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, Ok(ModelStreamEvent::Completed(_))))
        );
    }
    let prefix = json!({"type":"response.created","response":{"id":"resp_1","usage":{"input_tokens":13,"input_tokens_details":{"cached_tokens":0}}}});
    let payload = event(&prefix) + &event(&added(0, call_item("a", "{}")));
    let endpoint = serve(payload, "200 OK").await;
    let service =
        HttpModelService::new(&endpoint, HttpWire::OpenAiResponses, Arc::new(|| None)).unwrap();
    let events = service.stream(&r).await.unwrap().collect::<Vec<_>>().await;
    assert!(matches!(
        events.first().unwrap(),
        Ok(ModelStreamEvent::Usage(Usage {
            input_tokens: Some(13),
            output_tokens: None,
            cache_read_input_tokens: Some(0),
            cache_write_input_tokens: None,
        }))
    ));
    assert!(matches!(
        events.get(1).unwrap(),
        Ok(ModelStreamEvent::OutputObserved)
    ));
    assert_eq!(
        events.last().unwrap().as_ref().unwrap_err().kind,
        ProviderErrorKind::Transport
    );
}

#[test]
fn migrated_aliases_pair_results_without_rewriting_native_continuation() {
    let mut r = request();
    r.messages.push(Message {
        role: Role::Assistant,
        content: vec![Content::Text("Earlier answer".into())],
        provider_replay: None,
    });
    r.messages
        .extend(super::tool_ids::exchange(&["functions.echo:0", "ion_0"]));
    let original = r.messages.clone();
    let first = responses_body(&r).unwrap();
    assert_eq!(first["input"][1]["content"][0]["type"], "input_text");
    let calls = &first["input"].as_array().unwrap()[2..4];
    assert_eq!(calls[0]["call_id"], "ion_0");
    assert_eq!(calls[1]["call_id"], "ion_1");
    for result in &first["input"].as_array().unwrap()[4..] {
        let envelope: Value = serde_json::from_str(result["output"].as_str().unwrap()).unwrap();
        let expected = if envelope["result"]["original"] == "ion_0" {
            "ion_1"
        } else {
            "ion_0"
        };
        assert_eq!(result["call_id"], expected);
    }
    assert_eq!(r.messages, original);
    let output = vec![
        json!({"id":"rs_1","type":"reasoning","summary":[],"encrypted_content":"CIPHER"}),
        text_item("Native answer"),
    ];
    r.messages.push(
        completed(
            ResponsesState::default()
                .accept(&terminal(output), &OutputContract::from(&r))
                .unwrap(),
        )
        .message,
    );
    let second = responses_body(&r).unwrap();
    let prefix = first["input"].as_array().unwrap();
    assert_eq!(&second["input"].as_array().unwrap()[..prefix.len()], prefix);
    let conflict = vec![call_item("ion_0", "{}")];
    r.messages.push(Message {
        role: Role::Assistant,
        content: project_output(&conflict, true, ResponsesMode::Api).unwrap(),
        provider_replay: Some(ProviderReplay::new(
            "test",
            RESPONSES_REPLAY,
            json!({"model":"test-model","output":conflict}),
        )),
    });
    r.messages.push(Message {
        role: Role::Tool,
        content: vec![Content::ToolResult(ToolResult {
            call_id: "ion_0".into(),
            name: "read".into(),
            result: json!(null),
            images: vec![],
            is_error: false,
        })],
        provider_replay: None,
    });
    assert_eq!(
        responses_body(&r).unwrap_err().kind,
        ProviderErrorKind::Unsupported
    );
}

#[test]
fn unsigned_native_messages_keep_required_identity_across_models() {
    let mut r = request();
    let output = vec![text_item("Earlier answer")];
    r.messages.push(
        completed(
            ResponsesState::default()
                .accept(&terminal(output.clone()), &OutputContract::from(&r))
                .unwrap(),
        )
        .message,
    );
    r.route.effective.model = "other-model".into();
    assert_eq!(responses_body(&r).unwrap()["input"][1], output[0]);
}

#[test]
fn readable_reasoning_is_not_confused_with_opaque_continuation() {
    let r = request();
    let mut state = ResponsesState::default();
    state
        .accept(
            &added(
                0,
                json!({"id":"rs_1","type":"reasoning","summary":[],"content":[]}),
            ),
            &OutputContract::from(&r),
        )
        .unwrap();
    let events = state.accept(&json!({"type":"response.reasoning_text.delta","output_index":0,"item_id":"rs_1","content_index":0,"delta":"Readable"}),&OutputContract::from(&r)).unwrap();
    assert!(
        matches!(&events[0],ModelStreamEvent::ThinkingDelta {block:0,text} if text=="Readable")
    );
    let response = completed(state.accept(&terminal(vec![json!({"id":"rs_1","type":"reasoning","summary":[],"content":[{"type":"reasoning_text","text":"Readable"}],"encrypted_content":"OPAQUE"}),text_item("Done")]),&OutputContract::from(&r)).unwrap());
    assert_eq!(
        response.message.content,
        vec![
            Content::Thinking("Readable".into()),
            Content::Text("Done".into())
        ]
    );
}

#[test]
fn decoded_replay_and_repeated_metadata_have_independent_bounds() {
    let r = request();
    let mut state = ResponsesState::default();
    let oversized = json!({"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":"x".repeat(8*1024*1024)});
    assert!(
        state
            .accept(&terminal(vec![oversized]), &OutputContract::from(&r))
            .unwrap_err()
            .message
            .contains("byte limit")
    );
    let mut decoder = Decoder::Responses(ResponsesState::default());
    let mut budget = StreamBudget::default();
    let frame = event(
        &json!({"type":"response.in_progress","response":{"id":"resp_1","model":"test-model"},"padding":"x".repeat(8192)}),
    );
    decode_stream_frame(
        frame.as_bytes(),
        &mut decoder,
        &OutputContract::from(&r),
        HttpWire::OpenAiResponses,
        &mut budget,
    )
    .unwrap();
    let retained = decoder.retained_bytes();
    let mut rejected = false;
    for _ in 0..1025 {
        if decode_stream_frame(
            frame.as_bytes(),
            &mut decoder,
            &OutputContract::from(&r),
            HttpWire::OpenAiResponses,
            &mut budget,
        )
        .is_err()
        {
            rejected = true;
            break;
        }
    }
    assert!(rejected);
    assert_eq!(decoder.retained_bytes(), retained);
    let mismatch =
        b"event: response.completed\ndata: {\"type\":\"response.in_progress\",\"response\":{}}\n\n";
    assert!(
        decode_frame(
            mismatch,
            &mut decoder,
            &OutputContract::from(&r),
            HttpWire::OpenAiResponses
        )
        .is_err()
    );
}

#[test]
fn usage_remains_unknown_when_absent_and_rejects_double_counting() {
    let r = request();
    let mut value = terminal(vec![text_item("Done")]);
    value["response"].as_object_mut().unwrap().remove("usage");
    assert_eq!(
        completed(
            ResponsesState::default()
                .accept(&value, &OutputContract::from(&r))
                .unwrap()
        )
        .usage,
        Usage::unknown()
    );
    for usage in [
        json!({"input_tokens":10,"input_tokens_details":{"cached_tokens":11}}),
        json!({"output_tokens":2,"output_tokens_details":{"reasoning_tokens":3}}),
        json!({"input_tokens":10,"output_tokens":8,"total_tokens":24}),
        json!({"input_tokens":-1}),
    ] {
        value["response"]["usage"] = usage;
        assert!(
            ResponsesState::default()
                .accept(&value, &OutputContract::from(&r))
                .is_err()
        );
    }
}

#[tokio::test]
async fn responses_stream_reports_unexpected_reasoning_removals_without_changing_replay() {
    let output = vec![text_item("Done")];
    let mut done = terminal(output.clone());
    done["response"]["input_transformations"] = json!([
        {"type":"reasoning", "action":"removed", "reason":"prefix_mismatch", "id":"rs_private"},
        {"type":"reasoning", "action":"removed", "reason":"prefix_mismatch"},
        {"type":"reasoning", "action":"removed", "reason":"turn_boundary"},
        {"type":"reasoning", "action":"removed", "reason":"future_reason"},
        {"type":"reasoning", "action":"removed", "reason":42},
        {"type":"message", "action":"removed", "reason":"prefix_mismatch"},
        {"type":"reasoning", "action":"retained", "reason":"prefix_mismatch"},
        null
    ]);
    let endpoint = serve_split(event(&done), "200 OK", 23).await;
    let service =
        HttpModelService::new(&endpoint, HttpWire::OpenAiResponses, Arc::new(|| None)).unwrap();
    let mut stream = service.stream(&request()).await.unwrap();
    let mut notices = Vec::new();
    let mut response = None;
    while let Some(event) = stream.next().await {
        match event.unwrap() {
            ModelStreamEvent::ProviderReplayNotice {
                action,
                reason,
                count,
            } => {
                assert!(response.is_none());
                assert_eq!(action, "removed");
                notices.push((reason, count));
            }
            ModelStreamEvent::Completed(value) => response = Some(value),
            _ => {}
        }
    }
    assert_eq!(
        notices,
        vec![("prefix_mismatch".into(), 2), ("other".into(), 1)]
    );
    let response = response.unwrap();
    assert_eq!(response.message.content, vec![Content::Text("Done".into())]);
    let replay = serde_json::to_value(response.message.provider_replay.unwrap()).unwrap();
    assert!(!replay.to_string().contains("rs_private"));
    assert!(!replay.to_string().contains("input_transformations"));
}

#[tokio::test]
async fn full_snapshot_frames_are_bounded_separately_from_chat_deltas() {
    let text = "x".repeat(MAX_FRAME + 1);
    let endpoint = serve_split(event(&terminal(vec![text_item(&text)])), "200 OK", 997).await;
    let service =
        HttpModelService::new(&endpoint, HttpWire::OpenAiResponses, Arc::new(|| None)).unwrap();
    let mut stream = service.stream(&request()).await.unwrap();
    let mut response = None;
    while let Some(event) = stream.next().await {
        if let ModelStreamEvent::Completed(value) = event.unwrap() {
            response = Some(value);
        }
    }
    assert_eq!(response.unwrap().message.content, vec![Content::Text(text)]);
}
