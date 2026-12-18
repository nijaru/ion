//! Executor-independent request, response and tool-batch decisions.
mod batch;
mod context;
pub mod driver;
mod envelope;
mod hints;
mod images;
mod response;
mod retry;
#[cfg(test)]
mod tests;

#[cfg(feature = "native")]
pub(crate) use batch::image_bytes;
pub use batch::{Admission, Batch, Call, Dispatch, Group, Observation, Room};
pub use context::{ContextPolicy, Projection, attempt_context, native_summary};
pub use envelope::{Envelope, Timeline};
pub use hints::{Hint, Receipt as HintReceipt};
pub use response::{Model, PreToolCall, Refusal, SentRequest, model_event};
pub use retry::RetryPolicy;

use ion_ai::{CacheRetention, ModelRef, ReplaySource, Request, StopReason, WireError, WireFormat};
use ion_session::Entry;

/// Combined media-type and base64 bytes, separate from text.
pub const TOOL_IMAGE_BYTES: usize = 5 * 1024 * 1024;
pub const VIEW_LIMIT: usize = 50 * 1024;

/// Ephemeral provider state. A prefix becomes reusable only after commit.
#[derive(Default)]
pub struct Requests {
    images_unsupported: Option<ModelRef>,
    sent: Option<ion_ai::ResponsePrefix>,
    anchor: Option<ion_ai::Continuation>,
}

impl Requests {
    pub fn committed(&mut self, entry: &Entry) {
        match entry {
            Entry::AssistantCommitted {
                response_id: Some(id),
                stop: StopReason::EndTurn | StopReason::ToolUse,
                msg,
                ..
            } => {
                self.anchor = self.sent.take().map(|sent| sent.finish(id.clone(), msg));
            }
            Entry::AssistantCommitted { .. }
            | Entry::Compaction { .. }
            | Entry::TurnStopRequested { .. }
            | Entry::ModelAborted { .. } => {
                self.sent = None;
                self.anchor = None;
            }
            _ => {}
        }
    }

    pub fn reset_images(&mut self) {
        self.images_unsupported = None;
    }

    pub fn invalidate(&mut self) {
        self.sent = None;
    }

    pub fn prepare(
        &mut self,
        req: &mut Request,
        source: ReplaySource,
        cache: CacheRetention,
        store: bool,
    ) -> bool {
        let scope = source
            .scope
            .filter(|_| source.api == Some(WireFormat::Responses) && store);
        req.cache_retention = cache;
        req.store_responses = scope.is_some();
        let sent_images = if self.images_unsupported.as_ref() == Some(&req.model) {
            images::omit(req);
            false
        } else {
            images::present(req)
        };
        let previous = self.anchor.take();
        self.sent = scope.map(|scope| ion_ai::ResponsePrefix::begin(req, scope, previous));
        sent_images
    }
}

/// One attempt can rebuild before first delivery, then only retry its frozen input.
#[derive(Default)]
struct Attempt {
    frozen: bool,
    overflow_retried: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Retry {
    WithoutImages,
    Compact,
}

impl Attempt {
    pub fn can_steer(&self) -> bool {
        !self.frozen
    }

    pub fn sending(&mut self, pruned: bool) {
        self.frozen = true;
        self.overflow_retried |= pruned;
    }

    pub fn retry(
        &mut self,
        requests: &mut Requests,
        model: &ModelRef,
        error: &WireError,
        sent_images: bool,
        compaction: bool,
    ) -> Option<Retry> {
        match error {
            WireError::UnsupportedImage(_) if sent_images => {
                requests.images_unsupported = Some(model.clone());
                Some(Retry::WithoutImages)
            }
            WireError::ContextOverflow(_) if compaction && !self.overflow_retried => {
                self.overflow_retried = true;
                Some(Retry::Compact)
            }
            _ => None,
        }
    }
}
