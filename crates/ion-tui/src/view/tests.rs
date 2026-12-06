use ion_core::{Item, ItemId, ItemKind, Seq, ToolStatus};
use ion_wire::{ContentPart, Message, Role};

use crate::{Frame, ShadowDiff, Style};

use super::{
    artifact::Preview,
    markdown,
    project::Layout,
    row::Row,
    style::{ACCENT, BOLD, BRAND, DIM, ERR, LINK, OK, THINK, WARN},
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
    let layout = Layout::new(&prompt, 80, false, false, true, None);
    assert!(layout.rows[0].spans.is_empty());
    let row = line(&layout.rows, "› **literal**");
    assert_eq!(row.spans[0].style, BRAND);
    assert_eq!(row.spans[1].style, BOLD);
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
        let layout = Layout::new(&item, w, false, false, false, None);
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
    let tool = Layout::new(&tool, 80, false, false, false, None);
    let layout = Layout::new(&reply, 80, false, false, true, None);
    let rows = tool
        .rows
        .iter()
        .chain(&layout.rows)
        .map(Row::text)
        .collect::<Vec<_>>();
    assert_eq!(&rows[rows.len() - 3..], ["  │ diff-ok", "", "Looks good."]);
    assert_eq!(layout.starts, [0, 0]);
    let first = Layout::new(&reply, 80, false, false, false, None);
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
    let rows = super::Viewport::default().rows(&items, &[], 80, 20, true);
    assert_eq!(
        rows,
        [
            "• bash src/**main**.rs · error",
            "  │ failed once",
            "  │ full detail"
        ]
    );
}

