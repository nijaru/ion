use super::*;
use crate::codec::tests as fixture;
use crate::{Continuation, Message, Role, StopReason, ToolSpec, Usage, prefix_hash};

#[test]
fn encodes_controls_and_exact_suffix() {
    let mut req = fixture::request("openai");
    req.tools.push(ToolSpec {
        name: "run".into(),
        description: "Run".into(),
        schema: json!({"type":"object"}),
    });
    let hash = prefix_hash(&req);
    req.continuation = Some(Continuation {
        response_id: "resp_0".into(),
        prefix_hash: hash,
        prefix_len: req.messages.len(),
        stateful: true,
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
fn decodes_text_parallel_calls_usage_and_signed_replay() {
    let mut dec = ResponsesDecoder::default();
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
    let mut req = fixture::request("openai");
    req.messages.push(Message {
        role: Role::Assistant,
        parts: resp.parts,
    });
    let val = encode_request(&req).unwrap();
    assert_eq!(val["input"][1], reasoning);
    req.model.provider.0 = "foreign".into();
    let val = encode_request(&req).unwrap();
    assert!(val["input"][1]["encrypted_content"].is_null());
    assert_eq!(val["input"][1]["content"][0]["text"], "thinking");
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
            {"type":"function_call","call_id":"a","name":"run","arguments":"{","status":"incomplete"}],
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
    req.continuation = Some(Continuation {
        response_id: "prior".into(),
        prefix_hash: prefix_hash(&req),
        prefix_len: req.messages.len(),
        stateful: false,
    });
    let out = encode_request(&req).unwrap();
    assert_eq!(out["store"], false);
    assert!(out.get("previous_response_id").is_none());
    assert_eq!(array(&out["input"]).len(), 1);
    assert_eq!(prefix_hash_of(&req, usize::MAX), None);
    if let Some(c) = &mut req.continuation {
        c.prefix_len += 1;
        c.stateful = true;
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
