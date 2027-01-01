use super::*;

#[test]
fn pasted_blocks_survive_cursor_motion_edits_undo_and_history() {
    let mut c = Composer::default();
    c.set_wrap_width(48);
    let log = "界\r\n".repeat(12);
    c.insert("why ");
    c.paste(&log);
    c.paste(&log);
    let end = c.caret();
    assert_eq!(c.layout().text, "why [Paste · 12 lines][Paste · 12 lines]");
    c.key(Key::Left);
    assert_eq!(c.caret(), 4 + "界\n".len() * 12);
    c.key(Key::Delete);
    c.key(Key::Backspace);
    assert_eq!(c.text(), "why ");
    c.key(Key::Ctrl('-'));
    c.key(Key::Ctrl('-'));
    c.key(Key::Right);
    assert_eq!(c.caret(), end);
    c.key(Key::Ctrl('a'));
    c.insert("👋 ");
    c.remember("old".into()).unwrap();
    c.key(Key::Up);
    c.key(Key::Up);
    assert_eq!(c.text(), "old");
    c.key(Key::Down);
    assert_eq!(c.caret(), "👋 ".len());
    c.prepend_prompt("queued".into());
    assert_eq!(
        c.layout().text,
        "queued\n\n👋 why [Paste · 12 lines][Paste · 12 lines]"
    );
    assert_eq!(c.take(), format!("queued\n\n👋 why {}", "界\n".repeat(24)));
    assert_eq!(c.layout().text, "");
}

#[test]
fn jumps_skip_adjacent_pastes_and_their_labels_at_fold_edges() {
    let mut c = Composer::default();
    c.insert("界");
    let start = c.caret();
    c.paste(&"界\n".repeat(18));
    c.paste(&"界\n".repeat(18));
    let end = c.caret();
    c.insert("界");
    c.key(Key::Left);
    c.key(Key::JumpBack);
    c.key(Key::Char('P'));
    assert_eq!(c.caret(), end);
    c.key(Key::JumpBack);
    c.key(Key::Char('界'));
    assert_eq!(c.caret(), 0);
    c.key(Key::Right);
    assert_eq!(c.caret(), start);
    c.key(Key::Ctrl(']'));
    c.key(Key::Char('界'));
    assert_eq!(c.caret(), end);
}

#[test]
fn folded_paste_cannot_merge_with_a_neighboring_grapheme() {
    let mut c = Composer::default();
    c.insert("keep");
    let marks = "\u{301}".repeat(1001);
    c.paste(&marks);
    c.key(Key::Backspace);
    assert_eq!(c.text(), "keep");
    c.key(Key::Ctrl('-'));
    c.key(Key::Left);
    assert_eq!(c.caret(), 4);
    c.insert("!");
    assert_eq!(c.caret(), 5);
    c.key(Key::Delete);
    assert_eq!(c.text(), "keep!");

    let mut c = Composer::default();
    c.insert("💻");
    c.key(Key::Ctrl('a'));
    let block = format!("{}👩\u{200d}", "x".repeat(1001));
    c.paste(&block);
    assert_eq!(c.caret(), block.len());
    c.key(Key::Ctrl('a'));
    c.key(Key::Delete);
    assert_eq!(c.text(), "💻");
}

#[test]
fn replacing_a_folded_prompt_keeps_the_same_prefix_literal_through_undo() {
    for prefix in ["!echo", "/skill:report", "  /new"] {
        let mut c = Composer::default();
        let prompt = format!("{prefix} {}", "x".repeat(1001));
        c.paste(&prompt);
        assert!(c.literal());
        c.replace(0..prompt.len(), &format!("{prefix} edited"));
        assert!(c.literal(), "{prefix}");
        c.key(Key::Ctrl('-'));
        assert_eq!(c.text(), prompt);
        assert!(c.literal());
        assert!(c.layout().text.starts_with("[Paste"));
        c.clear();
        c.insert("!echo explicit");
        assert!(!c.literal());
    }
}

#[test]
fn folded_text_cannot_turn_into_commands_or_forge_another_paste() {
    let mut c = Composer::default();
    let paste = format!("!echo {}", "x".repeat(1001));
    c.paste(&paste);
    assert!(c.literal());
    c.insert(" [Paste · 1007 chars]");
    assert_eq!(c.take(), format!("{paste} [Paste · 1007 chars]"));
    c.insert("!echo ");
    c.paste(&"a".repeat(1001));
    assert!(!c.literal());
    assert_eq!(c.layout().text.len(), 1007);
}

