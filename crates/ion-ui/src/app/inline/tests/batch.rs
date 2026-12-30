use std::time::Duration;

use ion_session::{ActiveTool, LiveTail, ReplayPolicy, ToolFacts};

use super::{resize::Terminal, *};
use crate::Mode;

const TURN: TurnId = TurnId(1);
const SIBLINGS: [&str; 4] = [
    "├ Read crates/ion-harness/src/prompt.rs",
    "├ Code Mode · 2 calls",
    "│ ├ Find crates/**/tests/*.rs",
    "│ └ Grep SessionActor in crates/ion-session/src",
];

const CHILDREN: [&str; 6] = ["Atlas", "Birch", "Coral", "Delta", "Ember", "Fjord"];

fn children(app: &mut TuiApp, n: usize) {
    let mut record = batch_record(TURN, &vec!["subagent"; n]);
    let Entry::AssistantCommitted { facts, .. } = &mut record.entry else {
        unreachable!()
    };
    *facts = CHILDREN[..n]
        .iter()
        .map(|name| ToolFacts::Label((*name).into()))
        .collect();
    app.notice(Notice::Committed(record)).unwrap();
    app.live(
        TURN,
        Seq(1),
        LiveTail {
            active_tools: CHILDREN[..n]
                .iter()
                .enumerate()
                .map(|(idx, name)| ActiveTool {
                    occ: Some(OccurrenceId {
                        seq: Seq(1),
                        idx: idx as u16,
                    }),
                    label: format!("subagent: {name}"),
                    output: format!("discard\n{name} one\n{name} two\n{name} latest"),
                })
                .collect(),
            ..Default::default()
        },
    );
}

#[test]
fn live_batch_completions_replace_the_declared_branch_in_place() {
    for mode in [Mode::Inline, Mode::Fullscreen] {
        let term = Terminal(vt100::Parser::new(32, 100, 128).into());
        let mut out = ShadowDiff::new(&term);
        let mut app = TuiApp::new(100, 32);
        app.set_mode(mode);
        let mut now = Instant::now();
        app.render(now, &mut out).unwrap();
        children(&mut app, 6);
        let mut top = None;
        let order = [1, 4, 5, 0, 3, 2];
        for done in 0..=order.len() {
            if done > 0 {
                tool(&mut app, 1, order[done - 1] + 1, "subagent");
            }
            now += Duration::from_millis(100);
            app.render(now, &mut out).unwrap();
            let rows = term.rows();
            let screen = rows[rows.len() - 32..]
                .iter()
                .map(|s| s.trim())
                .collect::<Vec<_>>();
            let at = screen.iter().position(|s| *s == "• 6 subagents").unwrap();
            if done < order.len() {
                assert_eq!(at, *top.get_or_insert(at));
            }
            assert_eq!(
                &screen[at + 1..at + 7],
                &[
                    "├ Subagent Atlas",
                    "├ Subagent Birch",
                    "├ Subagent Coral",
                    "├ Subagent Delta",
                    "├ Subagent Ember",
                    "└ Subagent Fjord",
                ],
                "{mode:?}, {done} completed"
            );
            assert_eq!(screen.iter().filter(|s| s.contains("Subagent")).count(), 6);
        }
    }
}

#[test]
fn grouped_publication_finishes_when_child_edits_outnumber_cached_previews() {
    let mut app = TuiApp::new(100, 32);
    app.ui.tool_display.grouped = true;
    app.ui.tool_display.inline_diffs = true;
    app.session.viewport.artifacts.enable();
    app.notice(Notice::Committed(batch_record(TURN, &["codemode"; 3])))
        .unwrap();
    for i in 0..257 {
        let seq = Seq(2 + 2 * i);
        app.notice(Notice::Committed(Record {
            seq,
            entry: Entry::ChildToolIntent {
                turn: TURN,
                generation: 1,
                parent: OccurrenceId {
                    seq: Seq(1),
                    idx: (i / 128) as u16,
                },
                tool: "edit".into(),
                facts: None,
                args: serde_json::json!({}),
                replay: ReplayPolicy::Unsafe,
            },
        }))
        .unwrap();
        app.notice(Notice::Committed(Record {
            seq: Seq(seq.0 + 1),
            entry: Entry::ChildToolObserved {
                turn: TURN,
                occ: OccurrenceId { seq, idx: 0 },
                status: ToolStatus::Ok,
                model_view: String::new(),
                evidence: ion_session::ToolEvidence::publication(vec![format!("{i}.rs")]),
                artifact: Some(ion_session::ArtifactRef {
                    id: ion_session::ArtifactId("shared".into()),
                    bytes: 100_000,
                    complete: true,
                    sha256: [0; 32],
                }),
            },
        }))
        .unwrap();
    }
    for call in 1..=3 {
        tool(&mut app, 1, call, "codemode");
    }
    app.session.next_item = 1;
    let mut loaded = std::collections::HashSet::new();
    for _ in 0..20 {
        if app.stage_publication(ItemGroup::Tool) {
            let p = app.session.publication.take().unwrap();
            assert!(p.end > app.session.next_item);
            app.session.next_item = p.end;
            if p.end == app.transcript().items().len() {
                break;
            }
        }
        while let Some(req) = app.session.viewport.artifacts.next() {
            assert!(loaded.insert(req.item), "group evicted its own preview");
            app.session.viewport.artifact_loaded(req.item, None);
        }
    }
    assert_eq!(loaded.len(), 257);
    assert_eq!(app.session.next_item, app.transcript().items().len());
}

