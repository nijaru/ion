use ion_agent::{CompactOutcome, Notice, Runtime, ScriptedProvider};
use ion_ai::{ContentPart, ModelId, ModelRef, ProviderId, Response, StopReason, Usage};

use crate::app::{TuiApp, session::Snapshot};
use crate::{Key, ModelMeta, ModelPricing, StatusOptions, TuiHost};

use super::key;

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
    app.session.snapshot = Snapshot::read(&s, &Host).await.unwrap();
    let mut obs = s.observe();
    let mut unpriced = TuiApp::new(120, 24);
    let stats = |app: &TuiApp| app.session.snapshot.stats(&app.session.usage);
    assert_eq!(stats(&app), "Context 0/262k (0%) · Auto-compaction on");
    let line = |app: &TuiApp| {
        app.session
            .snapshot
            .lines(120, 24, &app.session.usage, app.ui.status_options, 0)[0]
            .text()
    };
    for (prompt, context, cost, summary) in [
        (
            "one",
            "0.5%/262k",
            "$0.004",
            "Context 1.4k/262k (1%) · Session tokens ↑1.2k ↓240 · Cache read 800 · Cache write 100 · Latest request 67% cache hit · Cost $0.004 · Auto-compaction on",
        ),
        (
            "two",
            "1.3%/262k",
            "$0.013",
            "Context 3.5k/262k (1%) · Session tokens ↑4.2k ↓750 · Cache read 2300 · Cache write 100 · Latest request 50% cache hit · Cost $0.013 · Auto-compaction on",
        ),
    ] {
        s.prompt(prompt).await.unwrap();
        loop {
            let n = tokio::time::timeout(std::time::Duration::from_secs(2), obs.recv())
                .await
                .unwrap()
                .unwrap();
            let done = matches!(n, Notice::TurnSettled { .. });
            if matches!(&n, Notice::Committed(r) if matches!(r.entry, ion_session::Entry::AssistantCommitted { .. }))
            {
                app.observe(
                    Notice::StreamTiming {
                        turn: app.session.observed.turn.unwrap(),
                        first: std::time::Duration::from_millis(4290),
                        generation: std::time::Duration::from_secs(13),
                    },
                    &Host,
                )
                .unwrap();
            }
            unpriced.observe(n.clone(), &()).unwrap();
            app.observe(n, &Host).unwrap();
            if done {
                break;
            }
        }
        assert!(
            line(&app).contains(&format!("ephemeral · {cost}")) && line(&app).contains(context),
            "{}",
            line(&app)
        );
        assert!(!line(&app).contains("4.29s") && !line(&app).contains("tok/s"));
        if prompt == "one" {
            app.ui.status_options.show_ttft = true;
            assert!(line(&app).contains("4.29s") && !line(&app).contains("tok/s"));
            app.ui.status_options.show_tps = true;
            assert!(line(&app).contains("4.29s · 18.5 tok/s"), "{}", line(&app));
            app.ui.status_options = StatusOptions::default();
        }
        assert_eq!(stats(&app), summary);
        assert!(stats(&unpriced).contains("Cost unpriced"));
    }
    app.ui.status_options = StatusOptions {
        show_tokens: true,
        show_cache_hit: true,
        ..Default::default()
    };
    assert!(line(&app).contains("$0.013 · ↑4.2k ↓750 · CH50.0%"));
    assert_eq!(s.compact(None).await.unwrap(), CompactOutcome::Compacted);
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
        app.session.usage.totals,
        Usage {
            input: 4200,
            output: 750,
            cache_read: 2300,
            cache_write: 100
        }
    );
    assert!(app.session.usage.last.is_none());
    let estimate = s.settings().await.unwrap().context_tokens.unwrap();
    assert_eq!(
        app.session
            .snapshot
            .settings
            .as_ref()
            .unwrap()
            .context_tokens,
        Some(estimate)
    );
    let pct = 100.0 * estimate as f64 / 262_144.0;
    assert!(
        line(&app).contains("ephemeral · $0.013 · ↑4.2k ↓750"),
        "{}",
        line(&app)
    );
    assert_eq!(
        stats(&app),
        format!(
            "Context {}/262k ({pct:.0}%) · Session tokens ↑4.2k ↓750 · Cache read 2300 · Cache write 100 · Cost $0.013 · Auto-compaction on",
            super::super::usage::count(estimate)
        )
    );
    s.close().await.unwrap();
}

#[test]
fn cache_misses_are_distinct_from_missing_prompt_usage() {
    use crate::app::usage::cache_hit;
    for (input, cache_write) in [(500, 0), (500, 200), (0, 200)] {
        assert_eq!(
            cache_hit(Usage {
                input,
                cache_write,
                ..Default::default()
            }),
            Some(0.0)
        );
    }
    assert_eq!(
        cache_hit(Usage {
            output: 100,
            ..Default::default()
        }),
        None
    );
}

#[test]
fn settings_menu_toggles_status_options_independently_in_place() {
    use crate::{Action, ShadowDiff, UiPrefs};

    let mut app = TuiApp::new(80, 24);
    let mut out = ShadowDiff::new(Vec::new());
    let now = std::time::Instant::now();
    app.ui.composer.insert("/sess");
    app.update_complete();
    key(&mut app, Key::Tab);
    assert_eq!(app.ui.composer.take(), "/session ");
    app.update_complete();

    app.ui.composer.insert("/settings");
    app.update_complete();
    key(&mut app, Key::Enter);
    app.render(now, &mut out).unwrap();
    for ch in "status".chars() {
        key(&mut app, Key::Char(ch));
    }
    app.render(now, &mut out).unwrap();
    key(&mut app, Key::Enter);
    assert_eq!(
        app.next_action(),
        Some(Action::SaveUiPrefs(UiPrefs {
            show_tokens: true,
            ..UiPrefs::default()
        }))
    );
    app.render(now, &mut out).unwrap();
    key(&mut app, Key::Down);
    app.render(now, &mut out).unwrap();
    key(&mut app, Key::Right);
    assert_eq!(
        app.next_action(),
        Some(Action::SaveUiPrefs(UiPrefs {
            show_tokens: true,
            show_cache_hit: true,
            ..UiPrefs::default()
        }))
    );
    key(&mut app, Key::Escape);
    key(&mut app, Key::Escape);
    assert!(app.session.menu.is_none());
}
