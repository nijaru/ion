use std::{
    io::{self, IsTerminal},
    pin::Pin,
    time::Duration,
};

use ion_core::{Entry, Record, RecoveryProof, Seq, TurnId, TurnOutcome};
use ion_proto::stdio;
use ion_runtime::{CloseMode, Notice, Observer, Session};
use ion_wire::{ContentPart, Message, Role};
use serde::Serialize;
use tokio::io::{AsyncWrite, AsyncWriteExt};

use crate::{Result, cleanup, terminal_text::Filter};

const OUTPUT_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, thiserror::Error)]
enum RunError {
    #[error(
        "session has an interrupted turn (turn {turn}, generation {generation}); re-run with --resume to recover"
    )]
    Passive { turn: u64, generation: u64 },
    #[error("turn failed: {0}")]
    Failed(String),
    #[error("turn stopped")]
    Stopped,
    #[error("turn reached the output token limit")]
    MaxTokens,
}

pub async fn run(session: Session, prompt: String, json: bool, resume: bool) -> Result<()> {
    let io = || Ok::<_, io::Error>((stdio::shutdown()?, stdio::stdout()?));
    match io() {
        Ok((stop, out)) => {
            run_to(
                session,
                prompt,
                json,
                io::stdout().is_terminal(),
                resume,
                out,
                stop,
            )
            .await
        }
        Err(err) => {
            cleanup(session.close_with(CloseMode::StopAndJoin).await?)?;
            Err(err.into())
        }
    }
}

async fn run_to(
    session: Session,
    prompt: String,
    json: bool,
    tty: bool,
    resume: bool,
    stdout: impl AsyncWrite + Unpin,
    stop: impl Future<Output = ()>,
) -> Result<()> {
    let mut out = Output {
        stdout,
        json,
        filter: (tty && !json).then(Filter::default),
        newline: false,
        seq: Seq(0),
        frame: Vec::new(),
        sent: 0,
    };
    let mut stop = std::pin::pin!(stop);
    let settled = drive(&session, prompt, resume, &mut out, stop.as_mut()).await;
    let mode = match &settled {
        Ok(Some(end)) if end.interrupted => CloseMode::StopAndJoin,
        Err(_) => CloseMode::StopAndJoin,
        _ => CloseMode::Drain,
    };
    cleanup(session.close_with(mode).await?)?;
    let end = settled?;
    tokio::time::timeout(OUTPUT_TIMEOUT, async {
        if let Some(end) = &end {
            out.settled(end).await?;
        }
        out.finish().await?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    })
    .await??;
    match end.map(|end| end.outcome) {
        None | Some(TurnOutcome::Completed) => Ok(()),
        Some(TurnOutcome::Failed(err)) => Err(RunError::Failed(err).into()),
        Some(TurnOutcome::Stopped) => Err(RunError::Stopped.into()),
        Some(TurnOutcome::MaxTokens) => Err(RunError::MaxTokens.into()),
    }
}

struct End {
    turn: TurnId,
    outcome: TurnOutcome,
    interrupted: bool,
}

async fn drive(
    session: &Session,
    prompt: String,
    resume: bool,
    out: &mut Output<impl AsyncWrite + Unpin>,
    mut stop: Pin<&mut impl Future<Output = ()>>,
) -> Result<Option<End>> {
    let mut obs = session.observe();
    let st = session.status_detail().await?;
    out.seq = st.rev;
    if st.passive {
        let (Some(turn), Some(generation)) = (st.active_turn, st.generation) else {
            return Err(
                io::Error::other("interrupted session is missing its turn or generation").into(),
            );
        };
        if !resume {
            return Err(RunError::Passive {
                turn: turn.0,
                generation,
            }
            .into());
        }
        let turn = session
            .resume(RecoveryProof::CustodyLost {
                session_id: session.id().clone(),
                turn,
                generation,
            })
            .await?
            .ok_or_else(|| io::Error::other("interrupted turn disappeared during recovery"))?;
        let end = wait(session, &mut obs, turn, out, stop.as_mut()).await?;
        if prompt.is_empty() || end.interrupted {
            return Ok(Some(end));
        }
        out.settled(&end).await?;
        tokio::time::timeout(OUTPUT_TIMEOUT, out.finish()).await??;
    } else if resume && prompt.is_empty() {
        return Ok(None);
    }

    let turn = session
        .submit(Message {
            role: Role::User,
            parts: vec![ContentPart::Text(prompt)],
        })
        .await?
        .turn();
    Ok(Some(wait(session, &mut obs, turn, out, stop).await?))
}

