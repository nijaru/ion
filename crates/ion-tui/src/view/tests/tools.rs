use super::{ERR, OK, Row, ToolDisplay, ToolStatus, assistant, call, item, kind, line, tool};
use crate::Viewport;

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
        (false, false, 8),
        (true, true, 14),
        (true, false, 9),
    ] {
        let display = ToolDisplay {
            grouped,
            inline_diffs,
        };
        view.set_geometry(80, false, false, display);
        let rows = view.render(&items, [&[]; 5], 30, None);
        assert_eq!(rows.len(), n, "{display:?}");
        assert!(!rows.iter().any(|r| r.text().trim().is_empty()));
        let diag = if grouped { "│ " } else { "  │ " };
        line(&rows, &format!("{diag}failed once"));
        line(&rows, &format!("{diag}output lost"));
        let head = if grouped {
            "● 6 tool calls · read 2, edit 1, bash 2, write 1 · 1 failed"
        } else {
            "• read src/**main**.rs"
        };
        assert_eq!(rows[0].text(), head);
        if inline_diffs {
            let edit = rows
                .iter()
                .position(|r| r.text().contains("edit src/"))
                .unwrap();
            let write = rows
                .iter()
                .position(|r| r.text().contains("write src/"))
                .unwrap();
            assert_eq!(rows[edit + 1].text(), format!("{diag}@@ -1 +1 @@"));
            assert_eq!(rows[edit + 2].text(), format!("{diag}-old"));
            assert_eq!(rows[edit + 2].spans.last().unwrap().style, ERR);
            assert_eq!(rows[edit + 3].text(), format!("{diag}+new"));
            assert_eq!(rows[edit + 3].spans.last().unwrap().style, OK);
            let rail = if grouped { "  " } else { diag };
            assert_eq!(rows[write + 1].text(), format!("{rail}@@ -0,0 +1 @@"));
            assert_eq!(rows[write + 2].text(), format!("{rail}+last"));
        }
        assert_eq!(
            rows.iter().any(|r| r.text() == "  │ tail"),
            inline_diffs && !grouped
        );
        assert!(!rows.iter().any(|r| r.text().contains("read detail")));

        view.set_geometry(80, true, false, display);
        let rows = view.render(&items, [&[]; 5], 30, None);
        for text in ["read detail", "first", "full detail", "+new"] {
            line(&rows, &format!("  │ {text}"));
        }
        assert!(rows[0].text().starts_with('•'));
    }
}

#[test]
fn grouped_layouts_reuse_children_and_refresh_the_header_and_last_branch() {
    use std::sync::Arc;
    let items = [
        item(1, kind("read", ToolStatus::Ok, "")),
        item(2, kind("read", ToolStatus::Ok, "")),
        item(3, kind("read", ToolStatus::Ok, "")),
        item(4, assistant(vec![call()])),
        item(5, kind("bash", ToolStatus::Error, "failed")),
    ];
    let mut view = Viewport::default();
    view.set_geometry(80, false, false, ToolDisplay::default());
    let [head, mid, last] = [0, 1, 2].map(|i| view.layout(&items[..3], i));
    assert!(Arc::ptr_eq(&head, &view.layout(&items[..3], 0)));
    assert!(Arc::ptr_eq(&mid, &view.layout(&items, 1)));
    assert!(!Arc::ptr_eq(&last, &view.layout(&items, 2)));
    assert!(
        view.layout(&items, 0).rows[0]
            .text()
            .contains("4 tool calls · read 3, bash 1 · 1 failed")
    );
}

#[test]
fn short_live_groups_never_show_diff_lines_without_their_branch() {
    let items = [
        item(1, kind("edit", ToolStatus::Ok, "@@ -1 +1 @@\n-old\n+new")),
        item(2, kind("write", ToolStatus::Ok, "@@ -0,0 +1 @@\n+last")),
    ];
    let refs: Vec<_> = items.iter().collect();
    let rows = tool::render_group(&refs, 80, true, true, &Default::default(), 3).rows;
    assert_eq!(
        rows.iter().map(Row::text).collect::<Vec<_>>(),
        [
            "● 2 tool calls · edit 1, write 1",
            "└ write src/**main**.rs (+1 -0)",
            "  @@ -0,0 +1 @@",
        ]
    );
}
