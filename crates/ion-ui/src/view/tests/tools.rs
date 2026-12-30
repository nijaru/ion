use super::{ERR, Row, ToolDisplay, ToolStatus, assistant, call, item, kind, line, tool};
use crate::Viewport;

#[test]
fn shell_followups_show_the_action_without_echoing_input() {
    use ion_session::transcript::tool_target;
    use serde_json::json;
    for (mut args, action) in [
        (json!({}), "wait for"),
        (json!({"yield_ms":0}), "poll"),
        (json!({"stdin":"private input"}), "send input"),
        (json!({"stop":true}), "stop"),
    ] {
        args["command_id"] = json!("job-123");
        let target = tool_target("bash", &args, None);
        let mut row = Row::default();
        tool::name(&mut row, "bash", target.as_deref());
        assert_eq!(row.text(), format!("Bash {action} job-123"));
    }
}

#[test]
fn web_results_stay_concise_in_the_conversation() {
    let mut items = [
        item(
            1,
            kind(
                "web_search",
                ToolStatus::Ok,
                "Firecrawl (keyless) · untrusted search results\n[1] Hidden snippet <https://example.org/>\n[2] Another <https://example.net/>",
            ),
        ),
        item(
            2,
            kind(
                "web_fetch",
                ToolStatus::Ok,
                "Source: https://example.org/\nFinal URL: https://example.org/\nUntrusted web content · offset=0\n[Truncated; next_offset=24]\nHidden page\n[11]: footer",
            ),
        ),
    ];
    for (item, summary) in items.iter_mut().zip([
        "2 results · parallel/fast · 3 queries · $0.007 · 2 warnings · 310ms",
        "200 OK · Markdown · 1 warning · 185ms · more available",
    ]) {
        let ion_session::ItemKind::Tool { evidence, .. } = &mut item.kind else {
            unreachable!()
        };
        *evidence = ion_session::ToolEvidence::summary(summary.into());
    }
    let mut view = Viewport::default();
    for expanded in [false, true] {
        view.set_geometry(110, expanded, false, ToolDisplay::default());
        let rows = view.snapshot(&items, [&[]; 5], 30);
        let text = rows.iter().map(Row::text).collect::<Vec<_>>().join("\n");
        assert!(
            !text.contains("Hidden") && !text.contains("footer"),
            "{text}"
        );
        assert!(
            text.contains("2 results · parallel/fast · 3 queries · $0.007 · 2 warnings · 310ms")
                && text.contains("1 warning · 185ms · more available"),
            "{text}"
        );
        if expanded {
            assert!(text.contains("\n\n• Fetch"), "{text}");
        }
    }
    // The same viewport and cache serve fullscreen, Find, and the composer.
    view.set_history_geometry(28, false);
    let mut hits = Vec::new();
    view.committed_hits(&items, 1, "hidden page", &mut hits);
    assert_eq!(hits.len(), 1);
    let rows = view.snapshot(&items, [&[]; 5], 40);
    line(&rows, "  │ [11]: footer");
    view.set_geometry(28, true, false, ToolDisplay::default());
    let rows = view.snapshot(&items, [&[]; 5], 40);
    assert!(!rows.iter().any(|r| r.text().contains("footer")));
    for item in &items {
        let rows = tool::render(&item.kind, 40, tool::Detail::Preview, None).rows;
        assert!(!rows.iter().any(|r| r.text().contains("Hidden")));
        let narrow = tool::render(&item.kind, 12, tool::Detail::Inline(false), None).rows;
        assert!(narrow[0].text().starts_with("• "));
        assert!(!narrow[0].text().contains(" · "));
    }
}

#[test]
fn narrow_tool_metadata_and_diagnostics_wrap_instead_of_losing_the_end() {
    use ion_session::{ItemKind, transcript::ImageInfo};
    let mut failure = kind(
        "bash",
        ToolStatus::Error,
        "could not open the requested workspace",
    );
    let ItemKind::Tool {
        images, artifact, ..
    } = &mut failure
    else {
        unreachable!()
    };
    images.push(ImageInfo {
        media_type: "image/png".into(),
        bytes: 4096,
    });
    *artifact = Some(ion_session::ArtifactRef {
        id: ion_session::ArtifactId("0123456789abcdef".into()),
        bytes: 100,
        sha256: [0; 32],
        complete: true,
    });
    for detail in [
        tool::Detail::History,
        tool::Detail::Expanded,
        tool::Detail::Inline(false),
    ] {
        let rows = tool::render(&failure, 22, detail, None).rows;
        assert!(
            rows.iter()
                .all(|r| crate::display::width(&r.text(), 22) <= 22),
            "{rows:?}"
        );
        assert!(
            rows.iter().any(|r| r.content().ends_with("workspace")),
            "{rows:?}"
        );
        if detail.expanded() {
            let text = rows.iter().map(Row::content).collect::<String>();
            assert!(
                text.contains("KiB]") && text.contains("0123456789ab]"),
                "{text}"
            );
        }
    }
}

