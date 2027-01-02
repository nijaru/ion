use ion_ai::{ContentPart, Message, Role};
use ion_session::{Item, ItemId, ItemKind, Seq, ToolStatus};

use crate::{Frame, ShadowDiff, Style};

use super::{
    Detail, ToolDisplay,
    artifact::Preview,
    markdown,
    project::Projection,
    row::Row,
    style::{BOLD, BORDER, CODE, DIM, ERR, LINK, OK, PROMPT, THINK},
    tool,
};

mod tools;

#[test]
fn oversized_first_item_is_laid_out_once_per_paint() {
    let mut view = super::Viewport::default();
    view.set_geometry(1, true, true, ToolDisplay::default());
    let items = [Item {
        id: ItemId {
            seq: Seq(1),
            sub: 0,
        },
        kind: ItemKind::Notice("x".repeat(40_000)),
    }];
    for anchored in [false, true] {
        if anchored {
            view.focus_item(items[0].id);
        }
        let before = view.cache.tick;
        assert_eq!(view.snapshot(&items, [], 2).len(), 2);
        assert_eq!(view.cache.bytes, 0);
        assert_eq!(view.cache.tick - before, 1);
    }
}

fn line(rows: &[Row], text: &str) -> Row {
    rows.iter()
        .find(|row| row.text() == text)
        .cloned()
        .unwrap_or_else(|| {
            panic!(
                "missing {text:?} among {:?}",
                rows.iter().map(Row::text).collect::<Vec<_>>()
            )
        })
}

#[test]
fn commonmark_styles_blocks_and_never_emits_active_links_or_html() {
    let src = "# Head\n\n**bold** *italic* `code` ~~old~~\n\n```rust\n  let x = 1;\n```\n\n    indent\n\n> quote\n\n[site](https://example.com) [unsafe](javascript:bad) <b>x</b> \x1b]8;;bad";
    let rows = markdown::render(src, 100).rows;
    assert_eq!(
        line(&rows, "Head").spans[0].style,
        Style {
            underline: true,
            ..BOLD
        },
    );
    assert!(rows[1].spans.is_empty());
    let prose = line(&rows, "bold italic code old");
    for (word, check) in [
        ("bold", BOLD),
        (
            "italic",
            Style {
                italic: true,
                ..Style::default()
            },
        ),
        ("code", CODE),
        (
            "old",
            Style {
                strike: true,
                ..Style::default()
            },
        ),
    ] {
        assert!(
            prose
                .spans
                .iter()
                .any(|s| s.text == word && s.style == check)
        );
    }
    assert_eq!(line(&rows, "│ rust").spans[0].style, BORDER);
    assert_eq!(line(&rows, "│   let x = 1;").spans[0].style, BORDER);
    assert_eq!(line(&rows, "│ indent").spans[0].style, BORDER);
    assert_eq!(line(&rows, "│ quote").spans[1].style, THINK);
    let link = line(&rows, "site (https://example.com) unsafe <b>x</b> �]8;;bad");
    assert!(
        link.spans
            .iter()
            .any(|s| s.text == "site (https://example.com)" && s.style == LINK)
    );

    let mut frame = Frame::new(100, 20);
    for (y, row) in rows.iter().enumerate() {
        frame.put_spans(0, y as u16, &row.spans, 100);
    }
    let mut out = ShadowDiff::new(Vec::new());
    assert!(out.paint(frame).is_ok());
    let bytes = out.into_inner();
    assert!(!bytes.windows(2).any(|s| s == b"\x1b]"));
    assert!(bytes.windows(8).any(|s| s == b"\x1b[4mHead"));
    assert!(bytes.windows(7).any(|s| s == b"\x1b[9mold"));
}

#[test]
fn task_markers_and_subheadings_survive_wrap_and_nesting() {
    let src = "## Plan\n\n### Checks\n\n- [ ] pending pass now\n  - [x] nested\n- ordinary\n\n9. [X] finished\n10. [ ] queued";
    let rows = markdown::render(src, 14);
    for s in [
        "Plan",
        "### Checks",
        "☐ pending pass",
        "  now",
        "  ✓ nested",
        "• ordinary",
        "9. ✓ finished",
        "10. ☐ queued",
    ] {
        line(&rows.rows, s);
    }
    assert!(!line(&rows.rows, "Plan").spans[0].style.underline);
    assert!(rows.starts.is_sorted());

    let empty = "- [x]\n";
    assert!(markdown::visible(empty));
    assert_eq!(markdown::render(empty, 14).rows[0].text().trim_end(), "✓");

    let src = "```text\n- [ ] literal\n```\n\n- \\[x] escaped";
    let rows = markdown::render(src, 32).rows;
    line(&rows, "│ - [ ] literal");
    line(&rows, "• [x] escaped");
}

#[test]
fn wrapped_ascii_preserves_styles_and_source_offsets_across_empty_runs() {
    use super::row::Rows;
    use crate::Span;

    let runs = [
        Span::new("abc", DIM),
        Span::new("", ERR),
        Span::new("DEFG", BOLD),
        Span::new("hij", DIM),
    ];
    let expected = "abcDEFGhij";
    for w in 1..=expected.len() {
        let mut rows = Rows::default();
        let prefix = Row::default();
        rows.wrap(
            &runs,
            |i, offset| [0, 3, 3, 7][i] + offset,
            (&prefix, &prefix),
            w as u16,
            false,
        );
        assert_eq!(
            rows.starts,
            (0..expected.len()).step_by(w).collect::<Vec<_>>()
        );
        for (row, chunk) in rows.rows.iter().zip(expected.as_bytes().chunks(w)) {
            let mut want = Row::default();
            for &byte in chunk {
                let style = if byte.is_ascii_uppercase() { BOLD } else { DIM };
                want.push(&char::from(byte).to_string(), style);
            }
            assert_eq!(row.spans, want.spans);
        }
    }
}

#[test]
fn lists_hang_at_word_boundaries_and_graphemes_survive_style_boundaries() {
    let src = "- alpha beta gamma\n- end\n\n9. alpha beta gamma\n10. end";
    let rows = markdown::render(src, 13).rows;
    for s in [
        "• alpha beta",
        "  gamma",
        "• end",
        "9. alpha beta",
        "   gamma",
        "10. end",
    ] {
        line(&rows, s);
    }
    let src = "*e*\u{301} 👩🏽‍💻!";
    let rows = markdown::render(src, 4).rows;
    assert_eq!(
        rows.iter().map(Row::text).collect::<Vec<_>>(),
        ["e\u{301}", "👩🏽‍💻!"]
    );
    assert!(rows[0].spans[0].style.italic);
    let rows = markdown::render("> 👩🏽‍💻!", 3).rows;
    assert_eq!(
        rows.iter().map(Row::text).collect::<Vec<_>>(),
        ["│ �", "│ !"]
    );
}

