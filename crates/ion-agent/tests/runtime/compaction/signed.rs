use super::super::{input, model, say};
use ion_agent::*;
use ion_ai::ReplayScope;
use std::sync::{Arc, Mutex};

struct Provider {
    scope: ReplayScope,
    api: WireFormat,
    chat: ScriptedProvider,
    cuts: Mutex<Vec<Request>>,
}

impl Provider {
    fn new(route: &str) -> Arc<Self> {
        Self::with_api(route, WireFormat::Anthropic)
    }
    fn with_api(route: &str, api: WireFormat) -> Arc<Self> {
        Arc::new(Self {
            api,
            scope: ReplayScope::new(route, None),
            chat: ScriptedProvider::new([say("first"), say("second"), say("third")]),
            cuts: Mutex::default(),
        })
    }
}

impl ModelProvider for Provider {
    fn wire_format(&self) -> Option<WireFormat> {
        Some(self.api)
    }
    fn replay_scope(&self) -> Option<ReplayScope> {
        Some(self.scope)
    }
    fn supports_native_compaction(&self, _: &str) -> bool {
        true
    }
    fn stream(&self, req: Arc<Request>) -> StreamFuture<'_> {
        self.chat.stream(req)
    }
    fn compact(&self, req: Request) -> CompactFuture<'_> {
        let source = ReplaySource {
            model: req.model.clone(),
            api: self.wire_format(),
            scope: self.replay_scope(),
        };
        let envelope = req.envelope_hash();
        let mut cuts = self.cuts.lock().unwrap();
        cuts.push(req);
        let index = cuts.len();
        Box::pin(async move {
            if source.api == Some(WireFormat::Responses) {
                return Ok(NativeSummary::Window(ResponsesWindow {
                    source, envelope, output: vec![
                        serde_json::json!({"type":"retained","unknown":index}),
                        serde_json::json!({"type":"compaction","encrypted_content":format!("opaque-{index}")}),
                    ].into()
                }));
            }
            Ok(NativeSummary::Signed(SignedSummary {
                content: format!("checkpoint {index}"),
                proof: SummarySignature {
                    source,
                    signature: format!("private-sig-{index}"),
                },
            }))
        })
    }
}

#[tokio::test]
async fn responses_window_survives_reopen_but_changed_context_uses_the_journal() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("window.db");
    let provider = Provider::with_api("original", WireFormat::Responses);
    let rt = Runtime::builder(provider.clone(), model()).build().unwrap();
    let s = rt.open_or_create(&path).await.unwrap();
    s.prompt("Keep the public API").await.unwrap();
    assert_eq!(s.compact(None).await.unwrap(), CompactOutcome::Compacted);
    s.close().await.unwrap();
    let s = rt.open_existing(&path).await.unwrap();
    s.prompt("continue").await.unwrap();
    let req = &provider.chat.requests()[1];
    let wire = ion_ai::codec::responses::encode_request(req).unwrap();
    let items = wire["input"].as_array().unwrap();
    assert_eq!(items.len(), 3);
    assert_eq!(items[0]["unknown"], 1);
    assert_eq!(items[1]["encrypted_content"], "opaque-1");
    assert_eq!(items[2]["content"][0]["text"], "continue");
    assert!(!wire.to_string().contains("Earlier turns"));
    assert_eq!(s.compact(None).await.unwrap(), CompactOutcome::Compacted);
    let public = s.page(Seq(0), 64).await.unwrap();
    assert!(!serde_json::to_string(&public).unwrap().contains("opaque-"));
    s.close().await.unwrap();
    {
        let cuts = provider.cuts.lock().unwrap();
        assert_eq!(cuts.len(), 2);
        let wire = ion_ai::codec::responses::encode_request(&cuts[1]).unwrap();
        assert_eq!(wire["input"][1]["encrypted_content"], "opaque-1");
    }
    for (route, system) in [
        ("different", vec![]),
        ("original", vec!["New instructions".into()]),
    ] {
        let other = Provider::with_api(route, WireFormat::Responses);
        let rt = Runtime::builder(other.clone(), model())
            .system(system)
            .build()
            .unwrap();
        let s = rt.open_existing(&path).await.unwrap();
        s.prompt("next").await.unwrap();
        let req = &other.chat.requests()[0];
        assert!(req.native_summary.is_none());
        let wire = ion_ai::codec::responses::encode_request(req)
            .unwrap()
            .to_string();
        assert!(wire.contains("Keep the public API"), "{wire}");
        assert!(!wire.contains("opaque-"));
        s.close().await.unwrap();
    }
}

