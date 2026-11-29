use ion_ai::{
    BoxFuture, ModelRef, ModelRequest, ModelService, ModelStream, ProviderError, ProviderErrorKind,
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

    fn stream<'a>(
        &'a self,
        _: &'a ModelRequest,
    ) -> BoxFuture<'a, Result<ModelStream, ProviderError>> {
        Box::pin(async { Err(self.0.clone()) })
    }
}