fn kind(name: &str, status: ToolStatus, text: &str) -> ItemKind {
    ItemKind::Tool {
        evidence: Default::default(),
        occ: None,
        call_id: "call".into(),
        tool: name.into(),
        operator: false,
        target: Some("src/**main**.rs".into()),
        status,
        preview: text.into(),
        summarized: None,
        artifact: None,
        images: vec![],
        children: Default::default(),
    }
}

#[test]
fn tools_publish_capped_changes_and_keep_literal_full_detail() {
    let tool_kind = kind("edit", ToolStatus::Ok, "Edited");
    let capture = Preview {
        text: format!(
            "--- before\n+++ after\n@@ -1,2 +1,11 @@\n old context\n-**before**\n{}",
            (0..10)
                .map(|i| format!("+**line {i}**\n"))
                .collect::<String>()
        ),
        tail: None,
        clipped: false,
    };
    let rows = tool::render(&tool_kind, 80, Detail::Inline(true), Some(&capture)).rows;
    assert_eq!(rows.len(), 10);
    assert_eq!(rows[0].text(), "• Edit src/**main**.rs (+10 -1)");
    assert_eq!(
        rows[0].spans.iter().map(|s| s.style).collect::<Vec<_>>(),
        [DIM, Style::default(), DIM, OK, DIM, ERR, DIM]
    );
    assert_eq!(rows[1].spans[1].style, DIM);
    assert_eq!(rows[2].spans[1].style, ion_tui::style::REMOVE);
    assert_eq!(rows[3].spans[1].style, ion_tui::style::ADD);
    assert_eq!(rows[9].text(), "  │ … +4 more lines (Ctrl+O)");
    let rows = tool::render(&tool_kind, 80, Detail::Expanded, Some(&capture)).rows;
    line(&rows, "  │ --- before");
    line(&rows, "  │  old context");
    assert_eq!(
        line(&rows, "  │ +**line 9**").spans[1].style,
        ion_tui::style::ADD
    );

    let bash = kind("bash", ToolStatus::Ok, "# heading\n42\n\n**literal**\ntail");
    let rows = tool::render(&bash, 80, Detail::Inline(true), None).rows;
    assert_eq!(
        &rows.iter().map(Row::text).collect::<Vec<_>>()[1..],
        [
            "  │ 42",
            "  │ **literal**",
            "  │ tail",
            "  │ … Ctrl+O: 5 lines total"
        ]
    );
    let err = kind("bash", ToolStatus::Error, "*literal*");
    let rows = tool::render(&err, 80, Detail::Inline(true), None).rows;
    assert_eq!(rows[0].spans[0].style, ERR);
    assert_eq!(line(&rows, "  │ *literal*").spans[1].style, ERR);
}

#[test]
fn clipped_bash_does_not_count_a_line_spanning_both_slices_twice() {
    let bash = kind("bash", ToolStatus::Ok, "");
    let capture = Preview {
        text: "first\nsecond\nthird\nstart of long line".into(),
        tail: Some("end of long line".into()),
        clipped: true,
    };
    let rows = tool::render(&bash, 80, Detail::Inline(true), Some(&capture)).rows;
    line(&rows, "  │ … Ctrl+O: ≥4 lines total");
}

#[test]
fn partial_bash_capture_does_not_replace_the_observed_tail_with_a_prefix() {
    let mut bash = kind("bash", ToolStatus::Ok, "[Partial output]\nfinal result\n");
    if let ItemKind::Tool { artifact, .. } = &mut bash {
        *artifact = Some(ion_session::ArtifactRef {
            id: ion_session::ArtifactId("prefix".into()),
            bytes: 2 * 1024 * 1024,
            sha256: [0; 32],
            complete: false,
        });
    }
    let capture = Preview {
        text: "beginning".into(),
        tail: Some("middle".into()),
        clipped: true,
    };
    for detail in [Detail::Inline(true), Detail::Expanded] {
        let rows = tool::render(&bash, 80, detail, Some(&capture)).rows;
        line(&rows, "  │ final result");
        assert!(!rows.iter().any(|r| r.text().contains("middle")));
        assert!(!rows.iter().any(|r| r.text().contains("lines total")));
    }
}

#[test]
fn compact_bash_wraps_the_tail_and_discloses_only_omitted_rows() {
    let output = format!("{}suffix", "日".repeat(17));
    let bash = kind("bash", ToolStatus::Ok, &output);
    let compact = tool::render(&bash, 24, Detail::Inline(true), None).rows;
    assert_eq!(compact.len(), 3);
    assert_eq!(
        compact[1..].iter().map(Row::content).collect::<String>(),
        output
    );

    let long = kind(
        "bash",
        ToolStatus::Ok,
        &format!("{}{output}", "x".repeat(80)),
    );
    let compact = tool::render(&long, 24, Detail::Inline(true), None).rows;
    assert_eq!(compact.len(), 5);
    assert!(compact[3].text().ends_with("suffix"));
    line(&compact, "  │ … Ctrl+O for details");

    let detail = tool::render(&bash, 24, Detail::Expanded, None).rows;
    assert!(detail.last().unwrap().text().ends_with("suffix"));

    let fitting = tool::render(&bash, 44, Detail::Inline(true), None).rows;
    assert_eq!(fitting.len(), 2);
    assert_eq!(fitting[1].text(), format!("  │ {output}"));
}

#[test]
fn large_prompt_reuses_bounded_checkpoints_and_stages_only_the_next_line() {
    let items = [item(
        1,
        ItemKind::User(Message {
            role: Role::User,
            parts: vec![ContentPart::Text(format!(
                "{}last",
                "abc\n".repeat(300_000)
            ))],
        }),
    )];
    let mut view = super::Viewport::default();
    view.set_geometry(100, false, false, ToolDisplay::default());
    let Projection::Prompt(first) = view.layout(&items, 0) else {
        panic!()
    };
    assert_eq!(first.len, 300_001);
    assert!(view.cache_bytes() < super::Cache::BYTES / 4);
    for _ in 0..3 {
        let rows = view.snapshot(&items, [], 30);
        assert_eq!(rows.len(), 30);
        assert_eq!(rows[29].content(), "last");
    }
    view.scroll_items(&items, 0, 30, -100_000);
    let anchor = view.anchor();
    assert_eq!(
        anchor,
        Some(super::Anchor::Item {
            id: items[0].id,
            source: 1 + (first.len - 30 - 100_000) * "abc\n".len(),
            sub_row: 0,
        })
    );
    view.set_geometry(4, true, true, ToolDisplay::default());
    assert_eq!(view.snapshot(&items, [], 1)[0].content(), "ab");
    assert_eq!(view.anchor(), anchor);
    view.set_geometry(100, true, true, ToolDisplay::default());
    let Projection::Prompt(again) = view.layout(&items, 0) else {
        panic!()
    };
    assert!(std::sync::Arc::ptr_eq(&first, &again));

    let mut pending = super::Compact::new(&items[0], 100, true, Detail::Inline(false), None);
    assert_eq!(pending.staged_len(), 2);
    for _ in 0..256 {
        pending.advance(&items[0]);
        assert_eq!(pending.staged_len(), 1);
        assert_eq!(pending.row().unwrap().content(), "abc");
    }
}

