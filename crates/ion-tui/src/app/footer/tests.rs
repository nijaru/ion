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

#[test]
fn footer_shows_usage_only_after_it_is_known_and_qualifies_multiple_providers() {
    let mut footer = Footer {
        settings: Some(SessionSettings {
            model: ModelRef {
                provider: ProviderId("desktop".into()),
                model: ModelId("qwen".into()),
            },
            effort: Some(Effort::High),
            cwd: "/project".into(),
            context_window: None,
            context_tokens: None,
        }),
        dir: "project (main)".into(),
        ..Footer::default()
    };
    let line = footer.lines(40, 24, None, false, false)[0].clone().unwrap();
    assert_eq!(line, "project (main)               qwen · high");
    footer.multi_provider = true;
    let usage = Some(Usage {
        input: 1200,
        output: 340,
        ..Usage::default()
    });
    let [Some(left), Some(right)] = footer.lines(30, 8, usage, true, true) else {
        unreachable!()
    };
    assert_eq!(left, "project (main) · ↑1.2k ↓340 ·…");
    assert_eq!(right, "desktop/qwen · high");
    let [Some(line), None] = footer.lines(34, 7, usage, true, false) else {
        unreachable!()
    };
    assert_eq!(line, "desktop/qwen · high · ↑1.2k ↓340");

    footer.dir = "猫猫".into();
    footer.multi_provider = false;
    footer.settings.as_mut().unwrap().model.model.0 = "猫a".into();
    assert_eq!(
        footer.lines(2, 8, None, false, false),
        [Some("…".into()), Some("…".into())]
    );
    footer.dir.clear();
    assert_eq!(
        footer.lines(2, 7, None, false, false),
        [Some(" …".into()), None]
    );
}
