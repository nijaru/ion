use super::{
    ToolError, failed,
    fetch::{Format, Request},
    invalid,
};
use chrono::{DateTime, Utc};
use ion_session::SessionId;
use reqwest::StatusCode;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};
use tokio::time::Instant;
use url::Url;
use uuid::Uuid;

const TTL: Duration = Duration::from_secs(15 * 60);
const MAX_BYTES: usize = 16 << 20;

pub(super) fn needs_cleaning(c: char) -> bool {
    (c.is_control() && !matches!(c, '\n' | '\t'))
        || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

// Strip entire terminal sequences (including OSC payloads), not just ESC.
// Do this before retaining any text: every view addresses the same UTF-8 bytes.
pub(super) fn sanitize(text: &str) -> String {
    struct Clean(String);
    impl vte::Perform for Clean {
        fn print(&mut self, c: char) {
            if !needs_cleaning(c) {
                self.0.push(c);
            }
        }
        fn execute(&mut self, byte: u8) {
            if matches!(byte, b'\t' | b'\n' | b'\r') {
                self.0.push(char::from(byte));
            }
        }
    }
    let mut clean = Clean(String::with_capacity(text.len()));
    vte::Parser::new().advance(&mut clean, text.as_bytes());
    if clean.0.contains('\r') {
        clean.0.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        clean.0
    }
}

pub(super) fn compact(text: &str, max: usize) -> String {
    let mut out = String::new();
    for word in sanitize(text).split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        let room = max - out.len();
        out.push_str(&word[..word.floor_char_boundary(room.min(word.len()))]);
        if word.len() >= room {
            break;
        }
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Method {
    PlainText,
    Markdown,
    Pdf,
    Office,
    HtmlMain,
    HtmlArticle,
    HtmlBody,
    Raw,
}

impl Method {
    pub fn label(self) -> &'static str {
        match self {
            Self::PlainText => "plain-text",
            Self::Markdown => "markdown",
            Self::Pdf => "pdf",
            Self::Office => "office",
            Self::HtmlMain => "html-main",
            Self::HtmlArticle => "html-article",
            Self::HtmlBody => "html-body",
            Self::Raw => "raw",
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Warning {
    Notice(&'static str),
    Truncated(&'static str),
}

pub(super) struct Extraction {
    pub method: Method,
    pub title: String,
    pub content: String,
    // Generated document headings (e.g. PDF pages, slides, sheets) with exact
    // UTF-8 byte offsets so literal Markdown fences in extracted body text
    // cannot hide document structure.
    pub sections: Vec<(usize, String)>,
    // Keep only the most specific warning, never page-supplied diagnostic text.
    pub warning: Option<Warning>,
}

impl Extraction {
    pub fn text(method: Method, content: String) -> Self {
        Self {
            method,
            content,
            title: String::new(),
            sections: Vec::new(),
            warning: None,
        }
    }
}

pub(super) struct Document {
    pub source: Url,
    pub url: Url,
    pub format: Format,
    pub readable: bool,
    pub status: StatusCode,
    pub fetched_at: DateTime<Utc>,
    pub content_type: String,
    pub bytes_read: usize,
    pub extraction: Extraction,
}
impl Document {
    pub fn output(&self) -> Format {
        match self.extraction.method {
            Method::PlainText => Format::Text,
            Method::Markdown => Format::Markdown,
            _ => self.format,
        }
    }
}
pub(super) struct Snapshot {
    pub id: Uuid,
    pub doc: Document,
    owner: Option<SessionId>,
    created: Instant,
    bytes: usize,
}
#[derive(Default)]
pub(super) struct SnapshotStore(Mutex<VecDeque<Arc<Snapshot>>>);
impl SnapshotStore {
    fn live(&self) -> MutexGuard<'_, VecDeque<Arc<Snapshot>>> {
        let mut entries = self.0.lock().unwrap_or_else(|e| e.into_inner());
        entries.retain(|s| s.created.elapsed() < TTL);
        entries
    }
    pub fn prepare(
        &self,
        mut doc: Document,
        owner: Option<&SessionId>,
    ) -> Result<Arc<Snapshot>, ToolError> {
        let content = &mut doc.extraction.content;
        if content.contains(needs_cleaning) {
            *content = sanitize(content);
        }
        if content.trim().is_empty() {
            return Err(failed("Empty web response"));
        }
        if content.len() > 8 << 20 {
            return Err(failed("Extraction exceeds 8 MiB"));
        }
        content.shrink_to_fit();
        doc.extraction.sections.shrink_to_fit();
        for (_, heading) in &mut doc.extraction.sections {
            heading.shrink_to_fit();
        }
        let sections_bytes = doc.extraction.sections.capacity() * size_of::<(usize, String)>()
            + doc
                .extraction
                .sections
                .iter()
                .map(|(_, heading)| heading.capacity())
                .sum::<usize>();
        let bytes = content.capacity()
            + doc.extraction.title.capacity()
            + sections_bytes
            + doc.content_type.capacity()
            + doc.source.as_str().len()
            + doc.url.as_str().len()
            + size_of::<Snapshot>();
        if bytes > MAX_BYTES {
            return Err(failed("Extraction too large to retain"));
        }
        Ok(Arc::new(Snapshot {
            id: Uuid::new_v4(),
            doc,
            owner: owner.cloned(),
            created: Instant::now(),
            bytes,
        }))
    }
    pub fn publish(&self, snapshot: Arc<Snapshot>) {
        let mut entries = self.live();
        while entries.len() >= 8
            || entries.iter().map(|s| s.bytes).sum::<usize>() + snapshot.bytes > MAX_BYTES
        {
            entries.pop_front();
        }
        entries.push_back(snapshot);
    }
    pub fn read(
        &self,
        id: &str,
        source: &Url,
        r: &Request,
        owner: Option<&SessionId>,
    ) -> Result<Arc<Snapshot>, ToolError> {
        let id = Uuid::parse_str(id).map_err(|_| invalid("Invalid snapshot_id"))?;
        let entry = self.live().iter()
            .find(|s| s.id == id && s.owner.as_ref() == owner)
            .cloned().ok_or_else(|| {
                failed("Snapshot unknown, expired or evicted; fetch without snapshot_id for a fresh extraction")
            })?;
        if &entry.doc.source != source {
            return Err(invalid(
                "Snapshot URL must match the original requested URL, not the redirected URL",
            ));
        }
        if r.format.is_some_and(|f| f != entry.doc.format)
            || r.readable.is_some_and(|b| b != entry.doc.readable)
        {
            return Err(invalid(
                "Snapshot extraction controls differ; omit format and readable to reuse the snapshot",
            ));
        }
        Ok(entry)
    }
}
