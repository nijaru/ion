use std::{
    io::{self, IsTerminal},
    pin::Pin,
    time::Duration,
};

use ion_agent::{
    CancellationToken, CloseMode, Notice, Observer, RuntimeError, Session, SessionClient,
    ToolError, TurnSummary,
};
use ion_ai::{ContentPart, Usage};
use ion_proto::stdio;
use ion_session::{Entry, ExecutionId, Record, Seq, TurnId, TurnOutcome};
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
    #[error(
        "command outcome unknown; Ion did not rerun it or send further prompts. Check its effects before continuing"
    )]
    UnknownCommand,
    #[error("turn stopped")]
    Stopped,
    #[error("turn reached the output token limit")]
    MaxTokens,
}

const STDIN_LIMIT: u64 = 1024 * 1024;

pub async fn with_stdin(mut args: Vec<String>) -> Result<Vec<String>> {
    let mut bytes = Vec::new();
    if !io::stdin().is_terminal() {
        stdio::stdin()?
            .take(STDIN_LIMIT + 1)
            .read_to_end(&mut bytes)
            .await?;
        if bytes.len() as u64 > STDIN_LIMIT {
            return Err(clap::Error::raw(
                clap::error::ErrorKind::InvalidValue,
                "stdin exceeds 1 MiB",
            )
            .into());
        }
    }
    let text = std::str::from_utf8(&bytes)?.trim_end_matches(['\r', '\n']);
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
        session_id: session.id().clone(),
        defer: false,
        stdout,
        json,
        filter: (tty && !json).then(Filter::default),
        newline: false,
        streaming_agent: false,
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
    let Some(end) = end else { return Ok(0) };
    match end.outcome {
        TurnOutcome::Completed if end.succeeded() => Ok(0),
        // Print mode only sees operator turns when settling an interrupted command.
        TurnOutcome::Completed => Err(RunError::UnknownCommand.into()),
        TurnOutcome::Failed(err) => Err(RunError::Failed(err).into()),
        TurnOutcome::Stopped => Err(RunError::Stopped.into()),
        TurnOutcome::MaxTokens => Err(RunError::MaxTokens.into()),
    }
}

