use super::{activity::action_label, *};
use crate::tool_output::OutputDetail;
use ion_core::{
    ActivityGroup, ActivityResult, ActivityState, ToolActivity, ToolActivityKind,
    TranscriptActivity,
};
use ratatui::style::Color;

fn distinct_theme() -> Theme {
    let mut theme = Theme::default();
    for (role, color) in [
        (Role::Heading, Color::Rgb(1, 2, 3)),
        (Role::Secondary, Color::Rgb(4, 5, 6)),
        (Role::Error, Color::Rgb(7, 8, 9)),
        (Role::Running, Color::Rgb(10, 11, 12)),
        (Role::Added, Color::Rgb(13, 14, 15)),
        (Role::Removed, Color::Rgb(16, 17, 18)),
        (Role::Hunk, Color::Rgb(19, 20, 21)),
        (Role::Text, Color::Rgb(22, 23, 24)),
        (Role::Code, Color::Rgb(25, 26, 27)),
        (Role::Link, Color::Rgb(28, 29, 30)),
        (Role::SyntaxKeyword, Color::Rgb(31, 32, 33)),
        (Role::SyntaxString, Color::Rgb(34, 35, 36)),
    ] {
        theme.set_color(role, color);
    }
    theme
}

fn has_color(rows: &[Line<'_>], text: &str, color: Color) -> bool {
    rows.iter().any(|row| {
        row.spans.iter().any(|span| {
            span.content.contains(text) && row.style.patch(span.style).fg == Some(color)
        })
    })
}

#[test]
fn turn_terminations_are_literal_wrapped_status_not_assistant_markdown() {
    let theme = distinct_theme();
    let keys = crate::keybindings::KeyBindings::default();
    let options = RenderOptions::new(
        OutputDetail::Compact,
        &keys,
        &theme,
        ThinkingVisibility::Hidden,
        std::path::Path::new("/workspace"),
    );
    for (reason, expected) in [
        (ion_core::TurnTermination::Cancelled, "Turn 7 stopped"),
        (ion_core::TurnTermination::Interrupted, "Turn 7 interrupted"),
        (
            ion_core::TurnTermination::Failed("**provider**:\nInvalidRequest\x1b".into()),
            "Turn 7 failed · **provider**: InvalidRequest�",
        ),
    ] {
        let item = TranscriptItem::TurnTermination {
            source: ion_core::TranscriptSource { entry: 12, part: 0 },
            turn: 7,
            reason,
        };
        let rendered = layout(&item, 100, &options);
        assert_eq!(
            rendered
                .rows
                .iter()
                .map(Line::to_string)
                .collect::<Vec<_>>()
                .join(""),
            expected
        );
        let narrow = layout(&item, 12, &options);
        assert!(narrow.rows.len() > 1);
        assert!(narrow.rows.iter().all(|row| row.width() <= 12));
        assert!(
            !narrow
                .rows
                .iter()
                .any(|row| row.to_string().contains('\x1b'))
        );
        assert_eq!(narrow.rows.len(), narrow.provenance.len());
    }
}

#[test]
fn narrow_compact_edit_header_keeps_diff_counts_on_the_action_row() {
    let theme = distinct_theme();
    let keys = crate::keybindings::KeyBindings::default();
    let edit = activity(
        "edit",
        ToolActivityKind::Edit,
        "crates/ion-cli/src/terminal_client/long_module_name.rs",
        ActivityState::Completed,
        Some(
            serde_json::json!({"replacements":1,"diff":{"text":"-old\n+new\n","truncated":false,"added":3,"removed":1}}),
        ),
    );
    let items = [TranscriptItem::ActivityGroup(ActivityGroup {
        thinking: vec![],
        source: ion_core::TranscriptSource { entry: 1, part: 0 },
        turn: 1,
        open: false,
        activities: vec![edit],
    })];
    for detail in [OutputDetail::Compact, OutputDetail::Expanded] {
        let options = RenderOptions::new(
            detail,
            &keys,
            &theme,
            ThinkingVisibility::Hidden,
            std::path::Path::new("/workspace"),
        );
        let rendered = rows(&items, 42, &options);
        assert!(rendered.iter().all(|row| row.width() <= 42));
        let header = rendered[0].to_string();
        if detail == OutputDetail::Compact {
            assert!(
                header.starts_with("• Edited ") && header.ends_with("… · +3 / -1"),
                "{header}"
            );
            assert!(has_color(&rendered[..1], "+3", Color::Rgb(13, 14, 15)));
            assert!(has_color(&rendered[..1], "-1", Color::Rgb(16, 17, 18)));
        } else {
            assert!(
                rendered
                    .iter()
                    .any(|row| row.to_string().contains("long_module_name.rs")),
                "{rendered:?}"
            );
        }
    }
}

#[test]
fn compact_command_headers_fit_one_row_and_expanded_headers_keep_the_full_command() {
    let theme = distinct_theme();
    let keys = crate::keybindings::KeyBindings::default();
    let command = "python3 -B scripts/check_checkout.py --fixture checkout-界界👩‍💻 --case subtotal";
    let failed = activity(
        "exec",
        ToolActivityKind::Command,
        command,
        ActivityState::Failed,
        Some(serde_json::json!({"exit_code": 7, "stderr": "bad subtotal\n"})),
    );
    let mut running = activity(
        "exec",
        ToolActivityKind::Command,
        command,
        ActivityState::Running,
        None,
    );
    running.identity = ion_core::TranscriptActivityIdentity::Tool(ion_core::ToolOccurrence {
        assistant_entry: 17,
        ordinal: 1,
    });
    let source = ion_core::TranscriptSource { entry: 17, part: 0 };
    let group = |activities| {
        TranscriptItem::ActivityGroup(ActivityGroup {
            source,
            turn: 1,
            open: true,
            activities,
            thinking: vec![],
        })
    };
    let options = |detail| {
        RenderOptions::new(
            detail,
            &keys,
            &theme,
            ThinkingVisibility::Hidden,
            std::path::Path::new("/workspace"),
        )
    };
    let compact = options(OutputDetail::Compact);
    let expanded = options(OutputDetail::Expanded);
    let single = group(vec![running.clone()]);
    for width in 1..=95 {
        let block = layout(&single, width, &compact);
        assert_eq!(block.rows.len(), 1, "{width}: {:?}", block.rows);
        let row = &block.rows[0];
        assert!(row.width() <= width);
        assert_eq!(row.style.fg, theme.style(Role::Running).fg);
        let reading_point = block.reading_point(0);
        assert_eq!(block.locate(reading_point), Some(0));
        assert_eq!(
            layout(&single, width, &expanded).locate(reading_point),
            Some(0)
        );
    }

    let width = 70;
    let siblings = group(vec![failed, running]);
    let compact = layout(&siblings, width, &compact);
    let failure = compact.rows[1].to_string();
    assert!(failure.starts_with("├ Exited 7 python3"));
    assert!(failure.ends_with('…'));
    assert_eq!(compact.rows[1].style.fg, theme.style(Role::Error).fg);
    assert_eq!(compact.rows[2].to_string(), "│ └ stderr");
    assert_eq!(compact.rows[3].to_string(), "│   bad subtotal");
    assert!(compact.rows[4].to_string().starts_with("└ Running python3"));
    assert_eq!(compact.rows.len(), 5);

    let expanded = layout(&siblings, width, &expanded);
    assert_eq!(expanded.rows.len(), 7);
    let first = expanded.rows[1].to_string();
    let continuation = expanded.rows[2].to_string();
    assert_eq!(
        format!(
            "{}{}",
            first.strip_prefix("├ ").unwrap(),
            continuation.strip_prefix("│ ").unwrap()
        ),
        format!("Exited 7 {command}")
    );
    assert!(expanded.rows[6].to_string().starts_with("  "));
}

#[test]
fn mutation_totals_and_capture_omissions_remain_distinct_from_effect_state() {
    use serde_json::json;
    let theme = distinct_theme();
    let keys = crate::keybindings::KeyBindings::default();
    let edit = activity(
        "edit",
        ToolActivityKind::Edit,
        "file",
        ActivityState::Completed,
        Some(
            json!({"replacements":1,"diff":{"text":"--- file\n+++ file\n@@ -1 +1 @@\n-old\n","truncated":true,"added":3,"removed":1}}),
        ),
    );
    let mut write = activity(
        "write",
        ToolActivityKind::Write,
        "converted.txt",
        ActivityState::Completed,
        Some(json!({"created":false,"bytes":4,"diff_omitted":"existing file is not UTF-8"})),
    );
    write.identity = ion_core::TranscriptActivityIdentity::Tool(ion_core::ToolOccurrence {
        assistant_entry: 1,
        ordinal: 1,
    });
    for detail in [OutputDetail::Compact, OutputDetail::Expanded] {
        let options = RenderOptions::new(
            detail,
            &keys,
            &theme,
            ThinkingVisibility::Hidden,
            std::path::Path::new("/workspace"),
        );
        let mut group = ActivityGroup {
            thinking: vec![],
            source: ion_core::TranscriptSource { entry: 1, part: 0 },
            turn: 1,
            open: false,
            activities: vec![edit.clone(), write.clone()],
        };
        let rendered = rows(
            &[TranscriptItem::ActivityGroup(group.clone())],
            120,
            &options,
        );
        let text = rendered
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            text.contains("Edited file · 1 replacement · +3 / -1"),
            "{text}"
        );
        assert!(has_color(&rendered, "+3", Color::Rgb(13, 14, 15)));
        assert!(has_color(&rendered, "-1", Color::Rgb(16, 17, 18)));
        assert!(text.contains("diff capture truncated"), "{text}");
        assert!(text.contains("Wrote converted.txt · 4 B"), "{text}");
        assert!(
            text.contains("diff not captured: existing file is not UTF-8"),
            "{text}"
        );
        assert!(!text.contains("No text changes"), "{text}");
        assert_eq!(group.activities[1].state, ActivityState::Completed);
        let items = [TranscriptItem::ActivityGroup(group.clone())];
        let mut inspection = crate::transcript_detail::DetailView::new(None);
        inspection.prepare(items.iter(), &[], 0, 120);
        let raw = inspection.rows().join("\n");
        assert!(
            raw.contains("Recorded edit diff · +3 / -1 · capture truncated"),
            "{raw}"
        );
        assert!(
            raw.contains("diff_omitted") && raw.contains("existing file is not UTF-8"),
            "{raw}"
        );
        for state in [
            ActivityState::Failed,
            ActivityState::Unknown,
            ActivityState::Running,
        ] {
            for activity in &mut group.activities {
                activity.state = state;
            }
            let rendered = rows(
                &[TranscriptItem::ActivityGroup(group.clone())],
                120,
                &options,
            );
            let text = rendered
                .iter()
                .map(Line::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                !text.contains("+3 / -1") && !text.contains("diff not captured"),
                "{state:?}: {text}"
            );
        }
        // A read-like payload does not gain mutation presentation or authority.
        for activity in &mut group.activities {
            activity.state = ActivityState::Completed;
            activity.activity.kind = ToolActivityKind::Read;
        }
        let rendered = rows(&[TranscriptItem::ActivityGroup(group)], 120, &options);
        let text = rendered
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !text.contains("+3 / -1") && !text.contains("diff not captured"),
            "{text}"
        );
    }
}