#[test]
fn prompt_seeks_preserve_literal_wrap_selection_and_source_offsets() {
    let text = "界 e\u{301}  👩‍💻\tfoo  bar\r\n\nlongwordwithoutspaces\n".repeat(20);
    let msg = Message {
        role: Role::User,
        parts: vec![
            ContentPart::Text(text.clone()),
            call(),
            ContentPart::Text(String::new()),
            ContentPart::Image(ion_ai::ImageData {
                media_type: "image/png".into(),
                data_b64: "YWJj".into(),
            }),
            ContentPart::Text("tail\n".into()),
        ],
    };
    let items = [
        item(1, ItemKind::Notice("before".into())),
        item(2, ItemKind::Steer(msg)),
    ];
    let mut view = super::Viewport::default();
    for w in [1, 2, 3, 6, 13, 80] {
        let rail = Row::plain("┃ ", PROMPT);
        let mut want = super::Rows::default();
        want.push(Row::default(), 0);
        let mut at = 1;
        for part in [text.as_str(), "", "[image: image/png, 3 B]", "tail\n"] {
            want.wrap(
                &[crate::Span::new(part, PROMPT)],
                |_, off| at + off,
                (&rail, &rail),
                w,
                true,
            );
            at += part.len() + 1;
        }
        view.set_geometry(w, false, false, ToolDisplay::default());
        let layout = view.layout(&items, 1);
        assert_eq!(layout.len(), want.rows.len());
        let mut pending = super::Compact::new(&items[1], w, true, Detail::Inline(false), None);
        for row in 0..layout.len() {
            assert_eq!(pending.row(), Some(&want.rows[row]));
            pending.advance(&items[1]);
            if row % 31 == 0 || row + 5 >= layout.len() {
                let source = want.starts[row];
                let anchor = layout.anchor(&items[1], row);
                assert_eq!(
                    anchor,
                    Some(super::Anchor::Item {
                        id: items[1].id,
                        source,
                        sub_row: 0
                    })
                );
                assert_eq!(layout.row_at(&items[1], source, 0), row);
                view.set_anchor(anchor);
                assert_eq!(
                    view.snapshot(&items, [], 5),
                    want.rows[row..(row + 5).min(layout.len())]
                );
            }
        }
        assert!(pending.done());
        let mut hits = Vec::new();
        view.committed_hits(&items, 1, "tail", &mut hits);
        assert_eq!(hits.len(), 1);
        view.jump(hits[0]);
        let tail = want.starts.last().unwrap() - "tail\n".len();
        assert_eq!(
            view.anchor(),
            Some(super::Anchor::Item {
                id: items[1].id,
                source: tail,
                sub_row: 0
            })
        );
    }
}

#[test]
fn pending_prompt_reflows_only_unpublished_text_on_each_resize() {
    let item = item(
        1,
        ItemKind::Operator("published\nabcdefghijklmnopq\n界界界\n".into()),
    );
    let mut pending = super::Compact::new(&item, 12, false, Detail::Inline(false), None);
    assert_eq!(pending.row().unwrap().content(), "published");
    pending.advance(&item);
    for width in [8, 20, 6] {
        pending.resize(std::slice::from_ref(&item), width);
    }
    assert_eq!(pending.row().unwrap().text(), "┃ abcd");
    pending.advance(&item);
    pending.resize(std::slice::from_ref(&item), 15);
    let mut got = Vec::new();
    while let Some(row) = pending.row() {
        got.push(row.text());
        pending.advance(&item);
    }
    assert_eq!(got, ["┃ efghijklmnopq", "┃ 界界界", "┃ "]);
}

#[test]
fn inline_prompt_wraps_whole_printable_lines_without_repeating_the_rail() {
    use ion_tui::screen::PublicationUnit::Prompt;
    let text = "  ab cd ef gh ij kl mn  ".repeat(20);
    let user = item(
        1,
        ItemKind::User(Message {
            role: Role::User,
            parts: vec![ContentPart::Text(format!("first\n{text}\r\nlast"))],
        }),
    );
    let mut staged = super::Compact::new(&user, (22, 10), true, Detail::Inline(false), None);
    assert_eq!(staged.row().unwrap().text(), "");
    staged.advance(&user);
    let Some(Prompt(lines)) = staged.unit() else {
        panic!("expected native lines")
    };
    assert_eq!(
        lines.iter().map(|s| s.text.as_str()).collect::<Vec<_>>(),
        ["first", &text, "last"]
    );
    staged.advance(&user);
    assert!(staged.done());
}

#[test]
fn native_prompt_batch_resumes_at_the_first_unpublished_hard_line() {
    use ion_tui::screen::PublicationUnit::{self, Fixed, Prompt};
    let n = PublicationUnit::MAX_PROMPT_LINES;
    let text = format!("{}界\n{}\n", "abc\n".repeat(n), "x".repeat(600));
    let user = item(
        1,
        ItemKind::User(Message {
            role: Role::User,
            parts: vec![ContentPart::Text(text), ContentPart::Text("tail".into())],
        }),
    );
    let items = std::slice::from_ref(&user);
    let mut staged = super::Compact::new(&user, (80, 24), false, Detail::Inline(false), None);
    assert!(matches!(staged.unit(), Some(Prompt(lines)) if lines.len() == n));
    staged.advance(&user);
    assert_eq!(staged.row().unwrap().text(), "┃ 界");
    staged.advance(&user);
    assert!(matches!(staged.unit(), Some(Prompt(_))));
    staged.resize(items, (513, 24));
    assert_eq!(staged.row().unwrap().content(), "x".repeat(508));
    staged.advance(&user);
    staged.resize(items, (80, 24));
    // A partial fixed line must not be promoted or repeated.
    assert!(matches!(staged.unit(), Some(Fixed(_))));
    for expected in ["x".repeat(76), "x".repeat(16), String::new(), "tail".into()] {
        assert_eq!(staged.row().unwrap().content(), expected);
        staged.advance(&user);
    }
    assert!(staged.done());
}