async fn drive(
    session: &SessionClient,
    prompts: Vec<String>,
    resume: bool,
    out: &mut Output<impl AsyncWrite + Unpin>,
    mut stop: Pin<&mut impl Future<Output = Stop>>,
    interrupted: &mut Option<Stop>,
) -> Result<Option<TurnSummary>> {
    let st = session.status_detail().await?;
    out.seq = st.rev;
    let mut recovery = st.recovery();
    if !resume && let Some(target) = recovery {
        let ExecutionId {
            turn, generation, ..
        } = target;
        return Err(RunError::Passive {
            turn: turn.0,
            generation,
        }
        .into());
    }
    let mut prompts = prompts.into_iter().peekable();
    loop {
        if let Some(reason) = crate::ready_stop(stop.as_mut()).await {
            *interrupted = Some(reason);
            return Ok(None);
        }
        let mut obs = session.observe();
        let run = {
            let cancel = CancellationToken::new();
            let _guard = cancel.clone().drop_guard();
            let mut job = std::pin::pin!(async {
                if let Some(target) = recovery.take() {
                    let run = session
                        .resume(target, cancel.clone())
                        .await?
                        .ok_or_else(|| {
                            io::Error::other("interrupted turn disappeared during recovery")
                        })?;
                    Ok(Some(run))
                } else if let Some(prompt) = prompts.next() {
                    session
                        .submit_fresh(crate::message(prompt), cancel.clone())
                        .await
                        .map(Some)
                } else {
                    Ok(None)
                }
            });
            tokio::select! {
                biased;
                reason = stop.as_mut() => {
                    *interrupted = Some(reason);
                    cancel.cancel();
                    // Don't mistake a lost commit acknowledgement for a clean cancellation.
                    match job.await {
                        Ok(_) | Err(RuntimeError::RecoveryCancelled | RuntimeError::AdmissionCancelled) => return Ok(None),
                        Err(err) => return Err(err.into()),
                    }
                }
                res = &mut job => match res? {
                    Some(run) => run,
                    None => return Ok(None),
                },
            }
        };
        let end = tokio::select! {
            biased;
            reason = stop.as_mut() => {
                *interrupted = Some(reason);
                run.request_stop().await?;
                let end = run.wait().await?;
                // A blocked pipe must not retain the writer lease during shutdown.
                out.defer = true;
                replay(session, out).await?;
                end
            }
            res = notices(session, &mut obs, &run, out) => res?,
        };
        if interrupted.is_some() || !end.succeeded() || prompts.peek().is_none() {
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

async fn notices(
    session: &SessionClient,
    obs: &mut Observer,
    run: &ion_agent::Run,
    out: &mut Output<impl AsyncWrite + Unpin>,
) -> Result<TurnSummary> {
    let mut live = true;
    let wait = run.wait();
    tokio::pin!(wait);
    let end = loop {
        let note = tokio::select! {
            biased;
            end = &mut wait => break end,
            note = obs.recv() => match note {
                Some(note) => note,
                None => break wait.await,
            }
        };
        match note {
            Notice::Committed(rec) => {
                out.record(rec).await?;
            }
            Notice::Live { tail, .. } if live => {
                out.event(Event::Live {
                    text: &tail.text,
                    reasoning: &tail.reasoning,
                    retry: tail.retry,
                    active_tools: tail.active_tools.iter().map(|t| t.label.as_str()).collect(),
                })
                .await?;
            }
            Notice::CompactionFailed(message) => {
                out.event(Event::CompactionFailed { message: &message })
                    .await?
            }
            Notice::Lagged { dropped } => {
                live = false;
                out.event(Event::Lagged { dropped }).await?;
                replay(session, out).await?;
            }
            Notice::Live { .. }
            | Notice::TurnSettled { .. }
            | Notice::Compacting(_)
            | Notice::StreamTiming { .. }
            | Notice::ContextTokens(_) => {}
        }
    };
    if matches!(end, Ok(_) | Err(RuntimeError::Tool(ToolError::Cleanup(_)))) {
        replay(session, out).await?;
    }
    end.map_err(Into::into)
}

async fn replay(session: &SessionClient, out: &mut Output<impl AsyncWrite + Unpin>) -> Result<()> {
    let mut replay = session.replay(out.seq).await?;
    while let Some(rec) = replay.next().await? {
        out.record(rec).await?;
    }
    Ok(())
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
        #[serde(skip_serializing_if = "Option::is_none")]
        retry: Option<ion_session::transcript::RetryProgress>,
        active_tools: Vec<&'a str>,
    },
    TurnSettled {
        #[serde(rename = "type")]
        kind: &'static str,
        session_id: ion_session::SessionId,
        usage: Usage,
        turn: TurnId,
        outcome: &'a TurnOutcome,
        #[serde(skip_serializing_if = "Option::is_none")]
        operator_status: Option<ion_session::ToolStatus>,
        #[serde(skip_serializing_if = "Option::is_none")]
        final_text: Option<&'a str>,
    },
    CompactionFailed {
        message: &'a str,
    },
    Lagged {
        dropped: u64,
    },
}

struct Output<W> {
    session_id: ion_session::SessionId,
    defer: bool,
    stdout: W,
    json: bool,
    filter: Option<Filter>,
    newline: bool,
    streaming_agent: bool,
    settled: Option<TurnId>,
    seq: Seq,
    frame: Vec<u8>,
    sent: usize,
}

impl<W: AsyncWrite + Unpin> Output<W> {
    async fn record(&mut self, rec: Record) -> Result<()> {
        if rec.seq <= self.seq {
            return Ok(());
        }
        // Stage the whole record, including filter and deduplication state,
        // before the first cancellable write. Replay resumes at the next record.
        if self.json {
            self.queue(Event::Committed { record: &rec })?;
        } else if let Entry::AgentProgress {
            update: ion_session::AgentUpdate::Text(text),
            ..
        } = &rec.entry
        {
            // Agent chunks are already durable. Stream once, including across
            // replay catch-up; the final assistant entry repeats this text.
            self.text(text, !self.streaming_agent);
            self.streaming_agent = true;
        } else if let Entry::AssistantCommitted { msg, .. } = &rec.entry {
            if !std::mem::take(&mut self.streaming_agent) {
                let mut separated = false;
                for text in msg.parts.iter().filter_map(ContentPart::text) {
                    separated |= self.text(text, !separated);
                }
            }
        } else if matches!(
            rec.entry,
            Entry::TurnEnded { .. } | Entry::AgentInterrupted { .. }
        ) {
            self.streaming_agent = false;
        }
        self.seq = rec.seq;
        if !self.defer && !self.frame.is_empty() {
            tokio::time::timeout(OUTPUT_TIMEOUT, self.complete_frame()).await??;
            if !self.json {
                tokio::time::timeout(OUTPUT_TIMEOUT, self.stdout.flush()).await??;
            }
        }
        Ok(())
    }

    fn text(&mut self, text: &str, first: bool) -> bool {
        let filtered = self.filter.as_mut().map(|f| f.strip(text));
        let text = filtered.as_deref().unwrap_or(text);
        if text.is_empty() {
            return false;
        }
        if first && self.newline {
            self.frame.push(b'\n');
        }
        self.frame.extend_from_slice(text.as_bytes());
        self.newline = !text.ends_with('\n');
        true
    }

    fn queue(&mut self, event: Event<'_>) -> Result<()> {
        serde_json::to_writer(&mut self.frame, &event)?;
        self.frame.push(b'\n');
        Ok(())
    }

    async fn event(&mut self, event: Event<'_>) -> Result<()> {
        if self.json {
            self.queue(event)?;
            if !self.defer {
                tokio::time::timeout(OUTPUT_TIMEOUT, self.complete_frame()).await??;
            }
        }
        Ok(())
    }

    async fn settled(&mut self, end: &TurnSummary) -> Result<()> {
        self.defer = false;
        self.complete_frame().await?;
        if self.settled == Some(end.turn) {
            return Ok(());
        }
        self.settled = Some(end.turn);
        self.event(Event::TurnSettled {
            final_text: end.final_text(),
            kind: "done",
            session_id: self.session_id.clone(),
            usage: end.usage,
            turn: end.turn,
            outcome: &end.outcome,
            operator_status: end.operator_status,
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
            self.frame.push(b'\n');
            self.newline = false;
        }
        self.complete_frame().await?;
        self.stdout.flush().await
    }
}

#[cfg(test)]
mod tests;
