use ion_runtime::{Notice, Runtime, ScriptedProvider};
use ion_wire::{ContentPart, ModelId, ModelRef, ProviderId, Response, StopReason, Usage};

use crate::app::{TuiApp, footer::Footer};
use crate::{ModelMeta, ModelPricing, TuiHost};

struct Host;

impl TuiHost for Host {
    fn model_meta(&self, _: &ModelRef) -> ModelMeta {
        ModelMeta {
            pricing: Some(ModelPricing {
                input: 2.0,
                output: 10.0,
                cache_read: 0.5,
                cache_write: 3.0,
            }),
            ..Default::default()
        }
    }
}

#[tokio::test]
async fn committed_usage_survives_compaction_and_uses_the_new_context_estimate() {
    let first = Usage {
        input: 1200,
        output: 240,
        cache_read: 800,
        cache_write: 100,
    };
    let second = Usage {
        input: 3000,
        output: 510,
        cache_read: 1500,
        cache_write: 0,
    };
    let script = [Some(first), Some(second), None].map(|usage| Response {
        parts: vec![ContentPart::Text("summary or answer".into())],
        stop: StopReason::EndTurn,
        usage,
        response_id: None,
    });
    let model = ModelRef {
        provider: ProviderId("fixture".into()),
        model: ModelId("fixture".into()),
    };
    let rt = Runtime::builder(ScriptedProvider::new(script), model)
        .context_window(262_144)
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    let mut app = TuiApp::new(120, 24);
    app.footer = Footer::read(&s, &Host, false).await.unwrap();
    let mut obs = s.observe();
    let line = |app: &TuiApp| {
        app.footer.lines(120, 24, &app.usage, true, false)[0]
            .as_ref()
            .unwrap()
            .text()
    };
    for (prompt, expected) in [
        ("one", "↑1.2k ↓240 R800 W100 CH67% $0.004 0.5%/262k"),
        ("two", "↑4.2k ↓750 R2.3k W100 CH50% $0.013 1.3%/262k"),
    ] {
        s.prompt(prompt).await.unwrap();
        loop {
            let n = tokio::time::timeout(std::time::Duration::from_secs(2), obs.recv())
                .await
                .unwrap()
                .unwrap();
            let done = matches!(n, Notice::TurnSettled { .. });
            app.observe(n, &Host).unwrap();
            if done {
                break;
            }
        }
        assert!(line(&app).contains(expected), "{}", line(&app));
    }
    assert!(s.compact(None).await.unwrap());
    loop {
        let n = tokio::time::timeout(std::time::Duration::from_secs(2), obs.recv())
            .await
            .unwrap()
            .unwrap();
        let done = matches!(n, Notice::Compacting(false));
        app.observe(n, &Host).unwrap();
        if done {
            break;
        }
    }
    assert_eq!(
        app.usage.totals,
        Usage {
            input: 4200,
            output: 750,
            cache_read: 2300,
            cache_write: 100
        }
    );
    assert!(app.usage.last.is_none());
    let estimate = s.settings().await.unwrap().context_tokens.unwrap();
    assert_eq!(
        app.footer.settings.as_ref().unwrap().context_tokens,
        Some(estimate)
    );
    let pct = 100.0 * estimate as f64 / 262_144.0;
    assert!(
        line(&app).contains(&format!("↑4.2k ↓750 R2.3k W100 $0.013 {pct:.1}%/262k")),
        "{}",
        line(&app)
    );
    s.close().await.unwrap();
}