#[test]
fn end_before_a_wrapped_paste_does_not_delete_the_fold() {
    for width in [20, 9] {
        let mut c = Composer::default();
        c.set_wrap_width(width);
        c.insert("界界");
        let paste = "x\n".repeat(12);
        c.paste(&paste);
        c.key(Key::Ctrl('a'));
        c.key(Key::End);
        assert_eq!(c.layout().row, 0);
        assert_eq!(c.caret(), "界界".len());
        c.key(Key::Backspace);
        assert_eq!(c.text(), format!("界{paste}"));
    }
}

#[test]
fn folded_paste_reflows_without_exposing_an_interior_caret() {
    let mut c = Composer::default();
    c.insert("before ");
    let start = c.caret();
    c.paste(&"x".repeat(1001));
    let end = c.caret();
    c.insert(" after");
    for w in [100, 42, 22, 17, 5, 1, 80] {
        c.set_wrap_width(w);
        for key in [
            Key::Home,
            Key::Up,
            Key::End,
            Key::Down,
            Key::WordLeft,
            Key::WordRight,
        ] {
            c.key(key);
            assert!(c.caret() <= start || c.caret() >= end);
            let layout = c.layout();
            assert!(layout.row < layout.ranges.len());
            assert!(layout.col <= w as usize);
        }
    }
}

#[test]
fn recall_survives_eviction_and_queue_restoration_keeps_the_draft() {
    let mut c = Composer::default();
    c.remember_prompt("/status".into()).unwrap();
    let entry = c.history().next().unwrap().clone();
    c.insert("draft界");
    c.key(Key::Left);
    for i in 0..205 {
        c.remember(format!("new {i}")).unwrap();
    }
    c.recall_entry(entry);
    assert!(c.previewing() && c.literal());
    c.prepend_prompt("!literal".into());
    assert_eq!(c.text(), "!literal\n\ndraft界");
    assert!(c.literal());
    assert_eq!(c.caret(), "!literal\n\ndraft".len());
    assert!(!c.key(Key::Ctrl('-')));
}

#[test]
fn replay_deduplicates_and_evicts_older_entries_before_live_input() {
    let mut c = Composer::default();
    c.replay_input("first".into(), true);
    c.remember("first".into()).unwrap();
    c.remember("second".into()).unwrap();
    for i in 0..=Composer::HISTORY_LIMIT {
        c.replay_input(i.to_string(), true);
    }
    c.replay_input("first".into(), true);
    c.replay_input("3".into(), true);
    let entries: Vec<_> = c.history().map(|entry| entry.text()).collect();
    assert_eq!(entries.len(), Composer::HISTORY_LIMIT);
    assert_eq!(&entries[..3], &["second", "first", "3"]);
    assert_eq!(entries.last(), Some(&"4"));
    c.clear_history();
    c.replay_input("new".into(), true);
    assert_eq!(c.history().next().unwrap().text(), "new");
}

#[test]
fn parking_retains_refusals_until_accepted_or_cleared() {
    let mut c = Composer::default();
    c.remember("accepted".into()).unwrap();
    c.remember_refused("!one".into(), false).unwrap();
    c.remember_refused("!two".into(), true).unwrap();
    c.replay_input("!two".into(), true);
    c.key(Key::Up);
    c.park_history(false);
    assert_eq!(c.history().count(), 2);
    assert_eq!(c.text(), "!two");
    assert!(c.literal());
    c.key(Key::Up);
    assert_eq!(c.text(), "!one");
    assert!(!c.literal());
    c.remember("!one".into()).unwrap();
    c.park_history(false);
    assert_eq!(c.history().count(), 1);
    assert_eq!(c.history().next().unwrap().text(), "!two");
    c.remember("/review arg".into()).unwrap();
    c.park_history(true);
    assert_eq!(c.history().count(), 2);
    c.clear_history();
    c.park_history(false);
    assert_eq!(c.history().count(), 0);
}