#[test]
fn spacing_skips_invisible_tool_call_items() {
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
    let rows = super::Viewport::default().rows(&items, &[], 80, 20, false);
    assert_eq!(
        rows,
        [
            "› Start",
            "",
            "• read src/**main**.rs",
            "• write src/**main**.rs",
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
    let rows = tool::render(&edit, 80, false, Some(&capture)).rows;
    assert_eq!(
        rows.last().unwrap().text(),
        "  │ … more lines clipped (Ctrl+O)"
    );
}

#[test]
fn grouped_tools_show_the_run_tree_diff_stats_and_error_summary() {
    let items = [
        item(
            1,
            kind("edit", ToolStatus::Ok, "@@ -1 +1,2 @@\n-old\n+new\n+line"),
        ),
        item(2, assistant(vec![call()])),
        item(
            3,
            kind("bash", ToolStatus::Error, "failed once\nfull detail"),
        ),
    ];
    let mut view = super::Viewport::default();
    view.set_geometry(80, false, false, tool::ToolDisplay::Grouped);
    let rows = view.render(&items, [&[]; 4], 20, None);
    assert_eq!(
        rows.iter().map(Row::text).collect::<Vec<_>>(),
        [
            "● 2 tool calls · edit 1, bash 1 · 1 failed",
            "├ edit src/**main**.rs (+2 -1)",
            "└ bash src/**main**.rs · failed once",
        ]
    );
    view.set_geometry(80, true, false, tool::ToolDisplay::Grouped);
    let rows = view.render(&items, [&[]; 4], 20, None);
    line(&rows, "  │ full detail");
    assert!(!rows[0].text().starts_with('●'));
}

#[test]
fn live_markdown_keeps_open_blocks_literal_and_offsets_in_source_bytes() {
    use super::live::{LiveOffset::*, LiveRows};
    let mut rows = LiveRows::default();
    let mut live = ion_core::LiveTail {
        text: "é intro\n```rust\n**literal**".into(),
        reasoning: "reason".into(),
        ..Default::default()
    };
    rows.update(&live, 80, true, false);
    let body = live.text.find("**literal**").unwrap();
    assert_eq!(rows.slices()[2][0].text(), "é intro");
    line(rows.slices()[3], "│ **literal**");
    assert_eq!(rows.offset(0), Some((Reasoning(0), 0)));
    assert_eq!(rows.offset(4), Some((Text(body), 0)));
    live.text += "\n``";
    rows.update(&live, 80, true, true);
    assert_eq!(rows.offset(4), Some((Text(body), 0)));
    assert_eq!(rows.offset(5), None);
    live.text += "`\n\n| A | B |\n|---|---|\n| x | y |\n";
    rows.update(&live, 80, true, true);
    assert_eq!(rows.offset(4), Some((Text(body), 0)));
    let header = live.text.find("| A").unwrap();
    line(rows.slices()[3], "| A | B |");
    assert_eq!(rows.offset(6), Some((Text(header), 0)));
    live.text += "\nend";
    rows.update(&live, 80, true, true);
    line(rows.slices()[2], "A │ B");
    line(rows.slices()[2], "x │ y");
    assert_eq!(rows.offset(6), Some((Text(header), 0)));
    assert_eq!(rows.offset(7), Some((Text(header), 1)));
    assert_eq!(rows.offset(10), Some((Text(live.text.len() - 3), 0)));
    assert_eq!(rows.offset(11), None);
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
            let rows = tool::render(&kind, w, false, None).rows;
            assert!(rows[0].text().ends_with(label), "{:?}", rows[0].text());
        }
        items.push(item(i as u64, kind));
    }
    let refs: Vec<_> = items.iter().collect();
    let rows = tool::render_group(&refs, 30, false, &Default::default()).rows;
    assert!(rows[0].text().contains("3 tool calls"));
    assert!(rows[0].text().ends_with("1 failed"));
    let narrow = tool::render_group(&refs, 10, false, &Default::default()).rows;
    assert!(narrow[0].text().starts_with('3') && narrow[0].text().ends_with("1!"));
    for (rows, labels) in [
        (&rows, ["outcome unknown", "skipped", "failed once"]),
        (&narrow, ["unknown", "skip", "error"]),
    ] {
        for (row, label) in rows[1..].iter().zip(labels) {
            assert!(row.text().ends_with(label), "{:?}", row.text());
        }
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
    let id = ion_core::ArtifactId("captured".into());
    if let ItemKind::Tool { artifact, .. } = &mut kind {
        *artifact = Some(ion_core::ArtifactRef {
            id: id.clone(),
            bytes: 40,
            sha256: [0; 32],
            complete: false,
        });
    }
    let items = [item(1, kind)];
    let mut view = super::Viewport::default();
    view.rows(&items, &[], 80, 20, true);
    for (text, tail) in [
        ("partial output".to_owned(), None),
        (format!("partial output\n{err}"), None),
        ("partial output".to_owned(), Some(err.to_string())),
    ] {
        let separate = text == "partial output" && tail.is_none();
        view.artifact_loaded(
            items[0].id,
            id.clone(),
            Some(Preview {
                text,
                tail,
                clipped: false,
            }),
        );
        let rows = view.rows(&items, &[], 80, 20, true);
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
        let mut live = ion_core::LiveTail {
            text: format!("Intro\n\n{open}```rust\n"),
            ..Default::default()
        };
        rows.update(&live, 80, false, false);
        live.text += &format!("{prefix}**literal**\n{prefix}``");
        rows.update(&live, 80, false, true);
        assert_eq!(Projector::live(&live).complete, "Intro\n\n");
        let held = rows.slices()[3];
        line(held, "│ **literal**");
        assert!(!held.iter().any(|row| row.text().contains('`')));
        live.text += "`\n";
        rows.update(&live, 80, false, true);
        assert!(Projector::live(&live).held.is_empty());
        assert!(rows.slices()[3].is_empty());
    }
}

#[test]
fn narrow_tool_rows_keep_diagnostics_and_fit() {
    let err = kind("bash", ToolStatus::Error, "first\nsecond");
    for w in 1..=24 {
        let rows = tool::render(&err, w, true, None).rows;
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