#[test]
fn custom_theme_reaches_nested_markdown_without_theming_source_inspection() {
    let theme = distinct_theme();
    let keys = crate::keybindings::KeyBindings::default();
    let options = RenderOptions::new(
        OutputDetail::Compact,
        &keys,
        &theme,
        ThinkingVisibility::Visible,
        std::path::Path::new("/workspace"),
    );
    let message = TranscriptMessage {
        source: Some(ion_core::TranscriptSource { entry: 1, part: 0 }),
        turn: Some(1),
        steering: false,
        parts: vec![
            TranscriptPart::Text("body\n\n> - | Field | Value |\n>   | --- | --- |\n>   | table | `inline` [link](https://example.org) |\n>\n>   ```rust\n>   let n = \"value\";\n>   ```\n\nafter".into()),
            TranscriptPart::Thinking("thought".into()),
        ],
    };
    let items = [TranscriptItem::Assistant(message.clone())];
    // Exercise aligned and stacked table cells as well as a nested code block.
    for width in [24, 120] {
        let rendered = rows(&items, width, &options);
        assert!(rendered.iter().all(|row| row.width() <= width));
        for (text, color) in [
            ("body", Color::Rgb(22, 23, 24)),
            ("table", Color::Rgb(22, 23, 24)),
            ("inline", Color::Rgb(25, 26, 27)),
            ("link", Color::Rgb(28, 29, 30)),
            ("code · rust", Color::Rgb(4, 5, 6)),
            ("let", Color::Rgb(31, 32, 33)),
            ("value", Color::Rgb(34, 35, 36)),
            ("after", Color::Rgb(22, 23, 24)),
            ("thought", Color::Rgb(4, 5, 6)),
        ] {
            assert!(
                has_color(&rendered, text, color),
                "missing themed {text} at width {width}: {rendered:?}"
            );
        }
    }
    for user in [false, true] {
        let source = source_message_layout(&message, user, 120).rows;
        assert!(
            source
                .iter()
                .any(|row| row.to_string().contains("`inline`"))
        );
        assert!(source.iter().all(|row| row.style == Style::default()
            && row.spans.iter().all(|span| span.style == Style::default())));
    }
}

#[test]
fn custom_theme_styles_activity_and_diff_semantics_but_not_observations() {
    use serde_json::json;
    let theme = distinct_theme();
    let keys = crate::keybindings::KeyBindings::default();
    let mut parent = activity(
        "parent",
        ToolActivityKind::External,
        "composition",
        ActivityState::Running,
        None,
    );
    parent.children = vec![
        activity(
            "command",
            ToolActivityKind::Command,
            "test",
            ActivityState::Failed,
            Some(
                json!({"exit_code":7,"stdout":"OBSERVED_NATIVE","stderr":"OBSERVED_ERROR","error":"OBSERVED_TOOL_ERROR"}),
            ),
        ),
        activity(
            "read",
            ToolActivityKind::Read,
            "file",
            ActivityState::Completed,
            Some(json!({"content":"OBSERVED_READ"})),
        ),
    ];
    let items = [TranscriptItem::ActivityGroup(ActivityGroup {
        thinking: Vec::new(),
        source: ion_core::TranscriptSource { entry: 13, part: 0 },
        turn: 1,
        open: true,
        activities: vec![
            parent,
            activity(
                "r1",
                ToolActivityKind::Read,
                "one",
                ActivityState::Completed,
                Some(json!({"content":"OBSERVED_ONE","start_line":2,"next_line":3})),
            ),
            activity(
                "r2",
                ToolActivityKind::Read,
                "two",
                ActivityState::Completed,
                Some(json!({"content":"OBSERVED_TWO","has_more":true})),
            ),
            activity(
                "edit",
                ToolActivityKind::Edit,
                "file",
                ActivityState::Completed,
                Some(
                    json!({"diff":{"text":"--- old\n+++ new\n@@ hunk\n-old\n+new","truncated":true}}),
                ),
            ),
        ],
    })];
    for detail in [OutputDetail::Compact, OutputDetail::Expanded] {
        let options = RenderOptions::new(
            detail,
            &keys,
            &theme,
            ThinkingVisibility::Hidden,
            std::path::Path::new("/workspace"),
        );
        let rendered = rows(&items, 160, &options);
        for (text, color) in [
            ("• 4 actions", Color::Rgb(1, 2, 3)),
            ("composition", Color::Rgb(10, 11, 12)),
            ("Exited 7", Color::Rgb(7, 8, 9)),
        ] {
            assert!(
                has_color(&rendered, text, color),
                "missing themed {text}: {rendered:?}"
            );
        }
        for (text, color) in [
            ("stdout", Color::Rgb(4, 5, 6)),
            ("diff capture truncated", Color::Rgb(4, 5, 6)),
            ("@@ hunk", Color::Rgb(19, 20, 21)),
            ("-old", Color::Rgb(16, 17, 18)),
            ("+new", Color::Rgb(13, 14, 15)),
        ] {
            assert!(has_color(&rendered, text, color), "missing themed {text}");
        }
        for text in ["OBSERVED_NATIVE", "OBSERVED_ERROR", "OBSERVED_TOOL_ERROR"]
            .into_iter()
            .chain((detail == OutputDetail::Expanded).then_some("OBSERVED_READ"))
        {
            let row = rendered
                .iter()
                .find(|row| row.to_string().contains(text))
                .unwrap();
            assert_eq!(row.style, Style::default(), "{text}");
            assert!(
                row.spans.iter().all(|span| span.style == Style::default()),
                "{text}"
            );
        }
        if detail == OutputDetail::Compact {
            for text in [
                "read outputs folded",
                "earlier lines not recorded",
                "file continues",
            ] {
                assert!(
                    has_color(&rendered, text, Color::Rgb(4, 5, 6)),
                    "missing themed {text}"
                );
            }
        }
        let live = window_rows(&items, 160, 4, &options);
        assert!(
            live.iter()
                .any(|row| row.style.fg == Some(Color::Rgb(1, 2, 3)))
        );
        assert!(
            live.iter().any(|row| row.to_string().contains("Exited 7")
                && row.style.fg == Some(Color::Rgb(7, 8, 9)))
        );
    }
}

