use ion_agent::{ModelId, ModelRef, ProviderId, Runtime, ScriptedProvider};
use ion_session::Seq;

use super::*;
use crate::framing::QUEUE;
use tokio::io::BufReader;

#[tokio::test]
async fn drain_yields_before_exhausting_ready_input() {
    let input = b"{}\n".repeat(128);
    let mut reader = input.as_slice();
    let mut line = Line::default();
    assert!(futures_util::poll!(Box::pin(eof(&mut reader, &mut line))).is_pending());
    assert!(!reader.is_empty() && reader.len() < input.len());
    eof(&mut reader, &mut line).await.unwrap();
}

#[tokio::test]
async fn drain_preserves_partial_frame_while_waiting_for_reply_capacity() {
    use tokio::io::{AsyncWriteExt, duplex};
    let rt = Runtime::builder(
        ScriptedProvider::default(),
        ModelRef {
            provider: ProviderId("test".into()),
            model: ModelId("test".into()),
        },
    )
    .build()
    .unwrap();
    let session = rt.open_memory().await.unwrap();
    let (tx, mut rx) = mpsc::channel(1);
    tx.try_send(Vec::new()).unwrap();
    let (mut input, peer) = duplex(256);
    input
        .write_all(b"{}\n{\"cmd\":\"close\",\"mode\":\"drain\"}\n{")
        .await
        .unwrap();
    let mut reader = BufReader::new(peer);
    let mut cmd = Box::pin(commands(&session, &mut reader, &tx));
    assert!(futures_util::poll!(&mut cmd).is_pending());
    rx.recv().await.unwrap();
    let End::Close { mut line, .. } = cmd.await.unwrap() else {
        panic!("expected drain")
    };
    input.shutdown().await.unwrap();
    assert!(
        matches!(eof(&mut reader, &mut line).await, Err(ProtoError::Io(err)) if err.kind() == io::ErrorKind::UnexpectedEof)
    );
    session.close().await.unwrap();
}

#[test]
fn invalid_frames_cannot_claim_an_ambiguous_request_id() {
    for buf in [
        r#"{"id":"first","cmd":"unknown","id":"second"}"#,
        r#"{"id":"first","cmd":"unknown"} trailing"#,
        r#"["first"]"#,
    ] {
        assert!(matches!(decode(buf.as_bytes()), Err((None, _))));
    }
}

#[test]
fn correlation_limit_counts_decoded_utf8_bytes_even_on_invalid_commands() {
    let mut id = "é".repeat(MAX_ID_BYTES / 2);
    let frame = |id: &str, cmd: &str| {
        serde_json::to_vec(&serde_json::json!({"id": id, "cmd": cmd})).unwrap()
    };
    assert_eq!(
        decode(&frame(&id, "status")).unwrap().id.as_ref(),
        Some(&id)
    );
    id.push('x');
    for cmd in ["status", "unknown"] {
        assert!(matches!(decode(&frame(&id, cmd)), Err((None, _))));
    }
}

#[test]
fn oversized_reply_keeps_the_request_id() {
    let err = ProtoError::Io(io::Error::other("x".repeat(MAX_LINE_BYTES)));
    let buf = reply(Some("caller".into()), Err(err)).unwrap();
    let msg: Reply = serde_json::from_slice(&buf).unwrap();
    assert_eq!(msg.id.as_deref(), Some("caller"));
    assert!(matches!(
        msg.response,
        Response::Error {
            code: ErrorCode::FrameTooLarge,
            ..
        }
    ));
}

#[tokio::test]
async fn full_reply_queue_keeps_submit_unadmitted_until_a_slot_is_free() {
    let rt = Runtime::builder(
        ScriptedProvider::default(),
        ModelRef {
            provider: ProviderId("test".into()),
            model: ModelId("test".into()),
        },
    )
    .build()
    .unwrap();
    let session = rt.open_memory().await.unwrap();
    {
        let (tx, mut rx) = mpsc::channel(1);
        tx.send(Vec::new()).await.unwrap();
        use tokio::io::{AsyncWriteExt, duplex};

        let (mut input, peer) = duplex(256);
        input
            .write_all(b"{\"id\":\"sub\",\"cmd\":\"submit\",\"text\":\"x\"}\n")
            .await
            .unwrap();
        let mut reader = BufReader::new(peer);
        let mut cmd = std::pin::pin!(commands(&session, &mut reader, &tx));
        tokio::select! {
            biased;
            _ = &mut cmd => panic!("submit bypassed a full queue"),
            () = std::future::ready(()) => {}
        }
        assert_eq!(session.status().await.unwrap(), (Seq(0), None));
        assert_eq!(rx.recv().await, Some(Vec::new()));
        let frame = tokio::select! {
            biased;
            _ = &mut cmd => panic!("command loop ended before the reply"),
            frame = rx.recv() => frame.unwrap(),
        };
        let reply: Reply = serde_json::from_slice(&frame).unwrap();
        assert_eq!(reply.id.as_deref(), Some("sub"));
        assert!(matches!(reply.response, Response::Admitted { .. }));
        input.shutdown().await.unwrap();
        assert!(matches!(cmd.await, Ok(End::Eof)));
    }
    session.close().await.unwrap();
}

