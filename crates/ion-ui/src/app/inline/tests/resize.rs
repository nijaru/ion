use std::{cell::RefCell, io, time::Duration};

use ion_ai::{ContentPart, Message, Role, StopReason};
use ion_session::{AttemptId, LiveTail};

use super::*;
use crate::TermEvent;

pub(super) struct Terminal(pub(super) RefCell<vt100::Parser>);

impl io::Write for &Terminal {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.borrow_mut().process(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Terminal {
    pub(super) fn rows(&self) -> Vec<String> {
        let mut parser = self.0.borrow_mut();
        let screen = parser.screen_mut();
        let (_, w) = screen.size();
        screen.set_scrollback(usize::MAX);
        let mut rows = Vec::new();
        for offset in (1..=screen.scrollback()).rev() {
            screen.set_scrollback(offset);
            rows.push(screen.rows(0, w).next().unwrap());
        }
        screen.set_scrollback(0);
        rows.extend(screen.rows(0, w));
        rows
    }

    fn cursor(&self) -> (u16, u16) {
        let (y, x) = self.0.borrow().screen().cursor_position();
        (x, y)
    }

    fn resize(&self, w: u16, h: u16) {
        // vt100 crops. Reflow the hard lines of this fixture before SIGWINCH,
        // including history and the suffix below the draft caret.
        let rows = self.rows();
        let (x, y) = self.cursor();
        let old_h = self.0.borrow().screen().size().0;
        let below = rows[rows.len() - usize::from(old_h - y)..]
            .iter()
            .map(|line| crate::display::width(line, w).max(1).div_ceil(w.into()))
            .sum::<usize>();
        let mut parser = vt100::Parser::new(h, w, 512);
        parser.process(rows.join("\r\n").as_bytes());
        let y = h - below as u16 + x / w;
        parser.process(format!("\x1b[{};{}H", y + 1, x % w + 1).as_bytes());
        self.0.replace(parser);
    }
}

fn stream(resize: bool) -> Vec<String> {
    let term = Terminal(RefCell::new(vt100::Parser::new(34, 100, 512)));
    for i in 1..=128 {
        term.0
            .borrow_mut()
            .process(format!("prior {i}\r\n").as_bytes());
    }
    let mut out = ShadowDiff::new(&term);
    out.set_inline_origin(Some(term.cursor()));
    let mut app = TuiApp::new(100, 34);
    let turn = TurnId(1);
    app.activate(turn);
    app.session.snapshot.dir =
        "workspace (feature/streaming-resize-with-an-existing-conversation-history)".into();
    app.ui
        .composer
        .insert("retained draft: review the changes before sending");
    let mut now = Instant::now();
    let mut paint = |app: &mut TuiApp| {
        now += Duration::from_millis(20);
        app.render_with_cursor(now, &mut out, || Some(term.cursor()))
            .unwrap();
    };
    paint(&mut app);
    let mut text = String::new();
    for i in 1..=40 {
        if i > 1 {
            text.push_str("\n\n");
        }
        let marker = format!("LIVE{i:03}");
        text.push_str(&format!("{marker} numbered paragraph"));
        app.live(
            turn,
            Seq(0),
            LiveTail {
                text: text.clone(),
                ..Default::default()
            },
        );
        paint(&mut app);
        if resize && matches!(i, 17 | 24) {
            let (w, h) = if i == 17 { (36, 28) } else { (100, 34) };
            term.resize(w, h);
            app.step(TermEvent::Resize(w, h), None).unwrap();
            paint(&mut app);
        }
        let rows = term.rows();
        let (history, screen) = rows.split_at(rows.len() - usize::from(app.ui.size.1));
        assert!(!history.iter().any(|s| s.contains("LIVE")), "{history:?}");
        let shown = screen
            .iter()
            .filter_map(|s| s.trim().strip_prefix("LIVE"))
            .collect::<Vec<_>>();
        assert!(shown.windows(2).all(|pair| pair[0] < pair[1]), "{screen:?}");
        assert!(screen.iter().any(|s| s.contains(&marker)), "{screen:?}");
        assert!(screen.iter().any(|s| s.contains("retained draft")));
    }
    let mut response = batch_record(turn, &["bash"]);
    let Entry::AssistantCommitted { msg, .. } = &mut response.entry else {
        unreachable!()
    };
    msg.parts.insert(0, ContentPart::Text(text));
    app.notice(Notice::Committed(response)).unwrap();
    for _ in 0..8 {
        paint(&mut app);
    }
    tool(&mut app, 1, 1, "bash");
    app.notice(Notice::Committed(Record {
        seq: Seq(3),
        entry: Entry::AssistantCommitted {
            turn,
            attempt: AttemptId(2),
            input_rev: Seq(2),
            facts: vec![],
            msg: Message {
                role: Role::Assistant,
                parts: vec![ContentPart::Text("Final response".into())],
            },
            stop: StopReason::EndTurn,
            usage: None,
            response_id: None,
        },
    }))
    .unwrap();
    app.notice(Notice::TurnSettled {
        turn,
        continuation: None,
        rev: Seq(3),
        outcome: TurnOutcome::Completed,
    })
    .unwrap();
    paint(&mut app);
    term.rows()
}

#[test]
fn provisional_paragraphs_never_enter_scrollback_on_resize() {
    let rows = stream(true);
    let text = rows.join("\n");
    for i in 1..=40 {
        assert_eq!(text.matches(&format!("LIVE{i:03}")).count(), 1, "{text}");
    }
    for marker in ["Bash", "Final response", "retained draft"] {
        assert_eq!(text.matches(marker).count(), 1, "{text}");
    }
    assert_eq!(
        rows,
        stream(false),
        "including blank separators and prior history"
    );
}
