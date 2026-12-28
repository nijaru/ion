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
            peer_id: None,
            quota: None,
            compaction_model: None,
            compaction_available: true,
        }),
        dir: "project (main)".into(),
        ..Snapshot::default()
    }
}

#[test]
fn launch_authority_survives_compact_layout() {
    use ion_harness::Access::*;
    let mut f = footer();
    for (access, full, short) in [
        (WorkspaceWrite, "workspace-write", "WS"),
        (FullAccess, "full-access", "host"),
        (ReadOnly, "read-only", "RO"),
    ] {
        f.access = Some(access);
        for (w, h, expected) in [(120, 24, full), (42, 12, full), (20, 7, short)] {
            let rows = f.lines(w, h, &SessionUsage::default(), StatusOptions::default(), 1);
            assert!(rows.iter().all(|r| cols(r, w) <= usize::from(w)));
            let text = rows.iter().map(Row::text).collect::<Vec<_>>().join("\n");
            assert!(text.contains(expected) && text.contains("qwen"), "{text}");
        }
    }
}

#[test]
fn external_identity_outlasts_native_telemetry_and_workspace() {
    let mut f = footer();
    f.access = Some(ion_harness::Access::FullAccess);
    let s = f.settings.as_mut().unwrap();
    s.peer_id = Some("trusted-command".into());
    s.model.provider.0 = "antigravity".into();
    s.model.model.0 = "gemini-4-neon".into();
    s.auto_compact = false;
    s.context_window = Some(100_000);
    s.context_tokens = Some(92_000);
    let mut usage = SessionUsage::default();
    usage.totals.input = 1500;
    usage.last = Some(usage.totals);
    let opts = StatusOptions {
        show_tokens: true,
        show_cache_hit: true,
        show_ttft: true,
        show_tps: true,
    };
    for w in [6, 12, 18, 24, 36, 80, 140] {
        for h in [6, 24] {
            let rows = f.lines(w, h, &usage, opts, 1);
            let label = rows.last().unwrap().text();
            assert!(label.contains("ACP"), "{label}");
            if w >= 18 {
                assert!(label.contains("antigravity"));
            }
            if w >= 36 {
                assert!(label.contains("ACP · antigravity/gemini-4-neon"));
            }
            for text in ["manual", "%", "100k", "high", "1.5k", "full-access"] {
                assert!(!label.contains(text), "{label}");
            }
            assert!(width(&label, w) <= usize::from(w));
        }
    }
}

#[test]
fn workspace_and_session_name_fit_the_available_width() {
    let mut f = footer();
    f.settings.as_mut().unwrap().cwd = "/work/project".into();
    f.set_branch(Some("topic".into()));
    f.name = Some("release\nplan".into());
    let rows = f.lines(
        120,
        24,
        &SessionUsage::default(),
        StatusOptions::default(),
        0,
    );
    assert!(rows[0].text().starts_with("project (topic) · release plan"));
}

#[test]
fn context_is_visible_at_startup_and_styles_strict_thresholds() {
    let mut f = footer();
    f.meta.context_window = Some(262_144);
    let mut u = SessionUsage::default();
    let opts = StatusOptions::default();
    let line = |f: &Snapshot, u: &SessionUsage| f.lines(80, 24, u, opts, 0)[0].text();
    f.meta.pricing = Some(Default::default());
    assert!(line(&f, &u).ends_with("0.0%/262k · desktop/qwen · high"));
    u.totals = ion_ai::Usage {
        input: 32_000,
        output: 2_000,
        cache_read: 23_680,
        cache_write: 100,
    };
    u.last = Some(u.totals);
    assert!(line(&f, &u).ends_with("13.0%/262k · desktop/qwen · high"));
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
                .any(|s| s.style == style && s.text.contains(&format!("{pct}%/1.0k")))
        );
    }
    u.last = None;
    u.compacted = true;
    assert!(line(&f, &u).contains("  ?/1.0k · "));
    f.settings.as_mut().unwrap().context_tokens = Some(0);
    assert!(line(&f, &u).contains("  0.0%/1.0k · "));
    f.meta.context_window = None;
    f.settings.as_mut().unwrap().context_window = None;
    assert!(line(&f, &u).starts_with("project (main)  "));
    f.settings.as_mut().unwrap().context_tokens = Some(250);
    assert!(line(&f, &u).contains("  250 tokens · "));
}