#[test]
fn cleared_recall_can_restart_history_or_restore_the_original_draft() {
    let mut c = Composer::default();
    c.set_wrap_width(40);
    c.remember("older".into()).unwrap();
    c.remember("newest".into()).unwrap();
    c.insert("draft");
    c.key(Key::Left);
    c.key(Key::Up);
    c.key(Key::Up);
    c.key(Key::Up);
    assert_eq!(c.text(), "older");
    c.clear();
    c.key(Key::Up);
    assert_eq!(c.text(), "newest");
    c.clear();
    let older = c.history().last().unwrap().clone();
    assert!(c.recall_entry(older));
    assert_eq!(c.text(), "older");
    c.clear();
    assert!(c.cancel_preview());
    assert_eq!((c.text(), c.caret()), ("draft", 4));
}

#[test]
fn restoring_over_an_edited_history_entry_keeps_the_underlying_draft() {
    let mut c = Composer::default();
    c.set_wrap_width(40);
    c.remember("old".into()).unwrap();
    c.insert("draft");
    c.key(Key::Up);
    c.key(Key::Up);
    c.clear();
    assert_eq!(c.restore_command("!pwd".into()), Err("!pwd".into()));
    c.insert("edited");
    c.prepend_prompt("queued".into());
    assert_eq!(c.text(), "queued\n\nedited");
    c.key(Key::Down);
    assert_eq!(c.text(), "queued\n\nedited");
    c.key(Key::Up);
    c.key(Key::Up);
    assert_eq!(c.text(), "queued\n\nedited");
    c.key(Key::Ctrl('-'));
    assert_eq!(c.text(), "draft");
    c.key(Key::Ctrl('-'));
    assert_eq!(c.text(), "");
}

#[test]
fn undo_groups_typing_but_not_navigation_paste_or_newlines() {
    let mut c = Composer::default();
    for ch in "hello  界!".chars() {
        c.key(Key::Char(ch));
    }
    c.key(Key::Left);
    c.key(Key::Right);
    c.key(Key::Char('?'));
    c.key(Key::ShiftEnter);
    c.paste("abc");
    c.key(Key::Char('z'));
    for expected in [
        "hello  界!?\nabc",
        "hello  界!?\n",
        "hello  界!?",
        "hello  界!",
        "hello ",
        "hello",
        "",
    ] {
        assert!(c.key(Key::Ctrl('-')));
        assert_eq!(c.text(), expected);
        assert_eq!(c.caret(), expected.len());
    }
    assert!(!c.key(Key::Ctrl('-')));
}

#[test]
fn word_movement_and_cuts_never_split_a_grapheme_at_a_word_boundary() {
    // Unicode Prepend joins the following character, even across a word break.
    for unit in ["\u{600}界", "\u{600}👍", "\u{600} \u{301}"] {
        let mut c = Composer::default();
        c.insert(&format!("keep {unit}"));
        c.key(Key::WordLeft);
        assert_eq!(c.caret(), "keep ".len(), "{unit:?}");
        c.key(Key::WordRight);
        assert_eq!(c.caret(), c.text().len());
        c.key(Key::Ctrl('w'));
        assert_eq!(c.text(), "keep ");
        c.key(Key::Ctrl('y'));
        assert_eq!(c.text(), format!("keep {unit}"));
    }
}

#[test]
fn word_motion_makes_progress_at_unicode_segment_edges() {
    let mut c = Composer::default();
    c.insert("ג' foo.rs");
    c.key(Key::Ctrl('a'));
    for expected in ["ג", "ג'", "ג' foo", "ג' foo.", "ג' foo.rs"] {
        c.key(Key::WordRight);
        assert_eq!(c.caret(), expected.len());
    }
    for expected in ["ג' foo.", "ג' foo", "ג' ", "ג", ""] {
        c.key(Key::WordLeft);
        assert_eq!(c.caret(), expected.len());
    }
}

#[test]
fn word_edits_stop_at_code_delimiters_and_hard_lines() {
    let mut c = Composer::default();
    c.insert("a_b.rs...  界。\r\n  next");
    for expected in [
        "a_b.rs...  界。\r\n  ",
        "a_b.rs...  界。\r\n",
        "a_b.rs...  界。",
        "a_b.rs...  界",
        "a_b.rs...  ",
        "a_b.rs",
        "a_b.",
        "a_b",
        "",
    ] {
        c.key(Key::Ctrl('w'));
        assert_eq!(c.text(), expected);
    }
    c.set_wrap_width(80);
    c.insert("  foo.bar...\nxyz");
    c.key(Key::Up);
    c.key(Key::Ctrl('a'));
    for expected in [5, 6, 9, 12, 13, 16] {
        c.key(Key::WordRight);
        assert_eq!(c.caret(), expected);
    }
}

