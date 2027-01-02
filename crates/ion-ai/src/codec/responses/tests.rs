use super::*;
use crate::codec::tests as fixture;
use crate::{Continuation, Message, Role, StopReason, ToolSpec, Usage, prefix_hash};
use serde_json::json;

#[test]
fn empty_mask_disables_every_call_and_never_leaks_into_codex() {
    let mut req = fixture::request("openai");
    let hash = prefix_hash(&req);
    req.inactive_tools.push(ToolSpec {
        name: "optional".into(),
        description: "test".into(),
        schema: json!({"type":"object"}),
    });
    assert_ne!(hash, prefix_hash(&req));
    let body = encode_request(&req).unwrap();
    assert_eq!(body["tool_choice"], "none");
    assert_eq!(body["tools"][0]["name"], "optional");
    assert!(encode_codex_request(&req).get("tools").is_none());
    req.tools = req.inactive_tools.clone();
    assert!(encode_request(&req).is_err());
}

#[test]
fn native_window_replaces_the_developer_prefix_and_binds_continuations() {
    let mut req = fixture::request("openai");
    req.settings_history = Some(Default::default());
    req.tool_history = Some(vec![]);
    req.messages[0].parts = vec![ContentPart::Text(
        "Summary of earlier conversation:\nportable".into(),
    )];
    let portable_hash = prefix_hash(&req);
    let scope = crate::ReplayScope::new("route", None);
    let output = vec![
        json!({"role":"developer","content":"instructions"}),
        json!({"type":"compaction","encrypted_content":"one"}),
    ];
    req.native_summary = Some(crate::NativeSummary::Window(crate::ResponsesWindow {
        source: crate::ReplaySource {
            model: req.model.clone(),
            api: Some(WireFormat::Responses),
            scope: Some(scope),
        },
        envelope: req.envelope_hash(),
        output: output.clone().into(),
    }));
    req.store_responses = true;
    req.continuation = Some(Continuation {
        scope: Some(scope),
        response_id: "old".into(),
        prefix_len: 1,
        prefix_hash: portable_hash,
    });
    let body = encode_request(&req).unwrap();
    assert!(body.get("previous_response_id").is_none());
    assert_eq!(body["input"], json!(output));
    req.continuation = Some(Continuation {
        scope: Some(scope),
        response_id: "new".into(),
        prefix_len: 1,
        prefix_hash: prefix_hash(&req),
    });
    req.messages.push(Message {
        role: Role::User,
        parts: vec![ContentPart::Text("next".into())],
    });
    let body = encode_request(&req).unwrap();
    assert_eq!(body["previous_response_id"], "new");
    assert_eq!(array(&body["input"]).len(), 1);
    req.tools.push(ToolSpec {
        name: "added".into(),
        description: String::new(),
        schema: json!({}),
    });
    assert!(encode_request(&req).is_err());
}

#[test]
fn encodes_controls_and_exact_suffix() {
    let mut req = fixture::request("openai");
    req.tools.push(ToolSpec {
        name: "run".into(),
        description: "Run".into(),
        schema: json!({"type":"object"}),
    });
    let hash = prefix_hash(&req);
    req.store_responses = true;
    req.continuation = Some(Continuation {
        scope: None,
        response_id: "resp_0".into(),
        prefix_hash: hash,
        prefix_len: req.messages.len(),
    });
    let val = encode_request(&req).unwrap();
    assert_eq!(val["previous_response_id"], "resp_0");
    assert_eq!(val["input"], json!([]));
    req.messages.push(Message {
        role: Role::User,
        parts: vec![ContentPart::Text("next".into())],
    });
    let val = encode_request(&req).unwrap();
    assert_eq!(
        val["input"],
        json!([{"role":"user","content":[{"type":"input_text","text":"next"}]}])
    );
    assert_eq!(val["store"], true);
    assert_eq!(val["reasoning"]["effort"], "high");
    assert_eq!(val["tools"][0]["parameters"], json!({"type":"object"}));
    req.messages[0].parts[0] = ContentPart::Text("changed".into());
    let val = encode_request(&req).unwrap();
    assert!(val["previous_response_id"].is_null());
    req.messages[0].parts[0] = ContentPart::Text("hello".into());
    req.system.push("new rules".into());
    let val = encode_request(&req).unwrap();
    assert!(val["previous_response_id"].is_null());
    assert_eq!(array(&val["input"]).len(), 2);
}

#[test]
fn output_limit_respects_the_responses_minimum() {
    let mut req = fixture::request("openai");
    for n in 1..=17 {
        req.max_output = n;
        for out in [encode_request(&req).unwrap(), encode_codex_request(&req)] {
            assert_eq!(out["max_output_tokens"], n.max(16));
        }
    }
}

#[test]
fn cache_keys_stop_at_64_unicode_characters() {
    let mut req = fixture::request("openai");
    let key = "🦀".repeat(64);
    req.session_id = Some(format!("{key}extra"));
    for out in [encode_request(&req).unwrap(), encode_codex_request(&req)] {
        assert_eq!(out["prompt_cache_key"], key);
    }
}

#[test]
fn max_is_preserved_on_both_responses_wires() {
    let mut req = fixture::request("openai");
    req.model.model.0 = "gpt-6.2-astra".into();
    req.effort = Some(Effort::Max);
    for out in [encode_request(&req).unwrap(), encode_codex_request(&req)] {
        assert_eq!(out["reasoning"]["effort"], "max");
    }
}

