//! Bounded committed reconciliation, independent of provisional publication.
use std::io::{self, Write};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use ion_core::{JournalBookmark, JournalCut, JournalPage, SessionReader};
use serde::Deserialize;
use serde_json::value::RawValue;
use uuid::Uuid;

use super::{access::AccessData, *};

pub(super) const FRAME_BYTES: usize = 256 * 1024;
pub(super) const ID_BYTES: usize = 1024;
// The typed journal fact is limited to 64 MiB encoded. Inspection preserves
// its JSON representation except for a position and per-image data labels.
// Allow room for those labels even on a fact with many small typed images.
const PROJECTED_BYTES: usize = 128 * 1024 * 1024;

#[derive(Default)]
pub(super) struct Walk {
    generation: u64,
    next: Option<Continuation>,
}

struct Continuation {
    token: Uuid,
    cut: JournalCut,
    after: u64,
    fragment: Option<Fragment>,
}

struct Fragment {
    entry: u64,
    offset: usize,
    body: Vec<u8>,
}

pub(super) struct PageReply {
    generation: u64,
    bytes: Vec<u8>,
    next: Option<Continuation>,
}

impl Walk {
    pub(super) fn invalidate(&mut self) {
        self.generation = self
            .generation
            .checked_add(1)
            .expect("RPC binding generation exhausted");
        self.next = None;
    }

    pub(super) fn accept(&mut self, page: PageReply) -> Result<Vec<u8>> {
        ensure!(
            page.generation == self.generation,
            "Session binding changed; restart from a bookmark"
        );
        self.next = page.next;
        Ok(page.bytes)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Command {
    #[serde(rename = "type")]
    _kind: String,
    #[serde(rename = "id")]
    _id: Option<String>,
    since: Option<JournalBookmark>,
    cursor: Option<Uuid>,
}

impl Control {
    pub(super) fn queue_entries(
        &mut self,
        value: &Value,
        id: Option<Value>,
        credit: ReplyCredit,
    ) -> Result<()> {
        let command = Command::deserialize(value)
            .map_err(|_| anyhow!("invalid get_entries fields, bookmark or cursor"))?;
        let reader = self.host.session().reader()?;
        let generation = self.entries.generation;
        let page = match command.cursor {
            None => {
                self.entries.next = None;
                Pull::New(command.since)
            }
            Some(token) => {
                ensure!(
                    command.since.is_none(),
                    "get_entries accepts since or cursor, not both"
                );
                ensure!(
                    self.entries
                        .next
                        .as_ref()
                        .is_some_and(|next| next.token == token),
                    "unknown get_entries cursor; restart from a bookmark"
                );
                Pull::Next(self.entries.next.take().expect("checked continuation"))
            }
        };
        let reply_id = id.clone();
        self.queue_access(id, "get_entries", credit, async move {
            let page = page.read(reader, generation, reply_id).await?;
            Ok(AccessData::Entries(Box::new(page)))
        });
        Ok(())
    }
}

enum Pull {
    New(Option<JournalBookmark>),
    Next(Continuation),
}

impl Pull {
    async fn read(
        self,
        reader: SessionReader,
        generation: u64,
        id: Option<Value>,
    ) -> Result<PageReply> {
        enum Source {
            Entries(JournalPage),
            Fragment(JournalCut, u64, Fragment),
        }
        let source = match self {
            Self::New(since) => Source::Entries(reader.read_entries(since).await?),
            Self::Next(Continuation {
                cut,
                after,
                fragment,
                ..
            }) => match fragment {
                Some(fragment) => Source::Fragment(cut, after, fragment),
                None => Source::Entries(reader.continue_entries(cut, after).await?),
            },
        };
        drop(reader);
        // This handle is retained by the access lane through EOF. Serialization
        // may process one oversized fact, but never borrows the Session Store.
        tokio::task::spawn_blocking(move || {
            let render = Render {
                generation,
                id: id.as_ref(),
                token: Uuid::new_v4(),
            };
            match source {
                Source::Entries(page) => render.page(page),
                Source::Fragment(cut, after, fragment) => render.fragment(cut, after, fragment),
            }
        })
        .await?
    }
}

#[derive(Serialize)]
struct Frame<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    command: &'static str,
    success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<&'a Value>,
    data: Data<'a>,
}

#[derive(Serialize)]
struct Data<'a> {
    #[serde(flatten)]
    cut: &'a JournalCut,
    bookmark: JournalBookmark,
    next: Option<Uuid>,
    entries: &'a [Box<RawValue>],
    #[serde(skip_serializing_if = "Option::is_none")]
    fragment: Option<WireFragment<'a>>,
}