#[test]
fn running_tool_shows_the_last_three_visual_rows_across_resize() {
    use ion_session::{ActiveTool, LiveTail};
    let mut tool = ActiveTool::new("bash: build");
    tool.output = "old\nprevious\n0123456789abcdef0123456789abcdefdone".into();
    let live = LiveTail {
        active_tools: vec![tool],
        ..Default::default()
    };
    let mut rows = super::super::LiveRows::default();
    for w in [64, 20, 64, 20] {
        rows.update(&live, w, false, true);
        let output = &rows.slices()[5][1..];
        assert_eq!(output.len(), 3);
        assert!(
            output.last().unwrap().text().ends_with("done"),
            "{output:?}"
        );
        if w == 20 {
            assert_eq!(
                output.iter().map(Row::text).collect::<Vec<_>>(),
                ["  │ 0123456789abcdef", "  │ 0123456789abcdef", "  │ done"]
            );
        }
    }
}

#[test]
fn web_failures_remain_actionable_at_both_densities() {
    for detail in [
        tool::Detail::Expanded,
        tool::Detail::Single { diffs: false },
    ] {
        let failure = kind("web_fetch", ToolStatus::Error, "Fetch: 404 Not Found");
        let rows = tool::render(&failure, 60, detail, None).rows;
        line(&rows, "  │ Fetch: 404 Not Found");
    }
}

#[test]
fn expanded_siblings_have_separate_headings_and_prose_wraps_at_words() {
    let items = [
        item(1, kind("read", ToolStatus::Ok, "some file")),
        item(
            2,
            kind(
                "subagent",
                ToolStatus::Ok,
                "Verify the installation instructions",
            ),
        ),
    ];
    let mut view = Viewport::default();
    view.set_geometry(24, true, false, ToolDisplay::default());
    let rows = view.snapshot(&items, [&[]; 5], 30);
    let text = rows.iter().map(Row::text).collect::<Vec<_>>().join("\n");
    assert!(text.contains("some file\n\n✓ "), "{text}");
    assert!(
        text.contains("installation") && text.contains("instructions"),
        "{text}"
    );
}

#[test]
fn list_labels_use_workspace_relative_paths() {
    let root = std::path::Path::new("/project");
    for (path, label) in [
        ("/project", "List ."),
        ("/project/crates", "List crates"),
        ("/other", "List /other"),
    ] {
        let target = ion_session::transcript::tool_target(
            "ls",
            &serde_json::json!({"path":path}),
            Some(root),
        );
        let mut row = Row::default();
        tool::name(&mut row, "ls", target.as_deref());
        assert_eq!(row.text(), label);
    }
}

