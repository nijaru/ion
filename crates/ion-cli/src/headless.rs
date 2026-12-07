use std::{
    io::{self, IsTerminal},
    pin::Pin,
    time::Duration,
};

use ion_core::{Entry, Record, RecoveryProof, Seq, TurnId, TurnOutcome};
use ion_proto::stdio;
use ion_runtime::{
    CancellationToken, CloseMode, Notice, Observer, RuntimeError, Session, TurnSummary,
};
use ion_wire::{ContentPart, Usage};
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::{Result, Stop, cleanup, terminal_text::Filter};

const OUTPUT_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, thiserror::Error)]
enum RunError {
    #[error(
        "session has an interrupted turn (turn {turn}, generation {generation}); re-run with --recover-turn to recover"
    )]
    Passive { turn: u64, generation: u64 },
    #[error("turn failed: {0}")]
    Failed(String),
    #[error("turn stopped")]
    Stopped,
    #[error("turn reached the output token limit")]
    MaxTokens,
}

const STDIN_LIMIT: u64 = 1024 * 1024;

pub async fn with_stdin(mut args: Vec<String>) -> Result<Vec<String>> {
    let mut text = String::new();
    if !io::stdin().is_terminal() {
        stdio::stdin()?
            .take(STDIN_LIMIT + 1)
            .read_to_string(&mut text)
            .await?;
        if text.len() as u64 > STDIN_LIMIT {
            return Err(clap::Error::raw(
                clap::error::ErrorKind::InvalidValue,
                "stdin exceeds 1 MiB",
            )
            .into());
        }
    }
    let text = text.trim_end_matches(['\r', '\n']);
    if !text.trim().is_empty() {
        if let Some(first) = args.first_mut() {
            if first.trim().is_empty() {
                *first = text.to_owned();
            } else {
                *first = format!("{text}\n\n{first}");
            }
        } else {
            args.push(text.to_owned());
        }
    }
    Ok(args)
}

pub async fn prompts(args: Vec<String>, resume: bool) -> Result<Vec<String>> {
    let mut args = with_stdin(args).await?;
    if resume && args.len() == 1 && args[0].is_empty() {
        args.clear();
    }
    if (args.is_empty() && !resume) || args.iter().any(|s| s.trim().is_empty()) {
        return Err(clap::Error::raw(
            clap::error::ErrorKind::MissingRequiredArgument,
            "provide a non-empty prompt as an argument or on stdin",
        )
        .into());
    }
    Ok(args)
}

pub async fn run_to(
    session: Session,
    prompts: Vec<String>,
    json: bool,
    tty: bool,
    resume: bool,
    stdout: impl AsyncWrite + Unpin,
    stop: impl Future<Output = Stop>,
) -> Result<u8> {
    let mut out = Output {
        stdout,
        json,
        filter: (tty && !json).then(Filter::default),
        newline: false,
        settled: None,
        seq: Seq(0),
        frame: Vec::new(),
        sent: 0,
    };
    let mut stop = std::pin::pin!(stop);
    let mut interrupted = None;
    let settled = drive(
        &session,
        prompts,
        resume,
        &mut out,
        stop.as_mut(),
        &mut interrupted,
    )
    .await;
    let closed = if interrupted.is_some() || settled.is_err() {
        session.close_with(CloseMode::StopAndJoin).await
    } else {
        session
            .drain_until(async {
                interrupted = Some(stop.as_mut().await);
            })
            .await
    }
    .map_err(Into::into)
    .and_then(cleanup);
    let flush = tokio::time::timeout(OUTPUT_TIMEOUT, async {
        if let Ok(Some(end)) = &settled {
            out.settled(end).await?;
        }
        out.finish().await?;
        Result::Ok(())
    });
    let flushed = if interrupted.is_some() {
        flush.await
    } else {
        tokio::select! {
            biased;
            reason = stop.as_mut() => return reason.exit("print mode", closed),
            res = flush => res,
        }
    };
    if let Some(stop) = interrupted {
        return stop.exit(
            "print mode",
            closed.and(settled.map(|_| ())).and_then(|()| flushed?),
        );
    }
    closed?;
    let end = settled?;
    flushed??;
    match end.map(|end| end.outcome) {
        None | Some(TurnOutcome::Completed) => Ok(0),
        Some(TurnOutcome::Failed(err)) => Err(RunError::Failed(err).into()),
        Some(TurnOutcome::Stopped) => Err(RunError::Stopped.into()),
        Some(TurnOutcome::MaxTokens) => Err(RunError::MaxTokens.into()),
    }
}

