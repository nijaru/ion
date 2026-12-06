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
        }),
        dir: "project (main)".into(),
        ..Footer::default()
    }
}

#[test]
fn context_is_visible_at_startup_and_styles_strict_thresholds() {
    let mut f = footer();
    f.meta.context_window = Some(262_144);
    let mut u = SessionUsage::default();
    assert_eq!(f.context(&u, false), Some(("0.0%/262k (auto)".into(), DIM)));
    assert!(
        !f.lines(80, 24, &u, false, false)[0]
            .as_ref()
            .unwrap()
            .text()
            .contains('$')
    );
    f.meta.pricing = Some(Default::default());
    assert_eq!(f.stats(&u), ["$0.000"]);
    f.settings.as_mut().unwrap().context_window = Some(1000);
    for (input, pct, style) in [
        (700, "70.0", DIM),
        (701, "70.1", WARN),
        (900, "90.0", WARN),
        (901, "90.1", ERR),
    ] {
        u.last = Some(ion_wire::Usage {
            input,
            ..Default::default()
        });
        let [Some(row), None] = f.lines(80, 24, &u, true, false) else {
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
    assert_eq!(f.context(&u, true), Some(("?/1.0k (auto)".into(), DIM)));
    f.meta.context_window = None;
    let s = f.settings.as_mut().unwrap();
    s.context_window = None;
    s.context_tokens = Some(250);
    assert_eq!(f.context(&u, true), Some(("ctx 250".into(), DIM)));
}

#[test]
fn footer_uses_display_width_and_keeps_the_model_visible() {
    let mut f = footer();
    let u = SessionUsage::default();
    assert_eq!(
        f.lines(40, 24, &u, false, false)[0]
            .as_ref()
            .unwrap()
            .text(),
        "project (main)               qwen · high"
    );
    f.multi_provider = true;
    let [Some(ws), Some(model)] = f.lines(23, 8, &u, false, true) else {
        unreachable!()
    };
    assert_eq!(ws.text(), "project (main) · think…");
    assert!(model.text().ends_with("desktop/qwen · high"));

    f.dir = "猫猫".into();
    f.multi_provider = false;
    f.settings.as_mut().unwrap().model.model.0 = "猫a".into();
    for w in 1..30 {
        for h in [7, 8] {
            for row in f.lines(w, h, &u, false, false).into_iter().flatten() {
                assert!(width(&row.text(), w) <= usize::from(w), "{row:?}");
            }
        }
    }
}
