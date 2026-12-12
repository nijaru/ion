mod history;
mod types;

pub use types::{Command, ErrorCode, Notification, OversizedEntry, Reply, Request, Response};

use std::{future::pending, io};

use futures_util::StreamExt;
use ion_core::{JournalError, MachineError, RecoveryProof};
use ion_runtime::{Admission, CloseMode, Notice, Observer, RuntimeError, Session};
use ion_wire::{ContentPart, Message, Role};
use tokio::{
    io::{AsyncBufRead, AsyncWrite, BufReader},
    sync::mpsc,
};

use crate::{
    ProtoError,
    framing::{Line, MAX_LINE_BYTES, QUEUE, encode, finish, pump},
    settled, stdio, stop,
};

pub async fn serve_stdio(session: Session) -> Result<(), ProtoError> {
    let io = || Ok::<_, io::Error>((stdio::shutdown()?, stdio::stdin()?, stdio::stdout()?));
    match io() {
        Ok((shutdown, rx, tx)) => serve_until(session, BufReader::new(rx), tx, shutdown).await,
        Err(err) => {
            stop(session).await?;
            Err(err.into())
        }
    }
}

pub async fn serve(
    session: Session,
    reader: impl AsyncBufRead + Unpin,
    writer: impl AsyncWrite + Unpin,
) -> Result<(), ProtoError> {
    serve_until(session, reader, writer, pending()).await
}

async fn serve_until(
    session: Session,
    mut reader: impl AsyncBufRead + Unpin,
    writer: impl AsyncWrite + Unpin,
    shutdown: impl Future<Output = ()>,
) -> Result<(), ProtoError> {
    tokio::pin!(shutdown);
    let (tx, rx) = mpsc::channel(QUEUE);
    let mut out = std::pin::pin!(pump(writer, rx));
    {
        let fatal_slot = tx
            .reserve()
            .await
            .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
        let mut obs = session.observe();
        let mut notices = std::pin::pin!(forward(&mut obs, &tx));
        let end = tokio::select! {
            biased;
            () = &mut shutdown => {
                stop(session).await?;
                return Ok(());
            }
            out = &mut out => {
                stop(session).await?;
                return disconnected(out);
            }
            end = &mut notices => end.map(|()| End::ObserverClosed),
            end = commands(&session, &mut reader, &tx) => end,
        };
        match end {
            Ok(End::Close { id, mode, slot }) => {
                let mut lost = None;
                let report = {
                    let mut close = std::pin::pin!(async {
                        match mode {
                            CloseMode::Drain => {
                                session
                                    .drain_until(async {
                                        lost = tokio::select! {
                                            biased;
                                            () = &mut shutdown => Some(Ok(())),
                                            out = &mut out => Some(out),
                                            input = eof(&mut reader) => input.err().map(Err),
                                        };
                                    })
                                    .await
                            }
                            CloseMode::StopAndJoin => session.close_with(mode).await,
                        }
                    });
                    tokio::select! {
                        biased;
                        end = &mut notices => {
                            let report = close.await;
                            disconnected(end)?;
                            report
                        }
                        report = &mut close => report,
                    }
                };
                if let Some(end) = lost {
                    settled(report?.cleanup_errors)?;
                    return disconnected(end);
                }
                if let Err(err) = &report
                    && matches!(
                        err,
                        RuntimeError::Journal(
                            JournalError::CommitUncertain(_) | JournalError::Fenced
                        )
                    )
                {
                    fatal_slot.send(fatal(err)?);
                }
                slot.send(reply(
                    id,
                    report
                        .map(|r| Response::Closed {
                            cleanup_errors: r.cleanup_errors,
                        })
                        .map_err(Into::into),
                )?);
            }
            Ok(End::ObserverClosed) => {
                if let Some(err) = session.terminal_error() {
                    fatal_slot.send(fatal(&err)?);
                    // The actor's terminal error is already queued for the client.
                    let _ = session.close_with(CloseMode::StopAndJoin).await;
                } else {
                    stop(session).await?;
                }
            }
            end => {
                stop(session).await?;
                if let Err(err) = end {
                    return disconnected(Err(err));
                }
            }
        }
    }
    drop(tx);
    disconnected(finish(out).await)
}

