use std::future::Future;

use futures_core::Stream;
use futures_util::stream;
use serde_json::Value;
use url::Url;

use super::Incoming;
use crate::{Request, StreamEvent, WireError, codec::responses};

pub(super) async fn stream<F, Fut>(
    req: &Request,
    url: Url,
    body: Value,
    mut send: F,
) -> Result<impl Stream<Item = Result<StreamEvent, WireError>> + use<F, Fut>, WireError>
where
    F: FnMut(Url, Value) -> Fut,
    Fut: Future<Output = Result<Incoming, WireError>>,
{
    let stateful = body.get("previous_response_id").is_some();
    let (rx, retry) = match send(url.clone(), body).await {
        Ok(rx) => (rx, stateful.then(|| (url, req.clone()))),
        Err(WireError::PreviousResponseNotFound(_)) if stateful => {
            (send(url, responses::encode_full(req)?).await?, None)
        }
        Err(err) => return Err(err),
    };

    Ok(stream::unfold(
        Some((rx, retry, send)),
        |state| async move {
            let (mut rx, retry, mut send) = state?;
            let mut ev = rx.next().await;
            if matches!(ev, Err(WireError::PreviousResponseNotFound(_)))
                && let Some((url, req)) = retry
            {
                ev = match responses::encode_full(&req) {
                    Ok(body) => match send(url, body).await {
                        Ok(new) => {
                            rx = new;
                            rx.next().await
                        }
                        Err(err) => Err(err),
                    },
                    Err(err) => Err(rx.redact(err)),
                };
            }
            match ev {
                Ok(Some(ev)) => Some((Ok(ev), Some((rx, None, send)))),
                Ok(None) => None,
                Err(err) => Some((Err(err), None)),
            }
        },
    ))
}
