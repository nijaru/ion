use std::{cell::Cell, io, time::Instant};

use ion_core::TurnId;
use ion_runtime::SessionSettings;

use super::*;
use crate::{Action, Decoder, Intent, Mode, ShadowDiff, TermEvent};

fn feed(app: &mut TuiApp, bytes: &[u8]) {
    let mut dec = Decoder::default();
    let mut events = dec.feed(bytes);
    if let Some(event) = dec.expire_escape() {
        events.push(event);
    }
    app.input(&mut events.into()).unwrap();
}

fn paint(app: &mut TuiApp, out: &mut ShadowDiff<impl io::Write>) {
    app.render(Instant::now(), out).unwrap();
    app.complete.acknowledge(out);
}

#[test]
fn slash_filters_paints_completes_and_executes() {
    let mut app = TuiApp::new(80, 24);
    app.composer.remember("old prompt".into()).unwrap();

    feed(&mut app, b"/");
    assert_eq!(app.complete.len(), 6);
    feed(&mut app, b"m\x1b[A\x1b[B");
    assert_eq!(app.composer.text(), "/m");
    assert_eq!(app.complete.len(), 1);

    let mut out = ShadowDiff::new(Vec::new());
    app.render(Instant::now(), &mut out).unwrap();
    let frame = out.shadow().unwrap();
    let row = &frame.cells()[22 * 80..23 * 80];
    let text: String = row.iter().map(|c| c.ch).collect();
    assert!(text.starts_with("› /model    Find and switch model routes"));
    assert_eq!(row[2].style.fg, Some(crate::Color::Cyan));
    assert!(row[2].style.bold);
    assert!(row[12].style.dim);

    feed(&mut app, b"\t");
    assert_eq!(app.composer.text(), "/model ");
    assert_eq!(app.next_action(), None);
    feed(&mut app, b"\r");
    assert_eq!(app.next_action(), None);
    assert!(app.menu.is_some());
    feed(&mut app, b"\x1b");

    feed(&mut app, b"/th\x1b[9u");
    assert_eq!(app.composer.text(), "/thinking ");
    assert_eq!(app.complete.len(), 0);
    feed(&mut app, b"high\r");
    assert_eq!(
        app.next_action(),
        Some(Action::Think(Some(ion_wire::Effort::High)))
    );

    feed(&mut app, b"/co\r");
    assert_eq!(app.next_action(), Some(Action::Compact(None)));
    app.manual_compact = crate::app::turns::Admission::Idle;
    feed(&mut app, b"//model");
    assert_eq!(app.complete.len(), 0);
    feed(&mut app, b"\r");
    assert_eq!(
        app.next_action(),
        Some(Action::Submit {
            intent: Intent::Start,
            text: "/model".into()
        })
    );
}

#[tokio::test]
async fn skill_enter_uses_the_typed_name_not_the_highlight_and_keeps_failed_drafts() {
    use crate::{SkillCommand, TuiHost};

    struct Host;
    impl TuiHost for Host {
        async fn expand_skill(&self, skill: SkillCommand, args: String) -> Result<String, String> {
            match skill.name.as_str() {
                "review" => Ok(format!("review body: {args}")),
                _ => Err("manifest removed".into()),
            }
        }
    }

    let mut app = TuiApp::new(80, 24);
    app.skills_loaded(Ok(["review", "review-more"]
        .map(|name| SkillCommand {
            name: name.into(),
            path: name.into(),
        })
        .into()));
    feed(&mut app, b"/skill:rev\r");
    assert_eq!(app.skill_submit.take(), Some(false));
    app.invoke_skill(&Host, false).await;
    assert_eq!(app.composer.text(), "/skill:rev");
    assert!(app.status.as_deref().unwrap().contains("Unknown skill"));
    assert_eq!(app.next_action(), None);

    feed(&mut app, b"iew\x1b[B\t");
    assert_eq!(app.composer.text(), "/skill:review-more ");
    feed(&mut app, b"task\r");
    assert_eq!(app.skill_submit.take(), Some(false));
    app.invoke_skill(&Host, false).await;
    assert_eq!(app.composer.text(), "/skill:review-more task");
    assert!(app.status.as_deref().unwrap().contains("manifest removed"));
    assert_eq!(app.next_action(), None);

    app.composer.clear();
    feed(&mut app, b"/skill:review\x1b[B\r");
    assert_eq!(app.skill_submit.take(), Some(false));
    app.invoke_skill(&Host, false).await;
    assert_eq!(
        app.next_action(),
        Some(Action::Submit {
            intent: Intent::Start,
            text: "review body: ".into()
        })
    );
}

