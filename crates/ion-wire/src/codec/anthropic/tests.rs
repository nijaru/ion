use super::*;
use crate::codec::tests as fixture;
use crate::{Message, ToolSpec};

fn start(i: u64, block: Value) -> Value {
    json!({"type":"content_block_start","index":i,"content_block":block})
}

fn update(i: u64, delta: Value) -> Value {
    json!({"type":"content_block_delta","index":i,"delta":delta})
}

fn close(i: u64) -> Value {
    json!({"type":"content_block_stop","index":i})
}

#[test]
fn decodes_blocks_with_parallel_calls_and_cumulative_usage() {
    let mut dec = AnthropicDecoder::default();
    let mut out = Vec::new();
    for val in [
        json!({"type":"message_start","message":{"id":"m","usage":{"input_tokens":3,"output_tokens":1,"cache_creation_input_tokens":9,"cache_read_input_tokens":7}}}),
        start(0, json!({"type":"thinking","thinking":""})),
        update(0, json!({"type":"thinking_delta","thinking":"plan"})),
        update(0, json!({"type":"signature_delta","signature":"signed"})),
        close(0),
        start(1, json!({"type":"text","text":""})),
        update(1, json!({"type":"text_delta","text":"hi"})),
        close(1),
        start(
            2,
            json!({"type":"tool_use","id":"a","name":"one","input":{}}),
        ),
        start(
            3,
            json!({"type":"tool_use","id":"b","name":"two","input":{}}),
        ),
        update(
            2,
            json!({"type":"input_json_delta","partial_json":"{\"x\":"}),
        ),
        update(3, json!({"type":"input_json_delta","partial_json":"{}"})),
        close(3),
        update(2, json!({"type":"input_json_delta","partial_json":"1}"})),
        close(2),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":8}}),
        json!({"type":"message_stop"}),
    ] {
        out.extend(dec.feed(&fixture::event(val)).unwrap());
    }
    let resp = dec.finish().unwrap();
    assert_eq!(
        out.first(),
        Some(&StreamEvent::ReasoningDelta("plan".into()))
    );
    assert_eq!(out.get(1), Some(&StreamEvent::TextDelta("hi".into())));
    assert_eq!(out.last(), Some(&StreamEvent::Done(resp.clone())));
    assert_eq!(resp.stop, StopReason::ToolUse);
    assert_eq!(
        resp.usage.unwrap(),
        Usage {
            input: 19,
            output: 8,
            cache_read: 7,
            cache_write: 9
        }
    );
    assert!(
        matches!(&resp.parts[2], ContentPart::ToolCall { id, args, .. } if id == "a" && args == &json!({"x":1}))
    );
    assert!(matches!(&resp.parts[3], ContentPart::ToolCall { id, .. } if id == "b"));

    let mut req = fixture::request("anthropic");
    req.system.push("more".into());
    req.messages.push(Message {
        role: Role::Assistant,
        parts: resp.parts,
    });
    req.messages.push(Message {
        role: Role::Tool,
        parts: vec![ContentPart::ToolResult {
            call_id: "a".into(),
            name: "one".into(),
            text: "failed".into(),
            images: vec![ImageData {
                media_type: "image/png".into(),
                data_b64: "AA==".into(),
            }],
            is_error: true,
        }],
    });
    req.tools.push(ToolSpec {
        name: "one".into(),
        description: "One".into(),
        schema: json!({"type":"object"}),
    });
    let val = encode_request(&req).unwrap();
    assert_eq!(val["system"][1]["cache_control"]["type"], "ephemeral");
    assert_eq!(
        val["messages"][1]["content"][0],
        json!({"type":"thinking","thinking":"plan","signature":"signed"})
    );
    assert_eq!(val["messages"][2]["role"], "user");
    assert_eq!(val["messages"][2]["content"][0]["tool_use_id"], "a");
    assert_eq!(
        val["messages"][2]["content"][0]["content"][1]["source"]["media_type"],
        "image/png"
    );
    assert_eq!(val["tools"][0]["input_schema"]["type"], "object");
    req.model.provider.0 = "foreign".into();
    let val = encode_request(&req).unwrap();
    assert_eq!(
        val["messages"][1]["content"][0],
        json!({"type":"text","text":"plan"})
    );
}

#[test]
fn rejects_malformed_duplicate_and_unclosed_calls() {
    let make = || {
        let mut dec = AnthropicDecoder::default();
        dec.feed(&fixture::event(start(
            0,
            json!({"type":"tool_use","id":"a","name":"one","input":{}}),
        )))
        .unwrap();
        dec
    };
    let mut dec = make();
    dec.feed(&fixture::event(update(
        0,
        json!({"type":"input_json_delta","partial_json":"{\"a\":"}),
    )))
    .unwrap();
    let err = dec.feed(&fixture::event(close(0))).unwrap_err();
    assert!(matches!(err, WireError::Protocol(_)));
    assert_eq!(dec.feed(&fixture::event(close(0))), Err(err.clone()));
    assert_eq!(dec.finish(), Err(err));
    let mut dec = make();
    assert!(matches!(
        dec.feed(&fixture::event(start(
            1,
            json!({"type":"tool_use","id":"a","name":"two","input":{}})
        ))),
        Err(WireError::Protocol(_))
    ));
    let mut dec = make();
    dec.feed(&fixture::event(
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
    ))
    .unwrap();
    assert!(matches!(
        dec.feed(&fixture::event(json!({"type":"message_stop"}))),
        Err(WireError::TruncatedStream(_))
    ));
    assert!(matches!(dec.finish(), Err(WireError::TruncatedStream(_))));
}

#[test]
fn encodes_output_effort_when_requested() {
    let mut req = fixture::request("anthropic");
    for (level, expected) in [
        (Effort::Low, "low"),
        (Effort::Medium, "medium"),
        (Effort::High, "high"),
        (Effort::XHigh, "xhigh"),
    ] {
        req.effort = Some(level);
        let out = encode_request(&req).unwrap();
        assert_eq!(out["output_config"], json!({"effort": expected}));
    }
    req.effort = None;
    assert!(encode_request(&req).unwrap().get("output_config").is_none());
}
