use ion_wire::{
    Continuation, ModelRef, ReplayScope, Request, WireFormat, prefix_hash, prefix_hash_of,
};

/// Committed response anchor for stateful Responses continuation. Only built
/// from a request the driver actually sent, so the recorded prefix is the one
/// the provider saw.
#[derive(Clone)]
pub(super) struct Anchor {
    pub response_id: String,
    pub prefix_len: usize,
    pub prefix_hash: [u8; 32],
    pub scope: ReplayScope,
    pub model: ModelRef,
}

#[derive(Clone)]
pub(super) struct Sent {
    pub prefix_len: usize,
    pub prefix_hash: [u8; 32],
    pub scope: ReplayScope,
    pub model: ModelRef,
}

pub(super) fn sent(req: &Request, scope: ReplayScope, model: ModelRef) -> Sent {
    Sent {
        prefix_len: req.messages.len(),
        prefix_hash: prefix_hash(req),
        scope,
        model,
    }
}

/// Attaches a continuation only when the provider is Responses-compatible and
/// the recorded anchor matches the current scope, model, and reconstructed
/// committed prefix exactly. Any mismatch yields `None` so the wire codec
/// sends a full projection instead.
pub(super) fn attach(
    anchor: Option<&Anchor>,
    req: &Request,
    scope: Option<ReplayScope>,
    format: Option<WireFormat>,
) -> Option<Continuation> {
    let anchor = anchor?;
    let scope = scope?;
    if !matches!(
        format,
        Some(WireFormat::Responses | WireFormat::CodexResponses)
    ) {
        return None;
    }
    if scope != anchor.scope || req.model != anchor.model {
        return None;
    }
    if prefix_hash_of(req, anchor.prefix_len) != Some(anchor.prefix_hash) {
        return None;
    }
    Some(Continuation {
        scope: Some(scope),
        response_id: anchor.response_id.clone(),
        prefix_hash: anchor.prefix_hash,
        prefix_len: anchor.prefix_len,
        stateful: true,
    })
}
