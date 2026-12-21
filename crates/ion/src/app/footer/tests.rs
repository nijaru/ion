use ion_agent::SessionSettings;

use ion_ai::{Effort, ModelId, ModelRef, ProviderId};

use super::*;

#[test]
fn header_is_just_brand_and_dim_version() {
    let row = header();
    assert_eq!(row.text(), concat!("ion v", env!("CARGO_PKG_VERSION")));
    assert_eq!(
        row.spans.iter().map(|s| s.style).collect::<Vec<_>>(),
        [crate::view::style::BRAND, DIM]
    );
}

fn footer() -> Snapshot {
    Snapshot {
        settings: Some(SessionSettings {
            model: ModelRef {
                provider: ProviderId("desktop".into()),
                model: ModelId("qwen".into()),
            },
            effort: Some(Effort::High),
            cwd: "/project".into(),
            context_window: None,
            context_tokens: None,
            auto_compact: true,
            model_available: true,
            compaction_model: None,
            compaction_available: true,
        }),
        dir: "project (main)".into(),
        ..Snapshot::default()
    }
}

#[test]
fn workspace_and_session_name_fit_the_available_width() {
    let mut f = footer();
    let cwd = env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_default()
        .join("work/project");
    f.settings.as_mut().unwrap().cwd = cwd;
    f.set_branch(Some("topic".into()));
    f.name = Some("release\nplan".into());
    let rows = f.lines(
        120,
        24,
        &SessionUsage::default(),
        StatusOptions::default(),
        0,
    );
    assert!(
        rows[0]
            .text()
            .contains("work/project (topic) · release plan")
    );
    if env::var_os("HOME").is_some_and(|p| !p.is_empty()) {
        assert!(rows[0].text().starts_with("~/"));
    }
}

#[test]
fn context_is_visible_at_startup_and_styles_strict_thresholds() {
    let mut f = footer();
    f.meta.context_window = Some(262_144);
    let mut u = SessionUsage::default();
    let opts = StatusOptions::default();
    let line = |f: &Snapshot, u: &SessionUsage| f.lines(80, 24, u, opts, 0)[0].text();
    f.meta.pricing = Some(Default::default());
    assert!(line(&f, &u).starts_with("project (main) · 0.0%/262k (auto)  "));
    u.totals = ion_ai::Usage {
        input: 32_000,
        output: 2_000,
        cache_read: 23_680,
        cache_write: 100,
    };
    u.last = Some(u.totals);
    assert_eq!(
        line(&f, &u),
        format!(
            "{:<61}desktop/qwen · high",
            "project (main) · 13.0%/262k (auto)"
        )
    );

    f.settings.as_mut().unwrap().context_window = Some(1000);
    for (input, pct, style) in [
        (700, "70.0", DIM),
        (701, "70.1", WARN),
        (900, "90.0", WARN),
        (901, "90.1", ERR),
    ] {
        u.last = Some(ion_ai::Usage {
            input,
            ..Default::default()
        });
        let [row] = &f.lines(80, 24, &u, opts, 0)[..] else {
            unreachable!()
        };
        assert!(
            row.spans
                .iter()
                .any(|s| s.style == style && s.text.contains(&format!("{pct}%/1.0k (auto)")))
        );
    }
    u.last = None;
    u.compacted = true;
    assert!(line(&f, &u).contains(" · ?/1.0k (auto)  "));
    f.settings.as_mut().unwrap().context_tokens = Some(0);
    assert!(line(&f, &u).contains(" · 0.0%/1.0k (auto)  "));
    f.meta.context_window = None;
    f.settings.as_mut().unwrap().context_window = None;
    assert!(line(&f, &u).starts_with("project (main)  "));
    f.settings.as_mut().unwrap().context_tokens = Some(250);
    assert!(line(&f, &u).contains(" · 250 tokens  "));
}

#[test]
fn cost_precision_and_telemetry_are_independent() {
    let f = footer();
    let mut u = SessionUsage::default();
    u.totals = ion_ai::Usage {
        input: 12_000,
        output: 1_800,
        cache_read: 8_880,
        cache_write: 100,
    };
    u.last = Some(u.totals);
    for (tokens, cache, expected) in [
        (false, false, ""),
        (true, false, " · ↑12k ↓1.8k"),
        (false, true, " · 74% cached"),
        (true, true, " · ↑12k ↓1.8k · 74% cached"),
    ] {
        let opts = StatusOptions {
            show_tokens: tokens,
            show_cache_hit: cache,
        };
        for (cost, label) in [
            (-1.0, ""),
            (0.0, ""),
            (0.0001, " · <$0.001"),
            (0.039, " · $0.039"),
            (1.25, " · $1.25"),
        ] {
            u.cost_usd = cost;
            let [row] = &f.lines(100, 24, &u, opts, 0)[..] else {
                unreachable!()
            };
            let left = row.text();
            assert_eq!(
                left.split_once("  ").unwrap().0,
                format!("project (main) · 14k tokens{label}{expected}")
            );
        }
    }
}

