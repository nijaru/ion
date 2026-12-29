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
    sections: Vec<(usize, String)>,
    warning: Option<Warning>,
}

impl Output {
    fn new(format: Format) -> Self {
        Self {
            format,
            text: String::new(),
            sections: Vec::new(),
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

    fn truncate(&mut self, len: usize) {
        self.text.truncate(len);
        self.sections.retain(|(at, _)| *at < len);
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
        let heading_at = self.text.len();
        if self.format == Format::Markdown {
            self.push("## ");
        }
        self.push(label);
        let title_end = self.text.len();
        self.push("\n");
        if self.stopped() {
            self.truncate(start);
            return false;
        }
        if self.format == Format::Markdown {
            let title = self.text[heading_at..title_end].trim_end();
            let clipped = &title[..title.floor_char_boundary(title.len().min(80))];
            self.sections.push((heading_at, clipped.to_owned()));
        }
        true
    }

    fn finish(self, method: Method, title: &str) -> Extraction {
        let (content, sections) = if self.text.contains(needs_cleaning) {
            if self.sections.is_empty() {
                (sanitize(&self.text), Vec::new())
            } else {
                // Sanitize each segment between generated headings so control
                // sequences split across runs are stripped whole while keeping
                // section byte offsets exact.
                let mut content = String::with_capacity(self.text.len());
                let mut sections = Vec::with_capacity(self.sections.len());
                let mut prev = 0;
                for (at, heading) in self.sections {
                    content.push_str(&sanitize(&self.text[prev..at]));
                    let new_at = content.len();
                    sections.push((new_at, sanitize(&heading)));
                    prev = at;
                }
                content.push_str(&sanitize(&self.text[prev..]));
                (content, sections)
            }
        } else {
            (self.text, self.sections)
        };
        Extraction {
            method,
            title: compact(title, 500),
            content,
            sections,
            warning: self.warning,
        }
    }
}