#[derive(Serialize)]
struct WireFragment<'a> {
    entry: u64,
    offset: usize,
    total: usize,
    data: &'a str,
}

struct Render<'a> {
    generation: u64,
    id: Option<&'a Value>,
    token: Uuid,
}

impl Render<'_> {
    fn frame(&self, data: Data<'_>) -> Result<Vec<u8>> {
        let mut bytes = serde_json::to_vec(&Frame {
            kind: "response",
            command: "get_entries",
            success: true,
            id: self.id,
            data,
        })?;
        bytes.push(b'\n');
        ensure!(
            bytes.len() <= FRAME_BYTES,
            "get_entries frame budget exceeded"
        );
        Ok(bytes)
    }

    fn envelope(&self, cut: &JournalCut, fragment: Option<WireFragment<'_>>) -> Result<usize> {
        // Reserve the width of the largest bookmark and a nonempty cursor.
        self.frame(Data {
            cut,
            bookmark: cut.bookmark(cut.position().revision),
            next: Some(self.token),
            entries: &[],
            fragment,
        })
        .map(|bytes| bytes.len())
    }

    fn page(&self, page: JournalPage) -> Result<PageReply> {
        let JournalPage {
            cut,
            mut after,
            entries,
        } = page;
        let capacity = FRAME_BYTES - self.envelope(&cut, None)?;
        let mut remaining = capacity;
        let mut encoded = Vec::new();
        let mut fragment = None;
        for fact in entries {
            let entry = after.checked_add(1).context("entry position exhausted")?;
            let mut body = FactBuffer(Vec::new());
            inspection::write_entry(entry, &fact, &mut body)?;
            let body = body.0;
            // The empty array's brackets are already part of the envelope.
            let cost = body.len() + usize::from(!encoded.is_empty());
            if cost > remaining {
                if body.len() > capacity {
                    let oversized = Fragment {
                        entry,
                        offset: 0,
                        body,
                    };
                    if encoded.is_empty() {
                        return self.fragment(cut, after, oversized);
                    }
                    fragment = Some(oversized);
                }
                break;
            }
            remaining -= cost;
            encoded.push(RawValue::from_string(String::from_utf8(body)?)?);
            after = entry;
        }
        ensure!(
            !encoded.is_empty() || after == cut.position().revision,
            "empty incomplete journal page"
        );
        self.finish(cut, after, &encoded, fragment, None)
    }

    fn fragment(
        &self,
        cut: JournalCut,
        mut after: u64,
        mut fragment: Fragment,
    ) -> Result<PageReply> {
        let entry = fragment.entry;
        let offset = fragment.offset;
        let total = fragment.body.len();
        let meta = |data| WireFragment {
            entry,
            offset,
            total,
            data,
        };
        let available = FRAME_BYTES - self.envelope(&cut, Some(meta("")))?;
        // Base64 pads to a multiple of four bytes, even on the last slice.
        let count = (available / 4 * 3).min(total - offset);
        ensure!(count > 0, "empty journal fragment");
        let end = offset + count;
        let data = STANDARD.encode(&fragment.body[offset..end]);
        let next = if end == total {
            after = entry;
            None
        } else {
            fragment.offset = end;
            Some(fragment)
        };
        self.finish(cut, after, &[], next, Some(meta(&data)))
    }

    fn finish(
        &self,
        cut: JournalCut,
        after: u64,
        entries: &[Box<RawValue>],
        fragment: Option<Fragment>,
        wire: Option<WireFragment<'_>>,
    ) -> Result<PageReply> {
        let more = after < cut.position().revision;
        let bytes = self.frame(Data {
            cut: &cut,
            bookmark: cut.bookmark(after),
            next: more.then_some(self.token),
            entries,
            fragment: wire,
        })?;
        Ok(PageReply {
            generation: self.generation,
            bytes,
            next: more.then_some(Continuation {
                token: self.token,
                cut,
                after,
                fragment,
            }),
        })
    }
}

struct FactBuffer(Vec<u8>);

impl Write for FactBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let end = self.0.len().saturating_add(bytes.len());
        if end > PROJECTED_BYTES {
            return Err(io::Error::other(
                "projected journal fact exceeds the encoding limit",
            ));
        }
        if end > self.0.capacity() {
            let capacity = (self.0.capacity() * 2).max(end).min(PROJECTED_BYTES);
            self.0
                .try_reserve_exact(capacity - self.0.len())
                .map_err(io::Error::other)?;
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
