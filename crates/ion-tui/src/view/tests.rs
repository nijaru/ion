use ion_core::{Item, ItemId, ItemKind, Seq, ToolStatus};
use ion_wire::{ContentPart, Message, Role};

use crate::{Frame, ShadowDiff, Style};

use super::{
    artifact::Preview,
    markdown,
    project::Layout,
    row::Row,
    style::{ACCENT, BOLD, BRAND, DIM, ERR, OK, THINK, WARN},
    tool,
};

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
    assert_eq!(line(&rows, "Head").spans[0].style, BRAND);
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
        ("code", WARN),
        ("old", DIM),
    ] {
        assert!(
            prose
                .spans
                .iter()
                .any(|s| s.text == word && s.style == check)
        );
    }
    assert_eq!(line(&rows, "│ rust").spans[0].style, DIM);
    assert_eq!(line(&rows, "│   let x = 1;").spans[0].style, DIM);
    assert_eq!(line(&rows, "│ indent").spans[0].style, DIM);
    assert_eq!(line(&rows, "│ quote").spans[1].style, THINK);
    let link = line(&rows, "site (https://example.com) unsafe <b>x</b> �]8;;bad");
    assert!(
        link.spans
            .iter()
            .any(|s| s.text == " (https://example.com)" && s.style == DIM)
    );

    let mut frame = Frame::new(100, 20);
    for (y, row) in rows.iter().enumerate() {
        frame.put_spans(0, y as u16, &row.spans, 100);
    }
    let mut out = ShadowDiff::new(Vec::new());
    assert!(out.paint(frame).is_ok());
    let bytes = out.into_inner();
    assert!(!bytes.windows(2).any(|s| s == b"\x1b]"));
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
        call_id: "call".into(),
        tool: name.into(),
        target: Some("src/**main**.rs".into()),
        status,
        preview: text.into(),
        artifact: None,
        images: vec![],
    }
}

#[test]
fn tools_publish_capped_changes_and_keep_literal_full_detail() {
    let tool_kind = kind("edit", ToolStatus::Ok, "Edited");
    let capture = Preview {
        text: format!(
            "--- before\n+++ after\n@@ -1 +1,10 @@\n old context\n-**before**\n{}",
            (0..10)
                .map(|i| format!("+**line {i}**\n"))
                .collect::<String>()
        ),
        tail: None,
        clipped: false,
    };
    let rows = tool::render(&tool_kind, 80, false, Some(&capture)).rows;
    assert_eq!(rows.len(), 10);
    assert_eq!(rows[0].text(), "• edit src/**main**.rs (+10 -1)");
    assert_eq!(
        rows[0].spans.iter().map(|s| s.style).collect::<Vec<_>>(),
        [OK, BOLD, DIM, OK, DIM, ERR, DIM]
    );
    assert_eq!(rows[1].spans[1].style, ACCENT);
    assert_eq!(rows[2].spans[1].style, ERR);
    assert_eq!(rows[3].spans[1].style, OK);
    assert_eq!(rows[9].text(), "  │ … +4 more lines (Ctrl+O)");
    let rows = tool::render(&tool_kind, 80, true, Some(&capture)).rows;
    line(&rows, "  │ --- before");
    line(&rows, "  │  old context");
    assert_eq!(line(&rows, "  │ +**line 9**").spans[1].style, OK);

    let bash = kind("bash", ToolStatus::Ok, "# heading\n42\n\n**literal**\ntail");
    let rows = tool::render(&bash, 80, false, None).rows;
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
    let rows = tool::render(&err, 80, false, None).rows;
    assert_eq!(rows[0].spans[0].style, ERR);
    assert_eq!(line(&rows, "  │ *literal*").spans[1].style, ERR);
}

#[test]
fn compact_bash_discloses_a_clipped_line_only_when_it_does_not_fit() {
    let output = format!("{}suffix", "日".repeat(17));
    let bash = kind("bash", ToolStatus::Ok, &output);
    let compact = tool::render(&bash, 24, false, None).rows;
    line(&compact, "  │ … Ctrl+O for details");
    assert!(!compact[1].text().contains("suffix"));

    let detail = tool::render(&bash, 24, true, None).rows;
    assert!(detail.last().unwrap().text().ends_with("suffix"));

    let fitting = tool::render(&bash, 44, false, None).rows;
    assert_eq!(fitting.len(), 2);
    assert_eq!(fitting[1].text(), format!("  │ {output}"));
}

#[test]
fn user_turn_spacing_and_tool_arguments_preserve_raw_markdown() {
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
    let layout = Layout::new(&prompt, 80, false, false, false, None);
    assert!(layout.rows[0].spans.is_empty());
    let row = line(&layout.rows, "› **literal**");
    assert_eq!(row.spans[0].style, BRAND);
    assert_eq!(row.spans[1].style, BOLD);

    let tool_call = Item {
        id,
        kind: ItemKind::Assistant(Message {
            role: Role::Assistant,
            parts: vec![ContentPart::ToolCall {
                id: "call".into(),
                name: "bash".into(),
                args: r#"{"command":"**literal**"}"#.parse().unwrap_or_default(),
            }],
        }),
    };
    let layout = Layout::new(&tool_call, 80, true, false, false, None);
    line(&layout.rows, r#"bash {"command":"**literal**"}"#);
    assert!(
        Layout::new(&tool_call, 80, false, false, false, None)
            .rows
            .is_empty()
    );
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
    for (kind, w, first, next) in [
        (ItemKind::User(msg.clone()), 13, "› Check", "  function"),
        (ItemKind::Steer(msg), 19, "Steer › Check", "  function"),
    ] {
        let item = Item { id, kind };
        let layout = Layout::new(&item, w, false, false, true, None);
        assert_eq!(
            layout.rows.iter().map(Row::text).collect::<Vec<_>>(),
            [first, next, "  ", "  **raw**", "  "]
        );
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
    let tool = Layout::new(&tool, 80, false, false, true, None);
    let layout = Layout::new(&reply, 80, false, false, false, None);
    let rows = tool
        .rows
        .iter()
        .chain(&layout.rows)
        .map(Row::text)
        .collect::<Vec<_>>();
    assert_eq!(&rows[rows.len() - 3..], ["  │ diff-ok", "", "Looks good."]);
    assert_eq!(layout.starts, [0, 0]);
    let first = Layout::new(&reply, 80, false, false, true, None);
    assert_eq!(
        first.rows.iter().map(Row::text).collect::<Vec<_>>(),
        ["Looks good."]
    );
}