#[test]
fn hidden_popup_keys_fall_through_even_before_resize_paints() {
    for mode in [Mode::Inline, Mode::Fullscreen] {
        let mut app = TuiApp::new(80, 24);
        app.set_mode(mode);
        let mut out = ShadowDiff::new(Vec::new());
        feed(&mut app, b"/m");
        app.render(Instant::now(), &mut out).unwrap();
        app.step(TermEvent::Resize(80, 4), None).unwrap();

        feed(&mut app, b"\t\x1b[A");
        assert_eq!(app.composer.text(), "/m");
        assert_eq!(app.composer.caret(), 0);
        feed(&mut app, b"\x1b[B");
        assert_eq!(app.composer.caret(), 2);
        app.render(Instant::now(), &mut out).unwrap();
        let frame = out.shadow().unwrap();
        assert_eq!(frame.cursor(), Some((4, 1)));
        assert!(row(frame, 0).starts_with('─'));
        assert!(row(frame, 1).starts_with("› /m "));
        assert!(row(frame, 3).trim().is_empty());

        feed(&mut app, b"\r");
        assert_eq!(app.next_action(), None);
        assert!(
            app.status
                .as_deref()
                .unwrap()
                .starts_with("Unknown command")
        );
    }
}

#[test]
fn partial_popup_scrolls_selection_without_filling_inline_dock() {
    let mut app = TuiApp::new(80, 7);
    let mut out = ShadowDiff::new(Vec::new());
    app.status = Some("no spare status row".into());
    feed(&mut app, b"/");
    app.render(Instant::now(), &mut out).unwrap();
    assert_eq!(app.size.1 - app.dock_layout().live.start, 6);
    let frame = out.shadow().unwrap();
    assert!(row(frame, 2).starts_with("› /"));
    assert!(row(frame, 3).starts_with('─'));
    assert!(row(frame, 4).starts_with("› /model"));
    assert!(row(frame, 5).starts_with("  /thinking"));

    feed(&mut app, b"\x1b[B\x1b[B");
    app.render(Instant::now(), &mut out).unwrap();
    let frame = out.shadow().unwrap();
    assert!(row(frame, 4).starts_with("  /thinking"));
    assert!(row(frame, 5).starts_with("› /settings"));
    feed(&mut app, b"\x1b[A");
    app.render(Instant::now(), &mut out).unwrap();
    assert!(row(out.shadow().unwrap(), 4).starts_with("› /thinking"));
    feed(&mut app, b"\x1b[B\r");
    assert!(app.menu.is_some());
}

fn row(frame: &Frame, y: usize) -> String {
    let w = usize::from(frame.size().0);
    frame.cells()[y * w..(y + 1) * w]
        .iter()
        .map(|c| c.ch)
        .collect()
}

#[test]
fn slash_dismissal_preserves_the_draft_and_active_turn() {
    let mut app = TuiApp::new(80, 24);
    let turn = TurnId(1);
    app.admitted(turn);
    feed(&mut app, b"/m\x1b");
    assert_eq!(app.composer.text(), "/m");
    assert_eq!(app.complete.len(), 0);
    assert_eq!(app.next_action(), None);
    assert_eq!(app.active, Some(turn));
    feed(&mut app, b"o");
    assert_eq!(app.complete.len(), 1);
}

fn file_app() -> TuiApp {
    let mut app = TuiApp::new(80, 24);
    app.footer.settings = Some(SessionSettings {
        model: ion_wire::ModelRef {
            model: ion_wire::ModelId("model".into()),
            provider: ion_wire::ProviderId("test".into()),
        },
        effort: None,
        cwd: "workspace".into(),
        context_window: None,
        context_tokens: None,
        auto_compact: false,
        model_available: true,
        compaction_model: None,
        compaction_available: true,
    });
    app
}