#[test]
fn paged_replay_orders_branches_but_changes_keeps_publication_ids() {
    let mut app = TuiApp::new(100, 32);
    let term = Terminal(vt100::Parser::new(32, 100, 128).into());
    let mut out = ShadowDiff::new(&term);
    let now = Instant::now();
    app.render(now, &mut out).unwrap();
    app.session.replay_through = Seq(3);
    let mut record = batch_record(TURN, &["write", "write"]);
    let Entry::AssistantCommitted { facts, msg, .. } = &mut record.entry else {
        unreachable!()
    };
    *facts = ["a.rs", "b.rs"].map(|s| ToolFacts::Label(s.into())).into();
    for part in &mut msg.parts {
        if let ion_ai::ContentPart::ToolCall { id, .. } = part {
            *id = "same".into();
        }
    }
    app.committed(&record, true, &());
    for (seq, idx, path) in [(2, 1, "b.rs"), (3, 0, "a.rs")] {
        let result = Record {
            seq: Seq(seq),
            entry: Entry::ToolResult {
                turn: TURN,
                occ: OccurrenceId { seq: Seq(1), idx },
                call_id: "same".into(),
                tool: "write".into(),
                status: ToolStatus::Ok,
                model_view: String::new(),
                evidence: ion_session::ToolEvidence::publication(vec![path.into()]),
                artifact: None,
                compact: None,
                scratch: None,
                images: vec![],
            },
        };
        app.committed(&result, true, &());
        app.render(now + Duration::from_millis(100 * seq), &mut out)
            .unwrap();
        if seq == 2 {
            assert_eq!(app.session.next_item, 1, "partial group entered scrollback");
        }
    }
    let rows = term.rows();
    let writes: Vec<_> = rows
        .iter()
        .filter(|s| s.contains("Write "))
        .map(|s| s.trim())
        .collect();
    assert_eq!(writes, ["├ Write a.rs", "└ Write b.rs"]);
    app.review_changes();
    let changes = &app.session.menu.as_ref().unwrap().all_rows;
    assert_eq!(changes.len(), 2);
    for (change, seq, path) in [(&changes[0], 3, "a.rs"), (&changes[1], 2, "b.rs")] {
        let crate::app::commands::Choice::PublishedChange { id, .. } = change.id else {
            unreachable!()
        };
        assert_eq!(id.seq, Seq(seq));
        assert_eq!(app.transcript().change_paths(id).unwrap(), [path]);
    }
}

#[test]
fn live_batch_disclosure_shows_each_running_child_tail_in_place() {
    for mode in [Mode::Inline, Mode::Fullscreen] {
        let term = Terminal(vt100::Parser::new(36, 100, 128).into());
        let mut out = ShadowDiff::new(&term);
        let mut app = TuiApp::new(100, 36);
        app.set_mode(mode);
        let mut now = Instant::now();
        app.render(now, &mut out).unwrap();
        children(&mut app, 3);
        for (expanded, finish) in [(false, false), (true, false), (true, true), (false, false)] {
            if app.expanded() != expanded {
                app.key(crate::Key::Ctrl('o'));
            }
            if finish {
                tool(&mut app, 1, 2, "subagent");
            }
            now += Duration::from_millis(100);
            app.render(now, &mut out).unwrap();
            let rows = term.rows();
            let shown = rows[rows.len() - 36..]
                .iter()
                .map(|s| s.trim())
                .filter(|s| s.contains("Subagent") || s.starts_with('│'))
                .collect::<Vec<_>>();
            if expanded {
                let mut expected = vec![
                    "• Subagent Atlas",
                    "│ Atlas one",
                    "│ Atlas two",
                    "│ Atlas latest",
                ];
                if !finish {
                    expected.extend([
                        "• Subagent Birch",
                        "│ Birch one",
                        "│ Birch two",
                        "│ Birch latest",
                    ]);
                } else {
                    expected.push("✓ Subagent Birch");
                }
                expected.extend([
                    "• Subagent Coral",
                    "│ Coral one",
                    "│ Coral two",
                    "│ Coral latest",
                ]);
                assert_eq!(shown, expected, "{mode:?}");
            } else {
                assert_eq!(
                    shown,
                    ["├ Subagent Atlas", "├ Subagent Birch", "└ Subagent Coral"]
                );
            }
        }
    }
}

