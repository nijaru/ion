use std::{
    collections::VecDeque,
    pin::Pin,
    time::{Duration, Instant},
};

use ion_core::{Seq, Transcript, TurnOutcome};
use ion_runtime::{Agent, Input, Notice, Outcome, RecoveryProof, RuntimeError};

use super::tty::{Shutdown, Terminal};
use crate::{
    Color, Composer, Frame, FrameScheduler, Key, ShadowDiff, Style, TermEvent, TuiError, Viewport,
    WriteStatus, screen::geometry, view::LiveRows,
};

struct Steering {
    text: String,
    ack: Pin<Box<dyn Future<Output = Result<(), RuntimeError>> + Send>>,
}

#[derive(Default)]
struct Screen {
    steering: Option<Steering>,
    follow_up: Option<String>,
    stopping: bool,
    transcript: Transcript,
    viewport: Viewport,
    live: LiveRows,
    draft: Composer,
    status: String,
    expanded: bool,
    recovery: Option<RecoveryProof>,
}

impl Screen {
    fn input(&mut self, event: TermEvent, agent: &mut Agent) -> Result<bool, TuiError> {
        match event {
            TermEvent::Key(Key::Ctrl('c') | Key::Escape) if agent.running() => {
                agent.stop();
                self.stopping = true;
                self.status = "Stopping…".into();
            }
            TermEvent::Key(Key::Ctrl('c')) if self.draft.text().is_empty() => return Ok(false),
            TermEvent::Key(Key::Ctrl('c')) => self.draft.clear(),
            TermEvent::Key(Key::Ctrl('o')) => self.expanded = !self.expanded,
            TermEvent::Key(Key::PageUp) => self.scroll(-10),
            TermEvent::Key(Key::PageDown) => self.scroll(10),
            TermEvent::MouseWheel(by) => self.scroll(by.into()),
            TermEvent::Key(key @ (Key::Enter | Key::AltEnter)) => {
                let text = self.draft.text().trim();
                if text.is_empty() {
                    return Ok(true);
                }
                if !self.draft.literal() && text == "/quit" {
                    return Ok(false);
                }
                if self.stopping {
                    self.status = "Stopping · draft kept".into();
                    return Ok(true);
                }
                if self.steering.is_some() {
                    self.status = "Sending correction · draft kept".into();
                    return Ok(true);
                }
                if agent.running() {
                    if key == Key::AltEnter {
                        if self.follow_up.is_none() {
                            self.follow_up = Some(self.draft.take());
                            self.status = "Follow-up queued · Esc stops".into();
                        } else {
                            self.status = "Follow-up already queued · draft kept".into();
                        }
                    } else if let Some(turn) = agent.active_turn() {
                        let text = self.draft.take();
                        let ack = Box::pin(agent.steer(turn, None, &text));
                        self.steering = Some(Steering { text, ack });
                        self.status = "Sending correction…".into();
                    } else {
                        self.status = "Task changing · draft kept".into();
                    }
                    return Ok(true);
                }
                let input = if let Some(proof) = &self.recovery {
                    if self.draft.literal() || text != "/recover" {
                        self.status =
                            "Interrupted task · /recover to resume · /quit to leave".into();
                        return Ok(true);
                    }
                    Input::Recover(proof.clone())
                } else {
                    Input::text(self.draft.text())
                };
                agent.start(input)?;
                let sent = self.draft.take();
                if self.recovery.is_none() {
                    let _ = self.draft.remember_prompt(sent);
                }
                self.viewport.follow();
                self.status = "Working · Enter steers · Alt+Enter queues · Esc stops".into();
            }
            TermEvent::Paste(text) => self.draft.paste(&text),
            TermEvent::PasteTooLarge | TermEvent::PasteAborted => {
                self.status = "Paste discarded".into()
            }
            TermEvent::Key(key) => {
                self.draft.key(key);
            }
            _ => {}
        }
        Ok(true)
    }

    fn steered(&mut self, result: Result<(), RuntimeError>) -> Result<(), TuiError> {
        if let Some(s) = self.steering.take() {
            match result {
                Ok(()) => {
                    let _ = self.draft.remember_prompt(s.text);
                    self.status = "Correction committed · Esc stops".into();
                }
                Err(RuntimeError::Machine(_) | RuntimeError::PassiveTurn(_)) => {
                    self.draft.prepend(s.text);
                    self.draft.protect_prompt();
                    self.status = "Correction not sent · draft restored".into();
                }
                Err(err) => return Err(err.into()),
            }
        }

        Ok(())
    }