#[test]
fn native_units_come_from_unwrapped_assistant_paragraphs_only() {
    use ion_tui::screen::PublicationUnit::{Fixed, Prose};
    let reply = item(
        1,
        assistant(vec![ContentPart::Text(
            concat!(
                "Ordinary  **styled**\nprose survives wrapping  \nhard break\n\n",
                "# Heading\n\n- list item\n\n> quote\n\n```\ncode\n```\n\n",
                "A | B\n--- | ---\nleft | right\n\n",
                "has\ta tab\n\ncombining e\u{301}\n\nwide 界\n\nnon-ASCII ñ"
            )
            .into(),
        )]),
    );
    let mut staged = super::Compact::new(&reply, (22, 10), false, Detail::Inline(false), None);
    let Some(Prose(spans)) = staged.unit() else {
        panic!("expected prose")
    };
    assert_eq!(
        spans.iter().map(|s| s.text.as_str()).collect::<String>(),
        "Ordinary  styled prose survives wrapping"
    );
    assert!(spans.iter().any(|s| s.style.bold && s.text == "styled"));
    staged.advance(&reply);
    assert!(matches!(staged.unit(), Some(Prose(_))));
    assert_eq!(staged.row().unwrap().text(), "hard break");
    staged.advance(&reply);
    let mut text = String::new();
    while let Some(unit) = staged.unit() {
        let Fixed(spans) = unit else {
            panic!("unexpected prose: {unit:?}")
        };
        text.extend(spans.iter().map(|s| s.text.as_str()));
        staged.advance(&reply);
    }
    for word in [
        "Heading",
        "list item",
        "quote",
        "code",
        "left",
        "right",
        "tab",
        "combining",
        "wide",
        "non-ASCII",
    ] {
        assert!(text.contains(word), "{text}");
    }
    for kind in [
        ItemKind::Operator("operator".into()),
        kind("bash", ToolStatus::Ok, "result"),
        kind("edit", ToolStatus::Ok, "diff"),
    ] {
        let item = item(2, kind);
        let mut staged = super::Compact::new(&item, (80, 24), false, Detail::Inline(true), None);
        assert!(!staged.done());
        while let Some(unit) = staged.unit() {
            assert!(matches!(unit, Fixed(_)));
            staged.advance(&item);
        }
    }
}

#[test]
fn uncapping_can_promote_a_whole_paragraph_but_not_a_fixed_suffix() {
    use ion_tui::screen::PublicationUnit::{Fixed, Prose};
    let reply = item(
        1,
        assistant(vec![ContentPart::Text(format!(
            "{}\n\nnext paragraph",
            "x".repeat(530)
        ))]),
    );
    let items = std::slice::from_ref(&reply);
    let mut staged = super::Compact::new(&reply, (512, 256), false, Detail::Inline(false), None);
    for size in [(513, 256), (512, 257)] {
        assert!(matches!(staged.unit(), Some(Prose(_))));
        staged.resize(items, size);
        assert!(matches!(staged.unit(), Some(Fixed(_))));
        assert_eq!(staged.row().unwrap().text().len(), 510);
        staged.resize(items, (512, 256));
    }
    staged.resize(items, (513, 256));
    staged.advance(&reply);
    staged.resize(items, (80, 24));
    assert!(matches!(staged.unit(), Some(Fixed(_))));
    assert_eq!(staged.row().unwrap().text(), "x".repeat(20));
    staged.advance(&reply);
    staged.advance(&reply);
    assert!(matches!(staged.unit(), Some(Prose(_))));
    assert_eq!(staged.row().unwrap().text(), "next paragraph");
}

#[test]
fn pending_reply_reflows_styled_words_and_code_without_old_line_breaks() {
    let reply = item(1, assistant(vec![ContentPart::Text(
        "already sent\n\n> **one two three four five six seven**\n\n```\nabc def ghi jkl mno\n```".into(),
    )]));
    let mut pending = super::Compact::new(&reply, 48, false, Detail::Inline(false), None);
    assert_eq!(pending.row().unwrap().text(), "already sent");
    pending.advance(&reply);
    pending.resize(std::slice::from_ref(&reply), 12);
    pending.advance(&reply);
    assert_eq!(pending.row().unwrap().text(), "│ one two");
    pending.advance(&reply);
    pending.resize(std::slice::from_ref(&reply), 19);
    let row = pending.row().unwrap();
    assert_eq!(row.text(), "│ three four five");
    assert!(row.spans.last().unwrap().style.bold);
    pending.advance(&reply);
    assert_eq!(pending.row().unwrap().text(), "│ six seven");
    pending.advance(&reply);
    pending.advance(&reply);
    assert_eq!(pending.row().unwrap().text(), "│ abc def ghi jkl m");
    pending.advance(&reply);
    assert_eq!(pending.row().unwrap().text(), "│ no");
    pending.advance(&reply);
    assert!(pending.done());
}

#[test]
fn pending_blocks_regenerate_prefixes_styles_and_glyphs_from_source() {
    let reply = item(
        1,
        assistant(vec![
            ContentPart::Text("- **first second ".into()),
            ContentPart::Text("third fourth**\n\n```\n12345678\tx界👩🏽‍💻\n```".into()),
        ]),
    );
    let mut pending = super::Compact::new(&reply, 10, false, Detail::Inline(false), None);
    let items = std::slice::from_ref(&reply);
    assert_eq!(pending.row().unwrap().text(), "• first");
    pending.advance(&reply);
    // At one column the glyphs become replacements and the rails disappear.
    // Without an acknowledgement neither transformation can become source.
    for w in [1, 42, 2, 15] {
        pending.resize(items, w);
    }
    let continuation = pending.row().unwrap();
    assert_eq!(continuation.text(), "  second third");
    assert!(continuation.spans.last().unwrap().style.bold);
    pending.advance(&reply);
    assert_eq!(pending.row().unwrap().text(), "  fourth");
    pending.advance(&reply);
    pending.advance(&reply);
    pending.resize(items, 10);
    assert_eq!(pending.row().unwrap().text(), "│ 12345678");
    pending.advance(&reply);
    for w in [3, 1, 80] {
        pending.resize(items, w);
    }
    assert_eq!(pending.row().unwrap().text(), "│     x界👩🏽‍💻");
    pending.advance(&reply);
    assert!(pending.done());
}

#[test]
fn resuming_a_wrapped_table_header_does_not_repeat_the_list_marker() {
    let reply = item(
        1,
        assistant(vec![ContentPart::Text(
            "- | abcd | efgh |\n  |---|---|\n  | x | y |".into(),
        )]),
    );
    let mut pending = super::Compact::new(&reply, 4, false, Detail::Inline(false), None);
    assert_eq!(pending.row().unwrap().text(), "• ab");
    pending.advance(&reply);
    pending.resize(std::slice::from_ref(&reply), 40);
    assert_eq!(pending.row().unwrap().text(), "  cd   │ efgh");
}

#[test]
fn table_publication_resumes_each_cell_independently_across_stacking() {
    let reply = item(
        1,
        assistant(vec![ContentPart::Text(
            "| A | B | C |\n|---|---|---|\n| abcdefghij | KLMNOPQRSTUVWXYZ | 123 |\n\nafter".into(),
        )]),
    );
    let mut pending = super::Compact::new(&reply, 18, false, Detail::Inline(false), None);
    let items = std::slice::from_ref(&reply);
    let mut source = String::new();
    for w in [18, 18, 18, 2, 1, 14, 3, 80]
        .into_iter()
        .chain(std::iter::repeat_n(80, 8))
    {
        pending.resize(items, w);
        let Some(row) = pending.row() else { break };
        source.extend(row.text().chars().filter(char::is_ascii_alphanumeric));
        pending.advance(&reply);
    }
    assert!(pending.done());
    for expected in ["ABC", "abcdefghij", "KLMNOPQRSTUVWXYZ", "123"] {
        let actual: String = source.chars().filter(|&c| expected.contains(c)).collect();
        let suffix: String = "after".chars().filter(|&c| expected.contains(c)).collect();
        assert_eq!(actual, format!("{expected}{suffix}"), "{source}");
    }
    assert!(source.ends_with("after"));
}

