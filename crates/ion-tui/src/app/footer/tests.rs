use std::fs;

use ion_wire::{Effort, ModelId, ModelRef, ProviderId};

use super::*;

#[test]
fn header_is_just_brand_and_dim_version() {
    let row = Footer::header();
    assert_eq!(row.text(), concat!("ion v", env!("CARGO_PKG_VERSION")));
    assert_eq!(
        row.spans.iter().map(|s| s.style).collect::<Vec<_>>(),
        [BRAND, DIM]
    );
}

#[test]
fn git_head_handles_ancestors_worktrees_and_detached_heads() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("repo/src");
    fs::create_dir_all(&cwd).unwrap();
    let git = dir.path().join("repo/.git");
    fs::create_dir(&git).unwrap();
    fs::write(git.join("HEAD"), "ref: refs/heads/feature/status\n").unwrap();
    assert_eq!(branch(&cwd).as_deref(), Some("feature/status"));

    let worktree = dir.path().join("worktree");
    let meta = git.join("worktrees/status");
    fs::create_dir_all(&meta).unwrap();
    fs::create_dir(&worktree).unwrap();
    fs::write(
        worktree.join(".git"),
        "gitdir: ../repo/.git/worktrees/status\n",
    )
    .unwrap();
    fs::write(meta.join("HEAD"), "ref: refs/heads/topic\n").unwrap();
    assert_eq!(branch(&worktree).as_deref(), Some("topic"));
    fs::write(
        meta.join("HEAD"),
        "abcdef1234567890abcdef1234567890abcdef12\n",
    )
    .unwrap();
    assert_eq!(branch(&worktree).as_deref(), Some("abcdef1"));
    fs::write(meta.join("HEAD"), "ref: invalid\n").unwrap();
    assert_eq!(branch(&worktree), None);
}

fn footer() -> Footer {
    Footer {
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
        ..Footer::default()
    }
}

#[test]
fn identity_and_startup_shortcuts_fit_the_available_width() {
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
        false,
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
    assert_eq!(f.welcome(10).unwrap().text(), "/help");
    f.settings.as_mut().unwrap().model_available = false;
    assert_eq!(f.welcome(20).unwrap().text(), "/login · /model");
    assert!(f.welcome(4).is_none());
}

#[test]
fn context_is_visible_at_startup_and_styles_strict_thresholds() {
    let mut f = footer();
    f.meta.context_window = Some(262_144);
    let mut u = SessionUsage::default();
    let opts = StatusOptions::default();
    let line = |f: &Footer, u: &SessionUsage| f.lines(80, 24, u, opts, false, 0)[0].text();
    f.meta.pricing = Some(Default::default());
    assert!(line(&f, &u).starts_with("project (main) · 0/262k  "));
    u.totals = ion_wire::Usage {
        input: 32_000,
        output: 2_000,
        cache_read: 23_680,
        cache_write: 100,
    };
    u.last = Some(u.totals);
    assert_eq!(
        line(&f, &u),
        format!("{:<69}qwen · high", "project (main) · 34k/262k 13%")
    );

    f.settings.as_mut().unwrap().context_window = Some(1000);
    for (input, pct, style) in [
        (700, 70, DIM),
        (701, 70, WARN),
        (900, 90, WARN),
        (901, 90, ERR),
    ] {
        u.last = Some(ion_wire::Usage {
            input,
            ..Default::default()
        });
        let [row] = &f.lines(80, 24, &u, opts, false, 0)[..] else {
            unreachable!()
        };
        assert!(
            row.spans
                .iter()
                .any(|s| s.style == style && s.text.contains(&format!("{input}/1.0k {pct}%")))
        );
    }
    u.last = None;
    u.compacted = true;
    assert!(line(&f, &u).contains(" · ?/1.0k  "));
    f.settings.as_mut().unwrap().context_tokens = Some(0);
    assert!(line(&f, &u).contains(" · 0/1.0k  "));
    f.meta.context_window = None;
    f.settings.as_mut().unwrap().context_window = None;
    assert!(line(&f, &u).starts_with("project (main)  "));
    f.settings.as_mut().unwrap().context_tokens = Some(250);
    assert!(line(&f, &u).contains(" · ctx 250  "));
}

#[test]
fn cost_precision_and_telemetry_are_independent() {
    let f = footer();
    let mut u = SessionUsage::default();
    u.totals = ion_wire::Usage {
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
            let [row] = &f.lines(100, 24, &u, opts, false, 0)[..] else {
                unreachable!()
            };
            let left = row.text();
            assert_eq!(
                left.split_once("  ").unwrap().0,
                format!("project (main) · ctx 14k{label}{expected}")
            );
        }
    }
}

#[test]
fn narrow_footer_drops_only_the_provider_before_clipping_the_model() {
    let mut f = footer();
    f.multi_provider = true;
    let model = &mut f.settings.as_mut().unwrap().model;
    model.provider.0 = "long-provider-name".into();
    model.model.0 = "vendor/astra".into();
    let usage = SessionUsage::default();
    for (w, expected) in [
        (20, "vendor/astra · high"),
        (60, "long-provider-name/vendor/astra · high"),
    ] {
        let lines = f.lines(w, 40, &usage, StatusOptions::default(), false, 0);
        assert!(
            lines.last().unwrap().text().ends_with(expected),
            "{lines:?}"
        );
    }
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
        let rows = f.lines(w, 48, &usage, StatusOptions::default(), true, 2);
        assert!(rows.len() <= 5);
        let lines: Vec<_> = rows.iter().map(Row::text).collect();
        for field in [
            "read-only",
            "ephemeral",
            "thinking",
            "2 queued",
            "0/262k",
            " · high",
        ] {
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
        f.lines(40, 24, &u, opts, false, 0)[0].text(),
        "project (main)               qwen · high"
    );
    f.multi_provider = true;
    let [ws, model] = &f.lines(23, 8, &u, opts, true, 0)[..] else {
        unreachable!()
    };
    assert_eq!(ws.text(), "project (main) · think…");
    assert!(model.text().ends_with("desktop/qwen · high"));

    f.dir = "猫猫".into();
    f.multi_provider = false;
    f.settings.as_mut().unwrap().model.model.0 = "猫a".into();
    for w in 1..30 {
        for h in [7, 8, 12, 24, 48] {
            for row in f.lines(w, h, &u, opts, false, 0) {
                assert!(width(&row.text(), w) <= usize::from(w), "{row:?}");
            }
        }
    }
}