enum End<'a> {
    Eof,
    ObserverClosed,
    Close {
        id: Option<String>,
        mode: CloseMode,
        slot: mpsc::Permit<'a, Vec<u8>>,
    },
}

const MAX_PENDING: usize = 128;
const MAX_PENDING_BYTES: usize = 16 * 1024 * 1024;

type InFlight<'a> = futures_util::stream::FuturesUnordered<
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<usize, ProtoError>> + Send + 'a>>,
>;

async fn commands<'a>(
    session: &Session,
    reader: &mut (impl AsyncBufRead + Unpin),
    tx: &'a mpsc::Sender<Vec<u8>>,
) -> Result<End<'a>, ProtoError> {
    // Commands run as in-flight futures polled beside the line reader: a
    // slow Submit or Resume must not head-of-line block an Interrupt read
    // from the next line. Data commands reserve a reply before dispatch.
    // Interrupt stops owned work even if the reply channel is full.
    // Bound pending request count and bytes, including malformed frames;
    // overload closes the transport and joins admitted work rather than
    // blocking the reader behind a pending data request.
    // EOF discards outstanding reply waits, not admitted work.
    let mut line = Line::default();
    let mut in_flight: InFlight<'_> = futures_util::stream::FuturesUnordered::new();
    let mut pending = 0usize;
    loop {
        tokio::select! {
            biased;
            done = in_flight.next(), if !in_flight.is_empty() => {
                if let Some(out) = done {
                    pending -= out?;
                }
            }
            req = line.read(reader) => {
                let (req, bytes) = match req {
                    Ok(None) => return Ok(End::Eof),
                    Ok(Some(n)) => {
                        let req = serde_json::from_slice::<Request>(&line.buf).map_err(Into::into);
                        line.buf.clear();
                        (req, n)
                    }
                    Err(err) if err.kind() == io::ErrorKind::InvalidData => (Err(ProtoError::FrameTooLarge), 0),
                    Err(err) => return Err(err.into()),
                };
                if !matches!(&req, Ok(Request { cmd: Command::Close { .. }, .. })) {
                    // Reserve one extra frame for stop, even with a blocked writer.
                    let urgent = matches!(&req, Ok(Request { cmd: Command::Interrupt, .. }));
                    let extra = usize::from(urgent);
                    if in_flight.len() >= MAX_PENDING + extra
                        || pending.saturating_add(bytes) > MAX_PENDING_BYTES + extra * MAX_LINE_BYTES
                    {
                        return Err(ProtoError::Backpressure);
                    }
                    pending += bytes;
                }
                let Request { id, cmd } = match req {
                    Ok(req) => req,
                    Err(err) => {
                        let buf = reply(None, Err(err))?;
                        let tx = tx.clone();
                        in_flight.push(Box::pin(async move {
                            let slot = tx
                                .reserve()
                                .await
                                .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
                            slot.send(buf);
                            Ok(bytes)
                        }));
                        continue;
                    }
                };
                match cmd {
                    Command::Close { mode } => {
                        let mode = mode.unwrap_or_default();
                        if mode == CloseMode::Drain {
                            let mut lost = std::pin::pin!(eof(reader));
                            while !in_flight.is_empty() {
                                tokio::select! {
                                    biased;
                                    done = in_flight.next() => {
                                        if let Some(done) = done {
                                            done?;
                                        }
                                    }
                                    end = &mut lost => {
                                        end?;
                                        return Ok(End::Eof);
                                    }
                                }
                            }
                        }
                        // Stop-and-join must not wait for requests that need
                        // that stop to complete. Only reply waits are dropped.
                        drop(in_flight);
                        let slot = tx
                            .reserve()
                            .await
                            .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
                        return Ok(End::Close {
                            id,
                            mode,
                            slot,
                        });
                    }
                    cmd => {
                        let tx = tx.clone();
                        in_flight.push(Box::pin(async move {
                            if matches!(cmd, Command::Interrupt) {
                                let buf = dispatch(session, id, cmd).await?;
                                tx.send(buf).await.map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
                            } else {
                                let slot = tx
                                    .reserve()
                                    .await
                                    .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
                                slot.send(dispatch(session, id, cmd).await?);
                            }
                            Ok(bytes)
                        }));
                    }
                }
            }
        }
    }
}

