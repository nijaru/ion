use std::{path::PathBuf, sync::Arc};

use ion_runtime::{ModelProvider, Session};
use ion_wire::ModelRef;

use crate::{PickerRow, ToolDisplay};

pub type ModelRoute = (Arc<dyn ModelProvider>, ModelRef);

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ModelPricing {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ModelMeta {
    pub context_window: Option<u64>,
    pub pricing: Option<ModelPricing>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct StatusOptions {
    pub show_tokens: bool,
    pub show_cache_hit: bool,
}

#[allow(async_fn_in_trait)]
pub trait TuiHost {
    /// Return paths relative to the active session's `cwd`. Offload blocking I/O:
    /// the terminal polls this future alongside input and drops it on session switch.
    async fn discover_files(&self, _cwd: PathBuf) -> Vec<String> {
        Vec::new()
    }

    fn models(&self) -> Vec<PickerRow<String>> {
        Vec::new()
    }

    fn tool_display(&self) -> ToolDisplay {
        ToolDisplay::default()
    }

    fn save_tool_display(&self, _display: ToolDisplay) -> Result<(), String> {
        Ok(())
    }

    fn status_options(&self) -> StatusOptions {
        StatusOptions::default()
    }

    fn save_status_options(&self, _opts: StatusOptions) -> Result<(), String> {
        Ok(())
    }

    fn read_only(&self) -> bool {
        false
    }

    fn model_meta(&self, _model: &ModelRef) -> ModelMeta {
        ModelMeta::default()
    }

    fn model(&self, _id: &str) -> Result<ModelRoute, String> {
        Err("No model routes available".into())
    }

    /// Offload blocking I/O. The terminal polls this alongside input and drops
    /// the future when the picker closes.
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