#[test]
fn line_kills_join_at_boundaries_as_one_undoable_edit() {
    for (motion, kill) in [
        (Key::Ctrl('a'), Key::Ctrl('u')),
        (Key::Left, Key::Ctrl('k')),
    ] {
        let mut c = Composer::default();
        c.insert("first\r\n界");
        c.key(Key::Ctrl('a'));
        c.key(motion);
        c.key(kill);
        assert_eq!(c.text(), "first界");
        assert_eq!(c.caret(), 5);
        c.key(Key::Ctrl('-'));
        assert_eq!(c.text(), "first\r\n界");
    }
}

#[test]
fn kills_accumulate_in_document_order_and_yanks_rotate_until_motion() {
    let mut c = Composer::default();
    c.insert("one two\r\n界");
    for key in ['w', 'u', 'w', 'u'] {
        c.key(Key::Ctrl(key));
    }
    assert_eq!(c.text(), "");
    c.insert("a\nb");
    c.key(Key::Ctrl('a'));
    c.key(Key::Left);
    c.key(Key::Ctrl('a'));
    for _ in 0..3 {
        c.key(Key::Ctrl('k'));
    }
    c.key(Key::Ctrl('y'));
    assert_eq!(c.text(), "a\nb");
    c.key(Key::AltChar('y'));
    assert_eq!(c.text(), "one two\r\n界");
    c.key(Key::Left);
    c.key(Key::AltChar('y'));
    assert_eq!(c.text(), "one two\r\n界");
    c.key(Key::Ctrl('z'));
    assert_eq!(c.text(), "a\nb");
    c.take();
    c.key(Key::Ctrl('y'));
    assert_eq!(c.text(), "one two\r\n界");
}

#[test]
fn word_kills_treat_each_paste_as_one_word_even_without_spaces() {
    let mut c = Composer::default();
    let block = "x".repeat(1001);
    c.insert("left");
    c.paste(&block);
    c.insert("right");
    c.key(Key::Ctrl('w'));
    assert_eq!(c.layout().text, "left[Paste · 1001 chars]");
    c.key(Key::Ctrl('w'));
    assert_eq!(c.text(), "left");
    c.key(Key::Ctrl('y'));
    assert_eq!(c.layout().text, "left[Paste · 1001 chars]right");
    c.key(Key::Ctrl('a'));
    c.key(Key::AltChar('d'));
    assert_eq!(c.layout().text, "[Paste · 1001 chars]right");
    c.key(Key::AltChar('d'));
    assert_eq!(c.text(), "right");
    c.key(Key::Ctrl('y'));
    assert_eq!(c.layout().text, "left[Paste · 1001 chars]right");
    assert_eq!(c.text(), format!("left{block}right"));
}

#[test]
fn yanks_preserve_structured_cuts_rotation_and_undo() {
    let mut c = Composer::default();
    let block = "界\n".repeat(12);
    c.insert("older");
    c.key(Key::Ctrl('u'));
    c.insert("prefix ");
    c.paste(&block);
    c.insert(" and ");
    c.paste(&block);
    c.key(Key::Ctrl('a'));
    c.key(Key::Ctrl('k'));
    assert_eq!(c.text(), "");
    c.insert("👋 ");
    c.key(Key::Ctrl('y'));
    let shown = "👋 prefix [Paste · 12 lines] and [Paste · 12 lines]";
    assert_eq!(c.layout().text, shown);
    c.key(Key::AltChar('y'));
    assert_eq!(c.layout().text, "👋 older");
    c.key(Key::AltChar('y'));
    assert_eq!(c.layout().text, shown);
    c.key(Key::Ctrl('-'));
    assert_eq!(c.layout().text, "👋 older");
    c.key(Key::Ctrl('-'));
    assert_eq!(c.layout().text, shown);
    assert_eq!(c.take(), format!("👋 prefix {block} and {block}"));
}