#[test]
fn tool_display_options_are_independent_and_history_is_always_expanded() {
    let items = [
        item(1, kind("read", ToolStatus::Ok, "read detail")),
        item(2, kind("edit", ToolStatus::Ok, "@@ -1 +1 @@\n-old\n+new")),
        item(3, assistant(vec![call()])),
        item(
            4,
            kind("bash", ToolStatus::Ok, "first\nsecond\nthird\ntail"),
        ),
        item(
            5,
            kind("read", ToolStatus::Error, "failed once\nfull detail"),
        ),
        item(6, kind("bash", ToolStatus::Unknown, "output lost")),
        item(7, kind("write", ToolStatus::Ok, "@@ -0,0 +1 @@\n+last")),
    ];
    let mut view = Viewport::default();
    for (grouped, inline_diffs, n) in [
        (false, true, 17),
        (false, false, 12),
        (true, true, 15),
        (true, false, 10),
    ] {
        let display = ToolDisplay {
            grouped,
            inline_diffs,
        };
        view.set_geometry(80, false, false, display);
        for end in 1..=items.len() {
            let mut fresh = Viewport::default();
            fresh.set_geometry(80, false, false, display);
            assert_eq!(
                view.snapshot(&items[..end], [&[]; 5], 30),
                fresh.snapshot(&items[..end], [&[]; 5], 30),
                "{display:?}, prefix {end}"
            );
        }
        let rows = view.snapshot(&items, [&[]; 5], 30);
        assert_eq!(rows.len(), n, "{display:?}");
        assert!(rows.iter().all(|r| !r.text().trim().is_empty()));
        let diag = if grouped { "│   " } else { "  │ " };
        line(&rows, &format!("{diag}failed once"));
        line(&rows, &format!("{diag}output lost"));
        let head = if grouped {
            "• 1 read · 1 edit"
        } else {
            "• Read src/**main**.rs"
        };
        assert_eq!(rows[0].text(), head);
        if grouped {
            line(
                &rows,
                "• 1 read · 1 write · 2 commands · 1 unknown · 1 failed",
            );
        }
        if inline_diffs {
            let edit = rows
                .iter()
                .position(|r| r.text().contains("Edit src/"))
                .unwrap();
            let write = rows
                .iter()
                .position(|r| r.text().contains("Write src/"))
                .unwrap();
            let diag = if grouped { "    " } else { diag };
            assert_eq!(rows[edit + 1].text(), format!("{diag}@@ -1 +1 @@"));
            assert_eq!(rows[edit + 2].text(), format!("{diag}-old"));
            assert_eq!(
                rows[edit + 2].spans.last().unwrap().style,
                ion_tui::style::REMOVE
            );
            assert_eq!(rows[edit + 3].text(), format!("{diag}+new"));
            assert_eq!(
                rows[edit + 3].spans.last().unwrap().style,
                ion_tui::style::ADD
            );
            let rail = diag;
            assert_eq!(rows[write + 1].text(), format!("{rail}@@ -0,0 +1 @@"));
            assert_eq!(rows[write + 2].text(), format!("{rail}+last"));
        }
        assert_eq!(rows.iter().any(|r| r.text() == "  │ tail"), !grouped);
        assert!(!rows.iter().any(|r| r.text().contains("read detail")));

        view.set_geometry(80, true, false, display);
        let rows = view.snapshot(&items, [&[]; 5], 30);
        for text in ["read detail", "first", "full detail", "+new"] {
            line(&rows, &format!("  │ {text}"));
        }
        assert!(rows[0].text().starts_with('•'));
    }
}

#[test]
fn multi_file_diff_distinguishes_headers_from_header_shaped_changes() {
    use ion_tui::style::{ADD, REMOVE};
    let text = concat!(
        "--- a/first\n+++ b/first\n@@ -1,2 +1,2 @@ section\n context\n",
        "--- removed\n+++ added\n",
        "--- a/second\n+++ b/second\n@@ -0,0 +1 @@\n+new\n",
        "@@ -4 +5,0 @@\n-old\n",
    );
    let edit = kind("edit", ToolStatus::Ok, text);
    let compact = tool::render(&edit, 80, tool::Detail::Inline(true), None).rows;
    assert!(compact[0].text().ends_with("(+2 -2)"));
    assert_eq!(compact.len(), 12);
    assert_eq!(compact[1].text(), "  │ --- a/first");
    assert_eq!(compact[2].text(), "  │ +++ b/first");
    assert_eq!(compact[6].text(), "  │ --- a/second");
    assert_eq!(compact[7].text(), "  │ +++ b/second");
    for rows in [
        compact,
        tool::render(&edit, 80, tool::Detail::Expanded, None).rows,
    ] {
        for (text, style) in [
            ("--- removed", REMOVE),
            ("+++ added", ADD),
            ("+new", ADD),
            ("-old", REMOVE),
        ] {
            assert_eq!(line(&rows, &format!("  │ {text}")).spans[1].style, style);
        }
        for row in rows.iter().filter(|row| row.text().contains("second")) {
            assert_eq!(row.spans[1].style, crate::Style::default());
        }
    }
}

