use super::{HttpClient, RequestAuth, WireFormat, anthropic, invalid, transport};
use crate::{
    NativeSummary, ReplaySource, Request, ResponsesWindow, SignedSummary, SummarySignature,
    WireError,
};
use serde_json::{Value, json};

impl HttpClient {
    pub(crate) fn supports_native_compaction(&self, model: &str) -> bool {
        self.replay_scope(None).is_some()
            && match self.wire {
                WireFormat::Anthropic => {
                    self.resource.as_str() == "https://api.anthropic.com/v1/messages"
                        && model == "claude-opus-5-5"
                }
                WireFormat::Responses => {
                    self.resource.as_str() == "https://api.openai.com/v1/responses"
                        && matches!(
                            model,
                            "gpt-6.3-astra"
                                | "gpt-6.2-astra"
                                | "gpt-6.2-sol"
                                | "gpt-5.5"
                                | "gpt-5.4"
                        )
                }
                _ => false,
            }
    }

    pub(crate) async fn compact(&self, req: &Request) -> Result<NativeSummary, WireError> {
        if !self.supports_native_compaction(&req.model.model.0) {
            return Err(invalid("unsupported native compaction route"));
        }
        self.summarize(req).await
    }

    pub(super) async fn summarize(&self, req: &Request) -> Result<NativeSummary, WireError> {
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
        let mut url = self.url(&req.model.model.0)?;
        let body = match self.wire {
            WireFormat::Anthropic => {
                let mut body = anthropic::encode_request(&req)?;
                body["stream"] = json!(false);
                body["max_tokens"] = json!(req.max_output);
                body["compaction"] = json!({"type":"summarize"});
                body
            }
            WireFormat::Responses => {
                url.path_segments_mut()
                    .map_err(|_| invalid("invalid compact URL"))?
                    .push("compact");
                crate::codec::responses::encode_compact(&req)?
            }
            _ => return Err(invalid("unsupported native compaction route")),
        };
        let body = serde_json::to_vec(&body).map_err(|_| invalid("invalid compaction request"))?;
        let response = self.post(url, body.into(), headers, &secrets).await?;
        let data = self
            .compact_body(response)
            .await
            .map_err(|err| secrets.error(err))?;
        if self.wire == WireFormat::Responses {
            decode_window(&data, source, req.envelope_hash()).map(NativeSummary::Window)
        } else {
            decode(&data, source).map(NativeSummary::Signed)
        }
    }

    pub(super) async fn compact_body(
        &self,
        mut response: reqwest::Response,
    ) -> Result<Vec<u8>, WireError> {
        let mut data = Vec::new();
        loop {
            let chunk = match self.timeouts.compact_body {
                Some(wait) => tokio::time::timeout(wait, response.chunk())
                    .await
                    .map_err(|_| {
                        WireError::RequestTimeout("compaction response timed out".into())
                    })?,
                None => response.chunk().await,
            };
            let Some(chunk) = chunk.map_err(transport)? else {
                return Ok(data);
            };
            if data.len().saturating_add(chunk.len()) > 1024 * 1024 {
                return Err(WireError::Protocol("oversized compaction response".into()));
            }
            data.extend_from_slice(&chunk);
        }
    }
}

fn decode_window(
    data: &[u8],
    source: ReplaySource,
    envelope: [u8; 32],
) -> Result<ResponsesWindow, WireError> {
    #[derive(serde::Deserialize)]
    struct Reply {
        output: Vec<Value>,
    }
    let bad = || WireError::Protocol("invalid Responses compaction window".into());
    let reply: Reply = serde_json::from_slice(data).map_err(|_| bad())?;
    let window = ResponsesWindow {
        source,
        envelope,
        output: reply.output.into(),
    };
    window.valid().then_some(window).ok_or_else(bad)
}

#[test]
fn rejects_incomplete_responses_windows() {
    let source = ReplaySource {
        scope: Some(crate::ReplayScope::new("fixture", None)),
        api: Some(WireFormat::Responses),
        model: crate::codec::tests::request("openai").model,
    };
    for output in [
        json!([]),
        json!([{"role":"user","content":"retained"}]),
        json!([{"type":"compaction","encrypted_content":" "}]),
        json!([null, {"type":"compaction","encrypted_content":"good"}]),
    ] {
        let data = json!({"output":output}).to_string();
        assert!(decode_window(data.as_bytes(), source.clone(), [0; 32]).is_err());
    }
}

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