async fn dispatch(
    session: &Session,
    id: Option<String>,
    cmd: Command,
) -> Result<Vec<u8>, ProtoError> {
    match cmd {
        Command::Entries {
            after,
            limit,
            max_bytes,
            summarize_oversized,
        } => history::entries(session, &id, after, limit, max_bytes, summarize_oversized)
            .await
            .or_else(|err| reply(id, Err(err))),
        cmd => reply(id, run(session, cmd).await),
    }
}

async fn eof(reader: &mut (impl AsyncBufRead + Unpin)) -> Result<(), ProtoError> {
    let mut line = Line::default();
    loop {
        match line.read(reader).await {
            Ok(None) => return Ok(()),
            Ok(Some(_)) => line.buf.clear(),
            Err(err) if err.kind() == io::ErrorKind::InvalidData => {}
            Err(err) => return Err(err.into()),
        }
    }
}

async fn run(session: &Session, cmd: Command) -> Result<Response, ProtoError> {
    let out = match cmd {
        Command::Submit { key, text, images } => {
            let msg = input(text, images);
            let adm = match key {
                Some(key) => session.submit_keyed(key, msg).await?,
                None => session.submit(msg).await?,
            };
            Response::Admitted {
                turn: adm.turn(),
                existing: matches!(adm, Admission::Existing { .. }),
                status: receipt_status(adm),
            }
        }
        Command::Steer {
            turn,
            key,
            text,
            images,
        } => {
            let adm = session.steer(turn, key, input(text, images)).await?;
            Response::Steered {
                turn: adm.turn(),
                existing: matches!(adm, Admission::Existing { .. }),
                status: receipt_status(adm),
            }
        }
        Command::Interrupt => Response::Interrupted {
            cleanup_errors: session.interrupt().await?.cleanup_errors,
        },
        Command::Resume {
            expected_generation: generation,
            turn,
        } => {
            let status = session.status_detail().await?;
            let active = status.active_turn.filter(|_| status.passive);
            if turn.is_some() && turn != active {
                return Err(ProtoError::InvalidRequest(
                    "turn must match the passive turn",
                ));
            }
            if !status.passive
                && let Some(turn) = status.active_turn
            {
                return Err(RuntimeError::from(MachineError::TurnActive(turn)).into());
            }
            let turn = match active {
                Some(turn) => {
                    session
                        .resume(
                            RecoveryProof::CustodyLost {
                                session_id: session.id().clone(),
                                turn,
                                generation,
                            },
                            Default::default(),
                        )
                        .await?
                }
                None => None,
            };
            Response::Resumed { turn }
        }
        Command::Status => {
            let st = session.status_detail().await?;
            Response::Status {
                rev: st.rev,
                active_turn: st.active_turn,
                passive: st.passive,
                compacting: st.compacting,
                generation: st.generation,
            }
        }
        Command::Entries { .. } | Command::Close { .. } => {
            return Err(io::Error::other("request was routed to the wrong handler").into());
        }
    };
    Ok(out)
}

fn receipt_status(admission: Admission) -> Option<ion_runtime::ReceiptStatus> {
    match admission {
        Admission::Started(_) => None,
        Admission::Existing { status, .. } => Some(status),
    }
}

fn input(text: String, images: Vec<ion_wire::ImageData>) -> Message {
    let parts = std::iter::once(ContentPart::Text(text))
        .chain(images.into_iter().map(ContentPart::Image))
        .collect();
    Message {
        role: Role::User,
        parts,
    }
}

