use std::sync::Arc;

use ion_runtime::{ModelProvider, Session};
use ion_wire::ModelRef;

use crate::PickerRow;

pub type ModelRoute = (Arc<dyn ModelProvider>, ModelRef);

#[allow(async_fn_in_trait)]
pub trait TuiHost {
    fn workspace_files(&self) -> Vec<String> {
        Vec::new()
    }

    fn models(&self) -> Vec<PickerRow<String>> {
        Vec::new()
    }

    fn model(&self, _id: &str) -> Result<ModelRoute, String> {
        Err("No model routes available".into())
    }

    async fn sessions(&self) -> Result<Vec<PickerRow<String>>, String> {
        Ok(Vec::new())
    }

    async fn workspace_notice(&self, _session: &Session) -> Result<Option<String>, String> {
        Ok(None)
    }

    async fn open(&self, _current: &Session, _id: Option<&str>) -> Result<Session, String> {
        Err("Session switching is unavailable".into())
    }
}

impl TuiHost for () {}