#[test]
fn cycling_cuts_recomputes_intent_from_the_original_draft() {
    for command in ["!!echo local", "/settings"] {
        let mut c = Composer::default();
        c.insert(command);
        c.key(Key::Ctrl('u'));
        let pasted = format!("{command} {}", "x".repeat(1001));
        c.paste(&pasted);
        c.key(Key::Ctrl('u'));
        c.key(Key::Ctrl('y'));
        assert!(c.literal());
        c.key(Key::AltChar('y'));
        assert_eq!(c.text(), command);
        assert!(!c.literal());
        c.key(Key::AltChar('y'));
        assert!(c.literal());
        c.key(Key::Ctrl('-'));
        assert_eq!(c.text(), command);
        assert!(!c.literal());
        c.key(Key::Ctrl('-'));
        assert_eq!(c.text(), pasted);
        assert!(c.literal());
    }
}

#[test]
fn cycling_back_to_whitespace_cannot_expose_a_protected_command() {
    let mut c = Composer::default();
    c.insert(" ");
    c.key(Key::Ctrl('u'));
    c.insert("prefix");
    c.key(Key::Ctrl('u'));
    c.hold_prompt("!!echo not a command");
    c.key(Key::Ctrl('a'));
    c.key(Key::Ctrl('y'));
    c.key(Key::AltChar('y'));
    assert_eq!(c.text(), " !!echo not a command");
    assert!(c.literal());
}

#[test]
fn yanks_keep_literal_commands_safe_and_explicit_arguments_visible() {
    let mut c = Composer::default();
    let block = format!("!echo {}", "x".repeat(1001));
    c.paste(&block);
    c.key(Key::Ctrl('u'));
    c.key(Key::Ctrl('y'));
    assert!(c.literal());
    assert_eq!(c.layout().text, "[Paste · 1007 chars]");
    c.take();
    c.paste(&"a".repeat(1001));
    c.key(Key::Ctrl('u'));
    c.insert("!echo ");
    c.key(Key::Ctrl('y'));
    assert_eq!(c.layout().text, format!("!echo {}", "a".repeat(1001)));
    assert!(!c.literal());
}

#[test]
fn yanking_a_word_from_literal_text_does_not_change_an_explicit_command() {
    for command in ["!echo ", "/skill:report "] {
        let mut c = Composer::default();
        c.hold_prompt("!literal argument");
        c.key(Key::Ctrl('w'));
        assert_eq!(c.take(), "!literal ");
        c.insert(command);
        c.key(Key::Ctrl('y'));
        assert_eq!(c.text(), format!("{command}argument"));
        assert!(!c.literal(), "{command}");
    }
}

#[test]
fn oversized_kill_sequences_never_yank_a_partial_or_stale_entry() {
    let mut c = Composer::default();
    c.insert("older");
    c.key(Key::Ctrl('u'));
    c.insert(&"x".repeat(super::kill::KILL_BYTES));
    c.insert("\ny");
    for _ in 0..3 {
        c.key(Key::Ctrl('u'));
    }
    c.key(Key::Ctrl('y'));
    assert_eq!(c.text(), "");
    c.key(Key::Ctrl('z'));
    assert_eq!(c.text().len(), super::kill::KILL_BYTES);
}

#[test]
fn large_submissions_do_not_evict_prior_recall_entries() {
    let mut c = Composer::default();
    for i in 0..150 {
        c.remember(format!("cmd {i}")).unwrap();
    }
    let big = "a".repeat(crate::input::PASTE_LIMIT + 1024);
    c.remember(big.clone()).unwrap();
    let entries: Vec<_> = c.history().map(|e| e.text()).collect();
    assert_eq!(entries.len(), 151);
    assert_eq!(entries[0], big.as_str());
    assert_eq!(entries[150], "cmd 0");
}

#[test]
fn yank_pop_preserves_a_joined_grapheme_suffix() {
    let mut c = Composer::default();
    for s in ["old", "e"] {
        c.insert(s);
        c.key(Key::Ctrl('u'));
    }
    c.insert("\u{301}!");
    c.key(Key::Ctrl('a'));
    c.key(Key::Ctrl('y'));
    assert_eq!(c.caret(), "e\u{301}".len());
    c.key(Key::AltChar('y'));
    assert_eq!(c.text(), "old\u{301}!");
}