#[tokio::test]
async fn automatic_signed_cut_excludes_the_active_request_and_preserves_the_tail() {
    let provider = Provider::new("automatic");
    let rt = Runtime::builder(provider.clone(), model())
        .context(ContextConfig {
            max_input_bytes: 2400,
            reply_reserve_bytes: 100,
            keep_recent_turns: 1,
        })
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    let prior = "old ".repeat(360);
    s.prompt(&prior).await.unwrap();
    s.prompt("keep this").await.unwrap();
    let active = "active ".repeat(120);
    s.prompt(&active).await.unwrap();
    let requests = provider.chat.requests();
    {
        let cuts = provider.cuts.lock().unwrap();
        assert_eq!(cuts.len(), 1);
        assert_eq!(cuts[0].messages, requests[1].messages[..2]);
    }
    assert_eq!(requests[2].messages[1], input("keep this"));
    assert_eq!(requests[2].messages[2].text(), "second");
    assert_eq!(requests[2].messages[3], input(&active));
    assert!(requests[2].native_summary.is_some());
    s.close().await.unwrap();
}

#[tokio::test]
async fn custom_compaction_instructions_use_the_portable_summarizer() {
    let provider = Provider::new("custom");
    let rt = Runtime::builder(provider.clone(), model()).build().unwrap();
    let s = rt.open_memory().await.unwrap();
    s.prompt("task").await.unwrap();
    assert_eq!(
        s.compact(Some("preserve commands".into())).await.unwrap(),
        CompactOutcome::Compacted
    );
    assert!(provider.cuts.lock().unwrap().is_empty());
    assert!(
        provider.chat.requests()[1].messages[0]
            .text()
            .contains("preserve commands")
    );
    s.close().await.unwrap();
}

#[tokio::test]
async fn signed_cuts_survive_reopen_but_only_text_crosses_routes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("signed.db");
    let provider = Provider::new("original");
    let runtime = Runtime::builder(provider.clone(), model()).build().unwrap();
    let s = runtime.open_or_create(&path).await.unwrap();
    s.prompt("task").await.unwrap();
    assert_eq!(s.compact(None).await.unwrap(), CompactOutcome::Compacted);
    s.close().await.unwrap();
    let s = runtime.open_existing(&path).await.unwrap();
    s.prompt("continue").await.unwrap();
    let requests = provider.chat.requests();
    assert_eq!(
        match requests[1].native_summary.as_ref().unwrap() {
            NativeSummary::Signed(s) => &s.proof.signature,
            _ => panic!("expected signed summary"),
        },
        "private-sig-1"
    );
    assert_eq!(s.compact(None).await.unwrap(), CompactOutcome::Compacted);
    let public = s.page(Seq(0), 128).await.unwrap();
    assert!(
        !serde_json::to_string(&public)
            .unwrap()
            .contains("private-sig")
    );
    s.close().await.unwrap();
    {
        let cuts = provider.cuts.lock().unwrap();
        assert_eq!(cuts.len(), 2);
        assert_eq!(cuts[0].system, requests[0].system);
        assert_eq!(cuts[0].messages[0], input("task"));
        assert_eq!(cuts[0].messages.len(), 2);
        assert_eq!(cuts[1].native_summary, requests[1].native_summary);
        assert!(cuts[1].messages.starts_with(&requests[1].messages));
        assert_eq!(cuts[1].messages.len(), 3);
    }
    let other = Provider::new("another account");
    let runtime = Runtime::builder(other.clone(), model()).build().unwrap();
    let s = runtime.open_existing(&path).await.unwrap();
    s.prompt("next").await.unwrap();
    let req = &other.chat.requests()[0];
    assert!(req.native_summary.is_none());
    assert_eq!(
        req.messages,
        [
            input("Summary of earlier conversation:\ncheckpoint 2"),
            input("next")
        ]
    );
    s.close().await.unwrap();
}