#[test]
fn grouped_publication_reselects_tool_sources_not_clipped_fragments() {
    let items = [
        item(
            1,
            kind(
                "read",
                ToolStatus::Error,
                "first second third fourth fifth sixth",
            ),
        ),
        item(
            2,
            kind(
                "edit",
                ToolStatus::Ok,
                "@@ -1 +1 @@\n-before\n+after-change",
            ),
        ),
    ];
    let mut pending = super::Compact::batch(&items, 14, false, true, &Default::default());
    pending.advance(&items[0]); // group heading
    pending.resize(&items, 80);
    assert!(pending.row().unwrap().text().contains("src/**main**.rs"));
    pending.advance(&items[0]);
    pending.resize(&items, 14);
    assert_eq!(pending.row().unwrap().content(), "first second");
    pending.advance(&items[0]);
    for w in [4, 22, 80] {
        pending.resize(&items, w);
    }
    assert_eq!(pending.row().unwrap().content(), "third fourth fifth sixth");
    pending.advance(&items[0]);
    pending.resize(&items, 8);
    pending.advance(&items[0]); // clipped edit heading
    pending.resize(&items, 80);
    let mut rest = Vec::new();
    while let Some(row) = pending.row() {
        rest.push(row.content());
        pending.advance(&items[0]);
    }
    assert_eq!(rest, ["@@ -1 +1 @@", "-before", "+after-change"]);
}

#[test]
fn prompt_tab_after_a_full_row_is_not_consumed_as_zero_cells() {
    let prompt = item(1, ItemKind::Operator("12345678\ttail".into()));
    assert_eq!(
        super::Projector::compact(&prompt, 10),
        ["┃ 12345678", "┃     tail"]
    );
}

#[test]
fn unicode_word_breaks_work_in_prompts_and_streamed_and_committed_replies() {
    let text = "alpha\u{2003}bravo";
    let items = [
        item(1, ItemKind::Operator(text.into())),
        item(2, assistant(vec![ContentPart::Text(text.into())])),
    ];
    let mut view = super::Viewport::default();
    let mut live = super::LiveRows::default();
    let tail = ion_session::LiveTail {
        text: text.into(),
        ..Default::default()
    };
    for w in [48, 10, 32, 9] {
        view.set_geometry(w, false, false, ToolDisplay::default());
        live.update(&tail, w, false, true);
        let rows = view.snapshot(&items, live.slices(), 20);
        assert_eq!(
            rows.iter()
                .filter(|r| r.content().contains("bravo"))
                .count(),
            3,
            "{w}: {rows:?}"
        );
    }
}

#[test]
fn user_turn_spacing_and_prompt_preserve_literal_markdown() {
    let id = ItemId {
        seq: Seq(7),
        sub: 0,
    };
    let prompt = Item {
        id,
        kind: ItemKind::User(Message {
            role: Role::User,
            parts: vec![ContentPart::Text("**literal**".into())],
        }),
    };
    let layout = Projection::new(&prompt, 80, Detail::Inline(true), false, true, None)
        .tail(&prompt, usize::MAX);
    assert!(layout.rows[0].spans.is_empty());
    let row = line(&layout.rows, "┃ **literal**");
    assert_eq!(row.spans[0].style, PROMPT);
    let mut pending = super::Compact::new(&prompt, 80, true, Detail::Inline(true), None);
    pending.resize(std::slice::from_ref(&prompt), 8);
    assert!(pending.row().unwrap().spans.is_empty());
    pending.advance(&prompt);
    let mut text = String::new();
    while let Some(row) = pending.row() {
        assert!(row.text().starts_with("┃ "));
        text.push_str(&row.content());
        pending.advance(&prompt);
    }
    assert_eq!(text, "**literal**");
}

#[test]
fn prompts_wrap_literally_and_visible_assistant_replies_follow_a_separator() {
    let id = ItemId {
        seq: Seq(7),
        sub: 0,
    };
    let msg = Message {
        role: Role::User,
        parts: vec![ContentPart::Text("Check function\r\n\n**raw**\n".into())],
    };
    for kind in [ItemKind::User(msg.clone()), ItemKind::Steer(msg)] {
        let item = Item { id, kind };
        for detail in [Detail::Inline(true), Detail::Expanded] {
            let layout =
                Projection::new(&item, 13, detail, false, false, None).tail(&item, usize::MAX);
            for row in &layout.rows {
                assert_eq!(row.spans[0].style, PROMPT);
                assert!(row.spans[1..].iter().all(|s| s.style == PROMPT));
                assert!(!row.content().contains('┃'));
            }
            assert_eq!(
                layout.rows.iter().map(Row::text).collect::<Vec<_>>(),
                ["┃ Check", "┃ function", "┃ ", "┃ **raw**", "┃ "]
            );
        }
    }

    let tool = Item {
        id,
        kind: kind("bash", ToolStatus::Ok, "diff-ok"),
    };
    let reply = Item {
        id,
        kind: ItemKind::Assistant(Message {
            role: Role::Assistant,
            parts: vec![ContentPart::Text("Looks good.".into())],
        }),
    };
    let tool = Projection::new(&tool, 80, Detail::Inline(true), false, false, None)
        .tail(&tool, usize::MAX);
    let layout = Projection::new(&reply, 80, Detail::Inline(true), false, true, None)
        .tail(&reply, usize::MAX);
    let rows = tool
        .rows
        .iter()
        .chain(&layout.rows)
        .map(Row::text)
        .collect::<Vec<_>>();
    assert_eq!(&rows[rows.len() - 3..], ["  │ diff-ok", "", "Looks good."]);
    assert_eq!(layout.starts, [0, 0]);
    let first = Projection::new(&reply, 80, Detail::Inline(true), false, false, None)
        .tail(&reply, usize::MAX);
    assert_eq!(
        first.rows.iter().map(Row::text).collect::<Vec<_>>(),
        ["Looks good."]
    );
}

#[test]
fn no_color_strips_colors_but_preserves_sgr_structure() {
    // Crossterm reads NO_COLOR once per process; don't mutate the test runner's environment.
    const CHILD: &str = "ION_TEST_NO_COLOR_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "view::tests::no_color_strips_colors_but_preserves_sgr_structure",
            ])
            .env(CHILD, "1")
            .env("NO_COLOR", "1")
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{output:?}"
        );
        return;
    }
    let mut frame = Frame::new(10, 2);
    let style = Style {
        fg: ERR.fg,
        bg: OK.fg,
        bold: true,
        ..THINK
    };
    frame.put_str(0, 0, "styled", style);
    let mut out = ShadowDiff::new(Vec::new());
    out.paint(frame).unwrap();
    let ansi = String::from_utf8(out.into_inner()).unwrap();
    assert!(ansi.contains("\x1b[1m\x1b[2m\x1b[3mstyled"), "{ansi:?}");
    assert!(
        !ansi.contains("\x1b[38;") && !ansi.contains("\x1b[48;"),
        "{ansi:?}"
    );
}