#[test]
fn usage_arriving_does_not_move_the_composer() {
    let mut f = footer();
    f.meta.context_window = Some(262_144);
    f.meta.pricing = Some(Default::default());
    let opts = StatusOptions {
        show_tokens: true,
        show_cache_hit: true,
        ..Default::default()
    };
    let mut u = SessionUsage::default();
    u.totals = ion_ai::Usage {
        input: 210_000,
        output: 1000,
        cache_read: 208_530,
        ..Default::default()
    };
    u.last = Some(u.totals);
    u.cost_usd = 12.34;
    for w in 24..=120 {
        let before = f.lines(w, 24, &SessionUsage::default(), opts, 0);
        let after = f.lines(w, 24, &u, opts, 0);
        assert_eq!(before.len(), after.len(), "{w}");
        assert!(after.len() <= 2);
        assert!(after.iter().all(|row| cols(row, w) <= usize::from(w)));
        if w == 120 {
            assert_eq!(after.len(), 1);
            assert!(after[0].text().contains("CH99.3%"));
        }
        if w == 48 {
            assert_eq!(after.len(), 2);
            assert!(after[0].text().ends_with("desktop/qwen · high"));
            assert!(after[1].text().ends_with("80.5%/262k"));
        }
    }
}

#[test]
fn subscription_windows_use_reported_duration_and_expire_independently() {
    let window = |minutes, used_percent, reset_unix| QuotaWindow {
        minutes,
        used_percent,
        reset_unix,
    };
    let weekly = window(10080, 20.0, 100 + 2 * 86400);
    let both = [window(300, 99.0, 100 + 3660), weekly];
    assert_eq!(
        quota_label(&both, 100).unwrap(),
        "5h 1% (1h01m) · wk 80% (2d0h)"
    );
    assert_eq!(quota_label(&[weekly], 100).unwrap(), "wk 80% (2d0h)");
    assert_eq!(quota_label(&both, 3760).unwrap(), "wk 80% (1d22h)");
    assert_eq!(quota_label(&both, 200000), None);
    assert_eq!(quota_label(&[window(300, 0., u64::MAX)], 0), None);
}

#[test]
fn quota_refresh_tracks_the_current_provider_and_only_visible_transitions() {
    let mut refresh = QuotaRefresh::default();
    let old = ion_ai::QuotaSource::default();
    let new = ion_ai::QuotaSource::default();
    let short = QuotaWindow {
        minutes: 300,
        used_percent: 20.,
        reset_unix: 171,
    };
    let weekly = QuotaWindow {
        minutes: 10080,
        used_percent: 40.,
        reset_unix: 100 + 2 * 86400,
    };
    old.publish(vec![short, weekly]);
    let feed = old.feed();
    let mut tick = |now| refresh.update(Some(feed.latest()), || now);
    assert!(tick(100));
    old.publish(vec![short, weekly]); // identical response
    assert!(!tick(110));
    assert!(tick(111)); // 2m -> 1m
    assert!(!tick(159));
    assert!(tick(160)); // 2d0h -> 1d23h
    assert!(tick(171)); // short window expires
    assert!(!tick(180));

    new.publish(vec![short]);
    let mut session = footer();
    session.settings.as_mut().unwrap().quota = Some(new.feed());
    assert!(refresh.changed(&session));
    old.publish(vec![]);
    assert!(!refresh.changed(&session));
    assert!(refresh.next.is_none());
    session.settings.as_mut().unwrap().quota = None;
    assert!(refresh.changed(&session));
    assert!(!refresh.changed(&session));
}