#[test]
fn completion_owns_page_keys_and_wraps_single_steps() {
    for mode in [Mode::Inline, Mode::Fullscreen] {
        let mut app = file_app();
        app.set_mode(mode);
        feed(&mut app, b"/");
        let n = app.complete.choices.len();
        let page = app.dock_layout().popup_len();
        assert!(page > 0 && page < n);
        feed(&mut app, b"\x1b[6~");
        assert_eq!(app.complete.selected, page);
        feed(&mut app, b"\x1b[5~\x1b[A");
        assert_eq!(app.complete.selected, n - 1);
        feed(&mut app, b"\x1b[6~");
        assert_eq!(app.complete.selected, n - 1);
        feed(&mut app, b"\x1b[B");
        assert_eq!(app.complete.selected, 0);
        assert_eq!(app.composer.text(), "/");
        assert!(app.next_action().is_none());
    }
}

#[test]
fn loading_and_empty_rows_paint_but_do_not_handle_completion_keys() {
    let mut app = file_app();
    feed(&mut app, b"@z");
    let (id, _) = app.file_scan().unwrap();
    for message in ["Searching files…", "No matching files"] {
        let layout = app.dock_layout();
        let frame = app.frame(&layout);
        assert_eq!(layout.popup_len(), 1);
        assert!(row(&frame, 22).starts_with(&format!("  {message}")));
        for key in [Key::Up, Key::Down, Key::Tab, Key::Enter] {
            assert!(!app.complete_key(key));
        }
        app.files_loaded(id, vec!["other.rs".into()]);
    }
    feed(&mut app, b"\r");
    assert_eq!(
        app.next_action(),
        Some(Action::Submit {
            intent: Intent::Start,
            text: "@z".into()
        })
    );
}

#[test]
fn file_ranking_prefers_basename_path_substring_then_subsequence() {
    let paths = ["src/Run.rs", "run/tool.rs", "a/prerun.txt", "r/u/n.rs"];
    let scores = paths.map(|path| score(path, "run").unwrap());
    assert!(scores.windows(2).all(|w| w[0] < w[1]));
    assert_eq!(score("src/lib.rs", "run"), None);
}

#[test]
fn file_completion_replaces_the_full_mid_draft_token() {
    let mut app = file_app();
    feed(&mut app, b"see @RUxyz tail");
    assert!(app.file_scan().is_none());
    for _ in 0..8 {
        feed(&mut app, b"\x1b[D");
    }
    assert_eq!(app.composer.caret(), 7);
    assert_eq!(app.complete.len(), 1);
    let (id, cwd) = app.file_scan().unwrap();
    assert_eq!(cwd, Path::new("workspace"));
    assert!(app.complete.is_loading());
    app.files_loaded(
        id,
        [
            "src/Run.rs",
            "run/tool.rs",
            "a/prerun.txt",
            "r/u/n.rs",
            "src/lib.rs",
        ]
        .map(str::to_owned)
        .into(),
    );
    assert_eq!(app.complete.len(), 4);
    feed(&mut app, b"\x1b[B");
    paint(&mut app, &mut ShadowDiff::new(Vec::new()));
    feed(&mut app, b"\t");
    assert_eq!(app.composer.text(), "see @run/tool.rs tail");
    assert_eq!(app.composer.caret(), "see @run/tool.rs ".len());

    feed(&mut app, b"\x1a");
    assert_eq!(app.composer.text(), "see @RUxyz tail");
    assert_eq!(app.composer.caret(), 7);
}

#[test]
fn new_file_token_refreshes_the_snapshot_without_moving_selection() {
    let mut app = file_app();
    feed(&mut app, b"@file");
    let (old, _) = app.file_scan().unwrap();
    app.files_loaded(old, vec!["file-a.txt".into(), "file-b.txt".into()]);
    feed(&mut app, b" \x1b[D");
    let (id, _) = app.file_scan().unwrap();
    assert_ne!(id, old);
    assert!(!app.complete.is_loading());
    assert_eq!(app.complete.len(), 2);
    feed(&mut app, b"\x1b[B");
    assert_eq!(app.complete.selected_file(), Some("file-b.txt"));
    app.files_loaded(
        id,
        vec!["file-a.txt".into(), "file-b.txt".into(), "file.txt".into()],
    );
    assert_eq!(app.complete.len(), 3);
    assert_eq!(app.complete.selected_file(), Some("file-b.txt"));
    feed(&mut app, b".txt");
    paint(&mut app, &mut ShadowDiff::new(Vec::new()));
    feed(&mut app, b"\t");
    assert_eq!(app.composer.text(), "@file.txt ");
}

