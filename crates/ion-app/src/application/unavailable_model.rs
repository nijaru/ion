use ion_ai::{
    BoxFuture, GenerationControls, ModelRef, ModelRequest, ModelService, ModelStream,
    ProviderError, ProviderErrorKind,
};

/// Identity and diagnostics only: no provider adapter, credentials or fallback.
pub(super) struct UnavailableModel(ProviderError);

impl UnavailableModel {
    pub(super) fn new(model: &ModelRef) -> Self {
        Self(ProviderError {
            kind: ProviderErrorKind::Unsupported,
            message: format!(
                "saved model {}/{} is not configured; restore its route or choose another with /model",
                model.provider, model.model
            ),
            retry_after_ms: None,
        })
    }
}

impl ModelService for UnavailableModel {
    fn validate_access(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
        Box::pin(async { Err(self.0.clone()) })
    }

    fn validate_controls(
        &self,
        _: &ModelRef,
        controls: &GenerationControls,
    ) -> Result<(), ProviderError> {
        // Browse even with saved provider-specific reasoning. Its replacement
        // adapter validates that preference before an explicit model change.
        controls.validate()
    }

    fn stream<'a>(
        &'a self,
        _: &'a ModelRequest,
    ) -> BoxFuture<'a, Result<ModelStream, ProviderError>> {
        Box::pin(async { Err(self.0.clone()) })
    }
}