#[test]
fn subscription_replaces_cost_without_changing_footer_height() {
    let mut f = footer();
    let tx = ion_ai::QuotaSource::default();
    f.settings.as_mut().unwrap().quota = Some(tx.feed());
    let mut u = SessionUsage::default();
    u.cost_usd = 1.23;
    for w in 24..=120 {
        tx.publish(vec![]);
        let before = f.lines(w, 24, &u, Default::default(), 0);
        tx.publish(vec![QuotaWindow {
            minutes: 10080,
            used_percent: 28.,
            reset_unix: unix_now() + 600,
        }]);
        let after = f.lines(w, 24, &u, Default::default(), 0);
        assert_eq!(before.len(), after.len(), "{w}");
        assert!(
            after
                .iter()
                .all(|r| cols(r, w) <= usize::from(w) && !r.text().contains('$'))
        );
        if w == 120 {
            assert!(after[0].text().contains("wk 72%"));
        }
    }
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
        (false, true, " · CH74.0%"),
        (true, true, " · ↑12k ↓1.8k · CH74.0%"),
    ] {
        let opts = StatusOptions {
            show_tokens: tokens,
            show_cache_hit: cache,
            ..Default::default()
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
                format!("project (main){label}{expected}")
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
fn phone_footer_prioritizes_badges_and_model_identity_before_context_and_effort() {
    let mut f = footer();
    f.dir = "猫の作業場所 (feature/very-long-branch-name)".into();
    let model = "very-long-model-name-with-a-version";
    f.settings.as_mut().unwrap().model.model.0 = model.into();
    f.meta.context_window = Some(262_144);
    f.access = Some(ion_harness::Access::ReadOnly);
    f.ephemeral = true;
    let usage = SessionUsage::default();
    for w in 20..=44 {
        let rows = f.lines(w, 48, &usage, StatusOptions::default(), 2);
        assert!(rows.iter().any(|row| row.text().contains("Alt+↑")));
        let rows = &rows[rows.len() - 2..];
        let lines: Vec<_> = rows.iter().map(Row::text).collect();
        assert!(
            lines[1].contains("read-only") && lines[1].contains("2 unsent"),
            "{lines:?}"
        );
        if width(model, w) <= usize::from(w) {
            assert!(lines[0].contains(model), "{lines:?}");
        } else {
            assert!(
                lines[0].contains('…') && lines[0].ends_with(" · high"),
                "{lines:?}"
            );
        }
        if w >= 31 {
            assert!(lines[1].ends_with("0.0%/262k"), "{lines:?}");
        }
        assert!(lines.iter().all(|l| width(l, w) <= usize::from(w)));
    }
}

#[test]
fn phone_operations_survive_a_full_telemetry_feed() {
    let mut f = footer();
    f.access = Some(ion_harness::Access::ReadOnly);
    f.ephemeral = true;
    f.meta.context_window = Some(262_144);
    let mut u = SessionUsage::default();
    u.totals.input = 10000;
    u.totals.cache_read = 8000;
    u.last = Some(u.totals);
    u.cost_usd = 1.25;
    u.ttft = Some(std::time::Duration::from_secs(3));
    u.tps = Some(48.0);
    let opts = StatusOptions {
        show_tokens: true,
        show_cache_hit: true,
        show_ttft: true,
        show_tps: true,
    };
    for w in 20..=42 {
        for h in [6, 7, 8, 10, 18] {
            let rows = f.lines(w, h, &u, opts, 12);
            let text = rows.iter().map(Row::text).collect::<Vec<_>>().join("\n");
            assert!(
                rows.iter().all(|row| cols(row, w) <= usize::from(w)),
                "{w}×{h}: {text}"
            );
            assert!(
                text.contains("qwen") && text.contains("12 unsent"),
                "{w}×{h}: {text}"
            );
            assert!(
                text.contains("read-only") || (h < 8 && text.starts_with("RO ")),
                "{w}×{h}: {text}"
            );
            if h < 8 {
                assert!(
                    !text.contains(['$', '↑'])
                        && !text.contains("CH")
                        && !text.contains("tok/s")
                        && !text.contains("3.00s"),
                    "{text}"
                );
            }
        }
    }
}

#[test]
fn footer_uses_display_width_and_keeps_the_model_visible() {
    let mut f = footer();
    let u = SessionUsage::default();
    let opts = StatusOptions::default();
    for w in [23, 40] {
        let rows = f.lines(w, 24, &u, opts, 0);
        assert_eq!(rows.len(), 2);
        assert!(rows[1].text().ends_with("qwen · high"));
    }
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
fn short_height_footer_keeps_distinguishing_model_suffix_before_effort_and_speed() {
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
            let l1 = f1.lines(w, h, &u, opts, 0).first().unwrap().text();
            let l2 = f2.lines(w, h, &u, opts, 0).first().unwrap().text();
            if w < 44 {
                assert!(
                    l1.ends_with("vendor/very-long-model-name-v1"),
                    "{w}x{h}: {l1}"
                );
                assert!(
                    l2.ends_with("vendor/very-long-model-name-v2"),
                    "{w}x{h}: {l2}"
                );
            } else {
                assert!(l1.contains(" · high · Fast"), "{w}x{h}: {l1}");
                assert!(l2.contains(" · high · Fast"), "{w}x{h}: {l2}");
            }
            assert!(
                l1.contains("v1") && l2.contains("v2"),
                "{w}x{h}: {l1} vs {l2}"
            );
            assert_ne!(l1, l2, "{w}x{h}");
            assert!(width(&l1, w) <= usize::from(w), "{w}x{h}: {l1}");
        }
    }
}
