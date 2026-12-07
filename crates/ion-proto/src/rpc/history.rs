use std::io;

use ion_core::{Entry, Record, Seq, SqliteHistory};
use ion_runtime::Session;

use super::OversizedEntry;
use crate::{
    ProtoError, blocking,
    framing::{MAX_LINE_BYTES, encode},
};

pub(super) async fn entries(
    session: &Session,
    id: &Option<String>,
    after: Seq,
    limit: usize,
    max: Option<usize>,
    summarize: bool,
) -> Result<Vec<u8>, ProtoError> {
    let mut page = Page::new(id, after, max, summarize)?;
    if let Some(path) = session.history_path().map(ToOwned::to_owned) {
        return blocking(move || {
            let db = SqliteHistory::open(path)?;
            while page.has_room(limit) {
                let n = page.batch(limit);
                if !page.extend(db.page(page.after, n)?, n)? {
                    break;
                }
            }
            Ok(page.finish())
        })
        .await;
    }
    while page.has_room(limit) {
        let n = page.batch(limit);
        if !page.extend(session.page(page.after, n).await?, n)? {
            break;
        }
    }
    Ok(page.finish())
}

struct Page {
    buf: Vec<u8>,
    count: usize,
    after: Seq,
    truncated: bool,
    max: usize,
    summarize: bool,
    oversized: Option<Vec<u8>>,
}

impl Page {
    fn new(
        id: &Option<String>,
        after: Seq,
        max: Option<usize>,
        summarize: bool,
    ) -> Result<Self, ProtoError> {
        let id = serde_json::to_string(id)?;
        let buf = format!(r#"{{"id":{id},"type":"entries","records":["#).into_bytes();
        let max = max.unwrap_or(MAX_LINE_BYTES + 1).min(MAX_LINE_BYTES + 1);
        let min = buf.len() + suffix(after, false).len() + 1;
        if max < min {
            return Err(ProtoError::PageBudget(min));
        }
        Ok(Self {
            buf,
            count: 0,
            after,
            truncated: false,
            max,
            summarize,
            oversized: None,
        })
    }

    fn has_room(&self, limit: usize) -> bool {
        self.count < limit
    }

    fn batch(&self, limit: usize) -> usize {
        (limit - self.count).min(9)
    }

    fn extend(&mut self, records: Vec<Record>, n: usize) -> Result<bool, ProtoError> {
        let len = records.len();
        let more = len == n && n == 9;
        for (i, rec) in records.into_iter().take(8).enumerate() {
            let comma = usize::from(self.count != 0);
            let used = self.buf.len() + comma + suffix(rec.seq, false).len() + 1;
            // A following record lets the envelope use the one-byte-shorter true.
            let room = self.max.saturating_sub(used - usize::from(i + 1 < len));
            let out = encode(&rec, room);
            match out {
                Ok(buf) => {
                    if comma != 0 {
                        self.buf.push(b',');
                    }
                    let full = used + buf.len() > self.max;
                    self.buf.extend(buf);
                    self.count += 1;
                    self.after = rec.seq;
                    if full {
                        self.truncated = true;
                        return Ok(false);
                    }
                }
                Err(ProtoError::FrameTooLarge) if self.count != 0 => {
                    self.truncated = true;
                    return Ok(false);
                }
                Err(ProtoError::FrameTooLarge) if self.summarize => {
                    self.summarize(&rec, i + 1 < len)?;
                    return Ok(false);
                }
                Err(ProtoError::FrameTooLarge) => return Err(ProtoError::EntryTooLarge(rec.seq)),
                Err(err) => return Err(err),
            }
        }
        Ok(more)
    }

    fn summarize(&mut self, rec: &Record, more: bool) -> Result<(), ProtoError> {
        let summary = serde_json::to_vec(&oversized(rec)?)?;
        let field = br#","oversized":["#;
        let min = self.buf.len() + suffix(rec.seq, more).len() + field.len() + summary.len() + 2;
        if min > self.max {
            return Err(ProtoError::PageBudget(min));
        }
        self.after = rec.seq;
        self.truncated = more;
        self.oversized = Some(summary);
        Ok(())
    }

    fn finish(mut self) -> Vec<u8> {
        let tail = suffix(self.after, self.truncated);
        if let Some(summary) = self.oversized {
            self.buf.extend(tail[..tail.len() - 1].bytes());
            self.buf.extend(br#","oversized":["#);
            self.buf.extend(summary);
            self.buf.extend(b"]}");
        } else {
            self.buf.extend(tail.bytes());
        }
        self.buf
    }
}

fn suffix(after: Seq, truncated: bool) -> String {
    format!(
        r#"],"next_after":{},"truncated_frame":{truncated}}}"#,
        after.0
    )
}

fn oversized(rec: &Record) -> Result<OversizedEntry, ProtoError> {
    let turn = match &rec.entry {
        Entry::TurnStarted { turn, .. }
        | Entry::OperatorStarted { turn, .. }
        | Entry::SteerAdmitted { turn, .. }
        | Entry::AssistantCommitted { turn, .. }
        | Entry::ModelAborted { turn, .. }
        | Entry::ToolIntent { turn, .. }
        | Entry::ToolResult { turn, .. }
        | Entry::ChildToolIntent { turn, .. }
        | Entry::ChildToolObserved { turn, .. }
        | Entry::AuthorityUpdated { turn, .. }
        | Entry::TurnResumed { turn, .. }
        | Entry::TurnStopRequested { turn, .. }
        | Entry::TurnEnded { turn, .. } => Some(*turn),
        Entry::Compaction { .. } | Entry::ContextPruned { .. } => None,
    };
    let artifact_id = match &rec.entry {
        Entry::ToolResult { artifact, .. } | Entry::ChildToolObserved { artifact, .. } => {
            artifact.as_ref().map(|a| a.id.clone())
        }
        _ => None,
    };
    let mut bytes = Count(0);
    serde_json::to_writer(&mut bytes, rec)?;
    Ok(OversizedEntry {
        seq: rec.seq,
        kind: rec.entry.kind().into(),
        turn,
        bytes: bytes.0,
        artifact_id,
    })
}

struct Count(usize);

impl io::Write for Count {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
