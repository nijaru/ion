use ion_core::{Entry, LiveTail, OccurrenceId, Record, Seq, ToolStatus, TurnId};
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

    keys(&mut app, b"\x0f\x1b[102;6uneedle\x14");
    assert!(!app.thinking);
    assert!(app.actions.is_empty());
    assert_eq!(app.mode(), Mode::Viewer);
    let layout = app.dock_layout();
    let frame = app.frame(&layout);
    let header: String = frame.cells()[..80].iter().map(|c| c.ch).collect();
    assert!(header.starts_with("Search: needle_ · 1/2 · Enter/Shift+Enter · Esc close"));
    assert!(highlighted(&mut app).contains("+NeEdLe in diff"));
    keys(&mut app, b"\r");
    assert!(highlighted(&mut app).contains("NEEDLE in output"));
    keys(&mut app, b"\x07");
    assert!(highlighted(&mut app).contains("+NeEdLe in diff"));
    keys(&mut app, b"\x1b[13;2u");
    assert!(highlighted(&mut app).contains("NEEDLE in output"));
    keys(&mut app, b"\x1b[103;6u");
    assert!(highlighted(&mut app).contains("+NeEdLe in diff"));

    keys(&mut app, b"\x1b");
    assert_eq!(app.mode(), Mode::Viewer);
    assert!(highlighted(&mut app).is_empty());

    keys(&mut app, b"\x1b[102;6ucancel\x1b");
    assert!(app.search.is_none());
    assert_eq!(app.mode(), Mode::Viewer);
    keys(&mut app, b"\x1b");
    assert_eq!(app.mode(), Mode::Inline);
    assert_eq!(app.next_action(), None);
    assert_eq!(app.active, Some(TurnId(1)));
}

#[test]
fn history_find_starts_at_viewport_and_preserves_batched_navigation() {
    let mut app = TuiApp::new(64, 5);
    for seq in 1..=3 {
        tool(
            &mut app,
            seq,
            "bash",
            format!("needle {seq}\n{}", "tail\n".repeat(8)),
        );
    }
    keys(&mut app, b"\x0f\x1b[1;5H\x1b[102;6uneedle\r");
    assert!(highlighted(&mut app).contains("needle 2"));
    keys(&mut app, b"\x1b[27u\x1b[102;6uneedle\x04");
    assert!(highlighted(&mut app).contains("needle 2"));
    assert_eq!(app.mode(), Mode::Viewer);
    assert!(app.next_action().is_none());
}

#[test]
fn fullscreen_find_uses_the_pi_chord_and_returns_to_the_draft() {
    let mut app = TuiApp::new(80, 24);
    app.set_mode(Mode::Fullscreen);
    keys(&mut app, b"/draft");
    assert!(app.search.is_none());
    keys(&mut app, b"\x1b[102;6u/ny");
    assert_eq!(app.search.as_ref().unwrap().query, "/ny");
    keys(&mut app, b"\x1b");
    assert_eq!(app.mode(), Mode::Fullscreen);
    assert_eq!(app.composer().text(), "/draft");
    assert!(app.next_action().is_none());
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
    keys(&mut app, b"\x0f\x1b[102;6ualpha beta");
    app.update_search();
    let search = app.search.as_ref().unwrap();
    assert_eq!(search.len(), 1);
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
    keys(
        &mut app,
        b"\x0f\x1b[1;5H\x1b[102;6ua very long search phrase",
    );
    app.update_search();
    for (w, tail, escape) in [(10, "…rase", false), (16, "…phrase", true)] {
        app.resize(w, 8);
        let layout = app.dock_layout();
        let frame = app.frame(&layout);
        let header: String = frame.cells()[..usize::from(w)]
            .iter()
            .map(|c| c.ch)
            .collect();
        assert!(header.starts_with(&format!("?{tail} 1/2")), "{header:?}");
        assert_eq!(header.trim_end().ends_with("Esc"), escape, "{header:?}");
    }
}

#[test]
fn live_search_deltas_keep_committed_matches_and_update_live_highlights() {
    let mut app = TuiApp::new(80, 8);
    tool(&mut app, 1, "bash", "needle in history".into());
    for seq in 2..=520 {
        tool(&mut app, seq, "bash", "ordinary output".into());
    }
    keys(&mut app, b"\x0f\x1b[102;6uneedle\r");
    let committed = app.search.as_ref().unwrap().committed.as_ptr();
    assert_eq!(app.search.as_ref().unwrap().len(), 1);
    for (text, n) in [("partial nee", 0), ("partial needle", 1), ("replaced", 0)] {
        app.notice(Notice::Live {
            rev: Seq(520),
            turn: Some(TurnId(1)),
            tail: LiveTail {
                text: text.into(),
                ..LiveTail::default()
            },
        })
        .unwrap();
        app.update_live(crate::Paint::Stream);
        let _ = highlighted(&mut app);
        let search = app.search.as_ref().unwrap();
        assert_eq!(search.committed.as_ptr(), committed);
        assert_eq!(search.live.len(), n);
        if n != 0 {
            keys(&mut app, b"\r");
            assert_eq!(highlighted(&mut app), "partial needle");
        } else {
            assert!(highlighted(&mut app).contains("needle in history"));
        }
    }
    tool(&mut app, 521, "bash", "another needle".into());
    app.update_search();
    assert_eq!(app.search.as_ref().unwrap().committed.len(), 2);
}

