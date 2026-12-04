#![cfg(test)]
#![allow(clippy::unwrap_used)]

use ion_core::{Item, ItemId, ItemKind, Seq, ToolStatus};
use ion_tui::{Anchor, Projector, Viewport};

#[test]
fn viewport_stays_anchored_and_bounds_layout_cache() {
    let mut items: Vec<_> = (1..=600)
        .map(|seq| Item {
            id: ItemId {
                seq: Seq(seq),
                sub: 0,
            },
            kind: ItemKind::Notice(format!("Item {seq} has multiple wrapped rows")),
        })
        .collect();
    let mut view = Viewport::default();
    view.rows(&items, &[], 14, 5, true);
    view.scroll(&items, 0, 5, -23);
    let anchor = view.anchor().unwrap();
    let old = view.rows(&items, &[], 14, 5, true);
    items.push(Item {
        id: ItemId {
            seq: Seq(601),
            sub: 0,
        },
        kind: ItemKind::Notice("new".into()),
    });
    assert_eq!(view.rows(&items, &[], 14, 5, true), old);
    assert_eq!(view.anchor(), Some(anchor));
    view.rows(&items, &[], 32, 5, false);
    assert_eq!(view.anchor(), Some(anchor));
    assert!(matches!(anchor, Anchor::Item { .. }));
    view.scroll(&items, 0, 5, -3000);
    assert_eq!(view.cache_len(), 512);
    view.scroll(&items, 0, 5, 3000);
    assert!(view.follow_tail());
}

#[test]
fn compact_tool_projection_leads_with_diagnostic_and_preserves_status() {
    fn tool(status: ToolStatus, preview: &str) -> Item {
        Item {
            id: ItemId {
                seq: Seq(1),
                sub: 0,
            },
            kind: ItemKind::Tool {
                call_id: "one".into(),
                tool: "bash".into(),
                status,
                preview: preview.into(),
                artifact: None,
            },
        }
    }
    assert_eq!(
        Projector::compact(&tool(ToolStatus::Ok, "routine\nstdout"), 80),
        ["bash · ok"]
    );
    assert_eq!(
        Projector::compact(
            &tool(
                ToolStatus::Error,
                "Command failed (exit status: 7).\nfile missing"
            ),
            80
        ),
        ["file missing · Command failed (exit status: 7). · bash"]
    );
    assert_eq!(
        Projector::compact(&tool(ToolStatus::Ok, "[output omitted]"), 80),
        ["bash · ok (partial output)"]
    );
    assert_eq!(
        Projector::compact(&tool(ToolStatus::Unknown, ""), 80),
        ["bash · outcome unknown"]
    );
}

#[test]
fn viewport_can_anchor_within_live_tail_without_committed_items() {
    let live: Vec<_> = (0..12).map(|i| format!("live{i}")).collect();
    let mut view = Viewport::default();
    assert_eq!(view.rows(&[], &live, 20, 3, true), live[9..]);
    view.scroll(&[], live.len(), 3, -1);
    assert_eq!(view.anchor(), Some(Anchor::LiveTail { row: 8 }));
    assert_eq!(view.rows(&[], &live, 20, 3, true), live[8..11]);
    view.scroll(&[], live.len(), 3, 1);
    assert!(view.follow_tail());
}

#[test]
fn disclosure_preserves_source_position_after_reasoning_is_hidden() {
    use ion_wire::{ContentPart, Message, Role};

    let item = Item {
        id: ItemId {
            seq: Seq(1),
            sub: 0,
        },
        kind: ItemKind::Assistant(Message {
            role: Role::Assistant,
            parts: vec![
                ContentPart::Reasoning {
                    text: "hidden\n".repeat(15),
                    sig: None,
                },
                ContentPart::Text("keep this line\nand this one\nfollowing line".into()),
            ],
        }),
    };
    let items = [item];
    let mut view = Viewport::default();
    view.rows(&items, &[], 20, 1, true);
    view.scroll(&items, 0, 1, -2);
    assert_eq!(view.rows(&items, &[], 20, 1, true), ["keep this line"]);
    let anchor = view.anchor();
    assert_eq!(view.rows(&items, &[], 18, 1, false), ["keep this line"]);
    assert_eq!(view.anchor(), anchor);
}

#[test]
fn oversized_layouts_do_not_displace_cached_rows() {
    let items = [
        Item {
            id: ItemId {
                seq: Seq(1),
                sub: 0,
            },
            kind: ItemKind::Notice("small".into()),
        },
        Item {
            id: ItemId {
                seq: Seq(2),
                sub: 0,
            },
            kind: ItemKind::Notice("x".repeat(100_000)),
        },
    ];
    let mut view = Viewport::default();
    view.rows(&items[..1], &[], 1, 2, true);
    let bytes = view.cache_bytes();
    view.rows(&items, &[], 1, 2, true);
    assert_eq!(view.cache_bytes(), bytes);
    assert_eq!(view.cache_len(), 1);
}

#[test]
fn markdown_cut_advances_only_at_confirmed_lines() {
    use ion_core::LiveTail;

    let mut tail = LiveTail::default();
    let mut off = 0;
    let text = "plain | prose\nstill plain\n~~~rust\nlet a = 0;\n~~~\n\n| a | b |\n| :-- | --: |\n| x | y |\n\nend";
    for ch in text.chars() {
        tail.text.push(ch);
        let cut = Projector::live(&tail).complete.len();
        assert!(cut >= off);
        assert!(cut == 0 || tail.text.as_bytes()[cut - 1] == b'\n');
        if tail.text.ends_with("~~~rust\nlet a = 0;\n~~~") {
            assert_eq!(
                Projector::live(&tail).complete,
                "plain | prose\nstill plain\n"
            );
        }
        if tail.text.ends_with("| x | y |\n") {
            assert!(Projector::live(&tail).held.starts_with("| a | b |"));
        }
        off = cut;
    }
    assert_eq!(Projector::live(&tail).held, "end");
}