async fn wait(
    session: &Session,
    obs: &mut Observer,
    turn: TurnId,
    out: &mut Output<impl AsyncWrite + Unpin>,
    stop: Pin<&mut impl Future<Output = ()>>,
) -> Result<End> {
    let interrupted = tokio::select! {
        biased;
        () = stop => true,
        res = notices(session, obs, turn, out) => {
            res?;
            false
        }
    };
    if interrupted {
        session.interrupt().await?;
    }
    Ok(End {
        turn,
        outcome: session.wait(turn).await?.outcome,
        interrupted,
    })
}

async fn notices(
    session: &Session,
    obs: &mut Observer,
    turn: TurnId,
    out: &mut Output<impl AsyncWrite + Unpin>,
) -> Result<()> {
    let mut live = true;
    while let Some(note) = obs.recv().await {
        match note {
            Notice::Committed(rec) => {
                out.record(&rec).await?;
            }
            Notice::Live(tail) if live => {
                out.event(Event::Live {
                    text: &tail.text,
                    reasoning: &tail.reasoning,
                    active_tools: &tail.active_tools,
                })
                .await?;
            }
            Notice::Lagged { dropped } => {
                live = false;
                out.event(Event::Lagged { dropped }).await?;
                if replay(session, turn, out).await? {
                    break;
                }
            }
            Notice::TurnSettled { turn: ended, .. } if ended == turn => break,
            Notice::Live(_) | Notice::TurnSettled { .. } => {}
        }
    }
    Ok(())
}

async fn replay(
    session: &Session,
    turn: TurnId,
    out: &mut Output<impl AsyncWrite + Unpin>,
) -> Result<bool> {
    let (rev, _) = session.status().await?;
    while out.seq < rev {
        let page = session.page(out.seq, 8).await?;
        if page.first().is_none_or(|rec| rec.seq > rev) {
            return Err(io::Error::other("committed notices unavailable").into());
        }
        for rec in page.iter().take_while(|rec| rec.seq <= rev) {
            out.record(rec).await?;
            if matches!(rec.entry, Entry::TurnEnded { turn: ended, .. } if ended == turn) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

#[derive(Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum Event<'a> {
    Committed {
        record: &'a Record,
    },
    Live {
        text: &'a str,
        reasoning: &'a str,
        active_tools: &'a [String],
    },
    TurnSettled {
        turn: TurnId,
        outcome: &'a TurnOutcome,
    },
    Lagged {
        dropped: u64,
    },
}

struct Output<W> {
    stdout: W,
    json: bool,
    filter: Option<Filter>,
    newline: bool,
    seq: Seq,
    frame: Vec<u8>,
    sent: usize,
}

impl<W: AsyncWrite + Unpin> Output<W> {
    async fn record(&mut self, rec: &Record) -> Result<()> {
        if rec.seq <= self.seq {
            return Ok(());
        }
        self.seq = rec.seq;
        if self.json {
            self.event(Event::Committed { record: rec }).await?;
        } else if let Entry::AssistantCommitted { msg, .. } = &rec.entry {
            for part in &msg.parts {
                if let ContentPart::Text(text) = part {
                    let filtered;
                    let text = match &mut self.filter {
                        Some(filter) => {
                            filtered = filter.strip(text);
                            &filtered
                        }
                        None => text,
                    };
                    if text.is_empty() {
                        continue;
                    }
                    tokio::time::timeout(OUTPUT_TIMEOUT, self.stdout.write_all(text.as_bytes()))
                        .await??;
                    self.newline = !text.ends_with('\n');
                }
            }
            tokio::time::timeout(OUTPUT_TIMEOUT, self.stdout.flush()).await??;
        }
        Ok(())
    }

    async fn event(&mut self, event: Event<'_>) -> Result<()> {
        if self.json {
            serde_json::to_writer(&mut self.frame, &event)?;
            self.frame.push(b'\n');
            tokio::time::timeout(OUTPUT_TIMEOUT, self.complete_frame()).await??;
        }
        Ok(())
    }

    async fn settled(&mut self, end: &End) -> Result<()> {
        self.complete_frame().await?;
        self.event(Event::TurnSettled {
            turn: end.turn,
            outcome: &end.outcome,
        })
        .await
    }

    async fn complete_frame(&mut self) -> io::Result<()> {
        // The cursor survives interruption so settlement can precede finishing the frame.
        while self.sent < self.frame.len() {
            let n = self.stdout.write(&self.frame[self.sent..]).await?;
            if n == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            self.sent += n;
        }
        self.frame.clear();
        self.sent = 0;
        Ok(())
    }

    async fn finish(&mut self) -> io::Result<()> {
        if self.newline {
            self.stdout.write_all(b"\n").await?;
            self.newline = false;
        }
        self.stdout.flush().await
    }
}

#[cfg(test)]
mod tests;