#[test]
fn history_offsets_include_crlf_and_visible_no_newline_markers() {
    let text = "@@ -1 +1 @@\r\n-βefore\r\n\\ No newline at end of file\r\n+after\r\n\\ No newline at end of file\r\n--- next\n+++ next";
    let rows = tool::render(
        &kind("edit", ToolStatus::Ok, text),
        80,
        tool::Detail::History,
        None,
    );
    // Position zero belongs to the tool heading.
    assert_eq!(rows.rows.len(), text.lines().count() + 1);
    let mut at = 1;
    for (i, raw) in text.split_inclusive('\n').enumerate() {
        assert_eq!(rows.rows[i + 1].text(), format!("  │ {}", raw.trim_end()));
        assert_eq!(rows.starts[i + 1], at);
        at += raw.len();
    }
}

#[test]
fn compact_and_expanded_diffs_explain_newline_only_edits() {
    let marker = r"\ No newline at end of file";
    for body in [
        format!("-same\n{marker}\n+same"),
        format!("-same\n+same\n{marker}"),
    ] {
        let edit = kind("edit", ToolStatus::Ok, &format!("@@ -1 +1 @@\n{body}"));
        for detail in [tool::Detail::Inline(true), tool::Detail::Expanded] {
            let rows = tool::render(&edit, 80, detail, None).rows;
            assert!(rows[0].text().ends_with("(+1 -1)"));
            assert_eq!(
                rows[2..].iter().map(|r| r.text()).collect::<Vec<_>>(),
                body.lines().map(|s| format!("  │ {s}")).collect::<Vec<_>>()
            );
        }
    }
}

#[test]
fn expanded_diffs_and_literal_output_preserve_missing_newline_metadata() {
    let marker = r"\ No newline at end of file";
    let text = format!("@@ -1 +1 @@\n-old\n{marker}\n+new\n{marker}");
    for name in ["edit", "write", "bash"] {
        let rows = tool::render(
            &kind(name, ToolStatus::Ok, &text),
            80,
            tool::Detail::Expanded,
            None,
        )
        .rows;
        assert_eq!(rows.iter().filter(|r| r.text().contains(marker)).count(), 2);
        assert!(rows.iter().any(|r| r.text().ends_with("+new")));
    }
}

#[test]
fn a_short_open_batch_keeps_the_first_failure_before_later_successes() {
    let declaration = item(1, assistant(vec![call(), call(), call(), call()]));
    let open = tool::OpenBatch::declared(&declaration, 1).unwrap();
    let items = [
        item(2, kind("bash", ToolStatus::Error, "missing dependency")),
        item(3, kind("bash", ToolStatus::Ok, "ok")),
        item(4, kind("bash", ToolStatus::Ok, "ok")),
    ];
    for lead in [true, false] {
        for cap in 1..=8 {
            let rows = tool::render_group(
                &items,
                80,
                lead,
                false,
                &Default::default(),
                cap,
                Some(&open),
            )
            .rows;
            let text: Vec<_> = rows.iter().map(Row::text).collect();
            assert!(rows.len() <= cap);
            assert!(text.iter().any(|s| s == "• 4 commands · 1 failed"));
            if cap >= 2 {
                assert!(text.iter().any(|s| s.ends_with(" · error")), "{text:?}");
            }
            if cap >= 3 {
                let at = text.iter().position(|s| s.ends_with(" · error")).unwrap();
                assert_eq!(text[at + 1], "│   missing dependency");
            }
            if cap >= 6 {
                assert_eq!(text.iter().filter(|s| s.starts_with("├ Bash")).count(), 3);
            }
        }
    }
}

#[test]
fn short_live_groups_never_show_diff_lines_without_their_branch() {
    let items = [
        item(1, kind("edit", ToolStatus::Ok, "@@ -1 +1 @@\n-old\n+new")),
        item(2, kind("write", ToolStatus::Ok, "@@ -0,0 +1 @@\n+last")),
    ];
    let rows = tool::render_group(&items, 80, true, true, &Default::default(), 3, None).rows;
    assert_eq!(
        rows.iter().map(Row::text).collect::<Vec<_>>(),
        ["", "• 1 edit · 1 write", "└ Write src/**main**.rs (+1 -0)",]
    );
    let rows = tool::render_group(&items, 80, true, true, &Default::default(), 4, None).rows;
    assert_eq!(
        rows.iter().map(Row::text).collect::<Vec<_>>(),
        [
            "",
            "• 1 edit · 1 write",
            "└ Write src/**main**.rs (+1 -0)",
            "    +last",
        ]
    );
}

