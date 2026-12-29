//! Bounded local extraction into the same UTF-8 source used by every snapshot view.
use super::{
    failed,
    fetch::Format,
    invalid,
    snapshot::{Extraction, Method, Warning, compact, needs_cleaning, sanitize},
};
use crate::file::check_cancel;
use ion_agent::{CancellationToken, ToolError};

mod office;
mod pdf;

pub(super) enum Source {
    Pdf(Vec<u8>),
    Office { bytes: Vec<u8>, declared: bool },
}

impl Source {
    pub fn extract(
        self,
        format: Format,
        cancel: &CancellationToken,
    ) -> Result<Extraction, ToolError> {
        if format == Format::Html {
            return Err(invalid(
                "PDF and Office documents require markdown or text format",
            ));
        }
        check_cancel(cancel)?;
        match self {
            Self::Pdf(bytes) => pdf::extract(&bytes, format, cancel),
            Self::Office { bytes, declared } => office::extract(&bytes, declared, format, cancel),
        }
    }
}

const MAX_TEXT: usize = 2 << 20;

// Bound writes, not just the final string: thousands of cells can refer to the
// same large shared string. Once truncated, never append past the first cut.
struct Output {
    format: Format,
    text: String,
    warning: Option<Warning>,
}

impl Output {
    fn new(format: Format) -> Self {
        Self {
            format,
            text: String::new(),
            warning: None,
        }
    }

    fn notice(&mut self, message: &'static str) {
        self.warning.get_or_insert(Warning::Notice(message));
    }

    fn stop(&mut self, message: &'static str) {
        self.warning = Some(Warning::Truncated(message));
    }

    fn stopped(&self) -> bool {
        matches!(self.warning, Some(Warning::Truncated(_)))
    }

    fn push(&mut self, s: &str) {
        if self.stopped() {
            return;
        }
        let room = MAX_TEXT - self.text.len();
        if s.len() > room {
            self.text.push_str(&s[..s.floor_char_boundary(room)]);
            self.stop("Document truncated at the 2 MiB extracted text limit");
        } else {
            self.text.push_str(s);
        }
    }

    // Never leave a partial generated label or decode a part that cannot fit.
    fn heading(&mut self, label: &str) -> bool {
        let start = self.text.len();
        if !self.text.is_empty() {
            self.push(if self.text.ends_with('\n') {
                "\n"
            } else {
                "\n\n"
            });
        }
        if self.format == Format::Markdown {
            self.push("## ");
        }
        self.push(label);
        self.push("\n");
        if self.stopped() {
            self.text.truncate(start);
            return false;
        }
        true
    }

    fn finish(self, method: Method, title: &str) -> Extraction {
        Extraction {
            method,
            title: compact(title, 500),
            content: if self.text.contains(needs_cleaning) {
                sanitize(&self.text)
            } else {
                self.text
            },
            warning: self.warning,
        }
    }
}