#[tokio::test]
async fn stop_and_join_does_not_wait_for_a_reply_slot() {
    let rt = Runtime::builder(
        ScriptedProvider::default(),
        ModelRef {
            provider: ProviderId("test".into()),
            model: ModelId("test".into()),
        },
    )
    .build()
    .unwrap();
    let session = rt.open_memory().await.unwrap();
    let (tx, _rx) = mpsc::channel(1);
    tx.try_send(Vec::new()).unwrap();
    let mut input = &b"{\"id\":\"end\",\"cmd\":\"close\",\"mode\":\"stop_and_join\"}\n"[..];
    let end = futures_util::poll!(Box::pin(commands(&session, &mut input, &tx)));
    assert!(matches!(
        end,
        std::task::Poll::Ready(Ok(End::Close {
            mode: CloseMode::StopAndJoin,
            ..
        }))
    ));
    session.close().await.unwrap();
}

#[tokio::test]
async fn interrupt_stops_work_with_a_full_reply_queue() {
    let events: ion_agent::EventStream = Box::pin(futures_util::stream::pending());
    let rt = Runtime::builder(
        ScriptedProvider::from_streams([Ok(events)]),
        ModelRef {
            provider: ProviderId("test".into()),
            model: ModelId("test".into()),
        },
    )
    .build()
    .unwrap();
    let session = rt.open_memory().await.unwrap();
    let turn = session
        .submit(input("start".into(), vec![]))
        .await
        .unwrap()
        .turn();
    {
        use tokio::io::{AsyncWriteExt, duplex};

        let (tx, mut rx) = mpsc::channel(1);
        tx.send(Vec::new()).await.unwrap();
        let (mut input, peer) = duplex(4096);
        for _ in 0..QUEUE {
            input
                .write_all(b"{\"id\":\"status\",\"cmd\":\"status\"}\n")
                .await
                .unwrap();
        }
        input
            .write_all(b"{\"id\":\"stop\",\"cmd\":\"interrupt\"}\n")
            .await
            .unwrap();
        let mut reader = BufReader::new(peer);
        let mut cmd = std::pin::pin!(commands(&session, &mut reader, &tx));
        let settled = tokio::select! {
            biased;
            _ = &mut cmd => panic!("command loop ended before stop"),
            settled = tokio::time::timeout(std::time::Duration::from_secs(5), session.wait(turn)) => settled.unwrap().unwrap(),
        };
        assert_eq!(settled.outcome, ion_session::TurnOutcome::Stopped);
        assert_eq!(rx.recv().await, Some(Vec::new()));
        for _ in 0..=QUEUE {
            tokio::select! {
                biased;
                _ = &mut cmd => panic!("command loop ended before replies"),
                frame = rx.recv() => {
                    let _: Reply = serde_json::from_slice(&frame.unwrap()).unwrap();
                }
            }
        }
        input.shutdown().await.unwrap();
        assert!(matches!(cmd.await, Ok(End::Eof)));
    }
    session.close().await.unwrap();
}

#[tokio::test]
async fn blocked_interrupt_replies_have_a_hard_limit() {
    let rt = Runtime::builder(
        ScriptedProvider::default(),
        ModelRef {
            provider: ProviderId("test".into()),
            model: ModelId("test".into()),
        },
    )
    .build()
    .unwrap();
    let session = rt.open_memory().await.unwrap();
    let (tx, _rx) = mpsc::channel(1);
    tx.send(Vec::new()).await.unwrap();
    let input = "{\"cmd\":\"interrupt\"}\n".repeat(MAX_PENDING + 2);
    let mut reader = input.as_bytes();
    assert!(matches!(
        commands(&session, &mut reader, &tx).await,
        Err(ProtoError::Backpressure)
    ));
    session.close().await.unwrap();
}

#[tokio::test]
async fn interrupt_bypasses_saturated_pending_bytes() {
    let rt = Runtime::builder(
        ScriptedProvider::default(),
        ModelRef {
            provider: ProviderId("test".into()),
            model: ModelId("test".into()),
        },
    )
    .build()
    .unwrap();
    let session = rt.open_memory().await.unwrap();
    {
        use tokio::io::{AsyncReadExt, duplex};
        let (tx, mut rx) = mpsc::channel(1);
        tx.send(Vec::new()).await.unwrap();
        // Saturate the real byte gate, not the model or the journal. The open
        // tail prevents EOF from discarding replies before we drain them.
        let mut frame = br#"{"cmd":"status"}"#.to_vec();
        frame.resize(MAX_LINE_BYTES, b' ');
        frame.push(b'\n');
        let mut frames = frame.repeat(MAX_PENDING_BYTES / MAX_LINE_BYTES);
        frames.extend_from_slice(b"{\"id\":\"stop\",\"cmd\":\"interrupt\"}\n");
        let (input, peer) = duplex(1);
        let mut reader = frames.as_slice().chain(BufReader::new(peer));
        let mut cmd = std::pin::pin!(commands(&session, &mut reader, &tx));
        tokio::select! {
            biased;
            _ = &mut cmd => panic!("interrupt rejected at the byte limit"),
            () = std::future::ready(()) => {}
        }
        assert_eq!(rx.recv().await, Some(Vec::new()));
        let stop = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                tokio::select! {
                    biased;
                    _ = &mut cmd => panic!("command loop ended before interrupt reply"),
                    frame = rx.recv() => {
                        let reply: Reply = serde_json::from_slice(&frame.unwrap()).unwrap();
                        if reply.id.as_deref() == Some("stop") {
                            break reply;
                        }
                    }
                }
            }
        })
        .await
        .unwrap();
        assert!(matches!(stop.response, Response::Interrupted { .. }));
        drop(input);
        assert!(matches!(cmd.await, Ok(End::Eof)));
    }
    session.close().await.unwrap();
}
