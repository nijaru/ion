use super::ToolCapture;
use ion_ai::ImageData;
use ion_session::ToolStatus;

/// The actor owns skipped and unknown results. A managed command can
/// outlive a completed launch or poll call.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ToolOutcome {
    #[default]
    Success,
    Yielded(uuid::Uuid),
    StopRequested(uuid::Uuid),
    Failure,
    Interrupted,
}

impl ToolOutcome {
    pub(crate) fn status(self) -> ToolStatus {
        match self {
            Self::Success => ToolStatus::Ok,
            Self::Yielded(_) => ToolStatus::Yielded,
            Self::StopRequested(_) => ToolStatus::StopRequested,
            Self::Failure => ToolStatus::Error,
            Self::Interrupted => ToolStatus::Interrupted,
        }
    }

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
    pub evidence: ion_session::ToolEvidence,
    /// The model view was clipped, independently of raw artifact completeness.
    /// Set this even if no bytes fit: an empty clipped view means omission, not silence.
    pub truncated: bool,
    pub raw: Option<Vec<u8>>,
    pub raw_truncated: bool,
    pub capture: Option<ToolCapture>,
    pub images: Vec<ImageData>,
    pub outcome: ToolOutcome,
    pub scratch: Option<ion_session::Scratchpad>,
}

impl ToolOutput {
    pub fn is_error(&self) -> bool {
        self.outcome.status().is_error()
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