fn assert_fresh_layout(c: &mut Composer) {
    let rows = c.layout();
    let actual = (rows.ranges.to_vec(), rows.row, rows.col);
    c.layout.invalidate();
    let fresh = c.layout();
    assert_eq!(actual, (fresh.ranges.to_vec(), fresh.row, fresh.col));
}

#[test]
fn edited_rows_match_full_wrap_across_hard_breaks() {
    let draft = "abc \n\r\n界 e\u{301}\nlast\n";
    for (start, _) in draft.char_indices() {
        for end in (start..=draft.len()).filter(|&i| draft.is_char_boundary(i)) {
            for inserted in ["", "x", "\r\n新\n"] {
                let mut c = Composer::default();
                c.set_wrap_width(3);
                c.insert(draft);
                c.layout();
                c.replace(start..end, inserted);
                assert_fresh_layout(&mut c);
            }
        }
    }
}

#[test]
fn soft_reflow_and_undo_match_fresh_wrap_across_lookahead_and_cluster_changes() {
    let draft = "start\nabc defgh ijkl   mno\t中\u{200b}👩‍💻e\u{301} 🇳🇿 xy ".repeat(3);
    for w in [1, 2, 5, 8, 13] {
        for (at, ch) in draft.char_indices() {
            for insert in ["", " ", "\u{301}", "\n", "\u{200d}💻"] {
                let mut c = Composer::default();
                c.set_wrap_width(w);
                c.insert(&draft);
                c.layout();
                c.replace(at..at + ch.len_utf8(), insert);
                assert_fresh_layout(&mut c);
                c.key(Key::Ctrl('z'));
                assert_eq!(c.text(), draft);
                assert_eq!(c.caret(), draft.len());
                assert_fresh_layout(&mut c);
            }
        }
    }
}

#[test]
fn undo_restoring_a_fold_replaces_the_plain_layout() {
    let mut c = Composer::default();
    c.set_wrap_width(8);
    c.insert("before ");
    c.paste(&"hidden\n".repeat(20));
    c.insert(" after");
    c.layout();
    c.key(Key::WordLeft);
    c.key(Key::Left);
    c.key(Key::Backspace);
    assert_eq!(c.layout().text, "before  after");
    c.key(Key::Ctrl('z'));
    assert_eq!(c.layout().text, "before [Paste · 20 lines] after");
    assert_fresh_layout(&mut c);
}

#[test]
fn pending_reflow_handles_batched_edits_resize_and_paste_labels() {
    let mut c = Composer::default();
    c.set_wrap_width(6);
    c.insert("first\nsecond\nthird\nlast");
    c.layout();
    c.replace(6..12, "two");
    c.replace(1..2, "👋");
    c.insert("more\n");
    assert_fresh_layout(&mut c);
    c.insert("x");
    c.set_wrap_width(9);
    assert_fresh_layout(&mut c);
    c.paste(&"hidden\n".repeat(20));
    assert_fresh_layout(&mut c);
    c.key(Key::Char('!'));
    assert_fresh_layout(&mut c);
}

#[test]
fn wraps_words_but_keeps_every_byte_and_hard_indent() {
    let mut c = Composer::default();
    c.set_wrap_width(8);
    c.insert("hello world\r\n  indent\n12345678 tail");
    let rows = c.layout();
    assert_eq!(
        rows.ranges
            .iter()
            .map(|r| &rows.text[r.clone()])
            .collect::<Vec<_>>(),
        ["hello ", "world", "  indent", "12345678 ", "tail"],
    );
    assert_eq!((rows.row, rows.col), (4, 4));
    c.key(Key::Home);
    c.key(Key::Backspace);
    assert_eq!(c.text(), "hello world\r\n  indent\n12345678tail");
    c.key(Key::Ctrl('z'));
    assert_eq!(c.take(), "hello world\r\n  indent\n12345678 tail");
}

#[test]
fn full_lines_before_a_hard_break_do_not_insert_phantom_rows() {
    let mut c = Composer::default();
    c.insert("one two  \n12345678 \r\nnext");
    for w in [20, 8, 9, 8] {
        c.set_wrap_width(w);
        let rows = c.layout();
        assert_eq!(
            rows.ranges
                .iter()
                .map(|r| &rows.text[r.clone()])
                .collect::<Vec<_>>(),
            ["one two  ", "12345678 ", "next"],
        );
        assert_eq!((rows.row, rows.col), (2, 4));
    }
    c.key(Key::Up);
    assert_eq!(c.caret(), "one two  \n1234".len());
}