async fn drive(
    session: &Session,
    prompts: Vec<String>,
    resume: bool,
    out: &mut Output<impl AsyncWrite + Unpin>,
    mut stop: Pin<&mut impl Future<Output = Stop>>,
    interrupted: &mut Option<Stop>,
) -> Result<Option<TurnSummary>> {
    let mut obs = session.observe();
    let st = session.status_detail().await?;
    out.seq = st.rev;
    let mut recovery = if st.passive {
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
        Some(RecoveryProof::CustodyLost {
            session_id: session.id().clone(),
            turn,
            generation,
        })
    } else {
        None
    };
    let mut prompts = prompts.into_iter().peekable();
    loop {
        if let Some(reason) = crate::ready_stop(stop.as_mut()).await {
            *interrupted = Some(reason);
            return Ok(None);
        }
        let mut turn = if let Some(proof) = recovery.take() {
            let cancel = CancellationToken::new();
            let _guard = cancel.clone().drop_guard();
            let mut job = std::pin::pin!(session.resume(proof, cancel.clone()));
            tokio::select! {
                biased;
                reason = stop.as_mut() => {
                    *interrupted = Some(reason);
                    cancel.cancel();
                    match job.await {
                        Ok(_) | Err(RuntimeError::RecoveryCancelled) => return Ok(None),
                        Err(err) => return Err(err.into()),
                    }
                }
                res = &mut job => res?,
            }
            .ok_or_else(|| io::Error::other("interrupted turn disappeared during recovery"))?
        } else if let Some(prompt) = prompts.next() {
            session.submit(crate::message(prompt)).await?.turn()
        } else {
            return Ok(None);
        };
        let end = loop {
            tokio::select! {
                biased;
                reason = stop.as_mut() => *interrupted = Some(reason),
                res = notices(session, &mut obs, turn, out) => res?,
            }
            if interrupted.is_some() {
                session.interrupt().await?;
            }
            let end = session.wait(turn).await?;
            if interrupted.is_some() || end.outcome != TurnOutcome::Completed {
                break end;
            }
            let Some(next) =
                await_continuation(session, &mut obs, out, stop.as_mut(), interrupted).await?
            else {
                break end;
            };
            turn = next;
        };
        if interrupted.is_some()
            || end.outcome != TurnOutcome::Completed
            || prompts.peek().is_none()
        {
            return Ok(Some(end));
        }
        tokio::select! {
            biased;
            reason = stop.as_mut() => {
                *interrupted = Some(reason);
                return Ok(Some(end));
            }
            res = tokio::time::timeout(OUTPUT_TIMEOUT, async {
                out.settled(&end).await?;
                out.finish().await?;
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
            }) => res??,
        }
    }
}

async fn await_continuation(
    session: &Session,
    obs: &mut Observer,
    out: &mut Output<impl AsyncWrite + Unpin>,
    mut stop: Pin<&mut impl Future<Output = Stop>>,
    interrupted: &mut Option<Stop>,
) -> Result<Option<TurnId>> {
    loop {
        let st = session.status_detail().await?;
        if let Some(turn) = st.active_turn {
            return Ok(Some(turn));
        }
        if !st.compacting {
            return Ok(None);
        }
        tokio::select! {
            biased;
            reason = stop.as_mut() => {
                *interrupted = Some(reason);
                session.interrupt().await?;
                return Ok(None);
            }
            note = obs.recv() => match note {
                Some(Notice::Committed(rec)) => {
                    let started = match rec.entry {
                        Entry::TurnStarted { turn, .. } => Some(turn),
                        _ => None,
                    };
                    out.record(&rec).await?;
                    if let Some(turn) = started {
                        return Ok(Some(turn));
                    }
                }
                Some(Notice::Lagged { dropped }) => {
                    out.event(Event::Lagged { dropped }).await?;
                }
                Some(_) => {}
                None => return Ok(None),
            },
            () = tokio::time::sleep(Duration::from_millis(25)) => {}
        }
    }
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
            Notice::Live { tail, .. } if live => {
                out.event(Event::Live {
                    text: &tail.text,
                    reasoning: &tail.reasoning,
                    active_tools: tail.active_tools.iter().map(|t| t.label.as_str()).collect(),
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
            Notice::Live { .. }
            | Notice::TurnSettled { .. }
            | Notice::Compacting(_)
            | Notice::ContextTokens(_) => {}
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
        active_tools: Vec<&'a str>,
    },
    TurnSettled {
        #[serde(rename = "type")]
        kind: &'static str,
        usage: Usage,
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
    settled: Option<TurnId>,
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
            let mut separated = false;
            for part in &msg.parts {
                if let ContentPart::Text(text) | ContentPart::ResponsesText { text, .. } = part {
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
                    if !separated && self.newline {
                        tokio::time::timeout(OUTPUT_TIMEOUT, self.stdout.write_all(b"\n"))
                            .await??;
                    }
                    separated = true;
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

    async fn settled(&mut self, end: &TurnSummary) -> Result<()> {
        self.complete_frame().await?;
        if self.settled == Some(end.turn) {
            return Ok(());
        }
        self.settled = Some(end.turn);
        self.event(Event::TurnSettled {
            kind: "done",
            usage: end.usage,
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
