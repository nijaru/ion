use serde_json::json;

use super::{
    anthropic::AnthropicDecoder, budget, chat::ChatDecoder, gemini::GeminiDecoder,
    responses::ResponsesDecoder, tests::event,
};
use crate::{SseEvent, StreamEvent, WireError};

fn bytes(mut feed: impl FnMut(&SseEvent) -> Result<Vec<StreamEvent>, WireError>, frame: SseEvent) {
    for _ in 0..16 {
        feed(&frame).unwrap();
    }
    assert!(
        matches!(feed(&frame), Err(WireError::Protocol(s)) if s.contains("assembled response"))
    );
}

#[test]
fn providers_bound_aggregate_bytes_before_more_deltas_are_emitted() {
    let s = "x".repeat(budget::MAX_BYTES / 16);
    let mut claude = AnthropicDecoder::default();
    claude
        .feed(&event(json!({"type":"message_start"})))
        .unwrap();
    claude.feed(&event(json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}))).unwrap();
    bytes(
        |ev| claude.feed(ev),
        event(
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":s}}),
        ),
    );

    let mut chat = ChatDecoder::default();
    bytes(
        |ev| chat.feed(ev),
        event(json!({"choices":[{"delta":{"content":s}}]})),
    );

    let mut gemini = GeminiDecoder::default();
    bytes(
        |ev| gemini.feed(ev),
        event(json!({"candidates":[{"content":{"parts":[{"thought":true,"text":s}]}}]})),
    );

    let mut responses = ResponsesDecoder::default();
    bytes(
        |ev| responses.feed(ev),
        event(json!({"type":"response.output_text.delta","delta":s})),
    );
}

#[test]
fn providers_bound_aggregate_parts_even_when_empty() {
    let mut claude = AnthropicDecoder::default();
    claude
        .feed(&event(json!({"type":"message_start"})))
        .unwrap();
    let mut chat = ChatDecoder::default();
    let mut gemini = GeminiDecoder::default();
    let mut responses = ResponsesDecoder::default();
    for i in 0..=budget::MAX_PARTS {
        let frames = [
            claude.feed(&event(json!({"type":"content_block_start","index":i,"content_block":{"type":"text","text":""}}))),
            chat.feed(&event(json!({"choices":[{"delta":{"tool_calls":[
                {"index":i,"id":format!("call-{i}"),"function":{"name":"f","arguments":"{}"}}
            ]}}]}))),
            gemini.feed(&event(json!({"candidates":[{"content":{"parts":[{"thought":true,"text":""}]}}]}))),
            responses.feed(&event(json!({"type":"response.output_text.delta","output_index":i,"delta":""}))),
        ];
        for out in frames {
            if i == budget::MAX_PARTS {
                assert!(
                    matches!(out, Err(WireError::Protocol(s)) if s.contains("assembled response"))
                );
            } else {
                out.unwrap();
            }
        }
    }
}