fn item(seq: u64, kind: ItemKind) -> Item {
    Item {
        id: ItemId {
            seq: Seq(seq),
            sub: 0,
        },
        kind,
    }
}

fn assistant(parts: Vec<ContentPart>) -> ItemKind {
    ItemKind::Assistant(Message {
        role: Role::Assistant,
        parts,
    })
}

fn call() -> ContentPart {
    ContentPart::ToolCall {
        id: "call".into(),
        name: "bash".into(),
        args: r#"{"command":"hidden argument"}"#.parse().unwrap(),
        replay: None,
    }
}

#[test]
fn history_uses_semantic_tools_and_prints_the_diagnostic_once() {
    let items = [
        item(
            1,
            assistant(vec![
                call(),
                ContentPart::ToolResult {
                    call_id: "call".into(),
                    name: "bash".into(),
                    text: "hidden result".into(),
                    images: vec![],
                    is_error: true,
                },
            ]),
        ),
        item(
            2,
            kind("bash", ToolStatus::Error, "failed once\nfull detail"),
        ),
    ];
    let rows = super::Viewport::default().rows(
        &ion_session::SessionId("test".into()),
        &items,
        &[],
        80,
        20,
        true,
    );
    assert_eq!(
        rows,
        [
            "× Bash src/**main**.rs · error",
            "  │ failed once",
            "  │ full detail"
        ]
    );
}

#[test]
fn sequential_tool_calls_share_spacing_but_not_a_batch() {
    let items = [
        item(
            1,
            ItemKind::User(Message {
                role: Role::User,
                parts: vec![ContentPart::Text("Start".into())],
            }),
        ),
        item(2, assistant(vec![call()])),
        item(3, kind("read", ToolStatus::Ok, "")),
        item(4, assistant(vec![call()])),
        item(5, kind("write", ToolStatus::Ok, "")),
        item(6, assistant(vec![ContentPart::Text("Done".into())])),
    ];
    let mut view = super::Viewport::default();
    view.set_geometry(
        80,
        false,
        false,
        ToolDisplay {
            grouped: false,
            inline_diffs: true,
        },
    );
    let rows = view.snapshot(&items, [&[]; 5], 20);
    assert_eq!(
        rows.iter().map(Row::text).collect::<Vec<_>>(),
        [
            "┃ Start",
            "",
            "• Read src/**main**.rs",
            "• Write src/**main**.rs",
            "",
            "Done"
        ]
    );
}

#[test]
fn clipped_small_edit_reports_omission_without_a_zero_count() {
    let edit = kind("edit", ToolStatus::Ok, "Edited");
    let capture = Preview {
        text: "@@ -1 +1 @@\n-before\n+after\n".into(),
        tail: None,
        clipped: true,
    };
    let rows = tool::render(&edit, 80, Detail::Inline(true), Some(&capture)).rows;
    assert_eq!(
        rows.last().unwrap().text(),
        "  │ … more lines clipped (Ctrl+O)"
    );
}

#[test]
fn streamed_thinking_only_adds_a_separator_when_an_answer_appears() {
    let mut rows = super::live::LiveRows::default();
    let mut live = ion_session::LiveTail {
        reasoning: "thought".into(),
        ..Default::default()
    };
    rows.update(&live, 80, true, false);
    assert_eq!(rows.len(), 1);
    live.text.push_str("reply");
    rows.update(&live, 80, true, true);
    assert_eq!(
        rows.slices()
            .into_iter()
            .flatten()
            .map(Row::text)
            .collect::<Vec<_>>(),
        ["thought", "", "reply"]
    );
    assert_eq!(rows.offset(1), None);
    assert_eq!(rows.row_at(super::live::LiveOffset::Text(0), 0), Some(2));
    rows.update(&live, 80, false, false);
    assert_eq!(rows.slices()[1][0].text(), "Thinking…");
    assert_eq!(rows.len(), 3);
}

#[test]
fn live_markdown_keeps_open_blocks_literal_and_offsets_in_source_bytes() {
    use super::live::{LiveOffset::*, LiveRows};
    let mut rows = LiveRows::default();
    let mut live = ion_session::LiveTail {
        text: "é intro\n```rust\n**literal**".into(),
        reasoning: "reason".into(),
        ..Default::default()
    };
    rows.update(&live, 80, true, false);
    let body = live.text.find("**literal**").unwrap();
    assert_eq!(rows.slices()[3][0].text(), "é intro");
    line(rows.slices()[4], "│ **literal**");
    assert_eq!(rows.offset(0), Some((Reasoning(0), 0)));
    assert_eq!(rows.offset(5), Some((Text(body), 0)));
    live.text += "\n``";
    rows.update(&live, 80, true, true);
    assert_eq!(rows.offset(5), Some((Text(body), 0)));
    assert_eq!(rows.offset(6), None);
    live.text += "`\n\n| A | B |\n|---|---|\n| x | y |\n";
    rows.update(&live, 80, true, true);
    assert_eq!(rows.offset(5), Some((Text(body), 0)));
    let header = live.text.find("| A").unwrap();
    line(rows.slices()[4], "| A | B |");
    assert_eq!(rows.offset(7), Some((Text(header), 0)));
    live.text += "\nend";
    rows.update(&live, 80, true, true);
    line(rows.slices()[3], "A │ B");
    line(rows.slices()[3], "x │ y");
    assert_eq!(rows.offset(7), Some((Text(header), 0)));
    assert_eq!(rows.offset(8), Some((Text(header), 1)));
    assert_eq!(rows.offset(11), Some((Text(live.text.len() - 3), 0)));
    assert_eq!(rows.offset(12), None);
}