#[test]
fn disclosure_hints_follow_configured_or_disabled_detail_action() {
    use serde_json::json;
    let activities = vec![
        activity(
            "r1",
            ToolActivityKind::Read,
            "one",
            ActivityState::Completed,
            Some(json!({"content":"one"})),
        ),
        activity(
            "r2",
            ToolActivityKind::Read,
            "two",
            ActivityState::Completed,
            Some(json!({"content":"two"})),
        ),
        activity(
            "c",
            ToolActivityKind::Command,
            "test",
            ActivityState::Completed,
            Some(json!({"stdout":"1\n2\n3\n4\n5\n6", "stdout_truncated":true})),
        ),
        activity(
            "e",
            ToolActivityKind::Edit,
            "file",
            ActivityState::Completed,
            Some(
                json!({"diff":{"text":"--- old\n+++ new\n@@ hunk\n-1\n+2\n-3\n+4\n-5\n+6\n-7\n+8\n-9\n+10", "truncated":false}}),
            ),
        ),
    ];
    let items = [TranscriptItem::ActivityGroup(ActivityGroup {
        thinking: Vec::new(),
        source: ion_core::TranscriptSource { entry: 14, part: 0 },
        turn: 1,
        open: false,
        activities,
    })];
    for (config, immutable_scrollback, expected) in [
        (r#"{"app.tools.expand":"f8"}"#, false, "F8"),
        (r#"{"app.tools.expand":[]}"#, false, "/tools"),
        (r#"{"app.tools.expand":"f8"}"#, true, "/tools"),
    ] {
        let keys = crate::keybindings::KeyBindings::parse(config.as_bytes()).unwrap();
        let theme = Theme::default();
        let options = RenderOptions::new(
            OutputDetail::Compact,
            &keys,
            &theme,
            ThinkingVisibility::Hidden,
            std::path::Path::new("/workspace"),
        )
        .with_inspector_hint(immutable_scrollback);
        let published = rows(&items, 160, &options);
        for label in [
            "read outputs folded",
            "earlier stdout lines",
            "stdout truncated",
            "more diff",
        ] {
            let notice = published
                .iter()
                .find(|row| row.to_string().contains(label))
                .unwrap();
            assert!(notice.to_string().contains(expected), "{notice}");
        }
        let live = window_rows(&items, 160, 4, &options);
        assert!(
            live.iter()
                .any(|row| row.to_string().contains("more · /tools"))
        );
        assert!(
            published
                .iter()
                .chain(&live)
                .all(|row| !row.to_string().contains("Ctrl-O"))
        );
    }
}

#[test]
fn thinking_visibility_preserves_literal_source_and_wrapping() {
    let projection = TranscriptProjection {
        items: vec![
            TranscriptItem::Assistant(TranscriptMessage {
                source: Some(ion_core::TranscriptSource { entry: 2, part: 0 }),
                turn: Some(1),
                steering: false,
                parts: vec![TranscriptPart::Text("answer".into())],
            }),
            TranscriptItem::Assistant(TranscriptMessage {
                source: Some(ion_core::TranscriptSource { entry: 3, part: 0 }),
                turn: Some(1),
                steering: false,
                parts: vec![TranscriptPart::Thinking(
                    "**human thought**\nnext\u{1b}[2J".into(),
                )],
            }),
        ],
    };
    for width in [1, 8, 24, 80] {
        let hidden = rows(
            &projection.items,
            width,
            &RenderOptions::new(
                OutputDetail::Expanded,
                &crate::keybindings::KeyBindings::default(),
                &Theme::default(),
                ThinkingVisibility::Hidden,
                std::path::Path::new("/workspace"),
            ),
        );
        assert!(
            !hidden
                .iter()
                .any(|line| line.to_string().contains("thought"))
        );
        assert_eq!(
            window_rows(
                &projection.items,
                width,
                3,
                &RenderOptions::new(
                    OutputDetail::Compact,
                    &crate::keybindings::KeyBindings::default(),
                    &Theme::default(),
                    ThinkingVisibility::Hidden,
                    std::path::Path::new("/workspace")
                )
            ),
            window_rows(
                &projection.items[..1],
                width,
                3,
                &RenderOptions::new(
                    OutputDetail::Compact,
                    &crate::keybindings::KeyBindings::default(),
                    &Theme::default(),
                    ThinkingVisibility::Hidden,
                    std::path::Path::new("/workspace")
                )
            )
        );
        let visible = rows(
            &projection.items,
            width,
            &RenderOptions::new(
                OutputDetail::Compact,
                &crate::keybindings::KeyBindings::default(),
                &Theme::default(),
                ThinkingVisibility::Visible,
                std::path::Path::new("/workspace"),
            ),
        );
        assert!(
            visible
                .iter()
                .all(|line| line.width() <= width && !line.to_string().contains('\u{1b}'))
        );
    }
    let shown = rows(
        &projection.items,
        80,
        &RenderOptions::new(
            OutputDetail::Compact,
            &crate::keybindings::KeyBindings::default(),
            &Theme::default(),
            ThinkingVisibility::Visible,
            std::path::Path::new("/workspace"),
        ),
    );
    assert!(shown.iter().any(|line| {
        line.to_string() == "  **human thought**"
            && line
                .spans
                .iter()
                .filter(|span| !span.content.trim().is_empty())
                .all(|span| !span.style.add_modifier.contains(Modifier::DIM))
    }));
    assert!(
        shown
            .iter()
            .any(|line| line.to_string().contains("next�[2J"))
    );
    let long = TranscriptProjection {
        items: vec![TranscriptItem::Assistant(TranscriptMessage {
            source: Some(ion_core::TranscriptSource { entry: 4, part: 0 }),
            turn: Some(1),
            steering: false,
            parts: vec![TranscriptPart::Thinking("long thought\n".repeat(20))],
        })],
    };
    let preview = window_rows(
        &long.items,
        80,
        3,
        &RenderOptions::new(
            OutputDetail::Compact,
            &crate::keybindings::KeyBindings::default(),
            &Theme::default(),
            ThinkingVisibility::Visible,
            std::path::Path::new("/workspace"),
        ),
    );
    assert_eq!(preview.len(), 3);
    assert!(
        preview
            .iter()
            .any(|line| line.to_string().starts_with("Thinking · … "))
    );
    let TranscriptItem::Assistant(message) = &projection.items[1] else {
        panic!()
    };
    let source = source_message_layout(message, false, 80).rows;
    assert!(
        source
            .iter()
            .any(|line| line.to_string().contains("**human thought**"))
    );
}

#[test]
fn interleaved_thinking_is_transparent_when_hidden_and_breaks_visible_folds() {
    let mut group = ActivityGroup {
        source: ion_core::TranscriptSource { entry: 2, part: 0 },
        turn: 1,
        open: false,
        activities: vec![
            activity(
                "first",
                ToolActivityKind::Read,
                "first.txt",
                ActivityState::Completed,
                None,
            ),
            activity(
                "second",
                ToolActivityKind::Read,
                "second.txt",
                ActivityState::Completed,
                None,
            ),
        ],
        thinking: Vec::new(),
    };
    let keys = crate::keybindings::KeyBindings::default();
    let theme = Theme::default();
    let hidden = RenderOptions::new(
        OutputDetail::Compact,
        &keys,
        &theme,
        ThinkingVisibility::Hidden,
        std::path::Path::new("/workspace"),
    );
    let shown = RenderOptions::new(
        OutputDetail::Compact,
        &keys,
        &theme,
        ThinkingVisibility::Visible,
        std::path::Path::new("/workspace"),
    );
    let baseline = layout(&TranscriptItem::ActivityGroup(group.clone()), 80, &hidden).rows;
    group.thinking = vec![
        ion_core::GroupThinking {
            source: ion_core::TranscriptSource { entry: 4, part: 0 },
            before: 1,
            text: "**BETWEEN**\nsecond line".into(),
        },
        ion_core::GroupThinking {
            source: ion_core::TranscriptSource { entry: 6, part: 0 },
            before: 2,
            text: "TRAILING\nlast line".into(),
        },
    ];
    let item = TranscriptItem::ActivityGroup(group);
    assert_eq!(layout(&item, 80, &hidden).rows, baseline);
    for width in [18, 80] {
        let block = layout(&item, width, &shown);
        assert!(block.rows.iter().all(|row| row.width() <= width));
        assert_eq!(
            block
                .activities
                .iter()
                .map(|row| row.source.clone())
                .collect::<Vec<_>>(),
            [0..1, 1..2]
        );
        let text = block
            .rows
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        let positions = [
            "first.txt",
            "**BETWEEN**",
            "second.txt",
            "TRAILING",
            "last line",
        ]
        .map(|needle| text.find(needle).unwrap());
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]), "{text}");
        assert!(block.provenance.iter().flatten().any(|(root, origin)| *root
            == ContentRoot::Thinking(ion_core::TranscriptSource { entry: 4, part: 0 })
            && matches!(origin, Origin::Raw(_))));
    }
}

fn plain_rows(projection: &TranscriptProjection, width: usize) -> Vec<String> {
    super::rows(
        &projection.items,
        width,
        &RenderOptions::new(
            OutputDetail::Compact,
            &crate::keybindings::KeyBindings::default(),
            &Theme::default(),
            ThinkingVisibility::Hidden,
            std::path::Path::new("/workspace"),
        ),
    )
    .iter()
    .map(ToString::to_string)
    .collect()
}
fn plain_window_rows(
    projection: &TranscriptProjection,
    width: usize,
    budget: usize,
) -> Vec<String> {
    super::window_rows(
        &projection.items,
        width,
        budget,
        &RenderOptions::new(
            OutputDetail::Compact,
            &crate::keybindings::KeyBindings::default(),
            &Theme::default(),
            ThinkingVisibility::Hidden,
            std::path::Path::new("/workspace"),
        ),
    )
    .iter()
    .map(ToString::to_string)
    .collect()
}