#[test]
fn explicit_off_requires_none_support() {
    let mut req = fixture::request("openai");
    req.effort = Some(Effort::Off);
    for model in ["gpt-5.1", "gpt-5.4-mini", "gpt-6.1-terra"] {
        req.model.model.0 = model.into();
        for out in [encode_request(&req).unwrap(), encode_codex_request(&req)] {
            assert_eq!(out["reasoning"], json!({"effort":"none"}));
        }
    }
    req.settings_history = Some(Default::default());
    assert_eq!(encode_request(&req).unwrap()["reasoning"]["effort"], "none");
    for model in [
        "o3",
        "gpt-5-mini",
        "gpt-5.2-pro",
        "gpt-5.3-codex",
        "gpt-6.1-sol",
        "gpt-6.2-astra",
        "gpt-6.2-sol",
    ] {
        req.model.model.0 = model.into();
        for out in [encode_request(&req).unwrap(), encode_codex_request(&req)] {
            assert!(out.get("reasoning").is_none());
        }
    }
}

#[test]
fn codex_keeps_instructions_in_the_cacheable_prefix_since_gpt_6_2() {
    let mut req = fixture::request("openai-codex");
    req.model.model.0 = "gpt-6.1-sol".into();
    let old = encode_codex_request(&req);
    assert_eq!(old["instructions"], "instructions");
    for model in ["gpt-6.2-sol", "gpt-6.3-astra", "gpt-6.10"] {
        req.model.model.0 = model.into();
        let out = encode_codex_request(&req);
        assert!(out.get("instructions").is_none());
        assert_eq!(
            out["input"][0],
            json!({"role":"developer","content":"instructions"})
        );
        assert_eq!(&array(&out["input"])[1..], array(&old["input"]));
    }
}

#[test]
fn codex_replays_full_input_without_server_state() {
    let mut req = fixture::request("codex");
    req.model.model.0 = "gpt-5-codex".into();
    req.session_id = Some("session-a".into());
    req.system = vec!["first".into(), "second".into()];
    req.effort = Some(Effort::Minimal);
    req.tools.push(ToolSpec {
        name: "run".into(),
        description: "Run".into(),
        schema: json!({"type":"object"}),
    });
    req.messages.push(Message {
        role: Role::Assistant,
        parts: vec![ContentPart::Reasoning {
            text: String::new(),
            sig: Some(crate::OpaqueSig {
                provider: req.model.provider.clone(),
                payload: json!({"type":"reasoning","encrypted_content":"opaque"}),
            }),
            source: Some(crate::ReplaySource {
                scope: None,
                model: req.model.clone(),
                api: Some(WireFormat::CodexResponses),
            }),
        }],
    });
    let full = encode_request(&req).unwrap();
    req.store_responses = true;
    req.continuation = Some(Continuation {
        scope: None,
        response_id: "prior".into(),
        prefix_hash: prefix_hash(&req),
        prefix_len: req.messages.len(),
    });
    assert!(
        encode_request(&req)
            .unwrap()
            .get("previous_response_id")
            .is_none()
    );
    let out = encode_codex_request(&req);
    assert_eq!(out["model"], "gpt-5-codex");
    assert_eq!(out["store"], false);
    assert_eq!(out["stream"], true);
    assert_eq!(out["tool_choice"], "auto");
    assert_eq!(out["parallel_tool_calls"], true);
    assert_eq!(out["include"], json!(["reasoning.encrypted_content"]));
    assert_eq!(out["reasoning"], json!({"effort":"low","summary":"auto"}));
    assert_eq!(out["prompt_cache_key"], "session-a");
    assert_eq!(out["prompt_cache_key"], full["prompt_cache_key"]);
    assert_eq!(out["tools"], full["tools"]);
    assert_eq!(out["instructions"], "first\n\nsecond");
    assert_eq!(out["input"][1]["encrypted_content"], "opaque");
    assert_eq!(array(&full["input"]).len(), 1);
    assert!(out.get("previous_response_id").is_none());
    assert_eq!(out["max_output_tokens"], full["max_output_tokens"]);
    req.system.clear();
    req.effort = None;
    req.tools.clear();
    req.session_id = None;
    let out = encode_codex_request(&req);
    assert!(out.get("prompt_cache_key").is_none());
    assert_eq!(out["instructions"], "You are a helpful assistant.");
    assert_eq!(out["include"], json!(["reasoning.encrypted_content"]));
    assert!(out.get("reasoning").is_none());
    assert!(out.get("tools").is_none());
}