    fn settled(&mut self, agent: &mut Agent, end: Outcome) -> Result<(), TuiError> {
        let completed = !self.stopping
            && matches!(&end,Outcome::Finished(end) if end.outcome == TurnOutcome::Completed);
        self.stopping = false;
        self.status = match end {
            Outcome::Finished(end) => match end.outcome {
                TurnOutcome::Completed => "Done · Enter sends · /quit".into(),
                TurnOutcome::Stopped => "Stopped".into(),
                TurnOutcome::MaxTokens => "Output limit reached".into(),
                TurnOutcome::Failed(err) => err,
            },
            Outcome::Existing(_) => "Already submitted".into(),
        };
        self.recovery = None;
        if let Some(text) = self.follow_up.take() {
            if completed {
                agent.start(Input::text(&text))?;
                let _ = self.draft.remember_prompt(text);
                self.status = "Working on follow-up · Esc stops".into();
            } else {
                self.draft.prepend(text);
                self.draft.protect_prompt();
                self.status.push_str(" · follow-up restored");
            }
        }

        Ok(())
    }

    fn scroll(&mut self, by: isize) {
        let live = self.live.slices().iter().map(|s| s.len()).sum();
        self.viewport
            .scroll_items(self.transcript.items(), live, 1, by);
    }

    fn paint(&mut self, mut frame: Frame) -> Frame {
        let (w, h) = frame.size();
        self.draft.set_wrap_width(w.saturating_sub(2).max(1));
        let edit = self.draft.layout();
        let n = edit
            .ranges
            .len()
            .min(usize::from(h.saturating_sub(1)).clamp(1, 6));
        let first = (edit.row + 1).saturating_sub(n);
        let top = h.saturating_sub(n as u16);
        let accent = Style {
            fg: Some(Color::Cyan),
            bold: true,
            ..Default::default()
        };
        if top > 0 {
            self.viewport
                .set_geometry(w, self.expanded, self.expanded, Default::default());
            self.live
                .update(self.transcript.live(), w, self.expanded, false);
            let rows = self.viewport.render(
                self.transcript.items(),
                self.live.slices(),
                usize::from(top - 1),
                None,
            );
            for (y, row) in (0..top - 1).zip(rows) {
                frame.put_spans(0, y, &row.spans, w);
            }
            frame.put_str(0, top - 1, "ion", accent);
            frame.put_str(
                5,
                top - 1,
                &self.status,
                Style {
                    dim: true,
                    ..Default::default()
                },
            );
        }
        frame.put_str(0, top, "›", accent);
        for (y, range) in (top..h).zip(edit.ranges.iter().skip(first)) {
            frame.put_str(2, y, &edit.text[range.clone()], Style::default());
        }
        frame.set_cursor(Some((
            (edit.col as u16).saturating_add(2).min(w - 1),
            top + (edit.row - first) as u16,
        )));
        frame
    }
}

pub async fn run_agent(agent: &mut Agent) -> Result<(), TuiError> {
    let mut signal = Shutdown::new()?;
    let mut tty = Terminal::open()?;
    let mut out = ShadowDiff::with_modes(tty.output()?, tty.modes());
    out.probe_geometry(Terminal::probe);
    let mut feed = agent.follow(Seq(0));
    let recovery = agent.recovery().await?;
    let ready = if recovery.is_some() {
        "Interrupted task · /recover to resume"
    } else {
        "Enter sends · Ctrl+O details · /quit"
    };
    let mut ui = Screen {
        status: ready.into(),
        recovery,
        ..Default::default()
    };
    let mut events = VecDeque::new();
    let mut tick = tokio::time::interval(Duration::from_millis(12));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut dirty = true;
    loop {
        tokio::select! {
            biased;
            code = signal.recv(false) => return Err(TuiError::Signal(code?)),
            _ = tick.tick() => {
                if !tty.read(Instant::now(), &mut events)? {return Ok(());}
                dirty |= !events.is_empty();
                for event in events.drain(..events.len().min(FrameScheduler::INPUT_BATCH)) {
                    if !ui.input(event, agent)? {return Ok(());}
                }
                out.begin_tick();
                out.set_geometry(tty.size());
                if out.drain()? == WriteStatus::Drained && dirty && out.enter_alt(|| tty.recover_cursor())? == WriteStatus::Drained {
                    let (w,h) = tty.size();
                    let (w,h) = geometry(w,h);
                    let frame = ui.paint(out.frame(w,h));
                    out.paint(frame)?;
                    dirty = false;
                }
            }
            result = async {
                match &mut ui.steering {
                    Some(s) => s.ack.as_mut().await,
                    None => std::future::pending().await,
                }
            } => {
                ui.steered(result)?;
                dirty = true;
            }
            end = agent.join(), if agent.running() && ui.steering.is_none() => {
                ui.settled(agent,end?)?;
                dirty = true;
            }
            note = feed.next() => {
                match note? {
                    Notice::Committed(rec) => {
                        if !ui.transcript.apply(&rec) { return Err(std::io::Error::other("transcript revision gap").into()); }
                    }
                    Notice::Live{tail,..} => ui.transcript.set_live(tail),
                    Notice::Compacting(active) if agent.running() => ui.status = if active {"Compacting · Esc stops"} else {"Working · Esc stops"}.into(),
                    _ => continue,
                }
                dirty = true;
            }
        }
    }
}