#[test]
fn output_modes_disclose_ranges_streams_and_uncoalesced_observations() {
    let mut read = activity(
        "r1",
        ToolActivityKind::Read,
        "data.txt",
        ActivityState::Completed,
        Some(
            serde_json::json!({"content":"**literal**\nsecond\nthird\nFOURTH_READ", "start_line":64, "next_line":68, "file_bytes":256, "has_more":true}),
        ),
    );
    read.result.as_mut().unwrap().projection =
        Some(ion_core::ToolResultProjection::RequestLimitExceeded);
    let mut second = activity(
        "r2",
        ToolActivityKind::Read,
        "/workspace/other.txt",
        ActivityState::Completed,
        Some(
            serde_json::json!({"content":"SECOND_READ", "start_line":4, "next_line":5, "file_bytes":15, "has_more":false}),
        ),
    );
    second.result.as_mut().unwrap().artifacts =
        vec![crate::tool_output::tests::artifact("read_capture", true)];
    let mut command = activity(
        "c",
        ToolActivityKind::Command,
        "test",
        ActivityState::Failed,
        Some(
            serde_json::json!({"exit_code":7, "stdout":"FIRST_STDOUT\ntwo\nthree\nLAST_STDOUT", "stderr":"diagnostic\u{1b}[2J", "stdout_truncated":true, "stdout_artifact":0}),
        ),
    );
    command.result.as_mut().unwrap().artifacts =
        vec![crate::tool_output::tests::artifact("stdout", true)];
    let single = TranscriptProjection {
        items: vec![TranscriptItem::ActivityGroup(ActivityGroup {
            thinking: Vec::new(),
            source: ion_core::TranscriptSource { entry: 15, part: 0 },
            turn: 1,
            open: false,
            activities: vec![read.clone(), command.clone()],
        })],
    };
    let compact_rows = rows(
        &single.items,
        120,
        &RenderOptions::new(
            OutputDetail::Compact,
            &crate::keybindings::KeyBindings::default(),
            &Theme::default(),
            ThinkingVisibility::Hidden,
            std::path::Path::new("/workspace"),
        ),
    );
    // Ranges, omission notices and retained metadata are essential evidence,
    // not decoration whose legibility may depend on terminal faint support.
    assert!(compact_rows.iter().all(|row| {
        !row.style.add_modifier.contains(Modifier::DIM)
            && row
                .spans
                .iter()
                .all(|span| !span.style.add_modifier.contains(Modifier::DIM))
    }));
    let compact = compact_rows
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !compact.contains("**literal**") && !compact.contains("FOURTH_READ"),
        "{compact}"
    );
    assert!(compact.contains("file continues"));
    assert!(compact.contains("lines 64–67") && compact.contains("earlier lines not recorded"));
    assert!(compact.contains("LAST_STDOUT") && !compact.contains("FIRST_STDOUT"));
    assert!(
        compact.contains("stderr")
            && compact.contains("diagnostic�[2J")
            && !compact.contains('\u{1b}')
    );
    assert!(compact.contains("1 earlier stdout lines"));
    assert!(compact.contains("not shared with model") && compact.contains("Exited 7"));
    assert!(
        compact.contains("Artifact 0 · stdout · 1234 bytes")
            && compact.contains("stdout truncated")
    );
    let grouped = TranscriptProjection {
        items: vec![TranscriptItem::ActivityGroup(ActivityGroup {
            thinking: Vec::new(),
            source: ion_core::TranscriptSource { entry: 16, part: 0 },
            turn: 1,
            open: false,
            activities: vec![
                read,
                second,
                activity(
                    "r3",
                    ToolActivityKind::Read,
                    "third.txt",
                    ActivityState::Completed,
                    Some(serde_json::json!({"content":"THIRD_READ"})),
                ),
                command,
            ],
        })],
    };
    let folded = rows(
        &grouped.items,
        120,
        &RenderOptions::new(
            OutputDetail::Compact,
            &crate::keybindings::KeyBindings::default(),
            &Theme::default(),
            ThinkingVisibility::Hidden,
            std::path::Path::new("/workspace"),
        ),
    )
    .iter()
    .map(ToString::to_string)
    .collect::<Vec<_>>()
    .join("\n");
    assert!(!folded.contains("SECOND_READ") && !folded.contains("/workspace/"));
    assert!(folded.contains("2 read outputs folded"));
    assert!(folded.contains("Artifact 0 · read_capture · 1234 bytes"));
    assert!(
        folded.contains("other.txt: lines 4–4") && folded.contains("earlier lines not recorded")
    );
    for width in [1, 8, 24, 120] {
        let expanded = rows(
            &grouped.items,
            width,
            &RenderOptions::new(
                OutputDetail::Expanded,
                &crate::keybindings::KeyBindings::default(),
                &Theme::default(),
                ThinkingVisibility::Hidden,
                std::path::Path::new("/workspace"),
            ),
        );
        assert!(expanded.iter().all(|row| row.width() <= width));
        assert!(
            expanded
                .iter()
                .all(|row| !row.to_string().contains('\u{1b}'))
        );
    }
    let expanded = rows(
        &grouped.items,
        120,
        &RenderOptions::new(
            OutputDetail::Expanded,
            &crate::keybindings::KeyBindings::default(),
            &Theme::default(),
            ThinkingVisibility::Hidden,
            std::path::Path::new("/workspace"),
        ),
    )
    .iter()
    .map(ToString::to_string)
    .collect::<Vec<_>>()
    .join("\n");
    for text in [
        "FOURTH_READ",
        "SECOND_READ",
        "FIRST_STDOUT",
        "**literal**",
        "not shared with model",
        "stdout truncated",
        "Session artifact 0 · read_capture · 1234 bytes · complete",
    ] {
        assert!(expanded.contains(text), "{expanded}");
    }
    assert!(!expanded.contains("earlier stdout lines"));
}

#[test]
fn activity_styles_follow_typed_state_and_wrapping_keeps_the_tree() {
    let subject = "deep/project/with/a/long/path/界界/important.rs";
    let projection = TranscriptProjection {
        items: vec![TranscriptItem::ActivityGroup(ActivityGroup {
            thinking: Vec::new(),
            source: ion_core::TranscriptSource { entry: 17, part: 0 },
            turn: 1,
            open: true,
            activities: vec![
                activity(
                    "read",
                    ToolActivityKind::Read,
                    subject,
                    ActivityState::Running,
                    None,
                ),
                activity(
                    "edit",
                    ToolActivityKind::Edit,
                    "failed.rs",
                    ActivityState::Failed,
                    None,
                ),
            ],
        })],
    };
    let rows = super::rows(
        &projection.items,
        24,
        &RenderOptions::new(
            OutputDetail::Compact,
            &crate::keybindings::KeyBindings::default(),
            &Theme::default(),
            ThinkingVisibility::Hidden,
            std::path::Path::new("/workspace"),
        ),
    );
    let read = rows
        .iter()
        .position(|row| row.to_string().starts_with("├ Reading"))
        .unwrap();
    let failed = rows
        .iter()
        .position(|row| row.to_string().starts_with("└ Edit failed"))
        .unwrap();
    assert!(failed > read + 1);
    assert_eq!(
        rows[read].style.fg,
        Theme::default().style(Role::Running).fg
    );
    assert_eq!(
        rows[failed].style.fg,
        Theme::default().style(Role::Error).fg
    );
    let wrapped = rows[read..failed]
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    assert!(wrapped[1..].iter().all(|row| row.starts_with("│ ")));
    let retained = wrapped
        .iter()
        .map(|row| row.chars().skip(2).collect::<String>())
        .collect::<String>();
    assert!(retained.contains(subject));
    assert!(rows.iter().all(|row| row.width() <= 24));
    let live = super::window_rows(
        &projection.items,
        24,
        6,
        &RenderOptions::new(
            OutputDetail::Compact,
            &crate::keybindings::KeyBindings::default(),
            &Theme::default(),
            ThinkingVisibility::Hidden,
            std::path::Path::new("/workspace"),
        ),
    );
    assert!(
        live.iter()
            .any(|row| row.style.fg == Theme::default().style(Role::Error).fg)
    );
    assert!(
        live.iter()
            .any(|row| row.style.fg == Theme::default().style(Role::Running).fg)
    );
}

#[test]
fn clipped_markdown_retains_inline_style_and_code_indentation() {
    for (source, width) in [
        ("**abcdefghijklmnoabcdefghijklmnopqrstuv**", 8),
        ("```\n  first\n  second\n  third\n  fourth\n```", 12),
    ] {
        let projection = TranscriptProjection {
            items: vec![TranscriptItem::Assistant(TranscriptMessage {
                source: Some(ion_core::TranscriptSource { entry: 5, part: 0 }),
                turn: Some(1),
                steering: false,
                parts: vec![TranscriptPart::Text(source.into())],
            })],
        };
        for narrow in 1..=width {
            assert!(
                super::window_rows(
                    &projection.items,
                    narrow,
                    3,
                    &RenderOptions::new(
                        OutputDetail::Compact,
                        &crate::keybindings::KeyBindings::default(),
                        &Theme::default(),
                        ThinkingVisibility::Hidden,
                        std::path::Path::new("/workspace")
                    )
                )
                .iter()
                .all(|row| row.width() <= narrow)
            );
        }
        let rows = super::window_rows(
            &projection.items,
            width,
            3,
            &RenderOptions::new(
                OutputDetail::Compact,
                &crate::keybindings::KeyBindings::default(),
                &Theme::default(),
                ThinkingVisibility::Hidden,
                std::path::Path::new("/workspace"),
            ),
        );
        let first = &rows[1];
        if source.starts_with("**") {
            assert!(
                first
                    .spans
                    .iter()
                    .any(|span| span.style.add_modifier.contains(Modifier::BOLD)),
                "{first:?}"
            );
        } else {
            assert!(first.to_string().starts_with("…     "), "{first:?}");
            assert!(
                first
                    .spans
                    .iter()
                    .any(|span| span.style.fg == Theme::default().style(Role::Code).fg),
                "{first:?}"
            );
        }
    }
}

#[test]
fn markdown_is_assistant_presentation_not_user_or_inspection_source() {
    let source = "# Heading\n\n**bold** [site](https://example.org)\n\n| Key | Value |\n| --- | --- |\n| state | verified |";
    let message = TranscriptMessage {
        source: Some(ion_core::TranscriptSource { entry: 6, part: 0 }),
        turn: Some(1),
        steering: false,
        parts: vec![TranscriptPart::Text(source.into())],
    };
    let mut formatted = Vec::new();
    render_message(
        &mut formatted,
        &message,
        false,
        80,
        &RenderOptions::new(
            OutputDetail::Compact,
            &crate::keybindings::KeyBindings::default(),
            &Theme::default(),
            ThinkingVisibility::Hidden,
            std::path::Path::new("/workspace"),
        ),
    );
    let formatted = formatted
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(formatted.contains("Heading\n\nbold site (https://example.org)"));
    assert!(!formatted.contains("**"));
    assert!(formatted.contains("state │ verified"));
    assert!(!formatted.contains("| --- |"));
    let raw = source_message_layout(&message, false, 80).rows;
    assert_eq!(
        raw.iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
        source
    );
    let mut user = Vec::new();
    render_message(
        &mut user,
        &message,
        true,
        80,
        &RenderOptions::new(
            OutputDetail::Compact,
            &crate::keybindings::KeyBindings::default(),
            &Theme::default(),
            ThinkingVisibility::Hidden,
            std::path::Path::new("/workspace"),
        ),
    );
    let user = user
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(user.starts_with("┃ # Heading"));
    assert!(user.contains("**bold** [site](https://example.org)"));
    assert!(matches!(&message.parts[0], TranscriptPart::Text(text) if text == source));
}

