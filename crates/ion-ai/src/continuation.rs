use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{Message, Request};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Continuation {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<crate::ReplayScope>,
    pub response_id: String,
    pub prefix_hash: [u8; 32],
    /// Number of messages already held by the server, including its reply.
    pub prefix_len: usize,
}

/// Incremental witness for a Responses request. Keep the digest state, not
/// another copy of the conversation, until the reply has been committed.
pub struct ResponsePrefix {
    scope: crate::ReplayScope,
    len: usize,
    hash: Sha256,
}

impl ResponsePrefix {
    pub fn begin(
        req: &mut Request,
        scope: crate::ReplayScope,
        previous: Option<Continuation>,
    ) -> Self {
        let mut hash = hash_params(req);
        let previous = previous.filter(|c| {
            !c.response_id.is_empty()
                && c.scope == Some(scope)
                && c.prefix_len <= req.messages.len()
        });
        let (prefix, suffix) = req
            .messages
            .split_at(previous.as_ref().map_or(0, |c| c.prefix_len));
        hash_messages(&mut hash, prefix);
        req.continuation =
            previous.filter(|c| <[u8; 32]>::from(hash.clone().finalize()) == c.prefix_hash);
        hash_messages(&mut hash, suffix);
        Self {
            scope,
            len: req.messages.len(),
            hash,
        }
    }

    pub fn finish(mut self, response_id: String, reply: &Message) -> Continuation {
        frame(&mut self.hash, json!(reply));
        Continuation {
            scope: Some(self.scope),
            response_id,
            prefix_hash: self.hash.finalize().into(),
            prefix_len: self.len + 1,
        }
    }
}

pub fn prefix_hash(req: &Request) -> [u8; 32] {
    hash_prefix(req, &req.messages)
}

pub fn prefix_hash_of(req: &Request, len: usize) -> Option<[u8; 32]> {
    Some(hash_prefix(req, req.messages.get(..len)?))
}

fn hash_prefix(req: &Request, messages: &[Message]) -> [u8; 32] {
    let mut hash = hash_params(req);
    hash_messages(&mut hash, messages);
    hash.finalize().into()
}

fn hash_messages(hash: &mut Sha256, messages: &[Message]) {
    for msg in messages {
        frame(hash, json!(msg));
    }
}

impl Request {
    /// Native windows can carry developer messages. Never let one replace
    /// changed instructions, declarations, settings, or a different session.
    pub fn envelope_hash(&self) -> [u8; 32] {
        hash_envelope(self).finalize().into()
    }
}

fn hash_params(req: &Request) -> Sha256 {
    let mut hash = hash_envelope(req);
    if let Some(crate::NativeSummary::Window(w)) = &req.native_summary {
        hash.update(b"responses-window\0");
        serde_json::to_writer(&mut hash, &w.output).unwrap_or_else(|_| unreachable!("JSON window"));
    }
    hash
}

fn hash_envelope(req: &Request) -> Sha256 {
    let mut hash = Sha256::new();
    hash.update(b"ion-wire request prefix v1\0");
    frame(
        &mut hash,
        json!([req.model, req.system, req.tools, req.max_output, req.effort]),
    );
    if req.validated_tools {
        frame(&mut hash, json!({"validated_tools":true}));
    }
    if req.settings_history.is_some() {
        frame(&mut hash, json!({"settings_history":req.settings_history}));
    }
    if req.tool_history.is_some() {
        frame(&mut hash, json!({"tool_history":req.tool_history}));
    }
    if !req.inactive_tools.is_empty() {
        frame(&mut hash, json!({"inactive_tools": req.inactive_tools}));
    }
    if let Some(id) = &req.session_id {
        frame(&mut hash, json!({"session_id": id}));
    }
    hash
}

fn frame(hash: &mut Sha256, mut val: Value) {
    val.sort_all_objects();
    // Serialize once: the length prefix and the hashed bytes must agree,
    // and prefix hashing runs over the full conversation per request.
    let bytes = serde_json::to_vec(&val)
        .unwrap_or_else(|err| unreachable!("JSON value could not be serialized: {err}"));
    hash.update((bytes.len() as u64).to_be_bytes());
    hash.update(&bytes);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::tests::request;

    use crate::{ContentPart, Role, ToolSpec};

    #[test]
    fn frame_preserves_length_prefixed_json() {
        let mut val = json!({"z": ["line\n", "🦀"], "a": {"b": -0.5, "a": null}});
        let mut got = Sha256::new();
        frame(&mut got, val.clone());

        val.sort_all_objects();
        let buf = val.to_string();
        let mut want = Sha256::new();
        want.update((buf.len() as u64).to_be_bytes());
        want.update(buf);
        assert_eq!(got.finalize(), want.finalize());
    }

    #[test]
    fn a_changed_reply_breaks_continuation_but_starts_a_new_prefix() {
        let scope = crate::ReplayScope::new("route", None);
        let mut req = request("openai");
        let reply = Message {
            role: Role::Assistant,
            parts: vec![ContentPart::Text("original".into())],
        };
        let first = ResponsePrefix::begin(&mut req, scope, None).finish("one".into(), &reply);
        req.messages.push(Message {
            role: Role::Assistant,
            parts: vec![ContentPart::Text("changed".into())],
        });
        let next = ResponsePrefix::begin(&mut req, scope, Some(first));
        assert!(req.continuation.is_none());
        let second = next.finish("two".into(), &reply);
        req.messages.push(reply);
        assert_eq!(second.prefix_hash, prefix_hash(&req));
    }

    #[test]
    fn canonical_prefix() {
        let mut req = request("openai");
        let mut tool = ToolSpec {
            name: "test".into(),
            description: String::new(),
            schema: json!({"properties":{"a":{},"b":{}},"type":"object"}),
        };
        req.tools.push(tool.clone());
        let hash = prefix_hash(&req);
        tool.schema = json!({"type":"object","properties":{"b":{},"a":{}}});
        req.tools[0] = tool;
        req.continuation = Some(Continuation {
            scope: None,
            response_id: "r".into(),
            prefix_hash: hash,
            prefix_len: req.messages.len(),
        });
        assert_eq!(prefix_hash(&req), hash);
        req.max_output += 1;
        assert_ne!(prefix_hash(&req), hash);
    }
}
