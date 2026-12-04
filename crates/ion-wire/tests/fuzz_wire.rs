use ion_wire::{
    ProviderId, SseDecoder, SseEvent,
    codec::{
        anthropic::AnthropicDecoder, chat::ChatDecoder, gemini::GeminiDecoder,
        responses::ResponsesDecoder,
    },
};

fn next(seed: &mut u32) -> usize {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 17;
    *seed ^= *seed << 5;
    *seed as usize
}

fn codecs(events: &[SseEvent]) {
    let provider = || ProviderId("fixture".into());
    let mut chat = ChatDecoder::new();
    let mut responses = ResponsesDecoder::new(provider());
    let mut anthropic = AnthropicDecoder::new(provider());
    let mut gemini = GeminiDecoder::new(provider());
    for ev in events {
        for out in [
            chat.feed(ev),
            responses.feed(ev),
            anthropic.feed(ev),
            gemini.feed(ev),
        ]
        .into_iter()
        .flatten()
        {
            assert!(out.len() <= ev.data.len() + 1);
        }
    }
    let _ = (
        chat.finish(),
        responses.finish(),
        anthropic.finish(),
        gemini.finish(),
    );
}

#[test]
fn seeded_sse_and_codec_streams() {
    let corpus: &[&[u8]] = &[
        b"\xef\xbb\xbfdata: null\r\n\r\n",
        b"data: \xff\xc3(\r\rdata: [1,{},false]\n\n",
        b"data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n",
        b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n",
        b"data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n",
        b"data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"hi\"}]}}]}\n\n",
        b"event: error\rdata: {\"error\":{\"message\":[{},null]}}\r\r",
        b"data: {\"candidates\":[0],\"choices\":{},\"type\":[],\"index\":18446744073709551615}\n\n",
        b"data: [DONE]\n\n",
        b"data: {\r\ndata: \"type\": null\r\ndata: }\r\n\r\n",
    ];
    let mut seed = 0xf43a_b857;
    for i in 0..2400 {
        let mut raw = Vec::new();
        for _ in 0..=next(&mut seed) % 5 {
            let sample = corpus[next(&mut seed) % corpus.len()];
            match next(&mut seed) % 5 {
                0 => raw.extend((0..next(&mut seed) % 256).map(|_| next(&mut seed) as u8)),
                1 => {
                    raw.extend_from_slice(sample);
                    let at = raw.len() - 1 - next(&mut seed) % sample.len();
                    raw[at] = next(&mut seed) as u8;
                }
                2 => raw.extend_from_slice(&sample[..next(&mut seed) % sample.len()]),
                _ => raw.extend_from_slice(sample),
            }
        }
        let mut dec = SseDecoder::new();
        let mut split = Vec::new();
        let mut rest = raw.as_slice();
        while !rest.is_empty() {
            let n = (next(&mut seed) % 37 + 1).min(rest.len());
            let (chunk, tail) = rest.split_at(n);
            split.extend(dec.feed(chunk));
            rest = tail;
        }
        assert_eq!(split, SseDecoder::new().feed(&raw), "stream {i}");
        assert!(
            split
                .iter()
                .map(|ev| ev.data.len() + ev.event.as_ref().map_or(0, String::len))
                .sum::<usize>()
                <= raw.len()
        );
        codecs(&split);
    }

    let mut dec = SseDecoder::new();
    for _ in 0..2400 {
        assert_eq!(dec.feed(b"data: \xff\r\n\r\n").len(), 1);
    }
    assert!(format!("{dec:?}").len() < 256);
}
