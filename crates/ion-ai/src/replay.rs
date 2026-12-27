use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{ContentPart, ReplaySource, Response};

/// Stable transport partition for native replay. Never use bearer tokens as identifiers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayScope([u8; 32]);

impl ReplayScope {
    pub fn new(route: &str, account: Option<&str>) -> Self {
        let mut hash = Sha256::new();
        hash.update(b"ion replay scope v1\0");
        hash.update((route.len() as u64).to_be_bytes());
        hash.update(route);
        if let Some(account) = account {
            hash.update([1]);
            hash.update(account);
        }
        Self(hash.finalize().into())
    }

    #[cfg(feature = "http")]
    pub(crate) fn partitioned(
        route: &str,
        account: Option<&str>,
        headers: &[(&str, Vec<&str>)],
    ) -> Option<Self> {
        let mut hash = Sha256::new();
        hash.update(b"ion replay scope v2\0");
        hash.update((route.len() as u64).to_be_bytes());
        hash.update(route);
        serde_json::to_writer(&mut hash, &(account, headers)).ok()?;
        Some(Self(hash.finalize().into()))
    }
}

impl ContentPart {
    /// Whether rewriting the preceding history would invalidate native replay.
    /// Route affinity alone (notably plain Chat reasoning) is not a barrier.
    pub fn protects_prefix(&self) -> bool {
        match self {
            Self::ResponsesText {
                replay: Some(_), ..
            }
            | Self::ToolCall {
                replay: Some(_), ..
            } => true,
            Self::Reasoning { sig: Some(sig), .. } => match &sig.payload {
                serde_json::Value::Array(details) => details.iter().any(|d| {
                    d["signature"].as_str().is_some_and(|s| !s.is_empty())
                        || (d["type"] == "reasoning.encrypted"
                            && d["data"].as_str().is_some_and(|s| !s.is_empty()))
                }),
                serde_json::Value::String(s) => !s.is_empty(),
                serde_json::Value::Object(_) => true,
                _ => false,
            },
            _ => false,
        }
    }
}

impl ReplaySource {
    pub fn accepts(&self, part: &ContentPart) -> bool {
        let scope = match part {
            ContentPart::Reasoning { source, .. } => source.as_ref().and_then(|s| s.scope),
            ContentPart::ResponsesText {
                replay: Some(r), ..
            } => r.scope,
            ContentPart::ToolCall {
                replay: Some(r), ..
            } => r.scope,
            _ => return true,
        };
        scope.is_some() && scope == self.scope && part.replay_matches(&self.model, self.api)
    }
}

impl Response {
    pub fn bind_replay(&mut self, source: &ReplaySource) {
        for part in &mut self.parts {
            let slot = match part {
                ContentPart::Reasoning { source: s, .. } => {
                    &mut s.get_or_insert_with(|| source.clone()).scope
                }
                ContentPart::ResponsesText {
                    replay: Some(r), ..
                } => &mut r.scope,
                ContentPart::ToolCall {
                    replay: Some(r), ..
                } => &mut r.scope,
                _ => continue,
            };
            if slot.is_none() {
                *slot = source.scope;
            }
        }
    }
}

#[cfg(feature = "http")]
impl crate::Request {
    pub(crate) fn for_transport(&self, target: &ReplaySource) -> std::borrow::Cow<'_, Self> {
        use std::borrow::Cow;
        let foreign = self
            .messages
            .iter()
            .any(|m| m.parts.iter().any(|p| !target.accepts(p)));
        let stale = self
            .continuation
            .as_ref()
            .is_some_and(|c| c.scope.is_none() || c.scope != target.scope);
        let foreign_summary = self
            .native_summary
            .as_ref()
            .is_some_and(|s| target.scope.is_none() || s.source() != target);
        if !foreign && !stale && !foreign_summary {
            return Cow::Borrowed(self);
        }
        let mut req = self.clone();
        if foreign_summary {
            req.native_summary = None;
        }
        req.continuation = None;
        if stale {
            req.store_responses = false;
        }
        if foreign {
            req.messages.retain_mut(|m| {
                let empty = m.parts.is_empty();
                m.parts.retain_mut(|p| {
                    if !target.accepts(p) {
                        match p {
                            ContentPart::Reasoning { .. } => return false,
                            ContentPart::ResponsesText { text, .. } => {
                                *p = ContentPart::Text(std::mem::take(text))
                            }
                            ContentPart::ToolCall { replay, .. } => *replay = None,
                            _ => {}
                        }
                    }
                    true
                });
                // Inline changes already refer to these assistant ordinals.
                // Both native codecs count an empty slot without sending it.
                empty
                    || !m.parts.is_empty()
                    || (m.role == crate::Role::Assistant
                        && (self.settings_history.is_some() || self.tool_history.is_some()))
            });
        }
        Cow::Owned(req)
    }
}