#[test]
fn fullscreen_can_scroll_to_the_last_running_child_before_any_result() {
    let term = Terminal(vt100::Parser::new(10, 80, 128).into());
    let mut out = ShadowDiff::new(&term);
    let mut app = TuiApp::new(80, 10);
    app.set_mode(Mode::Fullscreen);
    let mut now = Instant::now();
    app.render(now, &mut out).unwrap();
    children(&mut app, 6);
    app.key(crate::Key::Ctrl('o'));
    for delta in [0, -3, 3] {
        if delta != 0 {
            app.scroll(delta);
        }
        now += Duration::from_millis(100);
        app.render(now, &mut out).unwrap();
        let rows = term.rows();
        let screen = &rows[rows.len() - 10..];
        assert_eq!(
            screen.iter().any(|s| s.contains("Fjord latest")),
            delta > 0,
            "{delta}: {screen:?}"
        );
    }
}

#[test]
fn short_disclosure_shares_spare_rows_after_all_titles() {
    let mut app = TuiApp::new(100, 32);
    children(&mut app, 3);
    tool(&mut app, 1, 2, "subagent");
    app.key(crate::Key::Ctrl('o'));
    app.update_live(crate::Paint::Immediate);
    app.set_view_geometry();
    let session = &mut app.session;
    let live = &session.live_rows;
    let window = session
        .viewport
        .batch_window(session.transcript.items(), live, 5)
        .unwrap();
    assert_eq!(
        live.window_rows(&window).map(Row::text).collect::<Vec<_>>(),
        [
            "• Subagent Atlas",
            "  │ Atlas latest",
            "✓ Subagent Birch",
            "• Subagent Coral",
            "  │ Coral latest",
        ]
    );
}

fn batch(app: &mut TuiApp, last: &str) {
    let mut record = batch_record(TURN, &["read", "codemode", last]);
    let Entry::AssistantCommitted { facts, .. } = &mut record.entry else {
        unreachable!()
    };
    *facts = vec![
        ToolFacts::Label("crates/ion-harness/src/prompt.rs".into()),
        ToolFacts::Group,
        ToolFacts::Other,
    ];
    app.notice(Notice::Committed(record)).unwrap();
    tool(app, 1, 1, "read");
    for (seq, name, target) in [
        (3, "find", "crates/**/tests/*.rs"),
        (5, "grep", "SessionActor in crates/ion-session/src"),
    ] {
        app.notice(Notice::Committed(Record {
            seq: Seq(seq),
            entry: Entry::ChildToolIntent {
                turn: TURN,
                generation: 1,
                parent: OccurrenceId {
                    seq: Seq(1),
                    idx: 1,
                },
                tool: name.into(),
                facts: Some(Box::new(ToolFacts::Label(target.into()))),
                args: serde_json::json!({}),
                replay: ReplayPolicy::Idempotent,
            },
        }))
        .unwrap();
        app.notice(Notice::Committed(Record {
            seq: Seq(seq + 1),
            entry: Entry::ChildToolObserved {
                turn: TURN,
                occ: OccurrenceId {
                    seq: Seq(seq),
                    idx: 0,
                },
                status: ToolStatus::Ok,
                model_view: String::new(),
                evidence: Default::default(),
                artifact: None,
            },
        }))
        .unwrap();
    }
    tool(app, 1, 2, "codemode");
}

fn progress(app: &mut TuiApp, label: &str, output: &str) {
    app.live(
        TURN,
        app.transcript().rev(),
        LiveTail {
            active_tools: vec![ActiveTool {
                occ: Some(OccurrenceId {
                    seq: Seq(1),
                    idx: 2,
                }),
                label: label.into(),
                output: output.into(),
            }],
            ..Default::default()
        },
    );
}

#[test]
fn live_batch_window_budgets_branches_before_the_newest_output() {
    let mut app = TuiApp::new(100, 32);
    batch(&mut app, "bash");
    app.session.next_item = 1;
    for cap in 1..=10 {
        let mut baseline = Vec::new();
        for output in ["", "first\nsecond\nlatest", ""] {
            progress(&mut app, "bash: cargo test", output);
            app.update_live(crate::Paint::Stream);
            let live = &app.session.live_rows;
            let plan = live.window(cap, |room| app.open_group_rows(room));
            let rows = live.window_rows(&plan).map(Row::text).collect::<Vec<_>>();
            assert_eq!(rows.len(), plan.height);
            if baseline.is_empty() {
                baseline = rows;
                if cap >= 6 {
                    assert_eq!(baseline[baseline.len() - 5..baseline.len() - 1], SIBLINGS);
                }
            } else {
                assert!(rows.starts_with(&baseline), "cap {cap}: {rows:?}");
                if !output.is_empty() && cap > baseline.len() {
                    assert_eq!(rows.last().unwrap().trim(), "latest");
                }
            }
        }
    }
}

