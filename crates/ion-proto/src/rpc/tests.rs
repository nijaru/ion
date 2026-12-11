use ion_core::Seq;
use ion_runtime::{ModelId, ModelRef, ProviderId, Runtime, ScriptedProvider};

use super::*;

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
async fn interrupt_stops_work_with_a_full_reply_queue() {
    let events: ion_runtime::EventStream = Box::pin(futures_util::stream::pending());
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
        assert_eq!(settled.outcome, ion_core::TurnOutcome::Stopped);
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
        use tokio::io::{AsyncWriteExt, duplex};

        let (tx, mut rx) = mpsc::channel(1);
        tx.send(Vec::new()).await.unwrap();
        let (mut input, peer) = duplex(64 * 1024);
        let (hold, held) = tokio::sync::oneshot::channel::<()>();
        let (written, written_rx) = tokio::sync::oneshot::channel::<()>();
        let writer = tokio::spawn(async move {
            let big = "x".repeat(4_190_000);
            for i in 0..4 {
                let line = serde_json::json!({"id": format!("s{i}"), "cmd": "submit", "text": big})
                    .to_string()
                    + "\n";
                input.write_all(line.as_bytes()).await.unwrap();
            }
            let stop =
                serde_json::json!({"id": "stop", "cmd": "interrupt", "pad": "y".repeat(100_000)})
                    .to_string()
                    + "\n";
            input.write_all(stop.as_bytes()).await.unwrap();
            let _ = written.send(());
            // Keep the transport open until the interrupt reply lands:
            // EOF discards outstanding reply waits by design.
            let _ = held.await;
            input.shutdown().await.unwrap();
        });
        let mut written_rx = written_rx;
        let mut reader = BufReader::new(peer);
        let mut cmd = std::pin::pin!(commands(&session, &mut reader, &tx));
        // Saturate pending bytes before draining anything: submit futures
        // stay parked on the full reply channel, so their bytes all count
        // when the interrupt frame reaches the gate.
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            tokio::select! {
                biased;
                _end = &mut cmd => panic!("command loop ended before interrupt reply"),
                _ = &mut written_rx => {}
            }
        })
        .await
        .unwrap();
        let stop = tokio::time::timeout(std::time::Duration::from_secs(15), async {
            loop {
                tokio::select! {
                    biased;
                    _end = &mut cmd => panic!("command loop ended before interrupt reply"),
                    frame = rx.recv() => {
                        let frame = frame.unwrap();
                        if frame.is_empty() { continue; }
                        let reply: Reply = serde_json::from_slice(&frame).unwrap();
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
        let _ = hold.send(());
        writer.await.unwrap();
        assert!(matches!(
            tokio::time::timeout(std::time::Duration::from_secs(5), &mut cmd)
                .await
                .unwrap(),
            Ok(End::Eof)
        ));
    }
    session.close().await.unwrap();
}