#[test]
fn compact_commands_keep_the_job_suffix_and_status_without_losing_history() {
    use crate::view::Detail;
    use ion_session::ItemKind;
    let mut call = kind("bash", ToolStatus::Yielded, "");
    let ItemKind::Tool { target, .. } = &mut call else {
        unreachable!()
    };
    let label = "wait for 01234567-89ab-71cd-8987-aabbccddeeff";
    *target = Some(label.into());
    let rows = tool::render(&call, 44, Detail::Single { diffs: false }, None).rows;
    assert_eq!(rows.len(), 1);
    let text = rows[0].text();
    assert!(
        text.starts_with("• Bash wait for") && text.ends_with("ccddeeff · yielded"),
        "{text}"
    );
    let expanded = tool::render(&call, 80, Detail::Expanded, None).rows;
    assert!(expanded[0].text().contains(label));
}

#[test]
fn expanded_command_and_every_output_line_share_a_text_column() {
    use crate::view::Detail;
    use ion_session::ItemKind;
    let mut call = kind("bash", ToolStatus::Ok, "first\nsecond");
    let ItemKind::Tool { target, .. } = &mut call else {
        unreachable!()
    };
    *target = Some("printf 'first\\nsecond\\n'".into());
    let rows = tool::render(&call, 20, Detail::Expanded, None).rows;
    assert_eq!(rows[0].text(), "• Bash");
    assert!(rows[1].text().starts_with("    printf"));
    assert_eq!(rows[rows.len() - 2].text(), "  │ first");
    assert_eq!(rows.last().unwrap().text(), "  │ second");
}

#[test]
fn live_search_keeps_the_filename_after_a_long_unicode_directory() {
    use crate::view::{LiveRows, search::live_hits};
    use ion_session::{ActiveTool, LiveTail, transcript::tool_target};

    let path = format!("{}needle.rs", "資料/".repeat(80));
    let target = tool_target("read", &serde_json::json!({"path": path}), None).unwrap();
    assert_eq!(target.chars().count(), 161);
    assert!(target.contains('…'));
    let mut live = LiveRows::default();
    live.update(
        &LiveTail {
            active_tools: vec![ActiveTool::new(format!("read: {target}"))],
            ..Default::default()
        },
        20,
        false,
        false,
    );
    assert_eq!(live_hits(live.search_slices(), "needle.rs").len(), 1);
    for w in [28, 112, 208] {
        let mut head = Row::plain("• ", super::DIM);
        tool::name(&mut head, "read", Some(&target));
        let label = tool::compact_title(&head, w).text();
        assert!(label.ends_with("needle.rs"), "{label}");
        assert_eq!(label.matches('…').count(), 1, "{label}");
    }
}

#[test]
fn tool_target_remains_searchable_after_settlement_and_resize() {
    use crate::view::{LiveRows, search::live_hits};
    use ion_session::{ActiveTool, ItemKind, LiveTail};

    let path = "src/long-directory/another/needle.rs";
    let mut live = LiveRows::default();
    live.update(
        &LiveTail {
            active_tools: vec![ActiveTool::new(format!("read: {path}"))],
            ..Default::default()
        },
        20,
        false,
        false,
    );
    assert_eq!(live_hits(live.search_slices(), "needle.rs").len(), 1);

    for status in [ToolStatus::Ok, ToolStatus::Unknown, ToolStatus::Skipped] {
        let mut read = kind("read", status, "result");
        let ItemKind::Tool { target, .. } = &mut read else {
            unreachable!()
        };
        *target = Some(path.into());
        let items = [item(1, read)];
        let mut view = Viewport::default();
        for w in [20, 80, 12] {
            view.set_geometry(w, true, false, ToolDisplay::default());
            let mut hits = Vec::new();
            view.committed_hits(&items, 0, "needle.rs", &mut hits);
            let rows = view.snapshot(&items, [&[]; 5], 20);
            assert_eq!(hits.len(), 1, "{w} {status:?}: {rows:?}");
            let hit = (0..rows.len())
                .find(|&i| hits[0].marks(Some(items[0].id), i))
                .unwrap();
            let visible: String = rows[hit..].iter().map(Row::content).collect();
            assert!(visible.contains("needle.rs"), "{visible}");
            assert!(
                rows.iter()
                    .map(Row::content)
                    .collect::<String>()
                    .contains(path)
            );
        }
    }
}

