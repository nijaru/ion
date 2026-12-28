mod history;
mod requests;
mod types;

pub use types::{
    Command, CompactOutcome, ErrorCode, Notification, OversizedEntry, Reply, Request, Response,
};

use std::{future::pending, io};

use ion_agent::{CloseMode, Notice, Observer, RuntimeError, Session};
use ion_session::JournalError;
use tokio::{
    io::{AsyncBufRead, AsyncWrite, BufReader},
    sync::mpsc,
};

use requests::{commands, reply};

use crate::{
    ProtoError, disconnected,
    framing::{Line, MAX_LINE_BYTES, QUEUE, encode, finish, pump},
    settled, stdio, stop, with_cleanup,
};

pub async fn serve_stdio(session: Session) -> Result<(), ProtoError> {
    let io = || Ok::<_, io::Error>((stdio::shutdown()?, stdio::stdin()?, stdio::stdout()?));
    match io() {
        Ok((shutdown, rx, tx)) => serve_until(session, BufReader::new(rx), tx, shutdown).await,
        Err(err) => with_cleanup(Err(err.into()), stop(session).await),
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
    // The three terminal permits and command headroom must not consume the
    // notice budget. Even a single compact call can publish 13 frames at once.
    let (tx, rx) = mpsc::channel(QUEUE + 3 + REPLY_SLOTS);
    let mut out = std::pin::pin!(pump(writer, rx));
    {
        // Final notices and stop-and-join must not wait behind a blocked stdout.
        let fatal_slot = tx.try_reserve().map_err(queue_error)?;
        let close_slot = tx.try_reserve().map_err(queue_error)?;
        let lag_slot = tx.try_reserve().map_err(queue_error)?;
        let mut obs = session.observe();
        let mut notices = std::pin::pin!(forward(&mut obs, &tx, lag_slot));
        let end = tokio::select! {
            biased;
            () = &mut shutdown => return stop(session).await,
            out = &mut out => return with_cleanup(disconnected(out), stop(session).await),
            end = &mut notices => end.map(|()| End::ObserverClosed),
            end = commands(&session, &mut reader, &tx) => end,
        };
        match end {
            Ok(End::Close { id, mode }) => {
                let mut lost = None;
                let report = {
                    let close = async {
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
                    };
                    // Joining the actor ends the broadcast; drain its last notices before Closed.
                    let (end, report) = tokio::join!(&mut notices, close);
                    disconnected(end)?;
                    report
                };
                if let Some(end) = lost {
                    let cleanup = report
                        .map_err(ProtoError::from)
                        .and_then(|r| settled(r.cleanup_errors));
                    return with_cleanup(disconnected(end), cleanup);
                }
                if let Err(err) = &report
                    && err.writer_fatal()
                {
                    fatal_slot.send(fatal(err)?);
                }
                close_slot.send(reply(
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
            Ok(End::Eof) => stop(session).await?,
            Err(err) => return with_cleanup(disconnected(Err(err)), stop(session).await),
        }
    }
    drop(tx);
    disconnected(finish(out).await)
}

enum End {
    Eof,
    ObserverClosed,
    Close { id: Option<String>, mode: CloseMode },
}

async fn eof(reader: &mut (impl AsyncBufRead + Unpin)) -> Result<(), ProtoError> {
    let mut line = Line::default();
    loop {
        // An always-ready peer must not starve the outstanding replies we're draining.
        for _ in 0..32 {
            match line.read(reader).await {
                Ok(None) => return Ok(()),
                Ok(Some(_)) => line.buf.clear(),
                Err(err) if err.kind() == io::ErrorKind::InvalidData => {}
                Err(err) => return Err(err.into()),
            }
        }
        tokio::task::yield_now().await;
    }
}

const REPLY_SLOTS: usize = 4;

async fn forward(
    obs: &mut Observer,
    tx: &mpsc::Sender<Vec<u8>>,
    lag_slot: mpsc::Permit<'_, Vec<u8>>,
) -> Result<(), ProtoError> {
    let mut dropped = 0u64;
    loop {
        tokio::select! {
            biased;
            room = tx.reserve_many(REPLY_SLOTS + 1), if dropped > 0 => {
                let mut room = room.map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
                if let Some(slot) = room.next() {
                    slot.send(encode(&Notification::Lagged { dropped }, MAX_LINE_BYTES)?);
                    dropped = 0;
                }
            }
            msg = obs.recv() => {
                let msg = match msg {
                    Some(Notice::Committed(rec)) => Notification::Committed { seq: rec.seq, entry: rec.entry },
                    Some(Notice::TurnSettled { turn, outcome, rev, continuation }) => Notification::TurnSettled { turn, outcome, rev, continuation },
                    Some(Notice::Live { rev, turn, tail: live }) => Notification::Live { rev, turn, live },
                    Some(Notice::Compacting(active)) => Notification::Compacting { active },
                    Some(Notice::CompactionFailed(message)) => Notification::CompactionFailed { message },
                    Some(Notice::ContextTokens(_) | Notice::StreamTiming { .. }) => continue,
                    Some(Notice::Lagged { dropped: n }) => {
                        dropped = dropped.saturating_add(n);
                        continue;
                    }
                    None => {
                        if dropped > 0 {
                            lag_slot.send(encode(&Notification::Lagged { dropped }, MAX_LINE_BYTES)?);
                        }
                        return Ok(());
                    }
                };
                let sent = if dropped == 0 && tx.capacity() > REPLY_SLOTS {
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

fn queue_error<T>(err: mpsc::error::TrySendError<T>) -> ProtoError {
    match err {
        mpsc::error::TrySendError::Full(_) => ProtoError::Backpressure,
        mpsc::error::TrySendError::Closed(_) => io::Error::from(io::ErrorKind::BrokenPipe).into(),
    }
}

fn runtime_code(err: &RuntimeError) -> ErrorCode {
    match err.primary() {
        RuntimeError::Journal(JournalError::CommitUncertain(_)) => ErrorCode::CommitUncertain,
        RuntimeError::Journal(JournalError::Fenced) => ErrorCode::Fenced,
        RuntimeError::HistoryGap(_) => ErrorCode::HistoryGap,
        _ => ErrorCode::Runtime,
    }
}

#[test]
fn nested_cleanup_preserves_fatal_and_reply_codes() {
    let wrap = |err| RuntimeError::WithCleanup {
        primary: Box::new(err),
        cleanup: Box::new(RuntimeError::Closed),
    };
    let err = wrap(wrap(
        JournalError::CommitUncertain("lost ack".into()).into(),
    ));
    assert!(err.writer_fatal());
    for frame in [fatal(&err).unwrap(), reply(None, Err(err.into())).unwrap()] {
        let msg: serde_json::Value = serde_json::from_slice(&frame).unwrap();
        assert_eq!(msg["code"], "commit_uncertain");
        assert!(msg["message"].as_str().unwrap().contains("cleanup"));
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