#[test]
fn history_search_refreshes_when_an_artifact_arrives() {
    use ion_core::{ArtifactId, ArtifactRef};

    let mut app = TuiApp::new(80, 8);
    let id = ArtifactId("capture".into());
    app.notice(Notice::Committed(Record {
        seq: Seq(1),
        entry: Entry::ToolResult {
            turn: TurnId(1),
            occ: OccurrenceId {
                seq: Seq(0),
                idx: 0,
            },
            call_id: "call".into(),
            tool: "bash".into(),
            status: ToolStatus::Ok,
            model_view: "ordinary output".into(),
            artifact: Some(ArtifactRef {
                id: id.clone(),
                bytes: 16,
                sha256: [0; 32],
                complete: true,
            }),
            images: Vec::new(),
        },
    }))
    .unwrap();
    keys(&mut app, b"\x0f\x1b[102;6uneedle\r");
    assert_eq!(app.search.as_ref().unwrap().len(), 0);

    app.viewport.artifact_loaded(
        app.transcript.items()[0].id,
        id,
        Some(crate::view::artifact::Preview {
            text: "needle in capture".into(),
            tail: None,
            clipped: false,
        }),
    );
    app.update_search();
    assert_eq!(app.search.as_ref().unwrap().len(), 1);
    keys(&mut app, b"\r");
    assert!(highlighted(&mut app).contains("needle in capture"));
}

#[test]
fn search_does_not_cross_paragraphs_hard_breaks_or_live_parts() {
    use ion_core::AttemptId;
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
    keys(&mut app, b"\x0f\x1b[102;6u");
    for (keys_with_query, hits) in [
        (b"\x15alpha beta\r".as_slice(), 0),
        (b"\x15beta gamma\r", 0),
        (b"\x15delta epsilon\r", 0),
        (b"\x15delta\r", 1),
        (b"\x15epsilon\r", 1),
    ] {
        keys(&mut app, keys_with_query);
        assert_eq!(
            app.search.as_ref().unwrap().len(),
            hits,
            "{keys_with_query:?}"
        );
    }
}

#[test]
fn full_content_search_needs_a_snapshot_and_dedupes_preview_hits() {
    use std::rc::Rc;

    use ion_core::{
        Authority, Event, Journal, SessionId, SqliteHistory, SqliteJournal, TurnMachine, WallMs,
    };
    use ion_wire::{ContentPart, Message, ModelId, ModelRef, ProviderId, Role};

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("session.db");
    let mut db = SqliteJournal::open_new(&path, SessionId("find".into())).unwrap();
    let ev = Event::Submit {
        key: None,
        input: Message {
            role: Role::User,
            parts: vec![ContentPart::Text("alpha beta needle".into())],
        },
        authority: Authority::new(
            ModelRef {
                provider: ProviderId("p".into()),
                model: ModelId("m".into()),
            },
            Vec::new(),
            [0; 32],
        ),
        wall_ms: WallMs(1),
    };
    let plan = TurnMachine::step(&db.head().unwrap(), None, ev)
        .unwrap()
        .plan
        .unwrap();
    db.commit(plan).unwrap();
    let records = SqliteHistory::open(&path)
        .unwrap()
        .page(Seq(0), 16)
        .unwrap();
    drop(db);

    // Without a detached snapshot, full-content search stays disabled.
    let mut app = TuiApp::new(80, 8);
    keys(&mut app, b"\x0f\x1b[102;6uneedle\r");
    app.update_search();
    assert_eq!(app.search.as_ref().unwrap().len(), 0);

    // With the snapshot, a match already found in previewed rows counts once.
    let mut app = TuiApp::new(80, 8);
    app.history = Some(Rc::new(SqliteHistory::open(&path).unwrap()));
    for rec in &records {
        app.notice(Notice::Committed(rec.clone())).unwrap();
    }
    keys(&mut app, b"\x0f\x1b[102;6uneedle\r");
    app.update_search();
    let search = app.search.as_ref().unwrap();
    assert_eq!(search.len(), 1);
    assert!(search.hit().is_some());
    assert!(search.full.as_ref().is_some_and(|full| full.done));
}
