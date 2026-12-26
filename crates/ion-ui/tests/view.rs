#![cfg(test)]
#![allow(clippy::unwrap_used)]

use ion_session::{Item, ItemId, ItemKind, Seq, SessionId, ToolStatus};
use ion_ui::{Anchor, Projector, Viewport};

fn session() -> SessionId {
    SessionId("test".into())
}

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
    view.rows(&session(), &items, &[], 14, 5, true);
    view.scroll(&session(), &items, 0, 5, -23);
    let anchor = view.anchor().unwrap();
    let old = view.rows(&session(), &items, &[], 14, 5, true);
    items.push(Item {
        id: ItemId {
            seq: Seq(601),
            sub: 0,
        },
        kind: ItemKind::Notice("new".into()),
    });
    assert_eq!(view.rows(&session(), &items, &[], 14, 5, true), old);
    assert_eq!(view.anchor(), Some(anchor));
    view.rows(&session(), &items, &[], 32, 5, false);
    assert_eq!(view.anchor(), Some(anchor));
    assert!(matches!(anchor, Anchor::Item { .. }));
    view.scroll(&session(), &items, 0, 5, -3000);
    assert_eq!(view.cache_len(), 512);
    view.scroll(&session(), &items, 0, 5, 3000);
    assert!(view.follow_tail());
}

#[test]
fn viewport_discards_layout_and_visibility_across_journals() {
    use ion_ai::{ContentPart, Message, Role};

    let id = ItemId {
        seq: Seq(1),
        sub: 0,
    };
    let hidden = Item {
        id,
        kind: ItemKind::Assistant(Message {
            role: Role::Assistant,
            parts: vec![ContentPart::Reasoning {
                text: String::new(),
                sig: None,
                source: None,
            }],
        }),
    };
    let old = Item {
        id: ItemId {
            seq: Seq(2),
            sub: 0,
        },
        kind: ItemKind::Notice("old".into()),
    };
    let mut view = Viewport::default();
    assert_eq!(
        view.rows(&session(), &[hidden, old.clone()], &[], 80, 10, false),
        ["old"]
    );
    let visible = Item {
        id,
        kind: ItemKind::Notice("visible".into()),
    };
    let new = Item {
        kind: ItemKind::Notice("new".into()),
        ..old
    };
    let rows = view.rows(
        &SessionId("other".into()),
        &[visible, new],
        &[],
        80,
        10,
        false,
    );
    assert!(rows.iter().any(|r| r == "visible"));
    assert!(rows.iter().any(|r| r == "new"));
    assert!(!rows.iter().any(|r| r == "old"));
}

