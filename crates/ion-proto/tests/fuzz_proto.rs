#![allow(clippy::unwrap_used)]

use std::io::ErrorKind;

use ion_proto::{
    acp::{SessionFactory, serve},
    framing::{MAX_LINE_BYTES, read_line_lf},
    rpc::Request,
};
use tokio::io::{BufReader, sink};

fn next(seed: &mut u32) -> usize {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 17;
    *seed ^= *seed << 5;
    *seed as usize
}

#[tokio::test]
async fn seeded_frames_reach_both_parsers() {
    let corpus: &[&[u8]] = &[
        br#"{"id":"h","cmd":"entries","after":0,"limit":1,"summarize_oversized":true}"#,
        br#"{"id":null,"cmd":"submit","text":"\ud800"}"#,
        br#"{"cmd":"resume","session_id":"s","turn":1,"expected_generation":18446744073709551616}"#,
        br#"{"jsonrpc":"2.0","id":null,"method":"initialize","params":{"protocolVersion":1}}"#,
        br#"{"jsonrpc":"2.0","id":[{}],"method":"session/prompt","params":{"sessionId":0}}"#,
        br#"{"jsonrpc":"2.0","method":"session/cancel","params":[]}"#,
        b"{\"jsonrpc\":\"2.0\",\"id\":\"\xff\"}",
        b"[[[{},true,1e9999]]]",
    ];
    let mut seed = 0x7392_06ae;
    let mut raw = Vec::new();
    let factory = || SessionFactory::with_runtime(None, |_| panic!("unexpected session creation"));
    for i in 0..2400 {
        let start = raw.len();
        let sample = corpus[next(&mut seed) % corpus.len()];
        match i % 4 {
            0 => raw.extend_from_slice(sample),
            1 => raw.extend_from_slice(&sample[..next(&mut seed) % sample.len()]),
            2 => {
                let at = raw.len() + next(&mut seed) % sample.len();
                raw.extend_from_slice(sample);
                raw[at] = next(&mut seed) as u8;
            }
            _ => raw.extend((0..next(&mut seed) % 512).map(|_| next(&mut seed) as u8)),
        }
        if next(&mut seed).is_multiple_of(2) {
            raw.push(b'\r');
        }
        raw.push(b'\n');
        let reader = BufReader::with_capacity(1 + next(&mut seed) % 137, &raw[start..]);
        serve(factory(), reader, sink()).await.unwrap();
    }
    let start = raw.len();
    raw.resize(raw.len() + MAX_LINE_BYTES + 1, b'x');
    raw.extend_from_slice(b"\n{\"cmd\":\"status\"}\n{\"jsonrpc\":\"2.");

    let mut reader = BufReader::with_capacity(113, raw.as_slice());
    let mut buf = Vec::new();
    let mut count = 0;
    let mut huge = false;
    loop {
        match read_line_lf(&mut reader, &mut buf, MAX_LINE_BYTES).await {
            Ok(Some(n)) => {
                assert_eq!(n, buf.len());
                let req = serde_json::from_slice::<Request>(&buf);
                if huge {
                    assert!(matches!(req.unwrap().cmd, ion_proto::rpc::Command::Status));
                }
                count += 1;
            }
            Err(err) if err.kind() == ErrorKind::InvalidData => {
                assert!(buf.is_empty());
                huge = true;
            }
            Err(err) if err.kind() == ErrorKind::UnexpectedEof => break,
            other => panic!("unexpected frame: {other:?}"),
        }
    }
    assert!(huge && count >= 2401);

    let reader = BufReader::with_capacity(4096, &raw[start..]);
    assert!(matches!(
        serve(factory(), reader, sink()).await,
        Err(ion_proto::ProtoError::Io(err)) if err.kind() == ErrorKind::UnexpectedEof
    ));
}