#[test]
fn live_batch_child_progress_can_be_disclosed_without_a_new_update() {
    let mut app = TuiApp::new(100, 32);
    batch(&mut app, "subagent");
    progress(
        &mut app,
        "subagent: crate-boundary inventory",
        "read: lib.rs\nlast line",
    );
    app.update_live(crate::Paint::Stream);
    for expanded in [false, true, false] {
        if app.expanded() != expanded {
            app.key(crate::Key::Ctrl('o'));
        }
        app.update_live(crate::Paint::Immediate);
        let live = &app.session.live_rows;
        if expanded {
            assert_eq!(live.slices()[5][2].text(), "  │ last line");
        } else {
            assert_eq!(live.len(), 1);
            assert_eq!(
                live.slices()[5][0].text(),
                "└ Subagent crate-boundary inventory"
            );
        }
    }
}

fn frames(mode: Mode, w: u16, h: u16, label: &str, outputs: &[&str]) -> Vec<Vec<String>> {
    let term = Terminal(vt100::Parser::new(h, w, 128).into());
    let mut out = ShadowDiff::new(&term);
    let mut app = TuiApp::new(w, h);
    let mut now = Instant::now();
    app.render(now, &mut out).unwrap();
    batch(&mut app, label.split_once(':').unwrap().0);
    // Publish the invisible assistant item before the first live update.
    app.render(now, &mut out).unwrap();
    assert_eq!(app.session.next_item, 1);
    app.set_mode(mode);
    outputs
        .iter()
        .map(|output| {
            progress(&mut app, label, output);
            now += Duration::from_millis(100);
            assert!(app.render(now, &mut out).unwrap().is_some());
            let rows = term.rows();
            rows[rows.len() - usize::from(h)..]
                .iter()
                .map(|s| s.trim().to_owned())
                .collect()
        })
        .collect()
}

#[test]
fn live_batch_subagent_progress_never_changes_the_six_rows() {
    let outputs = [
        "",
        "read: src/lib.rs\nlast line",
        "Thinking…",
        "find\ngrep\nread",
        "",
    ];
    for (w, h) in [(120, 36), (80, 18)] {
        let screens = frames(
            Mode::Inline,
            w,
            h,
            "subagent: crate-boundary inventory",
            &outputs,
        );
        let head = "• 1 read · 1 Code Mode call · 1 subagent";
        let top = screens[0].iter().position(|s| s == head).unwrap();
        assert_eq!(screens[0][top + 1..top + 5], SIBLINGS);
        assert_eq!(screens[0][top + 5], "└ Subagent crate-boundary inventory");
        // Only the spinner cell may change.
        let stable = |screen: &[String]| {
            let mut rows = screen.to_vec();
            let rule = rows
                .iter_mut()
                .find(|s| s.contains("Running tool"))
                .unwrap();
            *rule = rule.replace(|c: char| ('\u{2800}'..='\u{28ff}').contains(&c), " ");
            rows
        };
        for rows in &screens[1..] {
            assert_eq!(stable(rows), stable(&screens[0]), "{w}x{h}");
        }
    }
}

#[test]
fn live_batch_bash_tail_never_moves_or_evicts_siblings() {
    let long = "x".repeat(350);
    let outputs = ["", "first\nsecond\nlatest", "", &long, "latest", ""];
    for (mode, w, h) in [
        (Mode::Inline, 120, 36),
        (Mode::Inline, 80, 18),
        (Mode::Fullscreen, 80, 12),
    ] {
        let screens = frames(mode, w, h, "bash: cargo test", &outputs);
        let head = "• 1 read · 1 command · 1 Code Mode call";
        let top = screens[0].iter().position(|s| s == head).unwrap();
        for rows in &screens {
            assert_eq!(rows[top], head, "{w}x{h}: {rows:?}");
            assert_eq!(rows[top + 1..top + 5], SIBLINGS);
            assert_eq!(rows[top + 5], "└ Bash cargo test");
        }
        if h == 36 {
            assert_eq!(screens[1][top + 6..top + 9], ["first", "second", "latest"]);
            assert_eq!(screens[2][top + 6..top + 9], ["", "", ""]);
        }
    }
}
