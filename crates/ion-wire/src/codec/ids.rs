use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
};

use sha2::{Digest, Sha256};

use crate::{ContentPart, Message};

#[derive(Clone, Copy)]
pub(super) enum IdFormat {
    Messages,
    Chat,
    Responses,
}

pub(super) struct Ids<'a>(HashMap<(usize, &'a str), String>);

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
        let portable = |id: &str| !id.is_empty() && id.len() <= cap && id.chars().all(valid);
        // Reserve valid IDs before remapping so a sanitized ID cannot displace one.
        let mut used = HashSet::new();
        let mut needed = false;
        for part in msgs.iter().flat_map(|msg| &msg.parts) {
            let Some(id) = raw(part) else { continue };
            let reserved = !used.insert(Cow::Borrowed(id));
            needed |= !portable(id) || (reserved && matches!(part, ContentPart::ToolCall { .. }));
        }
        if !needed {
            return Self(HashMap::new());
        }
        let mut remap = HashMap::<(usize, &str), String>::new();
        // IDs are unique within a reply, not across replies. For example,
        // Gemini can omit them and restart the local numbering each step.
        let mut latest = HashMap::new();
        for (index, msg) in msgs.iter().enumerate() {
            for part in &msg.parts {
                let Some(id) = raw(part) else { continue };
                if matches!(part, ContentPart::ToolResult { .. })
                    && let Some(&call) = latest.get(id)
                {
                    if let Some(alias) = remap.get(&(call, id)) {
                        remap.insert((index, id), alias.clone());
                    }
                    continue;
                }
                let repeated = latest.insert(id, index).is_some();
                if !repeated && portable(id) {
                    continue;
                }
                let mut stem: String = id.chars().map(|c| if valid(c) { c } else { '_' }).collect();
                if stem.is_empty() {
                    stem.push('_');
                }
                let mut out = stem.clone();
                if out.len() > cap || !used.insert(Cow::Owned(out.clone())) {
                    for i in 0u64.. {
                        let mut hash = Sha256::new();
                        hash.update(i.to_be_bytes());
                        if repeated {
                            hash.update((index as u64).to_be_bytes());
                        }
                        hash.update(id.as_bytes());
                        let sum = format!("{:x}", hash.finalize());
                        let suffix = &sum[..16];
                        let n = stem.floor_char_boundary(stem.len().min(cap - suffix.len() - 1));
                        out = format!("{}-{suffix}", &stem[..n]);
                        if used.insert(Cow::Owned(out.clone())) {
                            break;
                        }
                    }
                }
                remap.insert((index, id), out);
            }
        }
        Self(remap)
    }

    pub(super) fn get<'b>(&'b self, index: usize, id: &'b str) -> &'b str {
        self.0.get(&(index, id)).map_or(id, String::as_str)
    }

    pub(super) fn preserves(&self, msgs: &[Message]) -> bool {
        self.0.keys().all(|(index, _)| *index >= msgs.len())
    }
}

fn raw(part: &ContentPart) -> Option<&str> {
    match part {
        ContentPart::ToolCall { id, .. } | ContentPart::ToolResult { call_id: id, .. } => Some(id),
        _ => None,
    }
}
