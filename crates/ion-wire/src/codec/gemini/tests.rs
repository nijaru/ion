use super::*;
use crate::codec::tests as fixture;
use crate::{Message, ToolSpec};

fn frame(parts: Value) -> Value {
    json!({"candidates":[{"content":{"parts":parts}}]})
}

#[test]
fn signs_the_original_parts_and_rebases_foreign_signatures() {
    let mut dec = GeminiDecoder::default();
    let vals = [
        json!({"thought":true,"text":"plan","thoughtSignature":"think"}),
        json!({"text":"hi","thoughtSignature":"text-sig"}),
        json!({"functionCall":{"name":"one","id":"a","args":{"x":1}},"thoughtSignature":"call-sig"}),
        json!({"functionCall":{"name":"two","id":"b","args":{}}}),
    ];
    for val in &vals {
        dec.feed(&fixture::event(frame(json!([val])))).unwrap();
    }
    let out = dec.feed(&fixture::event(json!({
        "responseId":"r","candidates":[{"finishReason":"STOP"}],
        "usageMetadata":{"promptTokenCount":23,"cachedContentTokenCount":17,"candidatesTokenCount":2,"thoughtsTokenCount":3}
    }))).unwrap();
    let resp = fixture::done(out);
    assert!(matches!(dec.finish(), Err(WireError::Protocol(_))));
    assert_eq!(resp.stop, StopReason::ToolUse);
    assert_eq!(
        resp.usage.unwrap(),
        Usage {
            input: 23,
            output: 5,
            cache_read: 17,
            cache_write: 0
        }
    );
    assert!(resp.parts.contains(&ContentPart::Text("hi".into())));
    let mut req = fixture::request("gemini");
    req.effort = Some(Effort::XHigh);
    req.messages.push(Message {
        role: Role::Assistant,
        parts: resp.parts,
    });
    req.messages.push(Message {
        role: Role::Tool,
        parts: vec![ContentPart::ToolResult {
            call_id: "a".into(),
            name: "one".into(),
            text: "result".into(),
            images: vec![],
            is_error: false,
        }],
    });
    req.messages.push(Message {
        role: Role::Tool,
        parts: vec![ContentPart::ToolResult {
            call_id: "b".into(),
            name: "two".into(),
            text: "failed".into(),
            images: vec![],
            is_error: true,
        }],
    });
    req.tools.push(ToolSpec {
        name: "one".into(),
        description: "One".into(),
        schema: json!({"type":"object"}),
    });
    let val = encode_request(&req).unwrap();
    assert_eq!(val["systemInstruction"]["parts"][0]["text"], "instructions");
    assert_eq!(val["contents"][1]["parts"], json!(vals));
    assert_eq!(
        val["contents"][2]["parts"][0]["functionResponse"]["id"],
        "a"
    );
    assert_eq!(
        val["contents"][2]["parts"][1]["functionResponse"]["response"],
        json!({"error":"failed"})
    );
    assert_eq!(
        val["generationConfig"]["thinkingConfig"]["thinkingLevel"],
        "HIGH"
    );
    assert_eq!(val["tools"][0]["functionDeclarations"][0]["name"], "one");
    req.model.provider.0 = "foreign".into();
    let val = encode_request(&req).unwrap();
    assert_eq!(val["contents"][1]["parts"][0], json!({"text":"plan"}));
    assert_eq!(val["contents"][1]["parts"][1], json!({"text":"hi"}));
    assert!(val["contents"][1]["parts"][2]["thoughtSignature"].is_null());
}

#[test]
fn rejects_missing_signature_even_if_thinking_arrives_late() {
    let mut dec = GeminiDecoder::default();
    dec.feed(&fixture::event(frame(
        json!([{"functionCall":{"name":"one","id":"a","args":{}}}]),
    )))
    .unwrap();
    let out = dec.feed(&fixture::event(json!({
        "candidates":[{"finishReason":"STOP"}],"usageMetadata":{"thoughtsTokenCount":1}
    })));
    assert!(matches!(out, Err(WireError::Protocol(_))));

    let mut dec = GeminiDecoder::default();
    let out = dec.feed(&fixture::event(frame(json!([
        {"thought":true,"text":"plan"},{"functionCall":{"name":"one","args":{}}}
    ]))));
    assert!(matches!(out, Err(WireError::Protocol(_))));
}

#[test]
fn rejects_duplicate_malformed_and_partial_calls() {
    for (parts, truncated) in [
        (
            json!([{"functionCall":{"id":"a","name":"one","args":{}}},{"functionCall":{"id":"a","name":"two","args":{}}}]),
            false,
        ),
        (json!([{"functionCall":{"name":"one","args":"{"}}]), false),
        (
            json!([{"functionCall":{"name":"one","args":{},"willContinue":true}}]),
            true,
        ),
    ] {
        let mut dec = GeminiDecoder::default();
        let err = dec.feed(&fixture::event(frame(parts))).unwrap_err();
        assert_eq!(matches!(err, WireError::TruncatedStream(_)), truncated);
        assert_eq!(dec.finish(), Err(err));
    }
}

#[test]
fn models_without_wire_call_ids_replay_without_ids() {
    let mut dec = GeminiDecoder::default();
    dec.feed(&fixture::event(frame(
        json!([{"functionCall":{"name":"one"}}]),
    )))
    .unwrap();
    let out = dec
        .feed(&fixture::event(
            json!({"candidates":[{"finishReason":"STOP"}]}),
        ))
        .unwrap();
    let mut req = fixture::request("gemini");
    req.messages.push(Message {
        role: Role::Assistant,
        parts: fixture::done(out).parts,
    });
    let val = encode_request(&req).unwrap();
    assert_eq!(
        val["contents"][1]["parts"][0],
        json!({"functionCall":{"name":"one","args":{}}})
    );
}

#[test]
fn thought_images_round_trip_as_opaque_parts() {
    let images = json!([
        {"thought":true,"inlineData":{"mimeType":"image/png","data":"AA=="},"thoughtSignature":"signed"},
        {"thought":true,"inlineData":{"mimeType":"image/png","data":"AQ=="}}
    ]);
    let mut dec = GeminiDecoder::default();
    assert!(
        dec.feed(&fixture::event(frame(images.clone())))
            .unwrap()
            .is_empty()
    );
    let out = dec
        .feed(&fixture::event(
            json!({"candidates":[{"finishReason":"STOP"}]}),
        ))
        .unwrap();
    let resp = fixture::done(out);
    for (part, want) in resp.parts.iter().zip(images.as_array().unwrap()) {
        assert!(
            matches!(part, ContentPart::Reasoning { text, sig: Some(sig) } if text.is_empty() && sig.payload == *want)
        );
    }
    let mut req = fixture::request("gemini");
    req.messages.push(Message {
        role: Role::Assistant,
        parts: resp.parts,
    });
    assert_eq!(
        encode_request(&req).unwrap()["contents"][1]["parts"],
        images
    );
}
