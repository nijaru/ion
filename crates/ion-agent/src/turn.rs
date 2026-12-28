//! Executor-independent request, response and tool-batch decisions.
mod batch;
mod context;
pub mod driver;
mod envelope;
mod hints;
mod images;
pub mod lifecycle;
pub mod owner;
mod response;
mod retry;
#[cfg(test)]
mod tests;

use batch::Batch;
#[cfg(feature = "native")]
pub(crate) use batch::MAX_PARALLEL;
pub use batch::{Admission, Call, CallInfo, Completion, Group, Observation, Room};
pub use context::{ContextPolicy, Projection, attempt_context, native_summary};
pub use envelope::{Envelope, Timeline};
pub use hints::{Hint, Receipt as HintReceipt};
pub use response::{Delivered, Model, PreToolCall, Refusal, ToolOrigin};
pub use retry::RetryPolicy;

use ion_ai::{CacheRetention, ModelRef, ReplaySource, Request, StopReason, WireFormat};
use ion_session::Entry;

/// Combined media-type and base64 bytes, separate from text.
pub const TOOL_IMAGE_BYTES: usize = 5 * 1024 * 1024;
pub const VIEW_LIMIT: usize = 50 * 1024;

/// Ephemeral provider state. A prefix becomes reusable only after commit.
#[derive(Default)]
pub struct Requests {
    pub(crate) images_unsupported: Option<ModelRef>,
    pub(crate) image_required: Option<ion_session::TurnId>,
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
            | Entry::AgentSetupFailed { .. }
            | Entry::AgentInterrupted { .. }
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

    fn invalidate(&mut self) {
        self.sent = None;
    }

    fn prepare(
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