#[test]
fn manual_scroll_steps_through_table_header_divider_and_wrapped_cells() {
    use ion_ai::{ContentPart, Message, Role};

    let items = [Item {
        id: ItemId {
            seq: Seq(1),
            sub: 0,
        },
        kind: ItemKind::Assistant(Message {
            role: Role::Assistant,
            parts: vec![ContentPart::Text(
                "| Wide heading | B |\n|---|---|\n| several words | z |\n\nEnd".into(),
            )],
        }),
    }];
    let mut view = Viewport::default();
    let rows = view.rows(&session(), &items, &[], 12, 30, true);
    assert!(
        rows[1].contains("heading") || rows[1].contains("head"),
        "{rows:?}"
    );
    assert!(rows.iter().position(|s| s.contains('┼')).unwrap() > 1);
    assert!(rows.iter().position(|s| s.contains("words")).unwrap() > 3);
    assert_eq!(view.rows(&session(), &items, &[], 12, 1, true), ["End"]);
    for row in rows[..rows.len() - 1].iter().rev() {
        view.scroll(&session(), &items, 0, 1, -1);
        assert_eq!(
            view.rows(&session(), &items, &[], 12, 1, true),
            [row.as_str()]
        );
    }
    for row in &rows[1..] {
        view.scroll(&session(), &items, 0, 1, 1);
        assert_eq!(
            view.rows(&session(), &items, &[], 12, 1, true),
            [row.as_str()]
        );
    }
    view.scroll(&session(), &items, 0, 1, -1);
    let divider = rows.iter().position(|s| s.contains('┼')).unwrap();
    view.scroll(
        &session(),
        &items,
        0,
        1,
        -(rows.len() as isize - 2 - divider as isize),
    );
    assert!(view.rows(&session(), &items, &[], 80, 1, true)[0].contains('┼'));
    view.scroll(&session(), &items, 0, 1, -1);
    assert!(view.rows(&session(), &items, &[], 80, 1, true)[0].contains("Wide heading"));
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
                operator: false,
                target: None,
                status,
                preview: preview.into(),
                artifact: None,
                images: vec![],
                children: Default::default(),
            },
        }
    }
    let mut code = tool(
        ToolStatus::Error,
        "Traceback (most recent call last):\n  File \"code_exec.py\", line 1\nNameError: name 'x' is not defined\n",
    );
    if let ItemKind::Tool { tool, .. } = &mut code.kind {
        *tool = "code_exec".into();
    }
    assert_eq!(
        Projector::compact(&code, 80),
        [
            "× Code Mode · error",
            "  │ NameError: name 'x' is not defined"
        ]
    );
    assert_eq!(
        Projector::compact(&tool(ToolStatus::Ok, "routine\nstdout"), 80),
        ["• Bash", "  │ routine", "  │ stdout"]
    );
    assert_eq!(
        Projector::compact(
            &tool(
                ToolStatus::Error,
                "Command failed (exit status: 7).\nchecking inputs\nfile missing\n"
            ),
            80
        ),
        ["× Bash · error", "  │ exit 7 · file missing"]
    );
    for (output, cause) in [
        (
            "FAIL tests\nerror[E0308]: mismatch\nerror: build failed",
            "error[E0308]: mismatch",
        ),
        (
            "Traceback (most recent call last):\nValueError: invalid\ncleaning up",
            "ValueError: invalid",
        ),
        (
            "FAIL first\nFAIL second\npricing: checked subtotal 1800 USD",
            "FAIL first",
        ),
    ] {
        let preview = format!("Command failed (exit status: 1).\n{output}\n");
        assert_eq!(
            Projector::compact(&tool(ToolStatus::Error, &preview), 80)[1],
            format!("  │ exit 1 · {cause}")
        );
    }
    assert_eq!(
        Projector::compact(&tool(ToolStatus::Ok, "[output omitted]"), 80),
        ["• Bash · partial output"]
    );
    assert_eq!(
        Projector::compact(&tool(ToolStatus::Unknown, ""), 80),
        ["? Bash · outcome unknown", "  │ No outcome recorded"]
    );
}

#[test]
fn viewport_can_anchor_within_live_tail_without_committed_items() {
    let live: Vec<_> = (0..12).map(|i| format!("live{i}")).collect();
    let mut view = Viewport::default();
    assert_eq!(view.rows(&session(), &[], &live, 20, 3, true), live[9..]);
    view.scroll(&session(), &[], live.len(), 3, -1);
    assert_eq!(view.anchor(), Some(Anchor::LiveTail { row: 8 }));
    assert_eq!(view.rows(&session(), &[], &live, 20, 3, true), live[8..11]);
    view.scroll(&session(), &[], live.len(), 3, 1);
    assert!(view.follow_tail());
}

