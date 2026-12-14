use super::ToolCapture;
use ion_wire::ImageData;

const DIAGNOSTIC_BYTES: usize = 512;

/// Maximum combined media-type and base64 bytes per tool result, separate from text.
pub const TOOL_IMAGE_BYTES: usize = 5 * 1024 * 1024;

#[derive(Debug, Default)]
pub struct ToolOutput {
    pub model_view: String,
    /// The model view was clipped, independently of raw artifact completeness.
    pub truncated: bool,
    pub raw: Option<Vec<u8>>,
    pub raw_truncated: bool,
    pub capture: Option<ToolCapture>,
    pub images: Vec<ImageData>,
    pub is_error: bool,
}

impl ToolOutput {
    pub(crate) const VIEW_LIMIT: usize = 50 * 1024;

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

    pub(crate) fn omit_images(&mut self) {
        self.images.clear();
        self.truncated = true;
        self.model_view =
            "Tool attachments omitted: image budget exceeded. Retry with smaller images.".into();
        self.is_error = true;
    }

    pub(crate) fn bound_view(&mut self, limit: usize) {
        let len = self.model_view.len();
        self.bound_text(limit);
        self.truncated |= self.model_view.len() < len;
    }

    pub(crate) fn view_bytes(&self) -> usize {
        self.model_view.len().saturating_add(self.image_bytes())
    }

    pub(crate) fn image_bytes(&self) -> usize {
        self.images.iter().fold(0_usize, |n, img| {
            n.saturating_add(img.media_type.len())
                .saturating_add(img.data_b64.len())
        })
    }

    pub(crate) fn bound_text(&mut self, mut remaining: usize) {
        if self.is_error {
            // Diagnostics must survive even when successful tool views have exhausted the budget.
            remaining = remaining.max(DIAGNOSTIC_BYTES);
            if self.model_view.trim().is_empty() {
                self.model_view = "Tool failed without a diagnostic.".into();
            }
        }
        if self.model_view.len() > remaining {
            self.model_view
                .truncate(self.model_view.floor_char_boundary(remaining));
            self.truncated = true;
        }
    }
}
