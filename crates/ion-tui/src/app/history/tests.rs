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
fn narrow_search_header_keeps_query_before_count_and_hints() {
    let query = "a very long search phrase";
    let mut app = TuiApp::new(24, 8);
    tool(&mut app, 1, "bash", query.into());
    tool(&mut app, 2, "bash", query.into());
    keys(&mut app, b"\x0f/a very long search phrase");
    for confirm in [false, true] {
        if confirm {
            keys(&mut app, b"\r");
        }
        for (w, tail, escape) in [(10, "…rase", false), (16, "…phrase", true)] {
            app.resize(w, 8);
            let layout = app.dock_layout();
            let frame = app.frame(&layout);
            let header: String = frame.cells()[..usize::from(w)]
                .iter()
                .map(|c| c.ch)
                .collect();
            assert!(header.starts_with(&format!("/{tail} 1/2")), "{header:?}");
            assert_eq!(header.trim_end().ends_with("Esc"), escape, "{header:?}");
        }
    }
}

#[test]
fn search_does_not_cross_paragraphs_hard_breaks_or_live_parts() {
    use ion_core::{AttemptId, LiveTail};
    use ion_wire::{ContentPart, Message, Role, StopReason};

    let mut app = TuiApp::new(24, 9);
    let turn = TurnId(1);
    app.thinking = true;
    app.notice(Notice::Committed(Record {
        seq: Seq(1),
        entry: Entry::AssistantCommitted {
            turn,
            attempt: AttemptId(1),
            input_rev: Seq(0),
            msg: Message {
                role: Role::Assistant,
                parts: vec![ContentPart::Text("alpha\n\nbeta  \ngamma".into())],
            },
            stop: StopReason::EndTurn,
            usage: None,
            response_id: None,
        },
    }))
    .unwrap();
    app.notice(Notice::Live {
        rev: Seq(1),
        turn: Some(turn),
        tail: LiveTail {
            reasoning: "delta".into(),
            text: "epsilon".into(),
            ..Default::default()
        },
    })
    .unwrap();
    app.update_live(crate::Paint::Stream);
    keys(&mut app, b"\x0f");
    for (keys_with_query, hits) in [
        (b"/alpha beta\r".as_slice(), 0),
        (b"/beta gamma\r", 0),
        (b"/delta epsilon\r", 0),
        (b"/delta\r", 1),
        (b"/epsilon\r", 1),
    ] {
        keys(&mut app, keys_with_query);
        assert_eq!(
            app.search.as_ref().unwrap().hits.len(),
            hits,
            "{keys_with_query:?}"
        );
    }
}