#[test]
fn nested_wrapping_keeps_sibling_rails_for_actions_and_details() {
    let mut parent = activity(
        "parent",
        ToolActivityKind::External,
        "composition",
        ActivityState::Running,
        None,
    );
    parent.children = vec![
        activity(
            "first",
            ToolActivityKind::Command,
            "a long first child command that wraps across several rows",
            ActivityState::Completed,
            Some(
                serde_json::json!({"stdout":"a long first child output that wraps across several rows"}),
            ),
        ),
        activity(
            "second",
            ToolActivityKind::Edit,
            "second.rs",
            ActivityState::Completed,
            None,
        ),
    ];
    let projection = TranscriptProjection {
        items: vec![TranscriptItem::ActivityGroup(ActivityGroup {
            thinking: Vec::new(),
            source: ion_core::TranscriptSource { entry: 18, part: 0 },
            turn: 1,
            open: true,
            activities: vec![parent],
        })],
    };
    let rows = plain_rows(&projection, 24);
    let first = rows
        .iter()
        .position(|row| row.starts_with("  ├ Ran"))
        .unwrap();
    let last = rows
        .iter()
        .position(|row| row.starts_with("  └ Edited"))
        .unwrap();
    assert!(last > first + 2);
    assert!(
        rows[first + 1..last]
            .iter()
            .all(|row| row.starts_with("  │ ")),
        "{rows:?}"
    );
    assert!(
        rows[first + 1..last]
            .iter()
            .any(|row| row.starts_with("  │ └ "))
    );
    assert!(
        rows.iter()
            .all(|row| unicode_width::UnicodeWidthStr::width(row.as_str()) <= 24)
    );
}

#[test]
fn shell_preview_shows_observed_output_outcome_and_context_choice() {
    let projection = TranscriptProjection {
        items: vec![TranscriptItem::UserShell(ion_core::UserShellActivity {
            source: ion_core::TranscriptSource { entry: 28, part: 0 },
            command: "run-check".into(),
            outcome: Some(ion_core::UserShellOutcome::Observed {
                output: ion_core::ToolOutput {
                    value: serde_json::json!({
                        "stdout": "first\nsecond\nthird\nfourth\nOBSERVED_OUTPUT\n",
                        "stderr": "\u{1b}[2JOBSERVED_FAILURE\n",
                        "exit_code": 7,
                        "stdout_truncated": true,
                        "stdout_artifact": 0
                    }),
                    images: Vec::new(),
                    artifacts: vec![crate::tool_output::tests::artifact(
                        "stdout\u{1b}[2J",
                        false,
                    )],
                    is_error: true,
                },
            }),
            exclude_from_context: true,
        })],
    };
    let rendered = plain_rows(&projection, 120).join("\n");
    assert!(rendered.contains("OBSERVED_OUTPUT"), "{rendered}");
    assert!(rendered.contains("OBSERVED_FAILURE"));
    assert!(rendered.contains("exit 7"));
    assert!(rendered.contains("not shared with model"));
    assert!(rendered.contains("stdout truncated"));
    assert!(rendered.contains("Artifact 0 · stdout�[2J · 1234 bytes · incomplete"));
    assert!(!rendered.contains("temporary"));
    assert!(rendered.contains("earlier stdout lines"));
    assert!(!rendered.contains("\u{1b}"));
    let archive = rows(
        &projection.items,
        120,
        &RenderOptions::new(
            OutputDetail::Compact,
            &crate::keybindings::KeyBindings::default(),
            &Theme::default(),
            ThinkingVisibility::Hidden,
            std::path::Path::new("/workspace"),
        )
        .with_inspector_hint(true),
    );
    assert!(
        archive
            .iter()
            .any(|row| row.to_string().contains("earlier stdout lines · /tool all"))
    );
}

fn activity(
    id: &str,
    kind: ToolActivityKind,
    subject: &str,
    state: ActivityState,
    result: Option<serde_json::Value>,
) -> TranscriptActivity {
    TranscriptActivity {
        identity: ion_core::TranscriptActivityIdentity::Tool(ion_core::ToolOccurrence {
            assistant_entry: 1,
            ordinal: 0,
        }),
        call_id: id.into(),
        name: id.into(),
        activity: ToolActivity {
            kind,
            subject: Some(subject.into()),
        },
        arguments: serde_json::Value::Null,
        children: Vec::new(),
        child_progress: None,
        state,
        result: result.map(|value| ActivityResult {
            projection: Some(ion_core::ToolResultProjection::Observed),
            value,
            image_mime_types: Vec::new(),
            artifacts: Vec::new(),
            is_error: state != ActivityState::Completed,
        }),
    }
}

#[test]
fn recorded_discovery_and_external_output_is_visible_including_nested_calls() {
    use serde_json::json;
    let cases = [
        (
            ToolActivityKind::List,
            json!({"entries":[
            {"name":"FIRST_ENTRY", "type":"file"}, {"name":"SECOND_ENTRY", "type":"directory"},
            {"name":"THIRD_ENTRY", "type":"symlink"}, {"name":"LAST_ENTRY", "type":"file"}
        ], "exhaustive":false, "omissions":["PARTIAL_OBSERVATION"]}),
            "FIRST_ENTRY",
            "LAST_ENTRY",
        ),
        (
            ToolActivityKind::Search,
            json!({"files":["FIRST_FILE", "SECOND_FILE", "THIRD_FILE", "LAST_FILE"],
            "exhaustive":false, "omissions":["PARTIAL_OBSERVATION"]}),
            "FIRST_FILE",
            "LAST_FILE",
        ),
        (
            ToolActivityKind::Search,
            json!({"matches":[
            {"path":"src/a.rs", "line":7, "text":"FIRST_MATCH", "truncated":false, "context":[
                {"line":6, "text":"BEFORE_MATCH", "truncated":false},
                {"line":8, "text":"AFTER_MATCH", "truncated":false}
            ]},
            {"path":"src/b.rs", "line":8, "text":"SECOND_MATCH", "truncated":false},
            {"path":"src/c.rs", "line":9, "text":"THIRD_MATCH", "truncated":false},
            {"path":"src/d.rs", "line":10, "text":"LAST_MATCH", "truncated":true}
        ], "exhaustive":false, "omissions":["PARTIAL_OBSERVATION"]}),
            "FIRST_MATCH",
            "LAST_MATCH",
        ),
        (
            ToolActivityKind::External,
            json!({"content":"FIRST_EXTERNAL\nSECOND_EXTERNAL\nTHIRD_EXTERNAL\nLAST_EXTERNAL",
            "conversion_notices":["PARTIAL_OBSERVATION"]}),
            "FIRST_EXTERNAL",
            "LAST_EXTERNAL",
        ),
        (
            ToolActivityKind::Read,
            json!({"error":{"kind":"network", "message":"FIRST_REMOTE_ERROR\nPARTIAL_OBSERVATION\nTHIRD_ERROR\nLAST_REMOTE_ERROR"}}),
            "FIRST_REMOTE_ERROR",
            "LAST_REMOTE_ERROR",
        ),
    ];
    let keys = crate::keybindings::KeyBindings::default();
    let theme = Theme::default();
    for (kind, value, first, last) in cases {
        for nested in [false, true] {
            let mut observed = activity(
                "observed",
                kind,
                "query",
                if value.get("error").is_some() {
                    ActivityState::Failed
                } else {
                    ActivityState::Completed
                },
                Some(value.clone()),
            );
            observed.result.as_mut().unwrap().projection =
                Some(ion_core::ToolResultProjection::RequestLimitExceeded);
            let root = if nested {
                observed.identity = ion_core::TranscriptActivityIdentity::Child {
                    parent: ion_core::ToolOccurrence {
                        assistant_entry: 1,
                        ordinal: 0,
                    },
                    child: 0,
                };
                let mut parent = activity(
                    "code",
                    ToolActivityKind::External,
                    "script",
                    ActivityState::Completed,
                    Some(json!({"output":[]})),
                );
                parent.children.push(observed);
                parent
            } else {
                observed
            };
            let items = [TranscriptItem::ActivityGroup(ActivityGroup {
                thinking: Vec::new(),
                source: ion_core::TranscriptSource { entry: 1, part: 0 },
                turn: 1,
                open: false,
                activities: vec![root],
            })];
            for mode in [OutputDetail::Compact, OutputDetail::Expanded] {
                let rendered = rows(
                    &items,
                    120,
                    &RenderOptions::new(
                        mode,
                        &keys,
                        &theme,
                        ThinkingVisibility::Hidden,
                        std::path::Path::new("/workspace"),
                    ),
                )
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n");
                let discovery = matches!(kind, ToolActivityKind::List | ToolActivityKind::Search);
                let show_first = !discovery || mode == OutputDetail::Expanded;
                assert_eq!(
                    rendered.contains(first),
                    show_first,
                    "{kind:?}, nested={nested}, {mode:?}: {rendered}"
                );
                if first == "FIRST_MATCH" && show_first {
                    let before = rendered.find("src/a.rs-6- BEFORE_MATCH").unwrap();
                    let matched = rendered.find("src/a.rs:7: FIRST_MATCH").unwrap();
                    let after = rendered.find("src/a.rs-8- AFTER_MATCH").unwrap();
                    assert!(before < matched && matched < after, "{rendered}");
                }
                if discovery && mode == OutputDetail::Compact {
                    assert!(
                        ["4 entries", "4 files", "4 matches"]
                            .iter()
                            .any(|count| rendered.contains(count)),
                        "{rendered}"
                    );
                }
                assert_eq!(
                    rendered.contains(last),
                    mode == OutputDetail::Expanded,
                    "{rendered}"
                );
                assert!(rendered.contains("PARTIAL_OBSERVATION"), "{rendered}");
                assert!(rendered.contains("not shared with model"), "{rendered}");
                assert_eq!(
                    rendered.matches(first).count(),
                    usize::from(show_first),
                    "{rendered}"
                );
            }
        }
    }
}

