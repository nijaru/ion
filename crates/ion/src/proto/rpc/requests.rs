use std::io;

use futures_util::StreamExt;
use ion_agent::{Admission, CloseMode, RuntimeError, Session};
use ion_ai::{ContentPart, Message, Role};
use ion_session::{MachineError, RecoveryProof};
use tokio::{io::AsyncBufRead, sync::mpsc};

use super::{
    Command, CompactOutcome, End, ErrorCode, Reply, Request, Response, eof, history, runtime_code,
};
use crate::proto::{
    ProtoError,
    framing::{Line, MAX_LINE_BYTES, encode},
};

const MAX_PENDING: usize = 128;
const MAX_PENDING_BYTES: usize = 16 * 1024 * 1024;

type InFlight<'a> = futures_util::stream::FuturesUnordered<
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<usize, ProtoError>> + Send + 'a>>,
>;

fn decode(buf: &[u8]) -> Result<Request, (Option<String>, ProtoError)> {
    #[derive(serde::Deserialize)]
    struct Header {
        id: String,
    }

    serde_json::from_slice(buf).map_err(|err| {
        // Recover correlation only from an intact object with one valid id.
        let id = if buf.iter().find(|b| !b.is_ascii_whitespace()) == Some(&b'{') {
            serde_json::from_slice::<Header>(buf).ok().map(|h| h.id)
        } else {
            None
        };
        (id, err.into())
    })
}

pub(super) async fn commands(
    session: &Session,
    reader: &mut (impl AsyncBufRead + Unpin),
    tx: &mpsc::Sender<Vec<u8>>,
) -> Result<End, ProtoError> {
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
                        let req = decode(&line.buf);
                        line.buf.clear();
                        (req, n)
                    }
                    Err(err) if err.kind() == io::ErrorKind::InvalidData => (Err((None, ProtoError::FrameTooLarge)), 0),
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
                    Err((id, err)) => {
                        let buf = reply(id, Err(err))?;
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
                        return Ok(End::Close { id, mode });
                    }
                    cmd => {
                        let tx = tx.clone();
                        if matches!(cmd, Command::Interrupt) {
                            session.cancel_follow_ups();
                        }
                        if let Command::FollowUp { key, text, images } = cmd {
                            let admission = session.enqueue_follow_up(key, input(text, images));
                            in_flight.push(Box::pin(async move {
                                let ticket = admission.await;
                                let slot = tx.reserve().await.map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
                                let out = ticket.admit().await.map(admitted).map_err(Into::into);
                                slot.send(reply(id, out)?);
                                Ok(bytes)
                            }));
                            continue;
                        }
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

pub(super) fn admitted(adm: Admission) -> Response {
    Response::Admitted {
        turn: adm.turn(),
        existing: matches!(adm, Admission::Existing { .. }),
        status: receipt_status(adm),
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

async fn run(session: &Session, cmd: Command) -> Result<Response, ProtoError> {
    let out = match cmd {
        Command::Compact { instructions } => {
            use ion_agent::CompactOutcome as Outcome;
            let outcome = match session.compact(instructions).await? {
                Outcome::Compacted => CompactOutcome::Compacted,
                Outcome::LocalFallback => CompactOutcome::LocalFallback,
                Outcome::NothingToCompact => CompactOutcome::NothingToCompact,
                Outcome::Cancelled => CompactOutcome::Cancelled,
            };
            Response::Compacted { outcome }
        }
        Command::Submit { key, text, images } => {
            let msg = input(text, images);
            let adm = match key {
                Some(key) => session.submit_keyed(key, msg).await?,
                None => Admission::Started(session.submit(msg).await?),
            };
            admitted(adm)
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
            let active = status.active_turn().filter(|_| status.passive());
            if turn.is_some() && turn != active {
                return Err(ProtoError::InvalidRequest(
                    "turn must match the passive turn",
                ));
            }
            if let Some(turn) = status.running_turn() {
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
            Response::Resumed {
                turn: turn.map(|run| run.turn()),
            }
        }
        Command::SetThinking { effort } => {
            session.set_effort(effort).await?;
            Response::ThinkingSet
        }
        Command::SetName { name } => {
            session.set_name(name).await?;
            Response::NameSet
        }
        Command::Status => {
            let st = session.status_detail().await?;
            Response::Status {
                session_id: session.id().clone(),
                rev: st.rev,
                active_turn: st.active_turn(),
                passive: st.passive(),
                compacting: st.compacting,
                generation: st.generation(),
                model: st
                    .model
                    .ok_or_else(|| io::Error::other("session snapshot missing model"))?,
                effort: st.effort,
                name: st.name,
            }
        }
        Command::FollowUp { .. } | Command::Entries { .. } | Command::Close { .. } => {
            return Err(io::Error::other("request was routed to the wrong handler").into());
        }
    };
    Ok(out)
}

fn receipt_status(admission: Admission) -> Option<ion_agent::ReceiptStatus> {
    match admission {
        Admission::Started(_) | Admission::Steered(_) => None,
        Admission::Existing { status, .. } => Some(status),
    }
}

fn input(text: String, images: Vec<ion_ai::ImageData>) -> Message {
    let parts = std::iter::once(ContentPart::Text(text))
        .chain(images.into_iter().map(ContentPart::Image))
        .collect();
    Message {
        role: Role::User,
        parts,
    }
}

pub(super) fn reply(
    id: Option<String>,
    out: Result<Response, ProtoError>,
) -> Result<Vec<u8>, ProtoError> {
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
    let mut msg = Reply { id, response };
    match encode(&msg, MAX_LINE_BYTES) {
        Err(ProtoError::FrameTooLarge) => {}
        out => return out,
    }
    msg.response = Response::Error {
        code: ErrorCode::FrameTooLarge,
        message: "response exceeds the byte limit".into(),
        blocked_seq: None,
        min_bytes: None,
    };
    match encode(&msg, MAX_LINE_BYTES) {
        Err(ProtoError::FrameTooLarge) => {
            // Only the identifier itself can still exceed the frame budget.
            msg.id = None;
            encode(&msg, MAX_LINE_BYTES)
        }
        out => out,
    }
}

#[cfg(test)]
mod tests;
