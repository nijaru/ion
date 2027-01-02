//! Stdio JSONL RPC and ACP adapters over Ion's session control plane.

pub mod acp;
pub mod framing;
pub mod rpc;
pub mod stdio;

#[derive(Debug, thiserror::Error)]
pub enum ProtoError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Journal(#[from] ion_session::JournalError),
    #[error(transparent)]
    Runtime(#[from] ion_agent::RuntimeError),
    #[error("{0}")]
    InvalidRequest(&'static str),
    #[error("session not found")]
    SessionNotFound,
    #[error("frame exceeds the byte limit")]
    FrameTooLarge,
    #[error("ACP peer error {code}: {message}")]
    Remote { code: i32, message: String },
    #[error("ACP protocol error: {0}")]
    Protocol(String),
    #[error("ACP peer disconnected: {0}")]
    Disconnected(String),
    #[error("ACP timed out during {0}")]
    Timeout(&'static str),
    #[error("entry at sequence {0:?} exceeds the page byte limit")]
    EntryTooLarge(ion_session::Seq),
    #[error("max_bytes must be at least {0} for this entries request")]
    PageBudget(usize),
    #[error("protocol queue is stalled or full")]
    Backpressure,
    #[error("{primary}; cleanup: {cleanup}")]
    WithCleanup {
        #[source]
        primary: Box<Self>,
        cleanup: Box<Self>,
    },
}

fn validate_images<'a>(
    images: impl Iterator<Item = (&'a str, &'a str)>,
) -> Result<(), &'static str> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use ion_ai::ImageData;
    let mut room = ImageData::PROMPT_BYTES;
    for (mime, data) in images {
        if !matches!(
            mime,
            ImageData::PNG | ImageData::JPEG | ImageData::GIF | ImageData::WEBP
        ) {
            return Err("unsupported image media type");
        }
        if data.len() > room.div_ceil(3) * 4 {
            return Err("image exceeds 2 MiB total");
        }
        if data.is_empty() {
            return Err("empty image data");
        }
        let bytes = STANDARD.decode(data).map_err(|_| "invalid image base64")?;
        room = room
            .checked_sub(bytes.len())
            .ok_or("image exceeds 2 MiB total")?;
    }
    Ok(())
}

fn disconnected(out: Result<(), ProtoError>) -> Result<(), ProtoError> {
    use std::io::ErrorKind::{BrokenPipe, ConnectionReset};

    match out {
        Err(ProtoError::Io(err)) if matches!(err.kind(), BrokenPipe | ConnectionReset) => Ok(()),
        out => out,
    }
}

fn with_cleanup<T>(
    result: Result<T, ProtoError>,
    cleanup: Result<(), ProtoError>,
) -> Result<T, ProtoError> {
    match (result, cleanup) {
        (result, Ok(())) => result,
        (Ok(_), Err(err)) => Err(err),
        (Err(primary), Err(cleanup)) => Err(ProtoError::WithCleanup {
            primary: Box::new(primary),
            cleanup: Box::new(cleanup),
        }),
    }
}

async fn stop(session: ion_agent::Session) -> Result<(), ProtoError> {
    settled(
        session
            .close_with(ion_agent::CloseMode::StopAndJoin)
            .await?
            .cleanup_errors,
    )
}

fn settled(errors: Vec<String>) -> Result<(), ProtoError> {
    if errors.is_empty() {
        Ok(())
    } else {
        Err(std::io::Error::other(errors.join("\n")).into())
    }
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, ProtoError> + Send + 'static,
) -> Result<T, ProtoError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(std::io::Error::other)?
}
