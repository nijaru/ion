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
