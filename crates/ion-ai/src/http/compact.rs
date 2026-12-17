use super::{HttpClient, RequestAuth, WireFormat, anthropic, invalid, transport};
use crate::{ReplaySource, Request, SignedSummary, SummarySignature, WireError};
use serde_json::{Value, json};

impl HttpClient {
    pub(crate) fn supports_signed_compaction(&self, model: &str) -> bool {
        self.wire == WireFormat::Anthropic
            && self.resource.as_str() == "https://api.anthropic.com/v1/messages"
            && model == "claude-opus-5-5"
            && self.replay_scope(None).is_some()
    }

    pub(crate) async fn compact(&self, req: &Request) -> Result<SignedSummary, WireError> {
        if !self.supports_signed_compaction(&req.model.model.0) {
            return Err(invalid("unsupported signed compaction route"));
        }
        self.summarize(req).await
    }

    pub(super) async fn summarize(&self, req: &Request) -> Result<SignedSummary, WireError> {
        let (mut headers, secrets) = self.feature_headers(req, &RequestAuth::default(), true)?;
        headers.insert(
            reqwest::header::ACCEPT,
            reqwest::header::HeaderValue::from_static("application/json"),
        );
        let source = ReplaySource {
            model: req.model.clone(),
            api: Some(self.wire),
            scope: self.scope(None, &headers),
        };
        let req = req.for_transport(&source);
        let mut body = anthropic::encode_request(&req)?;
        body["stream"] = json!(false);
        body["compaction"] = json!({"type":"summarize"});
        let url = self.url(&req.model.model.0)?;
        let body = serde_json::to_vec(&body).map_err(|_| invalid("invalid compaction request"))?;
        let mut response = self.post(url, body.into(), headers, &secrets).await?;
        let mut data = Vec::new();
        while let Some(chunk) = tokio::time::timeout(self.timeouts.sse_idle, response.chunk())
            .await
            .map_err(|_| WireError::Transport("compaction response timed out".into()))?
            .map_err(|err| secrets.error(transport(err)))?
        {
            if data.len().saturating_add(chunk.len()) > 1024 * 1024 {
                return Err(WireError::Protocol("oversized compaction response".into()));
            }
            data.extend_from_slice(&chunk);
        }
        decode(&data, source)
    }
}

#[cfg(test)]
#[test]
fn incomplete_or_mixed_responses_are_not_checkpoints() {
    let source = ReplaySource {
        scope: Some(crate::ReplayScope::new("fixture", None)),
        api: Some(WireFormat::Anthropic),
        model: crate::codec::tests::request("anthropic").model,
    };
    let block = json!({"type":"compaction","content":"goal","signature":"sig"});
    for reply in [
        json!({"stop_reason":"max_tokens","content":[block]}),
        json!({"stop_reason":"compaction","content":[block, {"type":"tool_use"}]}),
        json!({"stop_reason":"compaction","content":[{"type":"compaction","content":"goal"}]}),
        json!({"stop_reason":"compaction","content":[{"type":"compaction","content":" ", "signature":"sig"}]}),
    ] {
        assert!(decode(reply.to_string().as_bytes(), source.clone()).is_err());
    }
}

fn decode(data: &[u8], source: ReplaySource) -> Result<SignedSummary, WireError> {
    let bad = || WireError::Protocol("expected one complete signed summary".into());
    let response: Value = serde_json::from_slice(data).map_err(|_| bad())?;
    let [block] = response["content"].as_array().ok_or_else(bad)?.as_slice() else {
        return Err(bad());
    };
    if response["stop_reason"] != "compaction" || block["type"] != "compaction" {
        return Err(bad());
    }
    let content = block["content"].as_str().ok_or_else(bad)?;
    let signature = block["signature"].as_str().ok_or_else(bad)?;
    if content.trim().is_empty() || signature.trim().is_empty() || signature.len() > 64 * 1024 {
        return Err(bad());
    }
    Ok(SignedSummary {
        content: content.into(),
        proof: SummarySignature {
            source,
            signature: signature.into(),
        },
    })
}
