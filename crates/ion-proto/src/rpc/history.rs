use ion_core::{Record, Seq, SqliteHistory};
use ion_runtime::Session;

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
) -> Result<Vec<u8>, ProtoError> {
    let mut page = Page::new(id, after, max)?;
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
}

impl Page {
    fn new(id: &Option<String>, after: Seq, max: Option<usize>) -> Result<Self, ProtoError> {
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
                Err(ProtoError::FrameTooLarge) => return Err(ProtoError::EntryTooLarge(rec.seq)),
                Err(err) => return Err(err),
            }
        }
        Ok(more)
    }

    fn finish(mut self) -> Vec<u8> {
        self.buf.extend(suffix(self.after, self.truncated).bytes());
        self.buf
    }
}

fn suffix(after: Seq, truncated: bool) -> String {
    format!(
        r#"],"next_after":{},"truncated_frame":{truncated}}}"#,
        after.0
    )
}