#[test]
fn disclosure_preserves_source_position_after_reasoning_is_hidden() {
    use ion_ai::{ContentPart, Message, Role};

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
                    source: None,
                },
                ContentPart::Text("keep this line\nand this one\nfollowing line".into()),
            ],
        }),
    };
    let items = [item];
    let mut view = Viewport::default();
    view.rows(&session(), &items, &[], 20, 1, true);
    view.scroll(&session(), &items, 0, 1, -2);
    assert_eq!(
        view.rows(&session(), &items, &[], 20, 1, true),
        ["keep this line"]
    );
    let anchor = view.anchor();
    assert_eq!(
        view.rows(&session(), &items, &[], 18, 1, false),
        ["keep this line"]
    );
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
    view.rows(&session(), &items[..1], &[], 1, 2, true);
    let bytes = view.cache_bytes();
    view.rows(&session(), &items, &[], 1, 2, true);
    assert_eq!(view.cache_bytes(), bytes);
    assert_eq!(view.cache_len(), 1);
}

#[test]
fn markdown_cut_advances_only_at_confirmed_lines() {
    use ion_session::LiveTail;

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

#[test]
fn tool_projection_keeps_targets_and_image_metadata_from_committed_records() {
    use ion_ai::{ContentPart, ImageData, Message, Role, StopReason};
    use ion_session::{
        ArtifactId, ArtifactRef, AttemptId, Entry, OccurrenceId, Record, Transcript, TurnId,
    };

    let tools = [
        ("write", r#"{"path":"hello.py"}"#, ToolStatus::Ok, ""),
        (
            "bash",
            r#"{"command":"python3 hello.py"}"#,
            ToolStatus::Ok,
            "hello",
        ),
        (
            "edit",
            r#"{"path":"src/lib.rs"}"#,
            ToolStatus::Error,
            "text not found\nmore",
        ),
        (
            "subagent",
            r#"{"label":"Check evidence","prompt":"Read the report"}"#,
            ToolStatus::Ok,
            r#"{"outcome":"completed","text":"Child answer"}"#,
        ),
    ];
    let mut log = Transcript::new();
    log.apply(&Record {
        seq: Seq(1),
        entry: Entry::AssistantCommitted {
            turn: TurnId(1),
            attempt: AttemptId(1),
            input_rev: Seq(0),
            msg: Message {
                role: Role::Assistant,
                parts: tools
                    .iter()
                    .map(|(name, args, ..)| ContentPart::ToolCall {
                        id: (*name).into(),
                        name: (*name).into(),
                        args: args.parse().unwrap(),
                        replay: None,
                    })
                    .collect(),
            },
            stop: StopReason::ToolUse,
            usage: None,
            response_id: None,
        },
    });
    for (i, (name, _, status, view)) in tools.into_iter().enumerate() {
        log.apply(&Record {
            seq: Seq(2 + i as u64),
            entry: Entry::ToolResult {
                turn: TurnId(1),
                occ: OccurrenceId {
                    seq: Seq(1),
                    idx: i as u16,
                },
                call_id: name.into(),
                tool: name.into(),
                status,
                model_view: view.into(),
                artifact: (name == "subagent").then(|| ArtifactRef {
                    id: ArtifactId("0123456789abcd".into()),
                    bytes: 100,
                    sha256: [0; 32],
                    complete: true,
                }),
                compact: None,
                scratch: None,
                images: if name == "write" {
                    vec![ImageData {
                        media_type: "image/png".into(),
                        data_b64: "A".repeat(16_384),
                    }]
                } else {
                    vec![]
                },
            },
        });
    }
    for (item, label) in log.items()[1..].iter().zip([
        "• Write hello.py",
        "• Bash python3 hello.py",
        "× Edit src/lib.rs · error",
        "✓ Subagent Check evidence",
    ]) {
        assert_eq!(Projector::compact(item, 80)[0], label);
    }
    let rows = Viewport::default().rows(&session(), log.items(), &[], 80, 24, true);
    assert!(rows.iter().any(|s| s == "[image: image/png, 12 KiB]"));
    assert!(
        rows.iter()
            .any(|s| s == "[full output captured: artifact 0123456789ab]")
    );
    assert!(rows.iter().any(|s| s == "  │ Child answer"));
    assert!(!rows.iter().any(|s| s.contains(r#""outcome""#)));
}
