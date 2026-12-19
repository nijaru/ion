use super::ToolCapture;
use ion_ai::ImageData;

/// A tool can report only settled outcomes. The actor owns skipped and
/// unknown results, which depend on dispatch and custody.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ToolOutcome {
    #[default]
    Success,
    Failure,
    Interrupted,
}

impl ToolOutcome {
    pub fn from_error(is_error: bool) -> Self {
        if is_error {
            Self::Failure
        } else {
            Self::Success
        }
    }
}

#[derive(Debug, Default)]
pub struct ToolOutput {
    pub model_view: String,
    /// The model view was clipped, independently of raw artifact completeness.
    pub truncated: bool,
    pub raw: Option<Vec<u8>>,
    pub raw_truncated: bool,
    pub capture: Option<ToolCapture>,
    pub images: Vec<ImageData>,
    pub outcome: ToolOutcome,
}

impl ToolOutput {
    pub fn is_error(&self) -> bool {
        self.outcome != ToolOutcome::Success
    }

    pub(crate) fn bytes(&self) -> usize {
        if let Some(capture) = &self.capture {
            capture.bytes
        } else {
            self.raw.as_ref().map_or(self.model_view.len(), Vec::len)
        }
    }

    pub(crate) fn bound_raw(&mut self, limit: usize) {
        if let Some(raw) = &mut self.raw
            && raw.len() > limit
        {
            raw.truncate(limit);
            raw.shrink_to_fit();
            self.raw_truncated = true;
        }
    }
}