#[test]
fn folded_discovery_keeps_capture_limitations_outside_the_body_preview() {
    use serde_json::json;
    let value = json!({"matches":[{"path":"src/a.rs", "line":7, "text":"FOLDED_MATCH", "truncated":true}],
        "exhaustive":false, "omissions":["LIMITED_SCAN"],
        "diagnostics":[{"path":"unreadable", "error":"PERMISSION_DENIED"}]});
    let mut second = activity(
        "same",
        ToolActivityKind::Search,
        "second",
        ActivityState::Completed,
        Some(value.clone()),
    );
    second.identity = ion_core::TranscriptActivityIdentity::Tool(ion_core::ToolOccurrence {
        assistant_entry: 1,
        ordinal: 1,
    });
    let projection = TranscriptProjection {
        items: vec![TranscriptItem::ActivityGroup(ActivityGroup {
            thinking: Vec::new(),
            source: ion_core::TranscriptSource { entry: 1, part: 0 },
            turn: 1,
            open: false,
            activities: vec![
                activity(
                    "same",
                    ToolActivityKind::Search,
                    "first",
                    ActivityState::Completed,
                    Some(value),
                ),
                second,
            ],
        })],
    };
    let rendered = plain_rows(&projection, 120).join("\n");
    assert!(rendered.contains("2 search outputs folded"), "{rendered}");
    assert!(!rendered.contains("FOLDED_MATCH"), "{rendered}");
    for text in [
        "LIMITED_SCAN",
        "PERMISSION_DENIED",
        "incomplete observation",
        "recorded search text is truncated",
    ] {
        assert_eq!(rendered.matches(text).count(), 2, "{rendered}");
    }
}

#[test]
fn external_structured_values_and_capture_notices_are_literal_and_width_safe() {
    use serde_json::json;
    let value = json!({"content":"**literal** first\nsecond\nthird\nLAST_TEXT",
        "structured_content":{"a":"first", "b":false, "c":0, "d":[], "e":{},
            "f":{"unsafe\u{1b}]52;c;KEY\u{7}":["LAST_STRUCTURED\t café 👩‍💻\u{1b}[2J", "LAST_STRUCTURED"]}},
        "conversion_notices":["CONVERSION_OMISSION\u{1b}[2J"], "truncated":true,
        "full_output_error":"CAPTURE_FAILURE",
        "output_schema_validation":{"notice":"SCHEMA_NOT_ESTABLISHED"}});
    let items = [TranscriptItem::ActivityGroup(ActivityGroup {
        thinking: Vec::new(),
        source: ion_core::TranscriptSource { entry: 1, part: 0 },
        turn: 1,
        open: false,
        activities: vec![activity(
            "mcp",
            ToolActivityKind::External,
            "remote",
            ActivityState::Completed,
            Some(value),
        )],
    })];
    let keys = crate::keybindings::KeyBindings::default();
    let theme = Theme::default();
    for mode in [OutputDetail::Compact, OutputDetail::Expanded] {
        for width in [1, 8, 24, 120] {
            let output = rows(
                &items,
                width,
                &RenderOptions::new(
                    mode,
                    &keys,
                    &theme,
                    ThinkingVisibility::Hidden,
                    std::path::Path::new("/workspace"),
                ),
            );
            assert!(output.iter().all(|row| row.width() <= width));
            let rendered = output
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            assert!(!rendered.contains(['\u{1b}', '\u{7}', '\r']), "{rendered}");
            if width == 120 {
                for text in [
                    "**literal**",
                    "CONVERSION_OMISSION",
                    "recorded output truncated",
                    "CAPTURE_FAILURE",
                    "SCHEMA_NOT_ESTABLISHED",
                ] {
                    assert!(rendered.contains(text), "{rendered}");
                }
                assert_eq!(
                    rendered.contains("LAST_TEXT"),
                    mode == OutputDetail::Expanded,
                    "{rendered}"
                );
                assert_eq!(
                    rendered.contains("LAST_STRUCTURED"),
                    mode == OutputDetail::Expanded,
                    "{rendered}"
                );
                if mode == OutputDetail::Expanded {
                    for text in ["b: false", "c: 0", "d: []", "e: {}"] {
                        assert!(rendered.contains(text), "{rendered}");
                    }
                }
            }
        }
    }
    let omitted = [TranscriptItem::ActivityGroup(ActivityGroup {
        thinking: Vec::new(),
        source: ion_core::TranscriptSource { entry: 1, part: 0 },
        turn: 1,
        open: false,
        activities: vec![activity(
            "mcp_omitted",
            ToolActivityKind::External,
            "remote",
            ActivityState::Completed,
            Some(
                json!({"content":"RETAINED_PREVIEW", "structured_content":null, "structured_content_omitted":true,
                "truncated":true, "raw_result_error":"RAW_CAPTURE_FAILURE"}),
            ),
        )],
    })];
    for mode in [OutputDetail::Compact, OutputDetail::Expanded] {
        let rendered = rows(
            &omitted,
            120,
            &RenderOptions::new(
                mode,
                &keys,
                &theme,
                ThinkingVisibility::Hidden,
                std::path::Path::new("/workspace"),
            ),
        )
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
        for text in [
            "RETAINED_PREVIEW",
            "structured content omitted",
            "RAW_CAPTURE_FAILURE",
        ] {
            assert!(rendered.contains(text), "{rendered}");
        }
    }
    let empty = [TranscriptItem::ActivityGroup(ActivityGroup {
        thinking: Vec::new(),
        source: ion_core::TranscriptSource { entry: 1, part: 0 },
        turn: 1,
        open: false,
        activities: vec![activity(
            "empty",
            ToolActivityKind::List,
            "root",
            ActivityState::Completed,
            Some(json!({"entries":[], "exhaustive":false, "omissions":["EMPTY_PARTIAL_SCAN"]})),
        )],
    })];
    let rendered = rows(
        &empty,
        120,
        &RenderOptions::new(
            OutputDetail::Compact,
            &keys,
            &theme,
            ThinkingVisibility::Hidden,
            std::path::Path::new("/workspace"),
        ),
    )
    .iter()
    .map(ToString::to_string)
    .collect::<Vec<_>>()
    .join("\n");
    assert!(
        rendered.contains("Listed root · 0 entries")
            && rendered.contains("EMPTY_PARTIAL_SCAN")
            && rendered.contains("not proof of absence"),
        "{rendered}"
    );
}

#[test]
fn grouped_tools_are_hierarchical_and_mutations_are_visually_distinct() {
    let projection = TranscriptProjection {
        items: vec![TranscriptItem::ActivityGroup(ActivityGroup {
            thinking: Vec::new(),
            source: ion_core::TranscriptSource { entry: 19, part: 0 },
            turn: 1,
            open: false,
            activities: vec![
                activity(
                    "r1",
                    ToolActivityKind::Read,
                    "src/a.rs",
                    ActivityState::Completed,
                    None,
                ),
                activity(
                    "r2",
                    ToolActivityKind::Read,
                    "src/b.rs",
                    ActivityState::Completed,
                    None,
                ),
                activity(
                    "r3",
                    ToolActivityKind::Read,
                    "src/c.rs",
                    ActivityState::Completed,
                    None,
                ),
                activity(
                    "e1",
                    ToolActivityKind::Edit,
                    "src/parser.rs",
                    ActivityState::Completed,
                    Some(serde_json::json!({"replacements":2})),
                ),
                activity(
                    "x1",
                    ToolActivityKind::Command,
                    "cargo test",
                    ActivityState::Completed,
                    Some(
                        serde_json::json!({"stdout":"running 148 tests\nunit tests passed\nintegration tests passed\ntest result: ok. 148 passed","stderr":""}),
                    ),
                ),
            ],
        })],
    };
    let rendered = plain_rows(&projection, 100).join("\n");
    for count in ["• 5 actions", "3 read", "1 edit", "1 command"] {
        assert!(rendered.contains(count));
    }
    assert!(rendered.contains("├ Read src/a.rs, src/b.rs, src/c.rs"));
    assert!(rendered.contains("├ Edited src/parser.rs · 2 replacements"));
    assert!(rendered.contains("└ Ran cargo test"));
    assert!(rendered.contains("  └ stdout"));
    assert!(rendered.contains("running 148 tests"));
    assert!(rendered.contains("test result: ok. 148 passed"));
    let expanded = rows(
        &projection.items,
        100,
        &RenderOptions::new(
            OutputDetail::Expanded,
            &crate::keybindings::KeyBindings::default(),
            &Theme::default(),
            ThinkingVisibility::Hidden,
            std::path::Path::new("/workspace"),
        ),
    );
    assert!(
        expanded
            .iter()
            .any(|row| row.to_string().contains("test result: ok. 148 passed"))
    );
    assert_eq!(rendered.matches("Read src/").count(), 1);
}