#[test]
fn navigates_visible_rows_and_restores_the_preferred_display_column() {
    let mut c = Composer::default();
    c.set_wrap_width(8);
    c.insert("界 word longer\nx\n界界界!");
    let at = |c: &mut Composer| {
        let rows = c.layout();
        (rows.row, rows.col)
    };
    c.key(Key::Left);
    assert_eq!(at(&mut c), (3, 6));
    c.key(Key::Up);
    assert_eq!(at(&mut c), (2, 1));
    c.key(Key::Up);
    assert_eq!(at(&mut c), (1, 6));
    c.key(Key::Down);
    c.key(Key::Down);
    assert_eq!(at(&mut c), (3, 6));
    c.key(Key::Up);
    c.key(Key::Up);
    c.key(Key::Home);
    assert_eq!(at(&mut c), (1, 0));
    c.key(Key::Left);
    c.key(Key::End);
    assert_eq!(at(&mut c), (0, 8));
    c.key(Key::Home);
    assert_eq!(at(&mut c), (0, 0));
    c.key(Key::Right);
    c.key(Key::End);
    assert_eq!(at(&mut c), (0, 8));
}

#[test]
fn vertical_motion_stops_before_an_invisible_separator() {
    let mut c = Composer::default();
    c.set_wrap_width(4);
    c.insert("1234\r\nabcd tail");
    for _ in 0..3 {
        c.key(Key::Up);
    }
    c.key(Key::End);
    assert_eq!(c.caret(), 4);
    c.key(Key::Down);
    assert_eq!(c.caret(), 10);
    c.key(Key::Home);
    c.key(Key::End);
    assert_eq!(c.caret(), 10);
    c.key(Key::Backspace);
    assert_eq!(c.text(), "1234\r\nabc tail");
}

#[test]
fn undo_and_recall_restore_the_visual_side_of_a_wrap_boundary() {
    let mut c = Composer::default();
    c.set_wrap_width(4);
    c.remember("old".into()).unwrap();
    c.insert("abcdef");
    c.key(Key::Up);
    c.key(Key::End);
    assert_eq!((c.caret(), c.layout().row), (4, 0));
    c.insert("?");
    c.key(Key::Ctrl('z'));
    assert_eq!((c.caret(), c.layout().row), (4, 0));
    c.key(Key::Up);
    c.key(Key::Up);
    assert_eq!(c.text(), "old");
    c.key(Key::Down);
    assert_eq!((c.caret(), c.layout().row), (4, 0));
    assert_eq!(c.text(), "abcdef");
}

#[test]
fn breaks_on_unicode_whitespace_but_not_a_nonbreaking_space() {
    let mut c = Composer::default();
    c.set_wrap_width(8);
    c.insert("abc\u{2003}hello\nabc\u{a0}hello");
    let rows = c.layout();
    assert_eq!(
        rows.ranges
            .iter()
            .map(|r| &rows.text[r.clone()])
            .collect::<Vec<_>>(),
        ["abc\u{2003}", "hello", "abc\u{a0}hell", "o"],
    );
}

#[test]
fn a_tab_after_a_full_row_still_takes_cells() {
    let mut c = Composer::default();
    c.set_wrap_width(4);
    c.insert("full\t\tletter");
    let rows = c.layout();
    assert_eq!(
        rows.ranges
            .iter()
            .map(|r| &rows.text[r.clone()])
            .collect::<Vec<_>>(),
        ["full", "\t", "\t", "lett", "er"],
    );
}

#[test]
fn wraps_at_one_column_without_splitting_graphemes() {
    let mut c = Composer::default();
    c.set_wrap_width(1);
    c.insert("e\u{301} 👩🏽‍💻\n");
    let rows = c.layout();
    assert_eq!(
        rows.ranges
            .iter()
            .map(|r| &rows.text[r.clone()])
            .collect::<Vec<_>>(),
        ["e\u{301} ", "👩🏽‍💻", ""],
    );
    assert_eq!((rows.row, rows.col), (2, 0));
}