#[test]
fn refresh_does_not_confirm_an_unseen_replacement() {
    struct Output<'a>(&'a Cell<bool>);
    impl io::Write for Output<'_> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.0.get() {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut app = file_app();
    let blocked = Cell::new(false);
    let mut out = ShadowDiff::new(Output(&blocked));
    feed(&mut app, b"@file");
    let (id, _) = app.file_scan().unwrap();
    app.files_loaded(id, vec!["file-old.txt".into()]);
    feed(&mut app, b" \x1b[D");
    let (id, _) = app.file_scan().unwrap();
    paint(&mut app, &mut out);
    assert!(row(out.shadow().unwrap(), 22).starts_with("› @file-old.txt"));

    app.files_loaded(id, vec!["file-new.txt".into()]);
    feed(&mut app, b"\r\t");
    assert_eq!(app.composer.text(), "@file ");
    assert_eq!(app.next_action(), None);
    blocked.set(true);
    paint(&mut app, &mut out);
    feed(&mut app, b"\t");
    assert_eq!(app.composer.text(), "@file ");
    blocked.set(false);
    paint(&mut app, &mut out);
    feed(&mut app, b"\r");
    assert_eq!(app.composer.text(), "@file-new.txt ");
}

#[test]
fn file_completion_in_wrappers() {
    for prefix in ["(", "[", "{", "'", "\"", "see (["] {
        let mut app = file_app();
        feed(&mut app, format!("{prefix}@fo").as_bytes());
        let (id, _) = app.file_scan().unwrap();
        app.files_loaded(id, vec!["foo.rs".into()]);
        paint(&mut app, &mut ShadowDiff::new(Vec::new()));
        feed(&mut app, b"\t");
        assert_eq!(app.composer.text(), format!("{prefix}@foo.rs "));
    }
    let mut app = file_app();
    feed(&mut app, b"email@foo");
    assert!(app.file_scan().is_none());
}

#[test]
fn file_completion_preserves_trailing_punctuation() {
    for suffix in [")", "]", "}", ",", ";", ":", "'", "\""] {
        let mut app = file_app();
        feed(
            &mut app,
            format!("(see @src/fix{suffix}\x1b[D\x1b[D").as_bytes(),
        );
        let (id, _) = app.file_scan().unwrap();
        app.files_loaded(id, vec!["src/file.rs".into()]);
        paint(&mut app, &mut ShadowDiff::new(Vec::new()));
        feed(&mut app, b"\t");
        let text = format!("(see @src/file.rs{suffix}");
        assert_eq!(app.composer.text(), text);
        feed(&mut app, b"\r");
        assert_eq!(
            app.next_action(),
            Some(Action::Submit {
                intent: Intent::Start,
                text
            })
        );
    }
}

#[test]
fn quoted_file_completion_round_trips_spaces_and_quotes() {
    for path in [
        "my file.txt",
        "my \\\"file\".txt",
        "my(file),a;b:c[d]{e}.txt",
    ] {
        let token = reference(path);
        assert!(token.starts_with("@\""));
        let mut app = file_app();
        let mut out = ShadowDiff::new(Vec::new());
        feed(&mut app, b"see @\"my");
        let (id, _) = app.file_scan().unwrap();
        app.files_loaded(id, vec![path.into()]);
        paint(&mut app, &mut out);
        feed(&mut app, b"\tmore");
        let text = format!("see {token} more");
        assert_eq!(app.composer.text(), text);

        let caret = "see @\"my".len();
        for _ in caret..text.len() {
            feed(&mut app, b"\x1b[D");
        }
        assert_eq!(app.composer.caret(), caret);
        assert_eq!(app.complete.len(), 1);
        paint(&mut app, &mut out);
        feed(&mut app, b"\t");
        assert_eq!(app.composer.text(), text);
        assert_eq!(app.composer.caret(), format!("see {token} ").len());
        feed(&mut app, b"\x1a");
        assert_eq!(app.composer.text(), text);
        assert_eq!(app.composer.caret(), caret);
        feed(&mut app, b"\x05\x1b[D\x1b[D\x1b[D\x1b[D\x1b[D");
        assert_eq!(app.complete.selected_file(), Some(path));
    }
}

