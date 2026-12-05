use ion_core::{Entry, OccurrenceId, Record, ToolStatus, TurnId};
use ion_runtime::Notice;

use super::*;
use crate::{Decoder, Mode};

fn keys(app: &mut TuiApp, bytes: &[u8]) {
    let mut dec = Decoder::default();
    let mut events = dec.feed(bytes);
    if let Some(event) = dec.expire_escape() {
        events.push(event);
    }
    app.input(&mut events.into()).unwrap();
}

fn tool(app: &mut TuiApp, seq: u64, name: &str, output: String) {
    app.notice(Notice::Committed(Record {
        seq: Seq(seq),
        entry: Entry::ToolResult {
            turn: TurnId(1),
            occ: OccurrenceId {
                seq: Seq(0),
                idx: 0,
            },
            call_id: seq.to_string(),
            tool: name.into(),
            status: ToolStatus::Ok,
            model_view: output,
            artifact: None,
            images: Vec::new(),
        },
    }))
    .unwrap();
}

fn highlighted(app: &mut TuiApp) -> String {
    let layout = app.dock_layout();
    app.frame(&layout)
        .cells()
        .iter()
        .filter(|c| c.style.reverse)
        .map(|c| c.ch)
        .collect()
}

#[test]
fn history_search_jumps_between_expanded_diff_and_tool_rows() {
    let mut app = TuiApp::new(80, 7);
    tool(
        &mut app,
        1,
        "edit",
        "@@ -0,0 +1,10 @@\n".to_owned() + &"+ordinary\n".repeat(9) + "+NeEdLe in diff",
    );
    tool(
        &mut app,
        2,
        "bash",
        "NEEDLE in output\na\nb\nc\nd\ne\nf\ng\n".into(),
    );
    assert_eq!(app.active, Some(TurnId(1)));

    keys(&mut app, b"\x0f/needle");
    assert_eq!(app.mode(), Mode::Viewer);
    let layout = app.dock_layout();
    let frame = app.frame(&layout);
    let header: String = frame.cells()[..80].iter().map(|c| c.ch).collect();
    assert!(header.starts_with("Search: needle_ · 1/2 · Enter jump · Esc clear"));

    keys(&mut app, b"\r");
    assert!(highlighted(&mut app).contains("+NeEdLe in diff"));
    keys(&mut app, b"n");
    assert!(highlighted(&mut app).contains("NEEDLE in output"));
    keys(&mut app, b"n");
    assert!(highlighted(&mut app).contains("+NeEdLe in diff"));
    keys(&mut app, b"N");
    assert!(highlighted(&mut app).contains("NEEDLE in output"));

    keys(&mut app, b"\x1b");
    assert_eq!(app.mode(), Mode::Viewer);
    assert!(highlighted(&mut app).is_empty());

    keys(&mut app, b"/cancel\x1b");
    assert!(app.search.is_none());
    assert_eq!(app.mode(), Mode::Viewer);
    keys(&mut app, b"\x1b");
    assert_eq!(app.mode(), Mode::Inline);
    assert_eq!(app.next_action(), None);
    assert_eq!(app.active, Some(TurnId(1)));
}

#[test]
fn wrapped_phrase_jumps_to_its_starting_row() {
    let mut app = TuiApp::new(24, 5);
    tool(
        &mut app,
        1,
        "bash",
        "before\n0123456789 Alpha BETA gamma\nafter".into(),
    );
    keys(&mut app, b"\x0f/alpha beta\r");
    let search = app.search.as_ref().unwrap();
    assert_eq!(search.hits.len(), 1);
    let layout = app.dock_layout();
    let frame = app.frame(&layout);
    let top: String = frame.cells()[24..48].iter().map(|c| c.ch).collect();
    assert!(top.contains("0123456789 Alpha"), "{top:?}");
    assert!(highlighted(&mut app).contains("Alpha"));
}

#[test]
fn narrow_search_header_keeps_escape_visible() {
    let mut app = TuiApp::new(24, 8);
    keys(&mut app, b"\x0f/a very long search phrase");
    for confirm in [false, true] {
        if confirm {
            keys(&mut app, b"\r");
        }
        let layout = app.dock_layout();
        let frame = app.frame(&layout);
        let header: String = frame.cells()[..24].iter().map(|c| c.ch).collect();
        assert!(
            header.starts_with("Search: ") && header.trim_end().ends_with("Esc"),
            "{header:?}"
        );
    }
}