#[test]
fn withheld_result_notice_survives_long_subject_without_overflow() {
    for projection in [
        ion_core::ToolResultProjection::RequestLimitExceeded,
        ion_core::ToolResultProjection::ImagesUnsupported,
    ] {
        let mut read = activity(
            "x",
            ToolActivityKind::Read,
            &"long/path/".repeat(30),
            ActivityState::Completed,
            Some(serde_json::json!({"path":"observed"})),
        );
        read.result.as_mut().unwrap().projection = Some(projection);
        let history = TranscriptProjection {
            items: vec![TranscriptItem::ActivityGroup(ActivityGroup {
                thinking: Vec::new(),
                source: ion_core::TranscriptSource { entry: 20, part: 0 },
                turn: 1,
                open: false,
                activities: vec![read],
            })],
        };
        for rendered in [
            plain_rows(&history, 80),
            plain_window_rows(&history, 80, 16),
        ] {
            let rendered = rendered.join("\n");
            assert!(rendered.contains("not shared with model"), "{rendered}");
            assert!(rendered.contains("Read"), "{rendered}");
            assert!(!rendered.contains("Read failed"), "{rendered}");
        }
    }
}

#[test]
fn command_exit_metadata_does_not_override_core_activity_state() {
    for (kind, state, expected) in [
        (ToolActivityKind::Command, ActivityState::Completed, "Ran"),
        (
            ToolActivityKind::Command,
            ActivityState::Cancelled,
            "Cancelled",
        ),
        (
            ToolActivityKind::Command,
            ActivityState::TimedOut,
            "Timed out",
        ),
        (
            ToolActivityKind::Command,
            ActivityState::Unknown,
            "Interrupted",
        ),
        (ToolActivityKind::Read, ActivityState::Failed, "Read failed"),
    ] {
        let activity = activity(
            "x",
            kind,
            "check",
            state,
            Some(serde_json::json!({"signal":15, "wait_error":"wait failed"})),
        );
        assert_eq!(action_label(&activity), expected);
    }
}

#[test]
fn failed_command_surfaces_recorded_exit_and_stderr() {
    for (exit, label, cause) in [
        (serde_json::json!({"exit_code": 1}), "Exited 1", None),
        (
            serde_json::json!({"exit_code": null, "signal": 15}),
            "Terminated by signal 15",
            None,
        ),
        (
            serde_json::json!({"exit_code": null, "signal": null, "wait_error": "wait failed 🦀\nstatus unavailable"}),
            "Exit unknown",
            Some("wait failed 🦀"),
        ),
    ] {
        let mut value = exit;
        value["stdout"] = serde_json::json!("partial check output");
        value["stderr"] = serde_json::json!(
            "compile failed\nprogress one\nprogress two\nprogress three\ncompiler exited"
        );
        let projection = TranscriptProjection {
            items: vec![TranscriptItem::ActivityGroup(ActivityGroup {
                thinking: Vec::new(),
                source: ion_core::TranscriptSource { entry: 21, part: 0 },
                turn: 1,
                open: false,
                activities: vec![activity(
                    "x",
                    ToolActivityKind::Command,
                    "cargo test",
                    ActivityState::Failed,
                    Some(value),
                )],
            })],
        };
        for mode in [OutputDetail::Compact, OutputDetail::Expanded] {
            let theme = Theme::default();
            let keys = crate::keybindings::KeyBindings::default();
            let rendered = rows(
                &projection.items,
                100,
                &RenderOptions::new(
                    mode,
                    &keys,
                    &theme,
                    ThinkingVisibility::Hidden,
                    std::path::Path::new("/workspace"),
                ),
            )
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
            assert!(
                rendered.contains(&format!("• {label} cargo test")),
                "{rendered}"
            );
            let first_diagnostic = rendered.find("compile failed").expect(&rendered);
            let final_diagnostic = rendered.find("compiler exited").expect(&rendered);
            let stdout = rendered.find("partial check output").expect(&rendered);
            assert!(first_diagnostic < final_diagnostic, "{rendered}");
            if mode == OutputDetail::Compact {
                assert!(final_diagnostic < stdout, "{rendered}");
                assert!(rendered.contains("2 middle stderr lines"), "{rendered}");
                assert!(!rendered.contains("progress one"), "{rendered}");
            } else {
                assert!(stdout < first_diagnostic, "{rendered}");
                assert!(rendered.contains("progress one"), "{rendered}");
            }
            if let Some(cause) = cause {
                assert!(
                    rendered.contains(cause) && rendered.contains("status unavailable"),
                    "{rendered}"
                );
            }
        }
    }
}

#[test]
fn submitted_prompts_keep_literal_text_and_connected_rails_without_padding() {
    let theme = distinct_theme();
    let keys = crate::keybindings::KeyBindings::default();
    let options = RenderOptions::new(
        OutputDetail::Compact,
        &keys,
        &theme,
        ThinkingVisibility::Hidden,
        std::path::Path::new("/workspace"),
    );
    let mut message = TranscriptMessage {
        source: Some(ion_core::TranscriptSource { entry: 7, part: 0 }),
        turn: Some(1),
        steering: false,
        parts: vec![
            TranscriptPart::Text("**界e\u{0301}**\n\nnext\u{1b}".into()),
            TranscriptPart::Image {
                mime_type: "image/png".into(),
            },
        ],
    };
    for steering in [false, true] {
        message.steering = steering;
        let mut rendered = Vec::new();
        render_message(&mut rendered, &message, true, 80, &options);
        let first = if steering {
            "┃ ↳ **界e\u{0301}**"
        } else {
            "┃ **界e\u{0301}**"
        };
        assert_eq!(rendered[0].to_string(), first);
        assert!(rendered.iter().all(|row| row.to_string().starts_with("┃ ")));
        assert!(rendered.iter().any(|row| row.to_string().trim_end() == "┃"));
        assert!(rendered.iter().any(|row| row.to_string().contains("next�")));
        assert!(
            rendered
                .last()
                .unwrap()
                .to_string()
                .ends_with("[image: image/png]")
        );
        for row in &rendered {
            assert_eq!(row.style.fg, theme.style(Role::Text).fg);
            assert!(row.style.add_modifier.contains(Modifier::BOLD));
            assert_eq!(row.spans[0].style.fg, theme.style(Role::UserInput).fg);
            assert_eq!(row.style.bg, None);
        }
        for width in 1..=16 {
            let mut narrow = Vec::new();
            render_message(&mut narrow, &message, true, width, &options);
            assert!(
                narrow.iter().all(|row| row.width() <= width),
                "{width}: {narrow:?}"
            );
            if width > 2 {
                assert!(narrow.iter().all(|row| row.to_string().starts_with("┃ ")));
            }
        }
        let source = source_message_layout(&message, true, 80).rows;
        assert!(
            source[0]
                .to_string()
                .starts_with(if steering { "↳ **" } else { "› **" })
        );
        assert!(
            source
                .iter()
                .all(|row| row.style == Style::default() && !row.to_string().contains('┃'))
        );
    }
}

#[test]
fn clipped_prompt_preview_keeps_its_rail_and_steering_provenance() {
    for steering in [false, true] {
        let projection = TranscriptProjection {
            items: vec![TranscriptItem::User(TranscriptMessage {
                source: Some(ion_core::TranscriptSource { entry: 8, part: 0 }),
                turn: Some(1),
                steering,
                parts: vec![TranscriptPart::Text("first\nsecond\nthird\nfourth".into())],
            })],
        };
        let preview = plain_window_rows(&projection, 20, 3);
        assert_eq!(preview.len(), 3);
        assert!(preview[1].starts_with(if steering { "↳ … ┃" } else { "… ┃" }));
        assert!(preview[2].ends_with("fourth"));
        assert!(!preview.iter().any(|row| row.contains('›')));
    }
}

#[test]
fn user_and_assistant_are_not_rendered_as_peer_tool_protocol_rows() {
    let projection = TranscriptProjection {
        items: vec![
            TranscriptItem::User(TranscriptMessage {
                source: Some(ion_core::TranscriptSource { entry: 9, part: 0 }),
                turn: Some(1),
                steering: false,
                parts: vec![TranscriptPart::Text("fix the parser".into())],
            }),
            TranscriptItem::Assistant(TranscriptMessage {
                source: Some(ion_core::TranscriptSource { entry: 10, part: 0 }),
                turn: Some(1),
                steering: false,
                parts: vec![TranscriptPart::Text("I found the issue.".into())],
            }),
        ],
    };
    assert_eq!(
        plain_rows(&projection, 80),
        vec!["┃ fix the parser", "", "I found the issue."]
    );
}