#[test]
fn narrow_footer_drops_only_the_provider_before_clipping_the_model() {
    let mut f = footer();
    let model = &mut f.settings.as_mut().unwrap().model;
    model.provider.0 = "long-provider-name".into();
    model.model.0 = "vendor/astra".into();
    let usage = SessionUsage::default();
    for (w, expected) in [
        (20, "vendor/astra · high"),
        (60, "long-provider-name/vendor/astra · high"),
    ] {
        let lines = f.lines(w, 40, &usage, StatusOptions::default(), 0);
        assert!(
            lines.last().unwrap().text().ends_with(expected),
            "{lines:?}"
        );
    }
}

#[test]
fn visible_reasoning_never_implies_an_effort_setting() {
    let mut f = footer();
    let render = |f: &Snapshot| {
        f.lines(
            100,
            24,
            &SessionUsage::default(),
            StatusOptions::default(),
            0,
        )[0]
        .text()
    };
    assert!(render(&f).ends_with("qwen · high"));
    f.settings.as_mut().unwrap().effort = None;
    assert!(render(&f).ends_with("qwen · default"));
    f.settings.as_mut().unwrap().effort = Some(Effort::Off);
    assert!(render(&f).ends_with("qwen · off"));
}

#[test]
fn phone_footer_wraps_badges_and_keeps_effort_on_long_models() {
    let mut f = footer();
    f.dir = "猫の作業場所 (feature/very-long-branch-name)".into();
    f.settings.as_mut().unwrap().model.model.0 = "very-long-model-name-with-a-version".into();
    f.meta.context_window = Some(262_144);
    f.read_only = true;
    f.ephemeral = true;
    let usage = SessionUsage::default();
    for w in 20..=44 {
        let rows = f.lines(w, 48, &usage, StatusOptions::default(), 2);
        assert!(rows.len() <= 5);
        let lines: Vec<_> = rows.iter().map(Row::text).collect();
        for field in ["read-only", "ephemeral", "2 queued", "0.0%/262k", " · high"] {
            assert!(
                lines.iter().any(|l| l.contains(field)),
                "{w}: {field}: {lines:?}"
            );
        }
        assert!(lines.iter().all(|l| width(l, w) <= usize::from(w)));
    }
}

#[test]
fn footer_uses_display_width_and_keeps_the_model_visible() {
    let mut f = footer();
    let u = SessionUsage::default();
    let opts = StatusOptions::default();
    assert_eq!(
        f.lines(40, 24, &u, opts, 0)[0].text(),
        "project (main)       desktop/qwen · high"
    );
    let [ws, model] = &f.lines(23, 8, &u, opts, 0)[..] else {
        unreachable!()
    };
    assert_eq!(ws.text(), "project (main)");
    assert_eq!(model.text(), "qwen · high");

    f.dir = "猫猫".into();
    f.settings.as_mut().unwrap().model.model.0 = "猫a".into();
    for w in 1..30 {
        for h in [7, 8, 12, 24, 48] {
            for row in f.lines(w, h, &u, opts, 0) {
                assert!(width(&row.text(), w) <= usize::from(w), "{row:?}");
            }
        }
    }
}

#[test]
fn short_height_footer_keeps_effort_fast_and_distinguishing_model_suffix() {
    let mut f1 = footer();
    f1.settings.as_mut().unwrap().model.model.0 = "vendor/very-long-model-name-v1".into();
    f1.meta.fast = true;
    f1.meta.context_window = Some(262_144);
    let mut f2 = footer();
    f2.settings.as_mut().unwrap().model.model.0 = "vendor/very-long-model-name-v2".into();
    f2.meta.fast = true;
    f2.meta.context_window = Some(262_144);
    let u = SessionUsage::default();
    let opts = StatusOptions::default();

    for w in [40, 48, 55] {
        for h in [7, 8, 11, 24] {
            let l1 = f1.lines(w, h, &u, opts, 0).last().unwrap().text();
            let l2 = f2.lines(w, h, &u, opts, 0).last().unwrap().text();
            assert!(l1.contains(" · high · Fast"), "{w}x{h}: {l1}");
            assert!(l2.contains(" · high · Fast"), "{w}x{h}: {l2}");
            assert!(
                l1.contains("v1") && l2.contains("v2"),
                "{w}x{h}: {l1} vs {l2}"
            );
            assert_ne!(l1, l2, "{w}x{h}");
            assert!(width(&l1, w) <= usize::from(w), "{w}x{h}: {l1}");
        }
    }
}
