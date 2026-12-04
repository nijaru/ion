use std::{
    io::{self, IsTerminal},
    time::Duration,
};

use ion_core::{Entry, Record, Seq, TurnId, TurnOutcome};
use ion_proto::stdio;
use ion_runtime::{CloseMode, Notice, Observer, Session};
use ion_wire::{ContentPart, Message, Role};
use serde::Serialize;
use tokio::io::{AsyncWrite, AsyncWriteExt};

use crate::{Result, cleanup, terminal_text::Filter};

const OUTPUT_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, thiserror::Error)]
enum RunError {
    #[error("turn failed: {0}")]
    Failed(String),
    #[error("turn stopped")]
    Stopped,
    #[error("turn reached the output token limit")]
    MaxTokens,
}

pub async fn run(session: Session, prompt: String, json: bool) -> Result<()> {
    let io = || Ok::<_, io::Error>((stdio::shutdown()?, stdio::stdout()?));
    match io() {
        Ok((stop, out)) => {
            run_to(session, prompt, json, io::stdout().is_terminal(), out, stop).await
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
    let mut obs = session.observe();
    let turn = match submit(&session, prompt, &mut out.seq).await {
        Ok(turn) => turn,
        Err(err) => {
            cleanup(session.close_with(CloseMode::StopAndJoin).await?)?;
            return Err(err);
        }
    };
    let streamed = tokio::select! {
        biased;
        () = stop => None,
        res = notices(&session, &mut obs, turn, &mut out) => Some(res),
    };
    let interrupted = streamed.is_none();
    let settled = match streamed {
        None => {
            async {
                session.interrupt().await?;
                Ok(session.wait(turn).await?.outcome)
            }
            .await
        }
        Some(Ok(())) => session
            .wait(turn)
            .await
            .map(|s| s.outcome)
            .map_err(Into::into),
        Some(Err(err)) => Err(err),
    };
    let mode = if interrupted || settled.is_err() {
        CloseMode::StopAndJoin
    } else {
        CloseMode::Drain
    };
    let closed: Result<()> = match session.close_with(mode).await {
        Ok(report) => cleanup(report).map_err(Into::into),
        Err(err) => Err(err.into()),
    };
    let outcome = match settled {
        Ok(outcome) => outcome,
        Err(err) => {
            closed?;
            return Err(err);
        }
    };
    let flushed = tokio::time::timeout(OUTPUT_TIMEOUT, async {
        out.complete_frame().await?;
        out.event(Event::TurnSettled {
            turn,
            outcome: &outcome,
        })
        .await?;
        out.finish().await?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    })
    .await;
    closed?;
    flushed??;
    match outcome {
        TurnOutcome::Completed => Ok(()),
        TurnOutcome::Failed(err) => Err(RunError::Failed(err).into()),
        TurnOutcome::Stopped => Err(RunError::Stopped.into()),
        TurnOutcome::MaxTokens => Err(RunError::MaxTokens.into()),
    }
}

async fn submit(session: &Session, prompt: String, seq: &mut Seq) -> Result<TurnId> {
    *seq = session.status().await?.0;
    let admission = session
        .submit(Message {
            role: Role::User,
            parts: vec![ContentPart::Text(prompt)],
        })
        .await?;
    Ok(admission.turn())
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
        }
        self.stdout.flush().await
    }
}

#[cfg(test)]
mod tests;