#[test]
fn live_budget_keeps_earlier_exception_and_mutations_across_narrative() {
    let mut activities = vec![activity(
        "failed",
        ToolActivityKind::Command,
        "FAILURE_MARKER",
        ActivityState::Failed,
        Some(serde_json::json!({"exit_code": 7})),
    )];
    activities.extend((0..14).map(|index| {
        activity(
            &format!("write-{index}"),
            ToolActivityKind::Write,
            "changed.txt",
            ActivityState::Completed,
            None,
        )
    }));
    let projection = TranscriptProjection {
        items: vec![
            TranscriptItem::ActivityGroup(ActivityGroup {
                thinking: Vec::new(),
                source: ion_core::TranscriptSource { entry: 22, part: 0 },
                turn: 1,
                open: false,
                activities,
            }),
            TranscriptItem::Assistant(TranscriptMessage {
                source: Some(ion_core::TranscriptSource { entry: 11, part: 0 }),
                turn: Some(1),
                steering: false,
                parts: vec![TranscriptPart::Text(
                    (0..20)
                        .map(|index| format!("NARRATIVE_{index}\n"))
                        .collect(),
                )],
            }),
            TranscriptItem::ActivityGroup(ActivityGroup {
                thinking: Vec::new(),
                source: ion_core::TranscriptSource { entry: 23, part: 0 },
                turn: 1,
                open: true,
                activities: vec![activity(
                    "pending",
                    ToolActivityKind::Read,
                    "CURRENT_READ",
                    ActivityState::Queued,
                    None,
                )],
            }),
        ],
    };
    for width in [24, 100] {
        let rendered = plain_window_rows(&projection, width, 7);
        assert!(rendered.len() <= 7);
        let text = rendered.join("\n");
        for fact in [
            "16 actions",
            "1 failed",
            "1 queued",
            "14 write",
            // Severity leads the pinned row; narrow subjects may be fitted.
            "Exited 7",
            "FAILURE_MA",
            "CURRENT_READ",
        ] {
            assert!(text.contains(fact), "missing {fact}: {text}");
        }
    }
    let tiny = plain_window_rows(&projection, 100, 2);
    assert_eq!(tiny.len(), 2);
    assert!(tiny.join("\n").contains("FAILURE_MARKER"));
    assert_eq!(
        plain_window_rows(&projection, 100, 100),
        plain_rows(&projection, 100)
    );
    assert!(plain_window_rows(&projection, 100, 0).is_empty());
}

#[test]
fn file_labels_are_relative_but_external_paths_and_nonfile_subjects_stay_literal() {
    let activities = [
        (ToolActivityKind::Read, "/workspace/src/café.rs"),
        (ToolActivityKind::Read, "/workspace/tests/check.rs"),
        (ToolActivityKind::Read, "/workspace-sibling/other.rs"),
        (ToolActivityKind::List, "/workspace"),
        (ToolActivityKind::Write, "/elsewhere/report.txt"),
        (ToolActivityKind::Command, "/workspace/run --arg"),
        (ToolActivityKind::Search, "/workspace/query*"),
        (ToolActivityKind::External, "/workspace/remote"),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, (kind, subject))| {
        activity(
            &index.to_string(),
            kind,
            subject,
            ActivityState::Completed,
            Some(serde_json::json!({})),
        )
    })
    .collect();
    let projection = TranscriptProjection {
        items: vec![TranscriptItem::ActivityGroup(ActivityGroup {
            thinking: Vec::new(),
            source: ion_core::TranscriptSource { entry: 24, part: 0 },
            turn: 1,
            open: false,
            activities,
        })],
    };
    let keys = crate::keybindings::KeyBindings::default();
    let theme = Theme::default();
    for detail in [OutputDetail::Compact, OutputDetail::Expanded] {
        let options = RenderOptions::new(
            detail,
            &keys,
            &theme,
            ThinkingVisibility::Hidden,
            std::path::Path::new("/workspace"),
        );
        let text = rows(&projection.items, 160, &options)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        for expected in [
            "src/café.rs",
            "tests/check.rs",
            "/workspace-sibling/other.rs",
            "Listed .",
            "/elsewhere/report.txt",
            "Ran /workspace/run --arg",
            "Searched /workspace/query*",
            "Called /workspace/remote",
        ] {
            assert!(text.contains(expected), "missing {expected}: {text}");
        }
        assert!(!text.contains("/workspace/src/"), "{text}");
        if detail == OutputDetail::Compact {
            assert!(
                text.contains("Read src/café.rs, tests/check.rs, /workspace-sibling/other.rs"),
                "{text}"
            );
        }
    }
}

#[test]
fn nested_failure_remains_visible_under_a_running_parent() {
    let mut parent = activity(
        "code",
        ToolActivityKind::External,
        "JavaScript",
        ActivityState::Running,
        None,
    );
    parent.children = vec![activity(
        "read",
        ToolActivityKind::Read,
        "/workspace/CHILD_FAILURE_LONG_PATH",
        ActivityState::Failed,
        Some(serde_json::json!({"error":"missing"})),
    )];
    let projection = TranscriptProjection {
        items: vec![TranscriptItem::ActivityGroup(ActivityGroup {
            thinking: Vec::new(),
            source: ion_core::TranscriptSource { entry: 24, part: 0 },
            turn: 1,
            open: true,
            activities: vec![parent],
        })],
    };
    let full = plain_rows(&projection, 80).join("\n");
    assert!(
        full.contains("1 child calls") && full.contains("1 exceptions"),
        "{full}"
    );
    assert!(
        full.contains("└ Read failed CHILD_FAILURE_LONG_PATH"),
        "{full}"
    );
    let tiny = plain_window_rows(&projection, 24, 2).join("\n");
    assert!(
        tiny.contains("Read failed") && tiny.contains("CHILD"),
        "{tiny}"
    );
}

#[test]
fn exception_pin_uses_source_location_when_call_ids_are_reused() {
    let projection = TranscriptProjection {
        items: vec![
            TranscriptItem::ActivityGroup(ActivityGroup {
                thinking: Vec::new(),
                source: ion_core::TranscriptSource { entry: 25, part: 0 },
                turn: 1,
                open: true,
                activities: vec![
                    activity(
                        "reused",
                        ToolActivityKind::Read,
                        "FIRST_READ",
                        ActivityState::Completed,
                        None,
                    ),
                    activity(
                        "read-2",
                        ToolActivityKind::Read,
                        "SECOND_READ",
                        ActivityState::Completed,
                        None,
                    ),
                    activity(
                        "reused",
                        ToolActivityKind::Command,
                        "REUSED_FAILURE",
                        ActivityState::Failed,
                        None,
                    ),
                    activity(
                        "running",
                        ToolActivityKind::Command,
                        "ACTIVE_COMMAND",
                        ActivityState::Running,
                        None,
                    ),
                    activity(
                        "queued",
                        ToolActivityKind::Write,
                        "LATER_WRITE",
                        ActivityState::Queued,
                        None,
                    ),
                ],
            }),
            TranscriptItem::Assistant(TranscriptMessage {
                source: Some(ion_core::TranscriptSource { entry: 12, part: 0 }),
                turn: Some(1),
                steering: false,
                parts: vec![TranscriptPart::Text("later narrative\n".repeat(20))],
            }),
        ],
    };
    let rendered = plain_window_rows(&projection, 100, 7).join("\n");
    assert_eq!(rendered.matches("REUSED_FAILURE").count(), 1, "{rendered}");
    assert!(
        rendered.contains("Read FIRST_READ, SECOND_READ"),
        "{rendered}"
    );
    assert!(rendered.contains("Running ACTIVE_COMMAND"), "{rendered}");
}

#[test]
fn running_call_keeps_its_tree_when_later_calls_are_queued() {
    let projection = TranscriptProjection {
        items: vec![TranscriptItem::ActivityGroup(ActivityGroup {
            thinking: Vec::new(),
            source: ion_core::TranscriptSource { entry: 26, part: 0 },
            turn: 1,
            open: true,
            activities: vec![
                activity(
                    "running",
                    ToolActivityKind::Command,
                    "ACTIVE_COMMAND",
                    ActivityState::Running,
                    None,
                ),
                activity(
                    "queued",
                    ToolActivityKind::Read,
                    "LATER_READ",
                    ActivityState::Queued,
                    None,
                ),
                activity(
                    "queued-2",
                    ToolActivityKind::Write,
                    "LATER_WRITE",
                    ActivityState::Queued,
                    None,
                ),
            ],
        })],
    };
    let rendered = plain_window_rows(&projection, 40, 3).join("\n");
    for fact in [
        "1 running",
        "2 queued",
        "Current activity",
        "Running ACTIVE_COMMAND",
    ] {
        assert!(rendered.contains(fact), "{rendered}");
    }
    assert!(!rendered.contains("Reading LATER_READ"), "{rendered}");
    assert!(
        rendered
            .lines()
            .any(|line| line.starts_with("└ ") && line.contains("ACTIVE_COMMAND"))
    );
}

#[test]
fn compact_group_never_hides_mutations_or_failures() {
    let mut activities = (0..20)
        .map(|index| {
            activity(
                &format!("r{index}"),
                ToolActivityKind::Read,
                &format!("file-{index}.rs"),
                ActivityState::Completed,
                None,
            )
        })
        .collect::<Vec<_>>();
    activities.push(activity(
        "edit",
        ToolActivityKind::Edit,
        "important.rs",
        ActivityState::Completed,
        Some(serde_json::json!({"replacements":1})),
    ));
    activities.push(activity(
        "failed",
        ToolActivityKind::Command,
        "cargo test",
        ActivityState::Failed,
        Some(serde_json::json!({"exit_code":1,"stderr":"failed"})),
    ));
    let projection = TranscriptProjection {
        items: vec![TranscriptItem::ActivityGroup(ActivityGroup {
            thinking: Vec::new(),
            source: ion_core::TranscriptSource { entry: 27, part: 0 },
            turn: 1,
            open: false,
            activities,
        })],
    };
    let rendered = plain_rows(&projection, 100).join("\n");
    assert!(rendered.contains("Edited important.rs"));
    assert!(rendered.contains("Exited 1 cargo test"));
    assert!(rendered.contains("Read file-0.rs, file-1.rs, file-2.rs · +17 more"));
}
