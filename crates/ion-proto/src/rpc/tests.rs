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
        let mut reader =
            BufReader::new(&b"{\"id\":\"sub\",\"cmd\":\"submit\",\"text\":\"x\"}\n"[..]);
        let mut cmd = std::pin::pin!(commands(&session, &mut reader, &tx));
        tokio::select! {
            biased;
            _ = &mut cmd => panic!("submit bypassed a full queue"),
            () = std::future::ready(()) => {}
        }
        assert_eq!(session.status().await.unwrap(), (Seq(0), None));
        assert_eq!(rx.recv().await, Some(Vec::new()));
        assert!(matches!(cmd.await, Ok(End::Eof)));
        let reply: Reply = serde_json::from_slice(&rx.recv().await.unwrap()).unwrap();
        assert_eq!(reply.id.as_deref(), Some("sub"));
        assert!(matches!(reply.response, Response::Admitted { .. }));
    }
    session.close().await.unwrap();
}