#[test]
fn completed_items_round_trip_only_for_their_source_route() {
    let mut req = fixture::request("openai-codex");
    req.model.model.0 = "gpt-6.2".into();
    let mut dec = ResponsesDecoder::for_model(req.model.provider.clone(), &req.model.model.0);
    let mut feed = |data: Value| {
        dec.feed(&SseEvent {
            event: None,
            data: data.to_string(),
        })
        .unwrap()
    };
    feed(json!({"type":"response.output_item.added","output_index":0,
        "item":{"type":"message","id":"msg_note","phase":"commentary"}}));
    feed(json!({"type":"response.output_item.added","output_index":2,
        "item":{"type":"function_call","id":"fc_tool","call_id":"call_a","name":"read"}}));
    let content = json!([
        {"type":"output_text","text":"first","annotations":[]},
        {"type":"output_text","text":"second","annotations":[]}
    ]);
    let reasoning =
        json!({"type":"reasoning","id":"rs_one","encrypted_content":"opaque","summary":[]});
    let args = r#"{ "path": "file" }"#;
    let events = feed(json!({"type":"response.completed","response":{"output":[
        {"type":"message","content":content,"status":"completed"},
        reasoning,
        {"type":"function_call","call_id":"call_a","name":"read","arguments":args,"status":"completed"},
        {"type":"message","id":"msg_final","phase":"final_answer","content":[{"type":"output_text","text":"done"}]}
    ]}}));
    let [StreamEvent::Done(resp)] = events.as_slice() else {
        panic!("expected completed response")
    };
    let msg = Message {
        role: Role::Assistant,
        parts: resp.parts.clone(),
    };
    let saved = serde_json::to_value(&msg).unwrap();
    assert_eq!(
        saved["parts"][0]["ResponsesText"]["replay"]["id"],
        "msg_note"
    );
    assert_eq!(
        saved["parts"][3]["ToolCall"]["replay"]["status"],
        "completed"
    );
    req.messages.push(serde_json::from_value(saved).unwrap());
    {
        let out = encode_request(&req).unwrap();
        let items = array(&out["input"]);
        assert_eq!(items.len(), 5);
        assert_eq!(
            items[1],
            json!({"type":"message","role":"assistant","id":"msg_note","phase":"commentary","status":"completed","content":content})
        );
        assert_eq!(items[2], reasoning);
        assert_eq!(
            items[3],
            json!({"type":"function_call","id":"fc_tool","call_id":"call_a","name":"read","arguments":args,"status":"completed"})
        );
        assert_eq!(items[4]["id"], "msg_final");
        assert_eq!(items[4]["phase"], "final_answer");
        assert_eq!(items[4]["status"], "completed");
    }
    {
        let mut edited = req.clone();
        let ContentPart::ToolCall { args, .. } = &mut edited.messages.last_mut().unwrap().parts[3]
        else {
            panic!()
        };
        *args = json!({"path":"edited"});
        let body = encode_request(&edited).unwrap();
        assert_eq!(
            body["input"][3],
            json!({"type":"function_call","call_id":"call_a","name":"read","arguments":r#"{"path":"edited"}"#})
        );
    }
    {
        let mut changed = req.clone();
        changed.messages.push(Message {
            role: Role::Tool,
            parts: vec![ContentPart::ToolResult {
                call_id: "call_a".into(),
                name: "read".into(),
                text: "data".into(),
                images: vec![],
                is_error: false,
            }],
        });
        changed.settings_history = Some(crate::SettingsHistory {
            systems: vec![(1, vec!["old".into()])],
            efforts: vec![(1, Some(Effort::Low))],
        });
        let hash = prefix_hash(&changed);
        let body = encode_request(&changed).unwrap();
        let items = array(&body["input"]);
        assert_eq!(items[0], json!({"role":"developer","content":"old"}));
        assert_eq!(items[3], reasoning);
        assert_eq!(items[4]["arguments"], args);
        assert_eq!(items[6]["type"], "function_call_output");
        assert_eq!(items[7]["role"], "developer");
        assert_eq!(
            items[8],
            json!({"type":"configuration_update","reasoning":{"effort":"high"}})
        );
        changed.tools.push(ToolSpec {
            name: "search".into(),
            description: "Find".into(),
            schema: json!({"type":"object"}),
        });
        changed.store_responses = true;
        changed.continuation = Some(Continuation {
            scope: None,
            response_id: "old".into(),
            prefix_hash: prefix_hash(&changed),
            prefix_len: changed.messages.len(),
        });
        changed.tool_history = Some(vec![crate::ToolPeriod {
            through: 1,
            added: vec!["search".into()],
            ..Default::default()
        }]);
        let dynamic = encode_request(&changed).unwrap();
        assert!(dynamic.get("previous_response_id").is_none());
        let input = array(&dynamic["input"]);
        assert_eq!(&input[..7], &items[..7]);
        assert_eq!(input[7]["type"], "additional_tools");
        assert_eq!(input[7]["tools"][0]["strict"], false);
        assert_eq!(&input[8..], &items[7..]);
        changed.tool_history.as_mut().unwrap()[0].through = 2;
        assert!(encode_request(&changed).is_err());
        changed.tool_history = None;
        changed.settings_history.as_mut().unwrap().systems[0].0 = 2;
        assert_ne!(prefix_hash(&changed), hash);
        assert!(encode_request(&changed).is_err());
    }
    req.system.clear();
    let mut foreign = req.clone();
    foreign.model.provider.0 = "other".into();
    let mut renamed = req.clone();
    renamed.model.model.0 = "other-model".into();
    for out in [
        encode_request(&foreign).unwrap(),
        encode_request(&renamed).unwrap(),
        encode_codex_request(&req),
    ] {
        let items = array(&out["input"]);
        for item in items {
            assert_ne!(item["type"], "reasoning");
            for key in ["id", "phase", "status"] {
                assert!(item.get(key).is_none(), "{item}");
            }
        }
        assert_eq!(items[1]["content"][0]["text"], "first");
        assert_eq!(items[2]["call_id"], "call_a");
        assert_eq!(items[3]["content"][0]["text"], "done");
    }
    let old: ContentPart =
        serde_json::from_value(json!({"ToolCall":{"id":"a","name":"read","args":{}}})).unwrap();
    assert!(matches!(old, ContentPart::ToolCall { replay: None, .. }));
}

fn stream_error(error: Value) -> WireError {
    let mut dec = ResponsesDecoder::new(ProviderId("test".into()));
    dec.feed(&SseEvent {
        event: None,
        data: json!({"type":"response.failed", "error":null, "response":{"error":error}})
            .to_string(),
    })
    .unwrap_err()
}

#[test]
fn early_response_id_alone_does_not_authorize_continuation() {
    for id in [Value::Null, json!(""), json!("resp_a")] {
        let mut dec = ResponsesDecoder::default();
        dec.feed(&fixture::event(
            json!({"type":"response.created","response":{"id":"resp_a"}}),
        ))
        .unwrap();
        let events = dec
            .feed(&fixture::event(json!({
                "type":"response.completed","response":{"id":id,"status":"completed","output":[]}
            })))
            .unwrap();
        let [StreamEvent::Done(resp)] = events.as_slice() else {
            panic!("missing completion")
        };
        assert_eq!(
            resp.response_id.as_deref(),
            id.as_str().filter(|s| !s.is_empty())
        );
    }
}

#[test]
fn completion_cannot_attach_another_response_to_streamed_calls() {
    let mut dec = ResponsesDecoder::default();
    for event in [
        json!({"type":"response.created","response":{"id":"resp_a"}}),
        json!({"type":"response.output_item.done","output_index":0,"item":{
            "type":"function_call","call_id":"call_a","name":"read","arguments":"{}"
        }}),
    ] {
        dec.feed(&fixture::event(event)).unwrap();
    }
    let completed = fixture::event(json!({
        "type":"response.completed","response":{"id":"resp_b","status":"completed"}
    }));
    assert!(matches!(dec.feed(&completed), Err(WireError::Protocol(_))));
}

#[test]
fn event_only_failure_survives_completion_and_eof() {
    let mut dec = ResponsesDecoder::new(ProviderId("test".into()));
    let failed = SseEvent {
        event: Some("response.failed".into()),
        data: json!({"response":{"error":{"code":"rate_limit_exceeded","message":"slow down"}}})
            .to_string(),
    };
    let err = dec.feed(&failed).unwrap_err();
    assert!(matches!(err, WireError::RateLimit { .. }));
    let completed = SseEvent {
        event: Some("response.completed".into()),
        data: json!({"response":{"status":"completed","output":[]}}).to_string(),
    };
    assert_eq!(dec.feed(&completed).unwrap_err(), err);
    assert_eq!(dec.finish().unwrap_err(), err);
}

#[test]
fn stream_errors_prefer_structured_codes() {
    for code in [
        "overloaded_error",
        "server_is_overloaded",
        "slow_down",
        "rate_limit_error",
        "rate_limit_exceeded",
    ] {
        let err = stream_error(json!({"type":code, "message":"too many tokens"}));
        assert!(
            matches!(
                err,
                WireError::RateLimit {
                    retry_after_ms: None,
                    ..
                }
            ),
            "{code}: {err}"
        );
        assert!(err.is_retryable());
    }
    let err = stream_error(json!({"status":"RESOURCE_EXHAUSTED","message":"try again later"}));
    assert!(matches!(
        err,
        WireError::RateLimit {
            retry_after_ms: None,
            ..
        }
    ));
    assert!(err.is_retryable());
    for code in [
        "server_error",
        "upstream_stream_read_error",
        "internal_error",
        "service_unavailable",
        "UNAVAILABLE",
        "INTERNAL",
    ] {
        let err = stream_error(json!({"code":code, "message":"too many tokens"}));
        assert!(matches!(err, WireError::Transport(_)), "{code}: {err}");
        assert!(err.is_retryable());
    }
    for code in [
        "usage_not_included",
        "insufficient_quota",
        "billing_hard_limit_reached",
        "usage_limit_reached",
    ] {
        let err = stream_error(json!({"code":code, "type":"rate_limit_error", "retry_after":0}));
        assert!(matches!(err, WireError::InvalidRequest(_)), "{code}: {err}");
        assert!(!err.is_retryable());
    }
    for error in [
        json!({"code":"context_length_exceeded", "message":"rate limit"}),
        json!({"message":"too many tokens"}),
    ] {
        assert!(matches!(stream_error(error), WireError::ContextOverflow(_)));
    }
    assert!(matches!(
        stream_error(json!({"message":"vision is not supported"})),
        WireError::UnsupportedImage(_)
    ));
}

#[test]
fn upstream_interruption_after_partial_text_requires_a_retryable_code() {
    for (code, retryable) in [
        ("upstream_stream_read_error", true),
        ("invalid_input", false),
    ] {
        let mut dec = ResponsesDecoder::default();
        dec.feed(&fixture::event(json!({
            "type":"response.output_text.delta","output_index":0,"delta":"partial"
        })))
        .unwrap();
        let err = dec.feed(&fixture::event(json!({
            "type":"response.failed",
            "response":{"error":{"code":code,"message":"Upstream response stream was interrupted"}}
        }))).unwrap_err();
        assert_eq!(err.is_retryable(), retryable, "{code}: {err}");
    }
}

#[test]
fn stream_errors_carry_unclamped_retry_advice() {
    for (field, val, want) in [
        ("retry_after_ms", json!(12.25), Some(13)),
        ("retry_after", json!("0.5"), Some(500)),
        ("resets_in_seconds", json!(120), Some(120_000)),
        ("retry_after_ms", json!("inf"), None),
        ("retry_after", json!(-2), None),
    ] {
        let err = stream_error(json!({"code":"server_error", (field):val}));
        assert_eq!(err.retry_after_ms(), want);
        assert!(err.is_retryable());
    }
}

#[test]
fn codex_rate_limit_retry_advice_prefers_headers_to_text() {
    for (msg, headers, ms) in [
        ("Please try again in 11.054s.", json!({}), 11_054),
        ("Please try again in 500ms.", json!({}), 500),
        ("Try again in 2m.", json!({}), 120_000),
        (
            "Try again in 2m.",
            json!({"Retry-After-Ms":"12.25","Retry-After":"5"}),
            13,
        ),
        (
            "Try again in 2m.",
            json!({"retry-after-ms":-1,"retry-after":"5"}),
            5_000,
        ),
        #[cfg(feature = "http")]
        (
            "Try again in 2m.",
            json!({"Retry-After":"Sun, 06 Nov 1994 08:49:37 GMT"}),
            0,
        ),
        (
            "Try again in 35 seconds.",
            json!({"rEtRy-AfTeR":"120"}),
            120_000,
        ),
    ] {
        let err =
            stream_error(json!({"code":"rate_limit_exceeded","message":msg,"headers":headers}));
        assert_eq!(err.retry_after_ms(), Some(ms));
    }
}

#[test]
fn response_done_uses_terminal_status_or_infers_it_from_details() {
    for (mut resp, want) in [
        (json!({"status":"completed"}), StopReason::EndTurn),
        (json!({}), StopReason::EndTurn),
        (
            json!({"error":null,"incomplete_details":null}),
            StopReason::EndTurn,
        ),
        (
            json!({"status":"incomplete","incomplete_details":{"reason":"content_filter"}}),
            StopReason::ContentFilter,
        ),
        (
            json!({"incomplete_details":{"reason":"max_output_tokens"}}),
            StopReason::MaxTokens,
        ),
    ] {
        let mut dec = ResponsesDecoder::default();
        dec.feed(&fixture::event(
            json!({"type":"response.output_text.delta","delta":"partial"}),
        ))
        .unwrap();
        if want != StopReason::EndTurn {
            let call = json!({"type":"function_call","name":"run","call_id":"a","arguments":"{"});
            dec.feed(&fixture::event(
                json!({"type":"response.output_item.added","output_index":1,"item":call}),
            ))
            .unwrap();
            resp["output"] = json!([
                {"type":"message","content":[{"type":"output_text","text":"partial"}]}, call
            ]);
        }
        let out = dec
            .feed(&fixture::event(
                json!({"type":"response.done","response":resp}),
            ))
            .unwrap();
        let resp = fixture::done(out);
        assert_eq!(resp.stop, want);
        assert_eq!(resp.parts, [ContentPart::Text("partial".into())]);
    }
}

#[test]
fn response_done_rejects_failed_cancelled_and_nonterminal_statuses() {
    for (resp, msg) in [
        (
            json!({"status":"failed","error":{"message":"failed upstream"}}),
            "failed upstream",
        ),
        (
            json!({"error":{"message":"inferred failure"},"incomplete_details":{}}),
            "inferred failure",
        ),
        (json!({"status":"cancelled"}), "unsuccessful"),
        (json!({"status":"in_progress"}), "unsuccessful"),
    ] {
        let mut dec = ResponsesDecoder::default();
        let err = dec
            .feed(&fixture::event(
                json!({"type":"response.done","response":resp}),
            ))
            .unwrap_err();
        assert!(matches!(&err, WireError::Protocol(s) if s.contains(msg)));
        assert_eq!(dec.finish(), Err(err));
    }
}

#[test]
fn decodes_text_parallel_calls_usage_and_signed_replay() {
    let mut req = fixture::request("openai");
    let mut dec = ResponsesDecoder::for_codex_model(req.model.provider.clone(), &req.model.model.0);
    let reasoning = json!({"type":"reasoning","id":"rs_1","encrypted_content":"opaque","summary":[{"type":"summary_text","text":"thinking"}]});
    let call =
        |id, name, args| json!({"type":"function_call","call_id":id,"name":name,"arguments":args});
    for (i, item) in [(2, call("a", "one", "")), (3, call("b", "two", ""))] {
        assert!(matches!(
            dec.feed(&fixture::event(
                json!({"type":"response.output_item.added","output_index":i,"item":item})
            ))
            .unwrap()
            .as_slice(),
            [StreamEvent::ToolCallDelta { name: Some(_), .. }]
        ));
    }
    for (i, s) in [(2, "{\"x\":"), (3, "{}"), (2, "1}")] {
        dec.feed(&fixture::event(
            json!({"type":"response.function_call_arguments.delta","output_index":i,"delta":s}),
        ))
        .unwrap();
    }
    assert_eq!(
        dec.feed(&fixture::event(
            json!({"type":"response.output_text.delta","output_index":1,"delta":"hi"})
        ))
        .unwrap(),
        vec![StreamEvent::TextDelta("hi".into())]
    );
    let out = dec.feed(&fixture::event(json!({"type":"response.completed","response":{
        "id":"resp_1","output":[reasoning,{"type":"message","content":[{"type":"output_text","text":"hi"}]},
            call("a", "one", "{\"x\":1}"), call("b", "two", "{}")],
        "usage":{"input_tokens":7,"output_tokens":4,"input_tokens_details":{"cached_tokens":3}}
    }}))).unwrap();
    let resp = fixture::done(out);
    assert!(matches!(dec.finish(), Err(WireError::Protocol(_))));
    assert_eq!(resp.stop, StopReason::ToolUse);
    assert_eq!(resp.response_id.as_deref(), Some("resp_1"));
    assert!(resp.parts[0].protects_prefix());
    assert_eq!(
        resp.usage.unwrap(),
        Usage {
            input: 7,
            output: 4,
            cache_read: 3,
            cache_write: 0
        }
    );
    assert!(
        matches!(&resp.parts[2], ContentPart::ToolCall { id, args, .. } if id == "a" && args == &json!({"x":1}))
    );
    assert!(matches!(&resp.parts[3], ContentPart::ToolCall { id, .. } if id == "b"));
    req.messages.push(Message {
        role: Role::Assistant,
        parts: resp.parts,
    });
    let val = encode_codex_request(&req);
    assert_eq!(val["input"][1], reasoning);
    req.model.model.0 = "other-model".into();
    let val = encode_codex_request(&req);
    assert!(val["input"][1]["encrypted_content"].is_null());
    assert_eq!(val["input"][1]["content"][0]["text"], "hi");
    assert_eq!(val["input"][2]["call_id"], "a");
}

#[test]
fn refuses_invalid_calls_and_eof_without_completion() {
    let call = |id, raw| json!({"type":"function_call","call_id":id,"name":"run","arguments":raw});
    for out in [
        json!([call("a", "{")]),
        json!([call("a", "[]")]),
        json!([call("a", "{}"), call("a", "{}")]),
    ] {
        let mut dec = ResponsesDecoder::default();
        let err = dec
            .feed(&fixture::event(
                json!({"type":"response.completed","response":{"output":out}}),
            ))
            .unwrap_err();
        assert!(matches!(err, WireError::Protocol(_)));
        assert_eq!(dec.finish(), Err(err));
    }
    let mut dec = ResponsesDecoder::default();
    dec.feed(&fixture::event(
        json!({"type":"response.output_item.added","output_index":0,"item":call("a", "")}),
    ))
    .unwrap();
    assert!(matches!(dec.finish(), Err(WireError::TruncatedStream(_))));
}

#[test]
fn refusal_evidence_survives_terminal_replacement_and_blocks_calls() {
    let refusal = json!({"type":"refusal","refusal":"No."});
    let message = json!({"type":"message","content":[refusal]});
    let call = json!({"type":"function_call","call_id":"a","name":"run","arguments":"{}"});
    for start in [
        json!({"type":"response.refusal.delta","output_index":0,"delta":"No."}),
        json!({"type":"response.refusal.done","output_index":0,"refusal":"No."}),
        json!({"type":"response.content_part.done","output_index":0,"part":refusal}),
        json!({"type":"response.output_item.done","output_index":0,"item":message}),
        Value::Null,
    ] {
        let mut dec = ResponsesDecoder::default();
        let final_message = if start.is_null() {
            message.clone()
        } else {
            dec.feed(&fixture::event(start)).unwrap();
            json!({"type":"message","content":[]})
        };
        let end = fixture::event(
            json!({"type":"response.completed","response":{"output":[final_message,call]}}),
        );
        let err = dec.feed(&end).unwrap_err();
        assert!(matches!(err, WireError::Protocol(_)));
        assert_eq!(dec.finish(), Err(err));
    }
}

#[test]
fn streamed_refusal_keeps_its_replay_kind_when_final_content_is_missing() {
    let mut dec = ResponsesDecoder::default();
    dec.feed(&fixture::event(
        json!({"type":"response.refusal.delta","delta":"No."}),
    ))
    .unwrap();
    let resp = fixture::done(
        dec.feed(&fixture::event(
            json!({"type":"response.completed","response":{"output":[
                {"type":"message","id":"msg_1","content":[]}
            ]}}),
        ))
        .unwrap(),
    );
    assert!(matches!(
        &resp.parts[..],
        [ContentPart::ResponsesText { refusal: true, .. }]
    ));
}

#[test]
fn a_responses_slot_cannot_turn_into_a_tool_call() {
    let call = json!({"type":"function_call","call_id":"a","name":"run","arguments":"{}"});
    for start in [
        json!({"type":"response.output_item.added","output_index":0,"item":{"type":"message"}}),
        json!({"type":"response.output_text.delta","output_index":0,"delta":"answer"}),
        json!({"type":"response.reasoning_summary_text.delta","output_index":0,"delta":"thinking"}),
        json!({"type":"response.output_item.done","output_index":0,"item":{"type":"reasoning"}}),
    ] {
        for change in [
            json!({"type":"response.output_item.added","output_index":0,"item":call}),
            json!({"type":"response.output_item.done","output_index":0,"item":call}),
            json!({"type":"response.completed","response":{"output":[call]}}),
        ] {
            let mut dec = ResponsesDecoder::default();
            dec.feed(&fixture::event(start.clone())).unwrap();
            let err = dec.feed(&fixture::event(change)).unwrap_err();
            assert!(matches!(err, WireError::Protocol(_)));
            assert_eq!(dec.finish(), Err(err));
        }
    }
}

#[test]
fn message_and_reasoning_ids_must_agree_across_snapshots() {
    for kind in ["message", "reasoning"] {
        for stage in ["added", "done"] {
            let mut dec = ResponsesDecoder::default();
            dec.feed(&fixture::event(
                json!({"type":format!("response.output_item.{stage}"),
                "output_index":0,"item":{"type":kind,"id":"first"}}),
            ))
            .unwrap();
            let err = dec
                .feed(&fixture::event(json!({"type":"response.completed",
                "response":{"output":[{"type":kind,"id":"second"}]}})))
                .unwrap_err();
            assert!(matches!(err, WireError::Protocol(_)));
        }
    }
}

#[test]
fn terminal_snapshot_cannot_move_a_closed_item_to_another_index() {
    let mut dec = ResponsesDecoder::default();
    let item = json!({"type":"reasoning","id":"rs_1"});
    dec.feed(&fixture::event(
        json!({"type":"response.output_item.done","output_index":1,"item":item}),
    ))
    .unwrap();
    let result = dec.feed(&fixture::event(
        json!({"type":"response.completed","response":{"output":[item]}}),
    ));
    assert!(matches!(result, Err(WireError::Protocol(_))));
}

#[test]
fn terminal_reasoning_keeps_signed_content_from_the_same_closed_item() {
    let mut dec = ResponsesDecoder::default();
    dec.feed(&fixture::event(
        json!({"type":"response.output_item.done","output_index":0,
        "item":{"type":"reasoning","id":"rs_1","encrypted_content":"opaque"}}),
    ))
    .unwrap();
    let out = dec
        .feed(&fixture::event(
            json!({"type":"response.completed","response":{"output":[
                {"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"final"}]}
            ]}}),
        ))
        .unwrap();
    let resp = fixture::done(out);
    let ContentPart::Reasoning {
        text,
        sig: Some(sig),
        ..
    } = &resp.parts[0]
    else {
        panic!()
    };
    assert_eq!(text, "final");
    assert_eq!(sig.payload["encrypted_content"], "opaque");
    assert_eq!(sig.payload["summary"][0]["text"], "final");
}

#[test]
fn terminal_usage_rejects_malformed_counters() {
    for usage in [
        json!({"input_tokens":-1}),
        json!({"output_tokens":"1"}),
        json!({"input_tokens_details":{"cached_tokens":false}}),
        json!({"input_tokens_details":{"cache_write_tokens":-1}}),
    ] {
        let result = ResponsesDecoder::default().feed(&fixture::event(json!({
            "type":"response.completed","response":{"usage":usage}
        })));
        assert!(matches!(result, Err(WireError::Protocol(_))), "{usage}");
    }
}

#[test]
fn empty_terminal_snapshot_keeps_closed_messages_but_cannot_infer_calls() {
    for item in [
        json!({"type":"message","content":[{"type":"output_text","text":"answer"}]}),
        json!({"type":"function_call","call_id":"a","name":"run","arguments":"{}"}),
    ] {
        let mut dec = ResponsesDecoder::default();
        dec.feed(&fixture::event(json!({
            "type":"response.output_item.done","output_index":0,"item":item
        })))
        .unwrap();
        let out = dec.feed(&fixture::event(json!({
            "type":"response.completed","response":{"output":[]}
        })));
        if item["type"] == "message" {
            assert_eq!(
                fixture::done(out.unwrap()).parts,
                [ContentPart::Text("answer".into())]
            );
        } else {
            assert!(matches!(out, Err(WireError::TruncatedStream(_))));
        }
    }
}

#[test]
fn malformed_or_missing_terminal_output_cannot_authorize_a_closed_call() {
    for response in [json!({"output":{}}), json!({})] {
        let mut dec = ResponsesDecoder::default();
        dec.feed(&fixture::event(json!({
            "type":"response.output_item.done","output_index":0,
            "item":{"type":"function_call","call_id":"a","name":"run","arguments":"{}"}
        })))
        .unwrap();
        let err = dec
            .feed(&fixture::event(json!({
                "type":"response.completed","response":response
            })))
            .unwrap_err();
        if response.get("output").is_none() {
            assert!(matches!(err, WireError::TruncatedStream(_)));
        } else {
            assert!(matches!(err, WireError::Protocol(_)));
        }
    }
}

#[test]
fn completed_response_does_not_override_unfinished_calls_or_errors() {
    for status in [json!("cancelled"), json!("unknown"), json!(false)] {
        let mut dec = ResponsesDecoder::default();
        let result = dec.feed(&fixture::event(json!({
            "type":"response.completed","response":{"output":[{
                "type":"function_call","call_id":"a","name":"run","arguments":"{}","status":status
            }]}
        })));
        assert!(result.is_err());
    }
    for mut response in [
        json!({"error":{"message":"failed upstream"}}),
        json!({"incomplete_details":{"reason":"max_output_tokens"}}),
    ] {
        response["output"] =
            json!([{"type":"function_call","call_id":"a","name":"run","arguments":"{}"}]);
        let mut dec = ResponsesDecoder::default();
        assert!(
            dec.feed(&fixture::event(json!({
                "type":"response.completed","response":response
            })))
            .is_err()
        );
    }
}

#[test]
fn token_limit_keeps_only_public_text() {
    let mut dec = ResponsesDecoder::default();
    dec.feed(&fixture::event(
        json!({"type":"response.output_text.delta","output_index":0,"delta":"partial"}),
    ))
    .unwrap();
    dec.feed(&fixture::event(json!({
        "type":"response.output_item.done","output_index":2,
        "item":{"type":"function_call","call_id":"a","name":"run","arguments":"{"}
    })))
    .unwrap();
    let out = dec.feed(&fixture::event(json!({"type":"response.incomplete","response":{
        "output":[{"type":"message","content":[{"type":"output_text","text":"partial"}]},
            {"type":"reasoning","summary":[{"text":"private"}]},
            {"type":"function_call","call_id":"a","name":"run","arguments":"{","status":"incomplete"},
            {"type":"function_call","call_id":"b","name":"run","arguments":"{}","status":"completed"}],
        "incomplete_details":{"reason":"max_output_tokens"}
    }}))).unwrap();
    let resp = fixture::done(out);
    assert_eq!(resp.stop, StopReason::MaxTokens);
    assert_eq!(resp.parts, vec![ContentPart::Text("partial".into())]);
}

#[test]
fn stateless_and_out_of_range_continuations_keep_full_input() {
    use crate::prefix_hash_of;
    let mut req = fixture::request("openai");
    req.store_responses = false;
    req.continuation = Some(Continuation {
        scope: None,
        response_id: "prior".into(),
        prefix_hash: prefix_hash(&req),
        prefix_len: req.messages.len(),
    });
    let out = encode_request(&req).unwrap();
    assert_eq!(out["store"], false);
    assert!(out.get("previous_response_id").is_none());
    assert_eq!(array(&out["input"]).len(), 1);
    assert_eq!(prefix_hash_of(&req, usize::MAX), None);
    if let Some(c) = &mut req.continuation {
        c.prefix_len += 1;
        req.store_responses = true;
    }
    let out = encode_request(&req).unwrap();
    assert!(out.get("previous_response_id").is_none());
    assert_eq!(array(&out["input"]).len(), 1);
}

#[test]
fn final_output_and_streamed_fallback_share_one_assembled_budget() {
    let mut dec = ResponsesDecoder::default();
    dec.feed(&fixture::event(json!({
        "type":"response.output_text.delta","output_index":1,"delta":"a".repeat(9 * 1024 * 1024)
    })))
    .unwrap();
    let out = dec.feed(&fixture::event(json!({
        "type":"response.completed","response":{"output":[
            {"type":"message","content":[{"type":"output_text","text":"b".repeat(8 * 1024 * 1024)}]}
        ]}
    })));
    assert!(matches!(out, Err(WireError::Protocol(_))));
}

#[test]
fn validates_argument_event_identity_and_seals_arguments_on_done() {
    let make = || {
        let mut dec = ResponsesDecoder::default();
        for i in 0..2 {
            dec.feed(&fixture::event(json!({
                "type":"response.output_item.added","output_index":i,
                "item":{"type":"function_call","id":format!("item{i}"),"call_id":format!("call{i}"),"name":"f"}
            }))).unwrap();
        }
        dec
    };
    let done = |id| {
        fixture::event(json!({
            "type":"response.function_call_arguments.done","output_index":0,"item_id":id,"arguments":"{}"
        }))
    };
    let delta = |i, id| {
        fixture::event(json!({
            "type":"response.function_call_arguments.delta","output_index":i,"item_id":id,"delta":" "
        }))
    };
    assert!(
        matches!(make().feed(&done("item1")), Err(WireError::Protocol(s)) if s.contains("item_id"))
    );
    assert!(
        matches!(make().feed(&delta(1, "item0")), Err(WireError::Protocol(s)) if s.contains("item_id"))
    );

    let mut dec = make();
    assert!(dec.feed(&done("item0")).unwrap().is_empty());
    assert!(dec.feed(&delta(1, "item1")).is_ok());
    assert!(
        matches!(dec.feed(&delta(0, "item0")), Err(WireError::Protocol(s)) if s.contains("completion"))
    );
}

#[test]
fn retained_completed_items_charge_fields_ignored_by_response_conversion() {
    for item in [
        json!({"type":"function_call","call_id":"a","name":"f","arguments":"{}"}),
        json!({"type":"message","content":[{"type":"output_text","text":"ok"}]}),
        json!({"type":"reasoning","summary":[{"type":"summary_text","text":"plan"}]}),
    ] {
        let mut dec = ResponsesDecoder::default();
        let mut item = item;
        item["ignored"] = json!("x".repeat(budget::MAX_BYTES / 2));
        let first = fixture::event(
            json!({"type":"response.output_item.done","output_index":0,"item":item}),
        );
        if item["type"] == "function_call" {
            item["call_id"] = json!("b");
        }
        let second = fixture::event(
            json!({"type":"response.output_item.done","output_index":1,"item":item}),
        );
        assert!(dec.feed(&first).unwrap().is_empty());
        assert!(matches!(dec.feed(&second), Err(WireError::Protocol(s)) if s.contains("16 MiB")));
    }
}