async fn forward(obs: &mut Observer, tx: &mpsc::Sender<Vec<u8>>) -> Result<(), ProtoError> {
    const RESERVED: usize = 4;
    let mut dropped = 0u64;
    loop {
        tokio::select! {
            biased;
            room = tx.reserve_many(RESERVED + 1), if dropped > 0 => {
                let mut room = room.map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
                if let Some(slot) = room.next() {
                    slot.send(encode(&Notification::Lagged { dropped }, MAX_LINE_BYTES)?);
                    dropped = 0;
                }
            }
            msg = obs.recv() => {
                let msg = match msg {
                    Some(Notice::Committed(rec)) => Notification::Committed { seq: rec.seq, entry: rec.into_public().entry },
                    Some(Notice::TurnSettled { turn, outcome, rev, continuation }) => Notification::TurnSettled { turn, outcome, rev, continuation },
                    Some(Notice::Live { rev, turn, tail: live }) => Notification::Live { rev, turn, live },
                    Some(Notice::Compacting(active)) => Notification::Compacting { active },
                    Some(Notice::ContextTokens(_)) => continue,
                    Some(Notice::Lagged { dropped: n }) => {
                        dropped = dropped.saturating_add(n);
                        continue;
                    }
                    None => return Ok(()),
                };
                let sent = if dropped == 0 && tx.capacity() > RESERVED {
                    match encode(&msg, MAX_LINE_BYTES) {
                        Ok(buf) => { tx.try_send(buf).map_err(queue_error)?; true }
                        Err(ProtoError::FrameTooLarge) => false,
                        Err(err) => return Err(err),
                    }
                } else {
                    false
                };
                if !sent && !matches!(msg, Notification::Live { .. }) {
                    dropped = dropped.saturating_add(1);
                }
            }
        }
    }
}

fn queue_error(err: mpsc::error::TrySendError<Vec<u8>>) -> ProtoError {
    match err {
        mpsc::error::TrySendError::Full(_) => ProtoError::Backpressure,
        mpsc::error::TrySendError::Closed(_) => io::Error::from(io::ErrorKind::BrokenPipe).into(),
    }
}

fn runtime_code(err: &RuntimeError) -> ErrorCode {
    match err {
        RuntimeError::Journal(JournalError::CommitUncertain(_)) => ErrorCode::CommitUncertain,
        RuntimeError::Journal(JournalError::Fenced) => ErrorCode::Fenced,
        _ => ErrorCode::Runtime,
    }
}

fn fatal(err: &RuntimeError) -> Result<Vec<u8>, ProtoError> {
    encode(
        &Notification::Fatal {
            code: runtime_code(err),
            message: err.to_string(),
        },
        MAX_LINE_BYTES,
    )
}

fn reply(id: Option<String>, out: Result<Response, ProtoError>) -> Result<Vec<u8>, ProtoError> {
    let response = match out {
        Ok(response) => response,
        Err(err) => Response::Error {
            code: match err {
                ProtoError::Json(_) | ProtoError::InvalidRequest(_) => ErrorCode::InvalidRequest,
                ProtoError::Runtime(ref err) => runtime_code(err),
                ProtoError::FrameTooLarge => ErrorCode::FrameTooLarge,
                ProtoError::HistoryGap(_) => ErrorCode::HistoryGap,
                ProtoError::EntryTooLarge(_) => ErrorCode::EntryTooLarge,
                ProtoError::PageBudget(_) => ErrorCode::PageBudget,
                _ => ErrorCode::Runtime,
            },
            // The structured size error must fit even at the empty page budget.
            message: match err {
                ProtoError::EntryTooLarge(_) => String::new(),
                _ => err.to_string(),
            },
            blocked_seq: match err {
                ProtoError::EntryTooLarge(seq) => Some(seq),
                _ => None,
            },
            min_bytes: match err {
                ProtoError::PageBudget(min) => Some(min),
                _ => None,
            },
        },
    };
    match encode(&Reply { id, response }, MAX_LINE_BYTES) {
        Err(ProtoError::FrameTooLarge) => encode(
            &Reply {
                id: None,
                response: Response::Error {
                    code: ErrorCode::FrameTooLarge,
                    message: "response exceeds the byte limit".into(),
                    blocked_seq: None,
                    min_bytes: None,
                },
            },
            MAX_LINE_BYTES,
        ),
        out => out,
    }
}

fn disconnected(out: Result<(), ProtoError>) -> Result<(), ProtoError> {
    match out {
        Err(err) if err.disconnected() => Ok(()),
        out => out,
    }
}

#[cfg(test)]
mod tests;