#[test]
fn bare_references_have_the_same_boundaries_in_prose_and_cells() {
    let body = "Visit (https://example.com/a_(b)), README.md and /tmp/ion-tool-check.txt. 15/15 read/write";
    for source in [body.to_owned(), format!("| Result |\n| --- |\n| {body} |")] {
        let rows = markdown::render(&source, 120).rows;
        let row = line(&rows, body);
        let spans = |style| {
            row.spans
                .iter()
                .filter(|s| s.style == style)
                .map(|s| s.text.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(spans(LINK), ["https://example.com/a_(b)"]);
        assert_eq!(spans(CODE), ["README.md", "/tmp/ion-tool-check.txt"]);
    }
    let standalone = markdown::render("Makefile", 80);
    assert_eq!(standalone.rows[0].spans[0].style, CODE);
    let files = markdown::render(
        "main.rs:42:3, Dockerfile Makefile .gitignore style.css main.rs:no 12:30 example.com",
        100,
    );
    let paths: Vec<_> = files.rows[0]
        .spans
        .iter()
        .filter(|s| s.style == CODE)
        .map(|s| s.text.as_str())
        .collect();
    assert_eq!(
        paths,
        [
            "main.rs:42:3",
            "Dockerfile",
            "Makefile",
            ".gitignore",
            "style.css"
        ]
    );
    let literal = markdown::render("    https://example.com README.md", 80);
    assert!(literal.rows[0].spans.iter().all(|s| s.style.fg.is_none()));
}

#[test]
fn local_links_keep_their_destination_without_promising_navigation() {
    let body = "[**parser**](src/parser.rs#L42) [main.rs](main.rs) [log](/tmp/out:3:2)";
    for source in [body.to_owned(), format!("| File |\n| --- |\n| {body} |")] {
        let rows = markdown::render(&source, 100).rows;
        let row = line(
            &rows,
            "parser (src/parser.rs#L42) main.rs log (/tmp/out:3:2)",
        );
        assert!(row.spans.iter().any(|s| s.text == "parser" && s.style.bold));
        for target in ["src/parser.rs#L42", "main.rs", "/tmp/out:3:2"] {
            assert!(
                row.spans
                    .iter()
                    .any(|s| s.text.contains(target) && s.style == CODE)
            );
        }
    }
    let rows = markdown::render(
        "[a](javascript:foo/main.rs) [b](//host/x.md) [c](file:///tmp/x.md) [d](#section)",
        80,
    );
    assert_eq!(rows.rows[0].text(), "a b c d");
}

#[test]
fn images_keep_a_visible_placeholder_and_only_safe_destinations() {
    for (source, expected) in [
        ("![](plot.png)", "![image] (plot.png)"),
        (
            "![**chart**](https://example.org/a)",
            "![chart] (https://example.org/a)",
        ),
        ("![alt](javascript:bad)", "![alt]"),
        ("![](data:image/png,abc)", "![image]"),
        (
            "[![logo](./a.png)](https://example.org)",
            "![logo] (./a.png) (https://example.org)",
        ),
    ] {
        assert!(markdown::visible(source));
        assert_eq!(markdown::render(source, 80).rows[0].text(), expected);
    }
}

#[test]
fn markdown_wraps_list_and_quote_prefixes_in_nesting_order() {
    for (source, first, next) in [
        ("> - quoted text", "│ • quoted", "│   text"),
        ("- > quoted text", "• │ quoted", "  │ text"),
        ("1. > - > quoted text", "1. │ • │ quoted", "   │   │ text"),
    ] {
        let rows = markdown::render(source, first.chars().count() as u16).rows;
        assert_eq!(
            rows.iter().map(Row::text).collect::<Vec<_>>(),
            [first, next],
            "{source}"
        );
    }
}

#[test]
fn tables_keep_quote_and_list_prefixes_when_wrapped_or_stacked() {
    let source = "> - | A | B |\n>   |---|---|\n>   | abcdef | 123 |";
    for w in [80, 10, 6] {
        let rows = markdown::render(source, w).rows;
        assert!(rows[0].text().starts_with("│ • A"));
        assert!(rows[1..].iter().all(|row| row.text().starts_with("│   ")));
        for row in &rows {
            let text = row.text();
            assert!(crate::display::width(&text, w) <= usize::from(w));
            for cell in &row.cells {
                assert!(cell.bytes.start >= row.prefix);
                assert!(text[cell.bytes.clone()].chars().all(char::is_alphanumeric));
            }
        }
        if w == 80 {
            assert_eq!(rows[1].text(), "│   ───────┼────");
            assert_eq!(rows[2].text(), "│   abcdef │ 123");
        }
    }
}

#[test]
fn markdown_tables_retain_inline_styles_across_wraps_and_narrow_fallback() {
    let source = "| `File` | Note |\n| --- | ---: |\n| **ok** | `src/main.rs`<br>*see* [docs](https://example.com) |";
    for w in [80, 19, 2] {
        let rendered = markdown::render(source, w);
        let styled = |style| {
            rendered
                .rows
                .iter()
                .flat_map(|row| &row.spans)
                .filter(|s| s.style == style)
                .map(|s| s.text.trim())
                .collect::<String>()
        };
        assert_eq!(styled(Style { bold: true, ..CODE }), "File", "{w}");
        assert_eq!(styled(CODE), "src/main.rs", "{w}");
        assert_eq!(
            styled(LINK).replace(' ', ""),
            "docs(https://example.com)",
            "{w}"
        );
        assert!(styled(BOLD).ends_with("ok"));
        assert_eq!(
            styled(Style {
                italic: true,
                ..Default::default()
            }),
            "see"
        );
    }
}

#[test]
fn table_breaks_wrap_only_html_tags_inside_cells() {
    let src = "| A | B |\n|---|---|\n| a<br>b<BR/>c<br />d | x |\n\n| A | B |\n|---|---|\n| `<br>` | \\<br> |\n\nplain<br>text";
    let rows = markdown::render(src, 40).rows;
    let lines: Vec<_> = rows.iter().map(|r| r.text()).collect();
    assert_eq!(&lines[2..6], ["a │ x", "b │ ", "c │ ", "d │ "]);
    assert!(lines.iter().any(|s| s == "<br> │ <br>"));
    assert_eq!(lines.last().unwrap(), "plain<br>text");
}

#[test]
fn tables_align_columns_and_autolinks_are_plain_single_urls() {
    let rows = markdown::render("| Left | Right |\n| :--- | ---: |\n| 猫 | 4 |\n\n<https://example.com>\n\n[https://example.com/A](https://example.com/a)", 80).rows;
    assert_eq!(
        rows.iter().map(Row::text).collect::<Vec<_>>(),
        [
            "Left │ Right",
            "─────┼──────",
            "猫   │     4",
            "",
            "https://example.com",
            "",
            "https://example.com/A (https://example.com/a)",
        ]
    );
    assert_eq!(rows[4].spans[0].style, LINK);
    let mut frame = Frame::new(80, 10);
    frame.put_spans(0, 0, &rows[4].spans, 80);
    let mut out = ShadowDiff::new(Vec::new());
    out.paint(frame).unwrap();
    assert!(!out.into_inner().windows(3).any(|s| s == b"\x1b]8"));
}

#[test]
fn long_tool_targets_leave_room_for_plain_text_status() {
    let mut items = Vec::new();
    for (i, (status, full, short, narrow)) in [
        (ToolStatus::Unknown, "outcome unknown", "unknown", 12),
        (ToolStatus::Skipped, "skipped", "skip", 10),
        (ToolStatus::Error, "error", "err", 8),
    ]
    .into_iter()
    .enumerate()
    {
        let mut kind = kind("bash", status, "failed once");
        if let ItemKind::Tool { target, .. } = &mut kind {
            *target = Some("very-long-target/".repeat(10));
        }
        for (w, label) in [(30, full), (narrow, short)] {
            let rows = tool::render(&kind, w, Detail::Inline(true), None).rows;
            assert!(rows[0].text().ends_with(label), "{:?}", rows[0].text());
        }
        items.push(item(i as u64, kind));
    }
    let rows = tool::render_group(
        &items,
        30,
        false,
        false,
        &Default::default(),
        usize::MAX,
        None,
    )
    .rows;
    let wide = tool::render_group(&items, 80, false, false, &Default::default(), 1, None);
    assert_eq!(
        wide.rows[0].text(),
        "• 3 commands · 1 unknown · 1 failed · 1 skipped"
    );
    assert_eq!(rows[0].text(), "• 3 commands 1? 1! 1–");
    let narrow = tool::render_group(
        &items,
        10,
        false,
        false,
        &Default::default(),
        usize::MAX,
        None,
    )
    .rows;
    assert_eq!(narrow[0].text(), "3 1? 1! 1–");
    for (rows, labels, indent, skipped) in [
        (&rows, ["outcome unknown", "skipped", "error"], "  ", 3),
        (&narrow, ["unknown", "skip", "error"], "", 4),
    ] {
        for (i, label) in [1, skipped, skipped + 1].into_iter().zip(labels) {
            assert!(rows[i].text().ends_with(label), "{:?}", rows[i].text());
        }
        assert!(rows[2].text().starts_with(&format!("│ {indent}failed")));
        assert!(
            rows[skipped + 2]
                .text()
                .starts_with(&format!("  {indent}failed"))
        );
        if indent.is_empty() {
            assert_eq!(rows[3].text(), "│ once");
            assert_eq!(rows[skipped + 3].text(), "  once");
        }
    }
}

#[test]
fn shared_capture_refreshes_each_history_row_with_its_own_preview() {
    let span = ion_session::ArtifactRef {
        id: ion_session::ArtifactId("shared".into()),
        bytes: 100_000,
        sha256: [0; 32],
        complete: true,
    };
    for names in [["bash", "reader"], ["reader", "bash"]] {
        let items = names
            .into_iter()
            .enumerate()
            .map(|(i, name)| {
                let mut k = kind(name, ToolStatus::Ok, "pending");
                if let ItemKind::Tool { artifact, .. } = &mut k {
                    *artifact = Some(span.clone());
                }
                item(i as u64 + 1, k)
            })
            .collect::<Vec<_>>();
        let mut view = super::Viewport::default();
        let session = ion_session::SessionId("test".into());
        view.rows(&session, &items, &[], 80, 30, true);
        view.artifacts.enable();
        view.rows(&session, &items, &[], 80, 30, true);
        for _ in 0..2 {
            let req = view
                .artifacts
                .next()
                .expect("each row needs its own preview");
            view.artifact_loaded(
                req.item,
                Some(Preview {
                    text: if req.bash {
                        "shell head"
                    } else {
                        "reader head"
                    }
                    .into(),
                    tail: req.bash.then(|| "shell tail".into()),
                    clipped: true,
                }),
            );
        }
        let rows = view.rows(&session, &items, &[], 80, 30, true).join("\n");
        for marker in ["shell head", "reader head", "shell tail"] {
            assert_eq!(rows.matches(marker).count(), 1, "{rows}");
        }
        // Item IDs are local to a session. Reusing a viewport must not carry
        // a previous session's loaded text into these same revision numbers.
        let other = ion_session::SessionId("other".into());
        let rows = view.rows(&other, &items, &[], 80, 30, true).join("\n");
        assert!(!rows.contains("shell head") && !rows.contains("reader head"));
    }
}

#[test]
fn history_keeps_committed_failure_alongside_captured_output() {
    let err = "Child session closed early";
    let mut kind = kind(
        "subagent",
        ToolStatus::Error,
        &format!("{err}\npartial output"),
    );
    let id = ion_session::ArtifactId("captured".into());
    if let ItemKind::Tool { artifact, .. } = &mut kind {
        *artifact = Some(ion_session::ArtifactRef {
            id,
            bytes: 40,
            sha256: [0; 32],
            complete: false,
        });
    }
    let items = [item(1, kind)];
    let mut view = super::Viewport::default();
    let session = ion_session::SessionId("test".into());
    view.rows(&session, &items, &[], 80, 20, true);
    for (text, tail) in [
        ("partial output".to_owned(), None),
        (format!("partial output\n{err}"), None),
        ("partial output".to_owned(), Some(err.to_string())),
    ] {
        let separate = text == "partial output" && tail.is_none();
        view.artifact_loaded(
            items[0].id,
            Some(Preview {
                text,
                tail,
                clipped: false,
            }),
        );
        let rows = view.rows(&session, &items, &[], 80, 20, true);
        assert_eq!(rows.iter().filter(|r| r.contains(err)).count(), 1);
        assert!(rows.iter().any(|r| r == "  │ partial output"));
        assert!(!rows.iter().any(|r| r.contains("artifact")));
        if separate {
            assert_eq!(rows[1].trim_start(), format!("│ {err}"));
        }
    }
}

#[test]
fn live_container_fences_hold_partial_closers_without_rendering_them_as_code() {
    use super::{LiveRows, Projector};

    for (open, prefix) in [(" > ", "> "), ("12. ", "    "), ("> - ", ">   ")] {
        let mut rows = LiveRows::default();
        let mut live = ion_session::LiveTail {
            text: format!("Intro\n\n{open}```rust\n"),
            ..Default::default()
        };
        rows.update(&live, 80, false, false);
        live.text += &format!("{prefix}**literal**\n{prefix}``");
        rows.update(&live, 80, false, true);
        assert_eq!(Projector::live(&live).complete, "Intro\n\n");
        let held = rows.slices()[4];
        line(held, "│ **literal**");
        assert!(!held.iter().any(|row| row.text().contains('`')));
        live.text += "`\n";
        rows.update(&live, 80, false, true);
        assert!(Projector::live(&live).held.is_empty());
        assert!(rows.slices()[4].is_empty());
    }
}

#[test]
fn narrow_tool_rows_keep_diagnostics_and_fit() {
    let err = kind("bash", ToolStatus::Error, "first\nsecond");
    for w in 1..=24 {
        let rows = tool::render(&err, w, Detail::Expanded, None).rows;
        assert!(
            rows.iter()
                .all(|r| crate::display::width(&r.text(), w) <= usize::from(w))
        );
        if w >= 3 {
            assert!(rows[0].text().ends_with("err") || rows[0].text().ends_with("error"));
        }
        assert!(
            rows[1..]
                .iter()
                .map(|r| r.content())
                .collect::<String>()
                .contains("first"),
            "width {w}"
        );
    }
}

#[test]
fn scrolling_down_to_bottom_of_plain_live_tail_resumes_following() {
    let mut view = super::Viewport::default();
    view.set_geometry(80, false, false, ToolDisplay::default());
    // Plain streaming text taller than the viewport must resume following
    // (anchor == None) when scrolled back to the bottom.
    view.scroll_items(&[], 8, 4, -2);
    assert_eq!(view.anchor(), Some(super::Anchor::LiveTail { row: 2 }));
    view.scroll_items(&[], 8, 4, 2);
    assert_eq!(view.anchor(), None);
}