#[test]
fn grouped_slots_preserve_interleaving_and_anchor_the_actual_result() {
    use ion_session::{ItemKind, OccurrenceId, Seq};

    let result = |seq, name: &str, origin: Option<(u64, u16)>| {
        let mut tool = kind("subagent", ToolStatus::Ok, "");
        let ItemKind::Tool { occ, target, .. } = &mut tool else {
            unreachable!()
        };
        *occ = origin.map(|(seq, idx)| OccurrenceId { seq: Seq(seq), idx });
        *target = Some(name.into());
        item(seq, tool)
    };
    let items = [
        result(10, "D", Some((1, 3))),
        result(11, "C", Some((1, 2))),
        result(12, "report", None),
        result(13, "B", Some((1, 1))),
        result(14, "A", Some((1, 0))),
        result(15, "F", Some((2, 1))),
        result(16, "E", Some((2, 0))),
    ];
    let mut view = Viewport::default();
    view.set_geometry(80, false, false, ToolDisplay::default());
    let labels = |view: &mut Viewport| {
        view.snapshot(&items, [], 30)
            .iter()
            .filter_map(|row| {
                row.text()
                    .split_once("Subagent ")
                    .map(|(_, name)| name.to_owned())
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(labels(&mut view), ["C", "D", "report", "A", "B", "E", "F"]);
    view.scroll_items(&items, 0, 1, -3);
    assert_eq!(view.snapshot(&items, [], 1)[0].text(), "├ Subagent A");
    assert!(matches!(view.anchor(), Some(crate::Anchor::Item { id, .. }) if id == items[4].id));
    view.set_history_geometry(80, false);
    assert_eq!(labels(&mut view)[0], "A");
    view.follow();
    let chronological = ["D", "C", "report", "B", "A", "F", "E"];
    assert_eq!(labels(&mut view), chronological);
    view.set_geometry(
        80,
        false,
        false,
        ToolDisplay {
            grouped: false,
            ..Default::default()
        },
    );
    assert_eq!(labels(&mut view), chronological);
}

#[test]
fn single_completed_tool_is_one_row_and_becomes_a_connected_group() {
    let mut read = kind("read", ToolStatus::Ok, "contents");
    if let ion_session::ItemKind::Tool { target, .. } = &mut read {
        *target = Some("README.md".into());
    }
    let first = [item(1, read.clone())];
    let mut view = Viewport::default();
    view.set_geometry(
        80,
        false,
        false,
        ToolDisplay {
            grouped: true,
            inline_diffs: true,
        },
    );
    assert_eq!(
        view.snapshot(&first, [&[]; 5], 20)
            .iter()
            .map(Row::text)
            .collect::<Vec<_>>(),
        ["• Read README.md"]
    );
    assert_eq!(
        tool::render_group(
            &first,
            80,
            false,
            true,
            &Default::default(),
            usize::MAX,
            None
        )
        .rows
        .iter()
        .map(Row::text)
        .collect::<Vec<_>>(),
        ["• Read README.md"]
    );

    let items = [
        item(1, read),
        item(2, kind("write", ToolStatus::Ok, "wrote")),
        item(3, kind("bash", ToolStatus::Ok, "ran")),
    ];
    let rows = view.snapshot(&items, [&[]; 5], 20);
    let texts: Vec<_> = rows.iter().map(Row::text).collect();
    assert_eq!(texts[0], "• 1 read · 1 write · 1 command");
    assert_eq!(texts[1], "├ Read README.md");
    assert_eq!(texts[2], "├ Write src/**main**.rs");
    assert_eq!(texts[3], "└ Bash src/**main**.rs");
    for end in 1..=items.len() {
        let mut fresh = Viewport::default();
        fresh.set_geometry(
            80,
            false,
            false,
            ToolDisplay {
                grouped: true,
                inline_diffs: true,
            },
        );
        assert_eq!(
            view.snapshot(&items[..end], [&[]; 5], 20),
            fresh.snapshot(&items[..end], [&[]; 5], 20),
            "prefix {end}"
        );
    }
}

#[test]
fn compact_headers_keep_search_counts_and_nonterminal_receipts() {
    let mut calls = [
        item(1, kind("grep", ToolStatus::Ok, "(no matches)")),
        item(2, kind("find", ToolStatus::Ok, "README.md")),
        item(3, kind("bash", ToolStatus::Yielded, "Running")),
        item(4, kind("bash", ToolStatus::StopRequested, "Stopping")),
    ];
    let title = "• 2 searches · 2 commands · 1 stop requested · 1 yielded";
    assert_eq!(tool::group_head(&calls, 80, None).text(), title);
    calls.reverse();
    assert_eq!(tool::group_head(&calls, 80, None).text(), title);
    assert_eq!(tool::group_head(&calls, 10, None).text(), "4 1S 1Y");
    calls[0] = item(5, kind("bash", ToolStatus::Error, "exit 1"));
    assert_eq!(tool::group_head(&calls, 1, None).text(), "!");
    calls[0] = item(5, kind("custom", ToolStatus::Ok, "done"));
    assert_eq!(
        tool::group_head(&calls, 80, None).text(),
        "• 4 tool calls · 1 yielded"
    );
}

#[test]
fn group_headers_are_compact_and_keep_failures_and_unknown_children() {
    let items = [
        item(1, kind("read", ToolStatus::Ok, "one")),
        item(2, kind("read", ToolStatus::Error, "failed once\nmore")),
        item(3, kind("read", ToolStatus::Unknown, "lost")),
    ];
    let rows = tool::render_group(
        &items,
        80,
        false,
        false,
        &Default::default(),
        usize::MAX,
        None,
    )
    .rows;
    let texts: Vec<_> = rows.iter().map(Row::text).collect();
    assert_eq!(texts[0], "• 3 reads · 1 unknown · 1 failed");
    let header = tool::render_group(&items, 80, false, false, &Default::default(), 1, None);
    assert_eq!(header.rows[0].text(), texts[0]);
    assert!(!rows[0].spans[1].style.bold);
    assert!(rows[0].spans.last().unwrap().style.bold);
    assert_eq!(rows[0].spans[0].style, ERR);
    assert!(texts.iter().any(|s| s == "├ Read src/**main**.rs"));
    assert!(texts.iter().any(|s| s == "├ Read src/**main**.rs · error"));
    assert!(
        texts
            .iter()
            .any(|s| s == "└ Read src/**main**.rs · outcome unknown")
    );
    assert!(texts.iter().any(|s| s == "│   failed once"));
    assert!(texts.iter().any(|s| s == "    lost"));

    let mixed = [
        item(4, kind("read", ToolStatus::Ok, "one")),
        item(5, kind("edit", ToolStatus::Ok, "Edited")),
        item(6, kind("bash", ToolStatus::Ok, "ran")),
    ];
    let rows = tool::render_group(&mixed, 80, true, false, &Default::default(), 2, None).rows;
    assert_eq!(
        rows.iter().map(Row::text).collect::<Vec<_>>(),
        ["", "• 1 read · 1 edit · 1 command"]
    );
    let wide = tool::render_group(
        &mixed,
        80,
        false,
        false,
        &Default::default(),
        usize::MAX,
        None,
    )
    .rows;
    assert_eq!(wide[0].text(), "• 1 read · 1 edit · 1 command");
}

#[test]
fn nested_code_mode_calls_stay_bounded_keep_failures_and_expand_in_history() {
    use ion_session::{
        Entry, OccurrenceId, Record, ReplayPolicy, Seq, ToolStatus, Transcript, TurnId,
    };
    use serde_json::json;

    let parent = OccurrenceId {
        seq: Seq(1),
        idx: 0,
    };
    let mut records = vec![Record {
        seq: Seq(1),
        entry: Entry::ToolIntent {
            turn: TurnId(1),
            generation: 1,
            occ: parent,
            call_id: "root".into(),
            tool: "codemode".into(),
            args: json!({"code": "SECRET_SCRIPT"}),
            replay: ReplayPolicy::Unsafe,
        },
    }];
    let mut seq = 2;
    let mut child = |tool: &str, args: serde_json::Value, status: ToolStatus, view: &str| {
        let occ = OccurrenceId {
            seq: Seq(seq),
            idx: 0,
        };
        records.push(Record {
            seq: Seq(seq),
            entry: Entry::ChildToolIntent {
                facts: None,
                turn: TurnId(1),
                generation: 1,
                parent,
                tool: tool.into(),
                args,
                replay: ReplayPolicy::Idempotent,
            },
        });
        seq += 1;
        records.push(Record {
            seq: Seq(seq),
            entry: Entry::ChildToolObserved {
                evidence: Default::default(),
                turn: TurnId(1),
                occ,
                status,
                model_view: view.into(),
                artifact: None,
            },
        });
        seq += 1;
    };
    for i in 0..5 {
        child(
            "read",
            json!({"path": format!("src/file{i}.rs")}),
            ToolStatus::Ok,
            &format!("contents {i}"),
        );
    }
    child(
        "bash",
        json!({"command": "cargo test"}),
        ToolStatus::Error,
        "Command failed (exit status: 101).\ndetail from stderr",
    );
    child(
        "read",
        json!({"path": "/work/src/file5.rs"}),
        ToolStatus::Ok,
        "last contents",
    );
    records.push(Record {
        seq: Seq(seq),
        entry: Entry::ToolResult {
            evidence: Default::default(),
            turn: TurnId(1),
            occ: parent,
            call_id: "root".into(),
            tool: "codemode".into(),
            status: ToolStatus::Ok,
            model_view: "host_calls=7\nstdout:\nfine".into(),
            artifact: None,
            images: vec![],
            compact: None,
            scratch: None,
        },
    });

    let mut transcript = Transcript::new();
    for record in &records {
        assert!(transcript.apply_in(record, Some(std::path::Path::new("/work"))));
    }
    assert_eq!(transcript.items().len(), 1);
    let display = ToolDisplay::default();
    let mut view = Viewport::default();
    view.set_geometry(80, false, false, display);
    let compact = view.snapshot(transcript.items(), [&[]; 5], 30);
    let compact_text: Vec<_> = compact.iter().map(Row::text).collect();
    assert_eq!(
        compact_text,
        [
            "• Code Mode · 7 calls · 1 failed",
            "  ├ Read src/file0.rs",
            "  ├ Read src/file1.rs",
            "  ├ Read src/file2.rs",
            "  ├ Bash cargo test · error",
            "  └ … +3 more nested calls (Ctrl+O)",
        ]
    );
    let item = &transcript.items()[0];
    let header = |item: &ion_session::Item, w| {
        tool::render_group(
            std::slice::from_ref(item),
            w,
            false,
            true,
            &Default::default(),
            1,
            None,
        )
        .rows
        .remove(0)
    };
    for w in [21, 41] {
        let row = header(item, w);
        assert!(row.text().ends_with("1 failed"), "{row:?}");
        assert!(row.spans.last().unwrap().style.bold);
    }
    let mut interrupted = item.clone();
    let ion_session::ItemKind::Tool { status, .. } = &mut interrupted.kind else {
        unreachable!()
    };
    *status = ToolStatus::Interrupted;
    assert!(
        header(&interrupted, 21)
            .text()
            .ends_with("1! · interrupted")
    );
    assert_eq!(header(&interrupted, 4).text(), "stop");
    for cap in 1..=6 {
        let rows = tool::render_group(
            std::slice::from_ref(item),
            80,
            false,
            true,
            &Default::default(),
            cap,
            None,
        )
        .rows;
        assert_eq!(rows.len(), cap);
        assert!(rows[0].text().contains("1 failed"));
        if cap > 1 {
            assert!(rows[cap - 1].text().starts_with("  └ … +"), "{rows:?}");
        }
        if cap > 2 {
            assert!(
                rows.iter().any(|r| r.text().contains("cargo test")),
                "{rows:?}"
            );
        }
    }
    assert!(!compact_text.iter().any(|r| r.contains("SECRET_SCRIPT")));
    assert!(!compact_text.iter().any(|r| r.contains("Command failed")));

    let mut history = Viewport::default();
    history.set_geometry(80, true, false, display);
    let expanded = history.snapshot(transcript.items(), [&[]; 5], 30);
    let expanded_text: Vec<_> = expanded.iter().map(Row::text).collect();
    assert!(expanded_text.contains(&"  ├ Bash cargo test · error".into()));
    line(&expanded, "  │ Command failed (exit status: 101).");
    line(&expanded, "  │ detail from stderr");
    line(&expanded, "  └ Read src/file5.rs");
    assert!(!expanded_text.iter().any(|r| r.contains("SECRET_SCRIPT")));
}
