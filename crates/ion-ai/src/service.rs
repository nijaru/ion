use std::future::Future;
use std::pin::Pin;

use futures_core::Stream;

use crate::{
    GenerationControls, ModelContextEncoding, ModelRef, ModelRequest, ModelStreamEvent,
    ProviderError, ProviderErrorKind, Reasoning,
};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
pub type ModelStream =
    Pin<Box<dyn Stream<Item = Result<ModelStreamEvent, ProviderError>> + Send + 'static>>;

pub trait ModelService: Send + Sync {
    /// Check current model access before durable admission. This may resolve
    /// credentials or check account model availability, but must not send a
    /// generation request. The caller owns cancellation by dropping the future.
    /// This is not an atomic grant: adapters recheck access at dispatch.
    /// Forwarding services must delegate.
    fn validate_access(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
        Box::pin(async { Ok(()) })
    }

    /// Pure route preflight: no credentials, transport or generation. Implementations
    /// accepting explicit reasoning must validate it with their wire compiler.
    /// Acceptance describes adapter support, not remote entitlement or reliability.
    fn validate_controls(
        &self,
        _model: &ModelRef,
        controls: &GenerationControls,
    ) -> Result<(), ProviderError> {
        controls.validate()?;
        if controls.reasoning != Reasoning::ProviderDefault {
            return Err(ProviderError {
                kind: ProviderErrorKind::Unsupported,
                message: "explicit reasoning controls are unsupported by this model service".into(),
                retry_after_ms: None,
            });
        }
        Ok(())
    }

    /// Additional encoded model-context bytes beyond the latest instructions
    /// and tool definitions. Return zero when that context is not transmitted.
    /// This is a pure planning query: no credentials, transport or generation.
    /// Forwarding services must delegate it. It is not a whole-wire size or token
    /// count; known provider usage already covers a stable historical prefix.
    fn context_encoding_overhead(
        &self,
        _context: ModelContextEncoding<'_>,
    ) -> Result<usize, ProviderError> {
        Ok(0)
    }

    /// Borrow the frozen request while opening a stream. The returned stream
    /// owns its transport and decoder state and does not borrow the request.
    fn stream<'a>(
        &'a self,
        request: &'a ModelRequest,
    ) -> BoxFuture<'a, Result<ModelStream, ProviderError>>;
}
