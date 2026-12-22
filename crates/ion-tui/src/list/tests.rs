use super::*;

#[test]
fn arrows_wrap_only_with_focus_and_pages_clamp() {
    use crate::Key::*;
    assert_eq!(navigate(Up, Some(0), 5, 3), Some(4));
    assert_eq!(navigate(Down, Some(4), 5, 3), Some(0));
    assert_eq!(navigate(Up, None, 5, 3), Some(0));
    assert_eq!(navigate(Down, None, 0, 3), None);
    assert_eq!(navigate(PageDown, Some(0), 5, 3), Some(3));
    assert_eq!(navigate(PageDown, Some(3), 5, 3), Some(4));
    assert_eq!(navigate(PageUp, Some(1), 5, 3), Some(0));
    assert_eq!(navigate(Enter, Some(0), 5, 3), None);
}

fn text(frame: &Frame, y: usize) -> String {
    let w = usize::from(frame.size().0);
    frame.cells()[y * w..(y + 1) * w]
        .iter()
        .map(|c| c.ch)
        .collect()
}

#[test]
fn window_moves_only_at_an_edge_and_clamps_when_the_list_shrinks() {
    let mut win = Window::default();
    for (index, len, visible, range) in [
        (0, 12, 3, 0..3),
        (2, 12, 3, 0..3),
        (3, 12, 3, 1..4),
        (2, 12, 3, 1..4),
        (0, 12, 3, 0..3),
        (11, 12, 3, 9..12),
        (5, 6, 2, 4..6),
        (5, 6, 4, 2..6),
        (0, 0, 4, 0..0),
        (0, 0, 0, 0..0),
    ] {
        assert_eq!(win.reveal(index, len, visible), range);
    }
}

#[test]
fn clipping_keeps_the_active_marker_when_focus_moves() {
    let mut frame = Frame::new(12, 1);
    let row = ListRow {
        label: "long session name",
        detail: None,
        selected: false,
        available: true,
        active: true,
        elide_left: false,
    };
    paint_list(&mut frame, 0..1, 0, &[row], None);
    assert_eq!(text(&frame, 0), "  long se… ✓");
}

#[test]
fn descriptions_align_at_a_bounded_column_and_disappear_at_forty_cells() {
    let rows = [
        ListRow {
            label: "/model",
            detail: Some("Select a model"),
            selected: true,
            available: true,
            active: true,
            elide_left: false,
        },
        ListRow {
            label: "/an-extremely-long-unavailable-command",
            detail: None,
            selected: false,
            available: false,
            active: false,
            elide_left: false,
        },
    ];
    let mut frame = Frame::new(60, 3);
    paint_list(&mut frame, 1..3, 0, &rows, None);
    assert!(text(&frame, 1).starts_with("› /model ✓"));
    assert_eq!(
        text(&frame, 1)
            .chars()
            .take_while(|_| true)
            .collect::<Vec<_>>()[29],
        'S'
    );
    assert_eq!(
        text(&frame, 2)
            .chars()
            .take_while(|_| true)
            .collect::<Vec<_>>()[29],
        '·'
    );
    assert_eq!(frame.cells()[60].style, BRAND);
    assert_eq!(frame.cells()[62].style, SELECT);
    assert_eq!(frame.cells()[60 + 29].style, DIM);
    assert_eq!(frame.cells()[122].style, DIM);
    let mut narrow = Frame::new(40, 2);
    paint_list(&mut narrow, 0..2, 0, &rows, None);
    assert!(!text(&narrow, 0).contains("Select a model"));
    assert!(!text(&narrow, 1).contains("· unavailable"));
    assert!(text(&narrow, 1).starts_with("  /an-extremely-long-unavailable-command"));
}

#[test]
fn narrow_paths_keep_the_basename_and_empty_text_is_dimmed() {
    let row = ListRow {
        label: "@very/long/親/dir/file.rs",
        detail: None,
        selected: true,
        available: true,
        active: false,
        elide_left: true,
    };
    let mut frame = Frame::new(15, 3);
    paint_list(&mut frame, 0..1, 0, &[row], None);
    paint_list(&mut frame, 1..2, 0, &[], Some("Searching…"));
    paint_list(&mut frame, 2..3, 0, &[], Some("No matches"));
    assert_eq!(text(&frame, 0), "› …/dir/file.rs");
    assert_eq!(text(&frame, 1).trim_end(), "  Searching…");
    assert_eq!(text(&frame, 2).trim_end(), "  No matches");
    assert_eq!(frame.cells()[17].style, DIM);
}