#[test]
fn closing_quote_is_part_of_the_token_but_not_the_query() {
    let mut app = file_app();
    feed(&mut app, b"@\"my file\"");
    let (id, _) = app.file_scan().unwrap();
    app.files_loaded(id, vec!["my file.txt".into()]);
    paint(&mut app, &mut ShadowDiff::new(Vec::new()));
    feed(&mut app, b"\t");
    assert_eq!(app.composer.text(), "@\"my file.txt\" ");
}

#[test]
fn delayed_files_do_not_reopen_dismissed_or_stale_tokens() {
    for event in [
        TermEvent::Key(Key::Escape),
        TermEvent::Paste("un".into()),
        TermEvent::Key(Key::Char(' ')),
    ] {
        let mut app = file_app();
        feed(&mut app, b"@r");
        let (old, _) = app.file_scan().unwrap();
        app.step(event, None).unwrap();
        assert_eq!(app.next_action(), None);
        assert!(app.file_scan().is_none());

        app.files_loaded(old, vec!["Run.rs".into()]);
        assert_eq!(app.complete.len(), 0);
        app.step(TermEvent::Resize(80, 25), None).unwrap();
        assert_eq!(app.complete.len(), 0);
        feed(&mut app, b" @ru");
        let (id, _) = app.file_scan().unwrap();
        assert_ne!(id, old);
        app.files_loaded(old, vec!["Run.rs".into()]);
        assert_eq!(app.complete.len(), 1);
        app.files_loaded(id, vec!["Rust.rs".into()]);
        assert_eq!(app.complete.selected_file(), Some("Rust.rs"));
    }
}

#[test]
fn cwd_change_rejects_old_results_and_invalidates_the_cache() {
    let mut app = file_app();
    feed(&mut app, b"@r");
    let (id, _) = app.file_scan().unwrap();
    app.files_loaded(id, vec!["Run.rs".into()]);
    feed(&mut app, b" @r");
    let (old, _) = app.file_scan().unwrap();
    assert_eq!(app.complete.len(), 1);

    app.footer.settings.as_mut().unwrap().cwd = "other".into();
    app.files_loaded(old, vec!["Rejected.rs".into()]);
    app.update_complete();
    assert!(app.complete.is_loading());
    assert_eq!(app.complete.len(), 1);
    let (id, cwd) = app.file_scan().unwrap();
    assert_eq!(cwd, Path::new("other"));
    app.files_loaded(old, vec!["Rejected.rs".into()]);
    app.files_loaded(id, vec!["Right.rs".into()]);
    assert_eq!(app.complete.selected_file(), Some("Right.rs"));
}

#[test]
fn pending_scan_does_not_swallow_interrupt() {
    for cached in [false, true] {
        let mut app = file_app();
        feed(&mut app, b"@r");
        if cached {
            let (id, _) = app.file_scan().unwrap();
            app.files_loaded(id, vec!["Run.rs".into()]);
            feed(&mut app, b" @r");
            app.step(TermEvent::Resize(80, 4), None).unwrap();
            assert_eq!(app.dock_layout().popup_len(), 0);
            app.set_compacting(true);
        } else {
            app.admitted(TurnId(1));
        }
        let (id, _) = app.file_scan().unwrap();
        feed(&mut app, b"\x1b");
        assert_eq!(app.next_action(), Some(Action::Interrupt));
        assert!(app.file_scan().is_none());
        app.files_loaded(id, vec!["Run.rs".into()]);
        assert_eq!(app.complete.len(), 0);
    }
}

#[test]
fn pasted_at_reference_submits_on_enter_without_autocomplete_hijack() {
    let mut app = file_app();
    app.step(TermEvent::Paste("inspect @src/Run.rs".into()), None)
        .unwrap();
    assert!(app.file_scan().is_none());
    app.step(TermEvent::Key(Key::Enter), None).unwrap();
    assert_eq!(
        app.next_action(),
        Some(Action::Submit {
            intent: Intent::Start,
            text: "inspect @src/Run.rs".into(),
        })
    );
}
