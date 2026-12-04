mod history;
mod types;

pub use types::{Command, ErrorCode, Notification, Reply, Request, Response};

use std::{future::pending, io};

use ion_core::RecoveryProof;
use ion_runtime::{Admission, CloseMode, Notice, Observer, Session};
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
        let mut obs = std::pin::pin!(forward(session.observe(), &tx));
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
            err = &mut obs => Err(err),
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
                                        lost = Some(tokio::select! {
                                            biased;
                                            () = &mut shutdown => Ok(()),
                                            out = &mut out => out,
                                            input = eof(&mut reader) => input,
                                        });
                                    })
                                    .await
                            }
                            CloseMode::StopAndJoin => session.close_with(mode).await,
                        }
                    });
                    tokio::select! {
                        biased;
                        err = &mut obs => {
                            settled(close.await?)?;
                            return disconnected(Err(err));
                        }
                        report = &mut close => report,
                    }
                };
                if let Some(end) = lost {
                    settled(report?)?;
                    return disconnected(end);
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
    Close {
        id: Option<String>,
        mode: CloseMode,
        slot: mpsc::Permit<'a, Vec<u8>>,
    },
}

async fn commands<'a>(
    session: &Session,
    reader: &mut (impl AsyncBufRead + Unpin),
    tx: &'a mpsc::Sender<Vec<u8>>,
) -> Result<End<'a>, ProtoError> {
    let mut line = Line::default();
    loop {
        let req = match line.read(reader).await {
            Ok(None) => return Ok(End::Eof),
            Ok(Some(_)) => {
                let req = serde_json::from_slice::<Request>(&line.buf).map_err(Into::into);
                line.buf.clear();
                req
            }
            Err(err) if err.kind() == io::ErrorKind::InvalidData => Err(ProtoError::FrameTooLarge),
            Err(err) => return Err(err.into()),
        };
        let slot = tx
            .reserve()
            .await
            .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
        let Request { id, cmd } = match req {
            Ok(req) => req,
            Err(err) => {
                slot.send(reply(None, Err(err))?);
                continue;
            }
        };
        let buf = match cmd {
            Command::Close { mode } => {
                return Ok(End::Close {
                    id,
                    mode: mode.unwrap_or_default(),
                    slot,
                });
            }
            Command::Entries {
                after,
                limit,
                max_bytes,
            } => history::entries(session, &id, after, limit, max_bytes)
                .await
                .or_else(|err| reply(id, Err(err))),
            cmd => reply(id, run(session, cmd).await),
        };
        slot.send(buf?);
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
                existing: matches!(adm, Admission::Existing(_)),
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
                existing: matches!(adm, Admission::Existing(_)),
            }
        }
        Command::Interrupt => Response::Interrupted {
            cleanup_errors: session.interrupt().await?.cleanup_errors,
        },
        Command::Resume {
            expected_generation: generation,
        } => {
            let turn = match session.status().await?.1 {
                Some(turn) => {
                    session
                        .resume(RecoveryProof::CustodyLost {
                            session_id: session.id().clone(),
                            turn,
                            generation,
                        })
                        .await?
                }
                None => None,
            };
            Response::Resumed { turn }
        }
        Command::Status => {
            let (rev, active_turn) = session.status().await?;
            Response::Status { rev, active_turn }
        }
        Command::Entries { .. } | Command::Close { .. } => {
            return Err(io::Error::other("request was routed to the wrong handler").into());
        }
    };
    Ok(out)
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

async fn forward(mut obs: Observer, tx: &mpsc::Sender<Vec<u8>>) -> ProtoError {
    match notices(&mut obs, tx).await {
        Ok(()) => std::future::pending().await,
        Err(err) => err,
    }
}

async fn notices(obs: &mut Observer, tx: &mpsc::Sender<Vec<u8>>) -> Result<(), ProtoError> {
    const RESERVED: usize = 4;
    let mut dropped = 0u64;
    let mut open = true;
    while open || dropped > 0 {
        tokio::select! {
            biased;
            room = tx.reserve_many(RESERVED + 1), if dropped > 0 => {
                let mut room = room.map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
                if let Some(slot) = room.next() {
                    slot.send(encode(&Notification::Lagged { dropped }, MAX_LINE_BYTES)?);
                    dropped = 0;
                }
            }
            msg = obs.recv(), if open => {
                let msg = match msg {
                    Some(Notice::Committed(rec)) => Notification::Committed { seq: rec.seq, entry: rec.entry },
                    Some(Notice::TurnSettled { turn, outcome }) => Notification::TurnSettled { turn, outcome },
                    Some(Notice::Live(live)) => Notification::Live { live },
                    Some(Notice::Lagged { dropped: n }) => {
                        dropped = dropped.saturating_add(n);
                        continue;
                    }
                    None => { open = false; continue; }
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
    Ok(())
}

fn queue_error(err: mpsc::error::TrySendError<Vec<u8>>) -> ProtoError {
    match err {
        mpsc::error::TrySendError::Full(_) => ProtoError::Backpressure,
        mpsc::error::TrySendError::Closed(_) => io::Error::from(io::ErrorKind::BrokenPipe).into(),
    }
}

fn reply(id: Option<String>, out: Result<Response, ProtoError>) -> Result<Vec<u8>, ProtoError> {
    let response = match out {
        Ok(response) => response,
        Err(err) => Response::Error {
            code: match err {
                ProtoError::Json(_) => ErrorCode::InvalidRequest,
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
