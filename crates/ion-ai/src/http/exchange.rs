use std::{future::Future, sync::Arc};

use bytes::Bytes;
use futures_core::Stream;
use futures_util::stream;
use serde_json::Value;
use url::Url;

use super::{HttpRetryConfig, Incoming, retry::Retries};
use crate::{Request, StreamEvent, WireError, WireFormat, codec::responses};

pub(super) async fn stream<F, Fut>(
    req: Arc<Request>,
    url: Url,
    body: Value,
    cfg: HttpRetryConfig,
    wire: WireFormat,
    mut send: F,
) -> Result<impl Stream<Item = Result<StreamEvent, WireError>> + use<F, Fut>, WireError>
where
    F: FnMut(Url, Bytes) -> Fut,
    Fut: Future<Output = Result<Incoming, WireError>>,
{
    let mut retries = Retries::new(cfg);
    let stateful = body.get("previous_response_id").is_some();
    let (rx, retry) = match retries
        .send(&mut send, url.clone(), bytes_of(wire, &url, body)?)
        .await
    {
        Ok(rx) => (rx, stateful.then_some((url, req))),
        Err(WireError::PreviousResponseNotFound(_)) if stateful => (
            retries
                .send(
                    &mut send,
                    url.clone(),
                    bytes_of(wire, &url, responses::encode_full(&req)?)?,
                )
                .await?,
            None,
        ),
        Err(err) => return Err(err),
    };

    Ok(stream::unfold(
        Some((rx, retry, send, retries, wire)),
        |state| async move {
            let (mut rx, retry, mut send, mut retries, wire) = state?;
            let mut ev = rx.next().await;
            if matches!(ev, Err(WireError::PreviousResponseNotFound(_)))
                && let Some((url, req)) = retry
            {
                ev = match responses::encode_full(&req).and_then(|b| bytes_of(wire, &url, b)) {
                    Ok(body) => match retries.send(&mut send, url, body).await {
                        Ok(new) => {
                            rx = new;
                            rx.next().await
                        }
                        // The caller already has a stream, so this 401 is not a pre-stream rejection.
                        Err(WireError::Unauthorized(msg)) => Err(WireError::Auth(msg)),
                        Err(err) => Err(err),
                    },
                    Err(err) => Err(rx.redact(err)),
                };
            }
            match ev {
                Ok(Some(ev)) => Some((Ok(ev), Some((rx, None, send, retries, wire)))),
                Ok(None) => None,
                Err(err) => Some((Err(err), None)),
            }
        },
    ))
}

/// Serialize the request body once so retries resend identical bytes
/// instead of deep-cloning and re-serializing the `Value` per attempt.
/// Responses-compatible proxies need not support OpenAI's cache fields, so
/// they are stripped here, where the wire format and URL are known.
fn bytes_of(wire: WireFormat, url: &Url, mut body: Value) -> Result<Bytes, WireError> {
    if wire == WireFormat::Responses
        && !(url.scheme() == "https" && url.host_str() == Some("api.openai.com"))
        && let Some(obj) = body.as_object_mut()
    {
        obj.remove("prompt_cache_key");
        obj.remove("prompt_cache_retention");
    }
    serde_json::to_vec(&body)
        .map(Bytes::from)
        .map_err(|err| WireError::Transport(format!("request serialization failed: {err}")))
}
