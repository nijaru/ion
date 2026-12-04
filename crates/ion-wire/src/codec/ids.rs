use std::collections::{HashMap, HashSet};

use sha2::{Digest, Sha256};

use crate::{ContentPart, Message};

#[derive(Clone, Copy)]
pub(super) enum IdFormat {
    Messages,
    Chat,
    Responses,
}

pub(super) struct Ids<'a>(HashMap<&'a str, String>);

impl<'a> Ids<'a> {
    pub(super) fn new(msgs: &'a [Message], fmt: IdFormat) -> Self {
        let cap = match fmt {
            IdFormat::Chat => 40,
            IdFormat::Messages | IdFormat::Responses => 64,
        };
        let valid = |c: char| match fmt {
            IdFormat::Responses => !c.is_whitespace() && !c.is_control(),
            _ => c.is_ascii_alphanumeric() || matches!(c, '_' | '-'),
        };
        let ids = || msgs.iter().flat_map(|msg| &msg.parts).filter_map(raw);
        // Reserve valid IDs before remapping so a sanitized ID cannot displace one.
        let mut used: HashSet<String> = ids()
            .filter(|id| !id.is_empty() && id.len() <= cap && id.chars().all(valid))
            .map(str::to_owned)
            .collect();
        let mut remap = HashMap::new();
        for id in ids() {
            if (!id.is_empty() && id.len() <= cap && id.chars().all(valid))
                || remap.contains_key(id)
            {
                continue;
            }
            let mut stem: String = id.chars().map(|c| if valid(c) { c } else { '_' }).collect();
            if stem.is_empty() {
                stem.push('_');
            }
            let mut out = stem.clone();
            if out.len() > cap || !used.insert(out.clone()) {
                for i in 0u64.. {
                    let mut hash = Sha256::new();
                    hash.update(i.to_be_bytes());
                    hash.update(id.as_bytes());
                    let sum = format!("{:x}", hash.finalize());
                    let suffix = &sum[..16];
                    let n = stem.floor_char_boundary(stem.len().min(cap - suffix.len() - 1));
                    out = format!("{}-{suffix}", &stem[..n]);
                    if used.insert(out.clone()) {
                        break;
                    }
                }
            }
            remap.insert(id, out);
        }
        Self(remap)
    }

    pub(super) fn get<'b>(&'b self, id: &'b str) -> &'b str {
        self.0.get(id).map_or(id, String::as_str)
    }

    pub(super) fn preserves(&self, msgs: &[Message]) -> bool {
        msgs.iter()
            .flat_map(|msg| &msg.parts)
            .filter_map(raw)
            .all(|id| self.get(id) == id)
    }
}

fn raw(part: &ContentPart) -> Option<&str> {
    match part {
        ContentPart::ToolCall { id, .. } | ContentPart::ToolResult { call_id: id, .. } => Some(id),
        _ => None,
    }
}
