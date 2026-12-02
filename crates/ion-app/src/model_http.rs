//! HTTP model transports. Provider wire formats stay outside Session state.
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};

use async_stream::try_stream;
use futures_util::StreamExt;
use ion_ai::{
    BoxFuture, Content, IncompleteReason, Message, ModelContextEncoding, ModelRequest,
    ModelResponse, ModelService, ModelStream, ModelStreamEvent, PromptCacheIntent, ProviderError,
    ProviderErrorKind, ProviderReplay, Reasoning, ResponseTermination, Role, ToolCall, ToolChoice,
    ToolSpec, Usage,
};
#[cfg(test)]
use ion_ai::{ModelRoute, ModelRouteReason};
use reqwest::{
    Client, Url,
    header::{AUTHORIZATION, HeaderMap, HeaderValue},
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::{CredentialResolver, catalog::ModelCapabilities};

mod anthropic;
mod anthropic_request;
mod chat;
mod chat_request;
mod controls;
mod errors;
mod gemini;
mod gemini_errors;
mod gemini_request;
mod limits;
mod plan;
mod responses;
mod responses_request;
mod tool_ids;
mod transcript;
use anthropic::AnthropicState;
#[cfg(test)]
use anthropic::anthropic_replay_notices;
#[cfg(test)]
use anthropic_request::{
    anthropic_body, anthropic_body_for_route, anthropic_body_prefix_digest,
    anthropic_body_uses_inline_tools,
};
use anthropic_request::{anthropic_context_encoding_overhead, anthropic_request_for_route};
use chat::ChatState;
use chat_request::chat_body;
use controls::control_fields;
use errors::{
    anthropic_sse_error, chat_stream_error, classify_status_error, problem_detail,
    provider_error_detail_value,
};
use gemini::GeminiState;
use gemini_errors::GeminiDiagnostics;
use gemini_request::{gemini_body, stream_url as gemini_stream_url};
use limits::{ResponseBudget, StreamBudget};
pub use plan::{ChatGptModel, ChatGptModels, ChatGptPlan, PlanModel};
use plan::{annotate_plan_failure, plan_request_id};
use responses::ResponsesState;
use responses_request::{ResponsesMode, responses_body};

const MAX_FRAME: usize = 256 * 1024;
const MAX_ERROR_BODY: usize = 16 * 1024;
const ERROR_BODY_TIMEOUT: Duration = Duration::from_secs(5);
const PROVIDER_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const CHAT_REASONING_CONTENT_REPLAY: &str = "chat_reasoning_content";
const OPENROUTER_PLAIN_REASONING_REPLAY: &str = "openrouter_plain_reasoning";
// Scope structured/signed replay to the tool-status envelope and withholding
// projection. Reject prior records rather than rewriting a possibly signed
// prefix when Core reconstructs model-visible tool messages after reopen.
const OPENROUTER_DETAILS_REPLAY: &str = "openrouter_reasoning_details_observed_tool_status";
const ANTHROPIC_CONTENT_REPLAY: &str = "anthropic_content_blocks";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpWire {
    ChatCompletions,
    LlamaCppNoThinking,
    DeepSeekChat,
    MiMoChat,
    OpenRouterChat,
    AnthropicMessages,
    OpenAiResponses,
    GeminiGenerateContent,
}

impl HttpWire {
    fn is_chat(self) -> bool {
        match self {
            Self::ChatCompletions
            | Self::LlamaCppNoThinking
            | Self::DeepSeekChat
            | Self::MiMoChat
            | Self::OpenRouterChat => true,
            Self::AnthropicMessages | Self::OpenAiResponses | Self::GeminiGenerateContent => false,
        }
    }

    fn frame_limit(self) -> usize {
        // Responses terminal events repeat the full output, not just a delta.
        if self == Self::OpenAiResponses {
            8 * 1024 * 1024
        } else {
            MAX_FRAME
        }
    }
}

pub struct HttpModelService {
    client: Client,
    endpoint: Url,
    wire: HttpWire,
    auth: RouteAuth,
    capabilities: ModelCapabilities,
    context_window_tokens: Option<u32>,
    gateway: crate::gateway::BoundGateway,
    dispatch: Option<GatewayDispatch>,
}

struct GatewayDispatch {
    identity: ion_ai::ModelRef,
    transport: Arc<dyn crate::GatewayTransport>,
}

enum RouteAuth {
    Key {
        resolver: Arc<dyn CredentialResolver>,
        missing_key: Option<String>,
    },
    Plan(Arc<plan::PlanBinding>),
}

impl HttpModelService {
    /// Validate an explicit route with the same URL rule used at dispatch.
    pub fn validate_endpoint(endpoint: &str) -> Result<(), ProviderError> {
        parse_endpoint(endpoint).map(|_| ())
    }

    /// Resolve a compatible API base URL to the request path for its wire.
    /// An already complete standard request URL is kept as-is.
    pub fn resolve_endpoint(
        base_or_endpoint: &str,
        wire: HttpWire,
    ) -> Result<String, ProviderError> {
        let mut url = parse_endpoint(base_or_endpoint)?;
        if wire == HttpWire::GeminiGenerateContent {
            return gemini_request::resolve_base(url).map(|base| base.to_string());
        }
        let path = url.path().trim_end_matches('/');
        let complete = match wire {
            HttpWire::AnthropicMessages => path.ends_with("/v1/messages"),
            HttpWire::OpenAiResponses => path.ends_with("/responses"),
            _ => path.ends_with("/chat/completions"),
        };
        if complete {
            return Ok(url.to_string());
        }
        let has_anthropic_version = path.ends_with("/v1");
        let trailing_slashes = url.path().len() - path.len();
        let mut segments = url
            .path_segments_mut()
            .map_err(|_| invalid("provider endpoint cannot contain path segments"))?;
        for _ in 0..trailing_slashes {
            segments.pop_if_empty();
        }
        match wire {
            HttpWire::AnthropicMessages => {
                if !has_anthropic_version {
                    segments.push("v1");
                }
                segments.push("messages");
            }
            HttpWire::OpenAiResponses => {
                segments.push("responses");
            }
            _ => {
                segments.push("chat").push("completions");
            }
        }
        drop(segments);
        Ok(url.to_string())
    }

    pub fn new(
        endpoint: &str,
        wire: HttpWire,
        credentials: Arc<dyn CredentialResolver>,
    ) -> Result<Self, ProviderError> {
        Self::new_with_capabilities(
            endpoint,
            wire,
            credentials,
            ModelCapabilities::conservative(),
            None,
        )
    }

    pub fn new_with_capabilities(
        endpoint: &str,
        wire: HttpWire,
        credentials: Arc<dyn CredentialResolver>,
        capabilities: ModelCapabilities,
        context_window_tokens: Option<u32>,
    ) -> Result<Self, ProviderError> {
        Self::for_route(
            endpoint,
            wire,
            credentials,
            capabilities,
            context_window_tokens,
            Default::default(),
        )
    }

    pub(crate) fn for_route(
        endpoint: &str,
        wire: HttpWire,
        credentials: Arc<dyn CredentialResolver>,
        capabilities: ModelCapabilities,
        context_window_tokens: Option<u32>,
        gateway: crate::gateway::BoundGateway,
    ) -> Result<Self, ProviderError> {
        let mut endpoint = parse_endpoint(endpoint)?;
        if wire == HttpWire::GeminiGenerateContent {
            endpoint = gemini_request::resolve_base(endpoint)?;
        }
        let mut builder = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(Duration::from_secs(30));
        // An explicit loopback HTTP endpoint is not consent to send secret
        // headers through a configured forward proxy in plaintext.
        if endpoint.scheme() == "http" && gateway.has_headers() {
            builder = builder.no_proxy();
        }
        let client = builder
            .build()
            .map_err(|_| transport("HTTP client setup failed"))?;
        Ok(Self {
            client,
            endpoint,
            wire,
            auth: RouteAuth::Key {
                resolver: credentials,
                missing_key: None,
            },
            capabilities,
            context_window_tokens,
            gateway,
            dispatch: None,
        })
    }

    pub(crate) fn with_dispatch(
        mut self,
        identity: ion_ai::ModelRef,
        transport: Arc<dyn crate::GatewayTransport>,
    ) -> Self {
        self.dispatch = Some(GatewayDispatch {
            identity,
            transport,
        });
        self
    }

    async fn send(
        &self,
        post: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, ProviderError> {
        if let Some(dispatch) = &self.dispatch {
            let request = post
                .build()
                .map_err(|_| invalid("invalid custom gateway request"))?;
            let result =
                tokio::time::timeout(PROVIDER_IDLE_TIMEOUT, dispatch.transport.send(request)).await;
            // No observed response: the embedder may have sent this request.
            // Do not synthesize a transient error that Core would replay.
            return match result {
                Ok(Ok(response)) => Ok(response),
                Ok(Err(_)) | Err(_) => Err(error(
                    ProviderErrorKind::Unknown,
                    "custom gateway transport did not return an HTTP response; dispatch outcome is unknown",
                )),
            };
        }
        tokio::time::timeout(PROVIDER_IDLE_TIMEOUT, post.send())
            .await
            .map_err(|_| {
                error(
                    ProviderErrorKind::Timeout,
                    "provider response headers timed out",
                )
            })?
            .map_err(|_| transport("provider HTTP request failed"))
    }

    fn gateway_headers(&self) -> Result<HeaderMap, ProviderError> {
        self.gateway
            .resolve_headers()
            .map_err(|failure| invalid(&failure.to_string()))
    }

    /// Require a credential for this selected route. Constructors otherwise allow
    /// anonymous custom endpoints; wire format alone does not imply access policy.
    pub fn require_credential(mut self, message: String) -> Self {
        if let RouteAuth::Key { missing_key, .. } = &mut self.auth {
            *missing_key = Some(message);
        }
        self
    }

    fn responses_mode(&self) -> ResponsesMode {
        match &self.auth {
            RouteAuth::Key { .. } => ResponsesMode::Api,
            RouteAuth::Plan(_) => ResponsesMode::ChatGptPlan,
        }
    }

    fn validate_binding(&self, requested: &ion_ai::ModelRef) -> Result<(), ProviderError> {
        if let Some(dispatch) = &self.dispatch
            && requested != &dispatch.identity
        {
            return Err(invalid(
                "model does not match the custom gateway transport binding",
            ));
        }
        if let RouteAuth::Plan(binding) = &self.auth
            && requested != &binding.identity
        {
            return Err(invalid(
                "model does not match the selected ChatGPT plan binding",
            ));
        }
        Ok(())
    }

    async fn credential_header(&self) -> Result<Option<HeaderValue>, ProviderError> {
        // The caller owns lookup cancellation by dropping this future. No lookup
        // or provider request is spawned into an independent task.
        let stop = CancellationToken::new();
        let (resolver, missing_key) = match &self.auth {
            RouteAuth::Plan(binding) => return binding.authorization(&stop).await.map(Some),
            RouteAuth::Key {
                resolver,
                missing_key,
            } => (resolver, missing_key),
        };
        let key = resolver.resolve(stop).await.map_err(|_| {
            error(
                ProviderErrorKind::Authentication,
                "credential resolution failed",
            )
        })?;
        let Some(key) = key else {
            return match missing_key {
                Some(message) => Err(error(ProviderErrorKind::Authentication, message)),
                None => Ok(None),
            };
        };
        if key.is_empty() || key.chars().any(char::is_control) {
            return Err(error(
                ProviderErrorKind::Authentication,
                "invalid provider credential",
            ));
        }
        let text = if matches!(
            self.wire,
            HttpWire::AnthropicMessages | HttpWire::GeminiGenerateContent
        ) {
            key
        } else {
            format!("Bearer {key}")
        };
        let mut header = HeaderValue::from_str(&text).map_err(|_| {
            error(
                ProviderErrorKind::Authentication,
                "invalid provider credential",
            )
        })?;
        header.set_sensitive(true);
        Ok(Some(header))
    }

    fn native_anthropic(&self) -> bool {
        self.wire == HttpWire::AnthropicMessages
            && self.endpoint.host_str() == Some("api.anthropic.com")
    }
}

fn parse_endpoint(endpoint: &str) -> Result<Url, ProviderError> {
    let endpoint = Url::parse(endpoint).map_err(|_| invalid("invalid provider endpoint"))?;
    if !matches!(endpoint.scheme(), "http" | "https") {
        return Err(invalid("provider endpoint must use HTTP or HTTPS"));
    }
    if !endpoint.username().is_empty()
        || endpoint.password().is_some()
        || endpoint.query().is_some()
        || endpoint.fragment().is_some()
    {
        return Err(invalid(
            "provider endpoint must not contain credentials, query or fragment",
        ));
    }
    Ok(endpoint)
}

impl ModelService for HttpModelService {
    fn validate_access(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
        Box::pin(async {
            self.gateway_headers()?;
            self.credential_header().await.map(|_| ())
        })
    }

    fn validate_controls(
        &self,
        model: &ion_ai::ModelRef,
        controls: &ion_ai::GenerationControls,
    ) -> Result<(), ProviderError> {
        self.validate_binding(model)?;
        if self.wire == HttpWire::OpenAiResponses {
            return self.responses_mode().controls(model, controls).map(|_| ());
        }
        control_fields(
            model,
            controls,
            self.wire,
            self.native_anthropic(),
            self.gateway.chat_token_field,
        )
        .map(|_| ())
    }

    fn context_encoding_overhead(
        &self,
        context: ModelContextEncoding<'_>,
    ) -> Result<usize, ProviderError> {
        anthropic_context_encoding_overhead(
            context,
            self.native_anthropic(),
            self.capabilities.context_mutation.inline_tool_definitions,
        )
    }

    fn stream<'a>(
        &'a self,
        request: &'a ModelRequest,
    ) -> BoxFuture<'a, Result<ModelStream, ProviderError>> {
        Box::pin(async move {
            self.validate_binding(&request.route.logical)?;
            self.validate_binding(&request.route.effective)?;
            let mode = self.responses_mode();
            let native_anthropic = self.native_anthropic();
            let endpoint = if self.wire == HttpWire::GeminiGenerateContent {
                gemini_stream_url(&self.endpoint, &request.route.effective.model)?
            } else {
                self.endpoint.clone()
            };
            let mut anthropic_betas = None;
            let mut anthropic_prefix = None;
            let mut body = match self.wire {
                HttpWire::OpenAiResponses => responses_body(request, &self.endpoint, mode)?,
                HttpWire::GeminiGenerateContent => gemini_body(request)?,
                HttpWire::AnthropicMessages => {
                    let prepared = anthropic_request_for_route(
                        request,
                        native_anthropic,
                        self.capabilities.context_mutation.inline_tool_definitions,
                    )?;
                    anthropic_betas = prepared.beta_header();
                    anthropic_prefix = Some(prepared.prefix_digest);
                    prepared.body
                }
                _ => chat_body(request, self.wire, self.gateway.chat_token_field)?,
            };
            if native_anthropic
                && request.prompt_cache == PromptCacheIntent::Reusable
                && self.capabilities.prompt_cache.automatic_request
            {
                body["cache_control"] = json!({"type":"ephemeral"});
            }
            let gateway_headers = self.gateway_headers()?;
            // These routes can carry arbitrary sensitive header values or a
            // trusted embedder's response. Classify errors from the original
            // envelope, but never publish its prose or a truncated echo.
            let details = ResponseDetails {
                disclose: gateway_headers.is_empty() && self.dispatch.is_none(),
            };
            let credential = self.credential_header().await?;
            let gemini_credential = (self.wire == HttpWire::GeminiGenerateContent)
                .then(|| credential.clone())
                .flatten();
            let plan_credential = (mode == ResponsesMode::ChatGptPlan)
                .then(|| credential.clone())
                .flatten();
            let mut post = self
                .client
                .post(endpoint)
                .headers(gateway_headers)
                .header("accept", "text/event-stream")
                .json(&body);
            // RequestBuilder now owns the serialized bytes, not this JSON tree.
            drop(body);
            if let Some(header) = credential {
                post = match self.wire {
                    HttpWire::AnthropicMessages => post.header("x-api-key", header),
                    HttpWire::GeminiGenerateContent => post.header("x-goog-api-key", header),
                    _ => post.header(AUTHORIZATION, header),
                };
            }
            if self.wire == HttpWire::AnthropicMessages {
                post = post.header("anthropic-version", "2023-06-01");
                if let Some(betas) = anthropic_betas {
                    post = post.header("anthropic-beta", betas);
                }
            }
            let mut response = self.send(post).await?;
            let mime = response
                .headers()
                .get("content-type")
                .and_then(|h| h.to_str().ok())
                .and_then(|h| h.split(';').next())
                .map(str::trim);
            let plan_request_id = (mode == ResponsesMode::ChatGptPlan)
                .then(|| plan_request_id(response.headers()))
                .flatten();
            let is_sse = mime.is_some_and(|mime| mime.eq_ignore_ascii_case("text/event-stream"));
            let is_json = mime.is_some_and(is_json_media_type);
            let is_problem =
                mime.is_some_and(|mime| mime.eq_ignore_ascii_case("application/problem+json"));
            let retry_after_ms = parse_retry_after(response.headers());
            let gemini_diagnostics =
                GeminiDiagnostics::new(gemini_credential, retry_after_ms, details.disclose);
            let success = response.status().is_success();
            if !success || is_json {
                let status = response.status().as_u16();
                let (value, body_failure) = read_http_diagnostic(&mut response).await;
                if self.wire == HttpWire::GeminiGenerateContent {
                    let mut failure = gemini_diagnostics.error(Some(status), value.as_ref());
                    if let Some(body_failure) = body_failure {
                        if success {
                            return Err(body_failure);
                        }
                        failure
                            .message
                            .push_str(&format!("; {}", body_failure.message));
                    }
                    return Err(failure);
                }
                let problem = value
                    .as_ref()
                    .filter(|_| details.disclose && is_problem)
                    .and_then(problem_detail);
                if success {
                    if let Some(failure) = body_failure {
                        return Err(failure);
                    }
                    // A gateway can return a JSON error envelope despite 2xx.
                    // Preserve bounded diagnostics, not arbitrary response data
                    // or retry/recovery semantics inferred from a success status.
                    if !details.disclose {
                        return Err(invalid(&format!(
                            "provider returned JSON instead of a stream (HTTP {status}); gateway error details withheld"
                        )));
                    }
                    let detail = if is_problem {
                        problem
                    } else {
                        value
                            .as_ref()
                            .filter(|value| value.get("error").is_some_and(Value::is_object))
                            .and_then(provider_error_detail_value)
                    };
                    let message = detail.map_or_else(
                        || "provider response is not text/event-stream".into(),
                        |detail| format!("provider returned a JSON error instead of a stream (HTTP {status}): {detail}"),
                    );
                    return Err(invalid(&message));
                }
                let provider_error = value.as_ref().filter(|_| !is_problem);
                let kind = classify_status_error(status, provider_error);
                let detail = provider_error
                    .filter(|_| details.disclose)
                    .and_then(provider_error_detail_value)
                    .or(problem)
                    .or_else(|| {
                        if mode == ResponsesMode::ChatGptPlan {
                            value.as_ref().and_then(problem_detail)
                        } else {
                            None
                        }
                    });
                let mut message = detail.map_or_else(
                    || format!("provider returned HTTP {status}"),
                    |detail| format!("provider returned HTTP {status}: {detail}"),
                );
                if !details.disclose {
                    message.push_str("; gateway error details withheld");
                }
                // Headers are authoritative even if the optional diagnostic
                // body fails. In particular, a 401 must not turn retryable.
                if let Some(failure) = body_failure {
                    message.push_str(&format!("; {}", failure.message));
                }
                if let Some(delay_ms) = retry_after_ms {
                    message.push_str(&format!("; retry after {} ms", delay_ms));
                }
                let mut failure = ProviderError {
                    kind,
                    message,
                    retry_after_ms,
                };
                if let RouteAuth::Plan(binding) = &self.auth {
                    annotate_plan_failure(
                        &mut failure,
                        Some(status),
                        value.as_ref(),
                        plan_request_id.as_deref(),
                    );
                    binding.finish_failure(&mut failure, plan_credential.as_ref());
                }
                return Err(failure);
            }
            if !is_sse {
                return Err(invalid("provider response is not text/event-stream"));
            }
            let mut decoder = match self.wire {
                HttpWire::OpenAiResponses => {
                    Decoder::Responses(ResponsesState::new(mode, plan_request_id))
                }
                HttpWire::GeminiGenerateContent => {
                    Decoder::Gemini(GeminiState::new(gemini_diagnostics))
                }
                HttpWire::AnthropicMessages => Decoder::Anthropic(AnthropicState::new(
                    anthropic_prefix.expect("Anthropic request supplies prefix digest"),
                )),
                _ => Decoder::Chat(ChatState::new(self.wire)),
            };
            let wire = self.wire;
            let context_window_tokens = self.context_window_tokens;
            let output = OutputContract::from(request);
            let stream: ModelStream = Box::pin(try_stream! {
                let mut bytes = response.bytes_stream();
                let mut frame = Vec::new();
                let mut frame_ended_with_cr = false;
                let mut budget = StreamBudget::default();
                while let Some(next) = tokio::time::timeout(PROVIDER_IDLE_TIMEOUT, bytes.next())
                    .await
                    .map_err(|_| error(ProviderErrorKind::Timeout, "provider stream idle timeout"))? {
                    let chunk = next.map_err(|_| transport("provider stream transport failed"))?;
                    for byte in chunk {
                        budget.byte()?;
                        // A blank CR line already dispatched the frame. Its
                        // optional LF is not part of the next frame, even
                        // when the transport delivers it in another chunk.
                        if std::mem::take(&mut frame_ended_with_cr) && byte == b'\n' { continue; }
                        if frame.len() == wire.frame_limit() { Err(invalid("provider SSE frame exceeded byte limit"))?; }
                        frame.push(byte);
                        // SSE ignores exactly one initial UTF-8 BOM. The absolute
                        // byte count recognizes it even across transport chunks.
                        if budget.wire_bytes == 3 && frame.as_slice() == b"\xef\xbb\xbf" {
                            frame.clear();
                            continue;
                        }
                        if !has_sse_event_boundary(&frame) { continue; }
                        frame_ended_with_cr = byte == b'\r';
                        let events = decode_stream_frame(&frame, &mut decoder, &output, wire, &mut budget)
                            .map_err(|failure| details.stream_failure(failure))?;
                        frame.clear();
                        let failure = decoder.take_error();
                        for event in events {
                            let event = details.event(normalize_capacity(event, wire, context_window_tokens));
                            let terminal = matches!(event, ModelStreamEvent::Completed(_));
                            yield event;
                            if terminal { return; }
                        }
                        if let Some(failure) = failure { Err(details.stream_failure(failure))?; }
                    }
                }
                // For provider compatibility, accept a final frame without a
                // trailing blank line. Some Chat Completions servers also close after finish_reason rather
                // than sending a separate [DONE] sentinel.
                if !frame.is_empty() {
                    let events = decode_stream_frame(&frame, &mut decoder, &output, wire, &mut budget)
                        .map_err(|failure| details.stream_failure(failure))?;
                    let failure = decoder.take_error();
                    for event in events {
                        let event = details.event(normalize_capacity(event, wire, context_window_tokens));
                        let terminal = matches!(event, ModelStreamEvent::Completed(_));
                        yield event;
                        if terminal { return; }
                    }
                    if let Some(failure) = failure { Err(details.stream_failure(failure))?; }
                }
                if wire.is_chat() {
                    let response = decoder.complete(&output).map_err(|failure| details.stream_failure(failure))?;
                    yield details.event(normalize_capacity(ModelStreamEvent::Completed(response), wire, context_window_tokens));
                    return;
                }
                Err(transport("provider stream ended before completion"))?;
            });
            Ok(stream)
        })
    }
}

#[derive(Clone, Copy)]
struct ResponseDetails {
    disclose: bool,
}

impl ResponseDetails {
    fn stream_failure(self, mut failure: ProviderError) -> ProviderError {
        if !self.disclose {
            failure.message = "provider stream failed; gateway error details withheld".into();
        }
        failure
    }

    fn event(self, mut event: ModelStreamEvent) -> ModelStreamEvent {
        if !self.disclose
            && let ModelStreamEvent::Completed(response) = &mut event
            && let ResponseTermination::Incomplete(IncompleteReason::Other(reason)) =
                &mut response.termination
        {
            *reason = "gateway incomplete-response details withheld".into();
        }
        event
    }
}

async fn read_http_diagnostic(
    response: &mut reqwest::Response,
) -> (Option<Value>, Option<ProviderError>) {
    // Diagnostics are optional and cannot hold a known failure open by
    // trickling bytes beneath the size cap.
    let deadline = tokio::time::Instant::now() + ERROR_BODY_TIMEOUT;
    let mut body = Vec::new();
    while body.len() < MAX_ERROR_BODY {
        match tokio::time::timeout_at(deadline, response.chunk()).await {
            Ok(Ok(Some(chunk))) => append_error_prefix(&mut body, &chunk),
            Ok(Ok(None)) => break,
            Ok(Err(_)) => {
                return (
                    None,
                    Some(transport("provider error response body could not be read")),
                );
            }
            Err(_) => {
                return (
                    None,
                    Some(error(
                        ProviderErrorKind::Timeout,
                        "provider error response body timed out",
                    )),
                );
            }
        }
    }
    (serde_json::from_slice(&body).ok(), None)
}

fn normalize_capacity(
    mut event: ModelStreamEvent,
    wire: HttpWire,
    context_window_tokens: Option<u32>,
) -> ModelStreamEvent {
    if let ModelStreamEvent::Completed(response) = &mut event {
        // MiMo reports a full context as a zero-output length stop. Interpret
        // that wire behavior here, independent of the caller's provider alias.
        if wire == HttpWire::MiMoChat
            && response.termination
                == ResponseTermination::Incomplete(IncompleteReason::MaxOutputTokens)
            && response.usage.output_tokens == Some(0)
            && response.usage.input_tokens.is_some_and(|input| {
                context_window_tokens
                    .is_some_and(|window| u128::from(input) * 100 >= u128::from(window) * 99)
            })
        {
            response.termination = ResponseTermination::Incomplete(IncompleteReason::ContextLength);
        }
    }
    event
}

fn is_json_media_type(mime: &str) -> bool {
    let Some((kind, subtype)) = mime.split_once('/') else {
        return false;
    };
    kind.eq_ignore_ascii_case("application")
        && (subtype.eq_ignore_ascii_case("json")
            || subtype.rsplit_once('+').is_some_and(|(prefix, suffix)| {
                !prefix.is_empty() && suffix.eq_ignore_ascii_case("json")
            }))
}

fn append_error_prefix(body: &mut Vec<u8>, chunk: &[u8]) {
    let retained = chunk.len().min(MAX_ERROR_BODY - body.len());
    body.extend_from_slice(&chunk[..retained]);
}

fn parse_retry_after(headers: &HeaderMap) -> Option<u64> {
    if let Some(value) = headers
        .get("retry-after-ms")
        .and_then(|value| value.to_str().ok())
        && let Some(ms) = retry_delay_digits(value.trim())
    {
        return Some(ms);
    }
    let value = headers.get("retry-after")?.to_str().ok()?.trim();
    if let Some(seconds) = retry_delay_digits(value) {
        return Some(seconds.saturating_mul(1000));
    }
    let instant = httpdate::parse_http_date(value).ok()?;
    Some(
        instant
            .duration_since(std::time::SystemTime::now())
            .unwrap_or_default()
            .as_millis()
            .try_into()
            .unwrap_or(u64::MAX),
    )
}

// Preserve a syntactically valid delay even when it exceeds our integer range.
// The retry owner declines long waits; losing the header would retry earlier.
fn retry_delay_digits(value: &str) -> Option<u64> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some(value.parse().unwrap_or(u64::MAX))
}

fn error(kind: ProviderErrorKind, message: &str) -> ProviderError {
    ProviderError {
        kind,
        message: message.into(),
        retry_after_ms: None,
    }
}
fn invalid(message: &str) -> ProviderError {
    error(ProviderErrorKind::InvalidRequest, message)
}
fn unsupported(message: &str) -> ProviderError {
    error(ProviderErrorKind::Unsupported, message)
}
fn transport(message: &str) -> ProviderError {
    error(ProviderErrorKind::Transport, message)
}

struct SseFrame {
    event: Option<String>,
    data: String,
}
fn decode_stream_frame(
    frame: &[u8],
    decoder: &mut Decoder,
    output: &OutputContract,
    wire: HttpWire,
    budget: &mut StreamBudget,
) -> Result<Vec<ModelStreamEvent>, ProviderError> {
    let before = decoder.retained_bytes();
    let events = decode_frame(frame, decoder, output, wire)?;
    let progress = decoder.retained_bytes() > before
        || events
            .iter()
            .any(|event| matches!(event, ModelStreamEvent::Completed(_)));
    budget.frame(frame.len(), progress)?;
    Ok(events)
}

fn decode_frame(
    frame: &[u8],
    decoder: &mut Decoder,
    output: &OutputContract,
    wire: HttpWire,
) -> Result<Vec<ModelStreamEvent>, ProviderError> {
    let Some(parsed) = parse_frame(frame)? else {
        return Ok(Vec::new());
    };
    if wire.is_chat() && parsed.data == "[DONE]" {
        return Ok(vec![ModelStreamEvent::Completed(decoder.complete(output)?)]);
    }
    let value: Value = serde_json::from_str(&parsed.data)
        .map_err(|_| invalid("provider sent invalid SSE JSON"))?;
    if wire == HttpWire::AnthropicMessages && parsed.event.as_deref() != value["type"].as_str() {
        return Err(invalid("Anthropic SSE event and data type disagree"));
    }
    if wire == HttpWire::OpenAiResponses
        && parsed
            .event
            .as_deref()
            .is_some_and(|event| Some(event) != value["type"].as_str())
    {
        return Err(invalid("Responses SSE event and data type disagree"));
    }
    decoder.accept(&value, output)
}
fn parse_frame(bytes: &[u8]) -> Result<Option<SseFrame>, ProviderError> {
    let text = std::str::from_utf8(bytes).map_err(|_| invalid("provider sent non-UTF-8 SSE"))?;
    let mut event = None;
    let mut data = String::new();
    let mut has_data = false;
    for line in text.split(['\r', '\n']) {
        if line.is_empty() || line.starts_with(':') {
            continue;
        }
        let (field, value) = line.split_once(':').unwrap_or((line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "event" => {
                if event.replace(value.to_owned()).is_some() {
                    return Err(invalid("duplicate SSE event field"));
                }
            }
            "data" => {
                if has_data {
                    data.push('\n');
                }
                data.push_str(value);
                has_data = true;
            }
            "id" | "retry" => {}
            _ => {} // SSE permits extension fields.
        }
    }
    if !has_data {
        return Ok(None);
    }
    Ok(Some(SseFrame { event, data }))
}

fn has_sse_event_boundary(frame: &[u8]) -> bool {
    fn last_line_break_start(bytes: &[u8]) -> Option<usize> {
        match bytes.last()? {
            b'\n' if bytes.get(bytes.len().saturating_sub(2)) == Some(&b'\r') => {
                Some(bytes.len() - 2)
            }
            b'\n' | b'\r' => Some(bytes.len() - 1),
            _ => None,
        }
    }
    last_line_break_start(frame)
        .is_some_and(|last_start| last_line_break_start(&frame[..last_start]).is_some())
}

fn validate_request(request: &ModelRequest) -> Result<(), ProviderError> {
    if request.route.effective.model.is_empty() || request.messages.is_empty() {
        return Err(invalid("model and conversation must be nonempty"));
    }
    if request.tools.is_empty()
        && matches!(
            request.controls.tool_choice,
            ToolChoice::Required | ToolChoice::Named(_)
        )
    {
        return Err(invalid("required tool choice has no tools"));
    }
    validate_tool_specs(&request.tools)?;
    if let ToolChoice::Named(name) = &request.controls.tool_choice
        && !request.tools.iter().any(|tool| &tool.name == name)
    {
        return Err(invalid("named tool is not in the loadout"));
    }
    if let Some(timeline) = &request.context_timeline {
        validate_tool_specs(&timeline.initial.tools)?;
        let mut previous_boundary = 0usize;
        for change in &timeline.changes {
            if change.after_message == 0
                || change.after_message > request.messages.len()
                || change.after_message < previous_boundary
            {
                return Err(invalid("invalid model context timeline boundary"));
            }
            previous_boundary = change.after_message;
            validate_tool_specs(&change.context.tools)?;
        }
        let effective = timeline
            .changes
            .last()
            .map_or(&timeline.initial, |change| &change.context);
        if effective.instructions != request.instructions || effective.tools != request.tools {
            return Err(invalid(
                "model context timeline does not match effective request context",
            ));
        }
    }
    Ok(())
}

fn validate_tool_specs(tools: &[ToolSpec]) -> Result<(), ProviderError> {
    let mut names = BTreeSet::new();
    for tool in tools {
        if !valid_identifier(&tool.name)
            || !names.insert(&tool.name)
            || tool.input_schema.get("type").and_then(Value::as_str) != Some("object")
        {
            return Err(invalid("invalid or duplicate tool specification"));
        }
    }
    Ok(())
}

fn valid_identifier(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

// An open response needs only attribution and the tool-choice constraint.
struct OutputContract {
    model: ion_ai::ModelRef,
    controls: ion_ai::GenerationControls,
}

impl From<&ModelRequest> for OutputContract {
    fn from(request: &ModelRequest) -> Self {
        Self {
            model: request.route.effective.clone(),
            controls: request.controls.clone(),
        }
    }
}

fn validate_output(output: &OutputContract, response: &ModelResponse) -> Result<(), ProviderError> {
    let names = response
        .message
        .content
        .iter()
        .filter_map(|item| match item {
            Content::ToolCall(call) => Some(call.name.as_str()),
            _ => None,
        });
    if !output.controls.permits_tool_calls(names) {
        return Err(invalid(
            "provider violated requested tool choice or parallel limit",
        ));
    }
    // A model can invent a tool name. Keep the call in the transcript and let
    // the host return a tool-not-found result so the next model step can fix it.
    Ok(())
}

fn parse_tool_arguments(raw: String) -> (Value, Option<String>) {
    match serde_json::from_str::<Value>(&raw) {
        Ok(arguments) if arguments.is_object() => (arguments, None),
        _ => (json!({}), Some(raw)),
    }
}

enum Decoder {
    Chat(ChatState),
    Anthropic(AnthropicState),
    Responses(ResponsesState),
    Gemini(GeminiState),
}
impl Decoder {
    fn take_error(&mut self) -> Option<ProviderError> {
        match self {
            Self::Responses(state) => state.pending_error.take(),
            Self::Gemini(state) => state.pending_error.take(),
            _ => None,
        }
    }

    fn retained_bytes(&self) -> usize {
        match self {
            Self::Chat(state) => state.budget.used,
            Self::Anthropic(state) => state.budget.used,
            Self::Responses(state) => state.budget.used,
            Self::Gemini(state) => state.budget.used,
        }
    }

    fn accept(
        &mut self,
        value: &Value,
        output: &OutputContract,
    ) -> Result<Vec<ModelStreamEvent>, ProviderError> {
        match self {
            Self::Chat(state) => state.accept(value),
            Self::Anthropic(state) => state.accept(value, output),
            Self::Responses(state) => state.accept(value, output),
            Self::Gemini(state) => state.accept(value, output),
        }
    }
    fn complete(&mut self, output: &OutputContract) -> Result<ModelResponse, ProviderError> {
        match self {
            Self::Chat(state) => std::mem::take(state).complete(output),
            Self::Anthropic(_) => Err(invalid("[DONE] is not an Anthropic completion")),
            Self::Responses(_) => Err(invalid("Responses requires a terminal response event")),
            Self::Gemini(_) => Err(invalid("Gemini requires a terminal candidate")),
        }
    }
}

fn valid_openrouter_detail(detail: &Value) -> bool {
    let Some(fields) = detail.as_object() else {
        return false;
    };
    if fields
        .get("id")
        .is_some_and(|value| !value.is_null() && !value.is_string())
        || fields.get("format").is_some_and(|value| !value.is_string())
        || fields.get("index").is_some_and(|value| !value.is_number())
        || fields
            .get("signature")
            .is_some_and(|value| !value.is_null() && !value.is_string())
    {
        return false;
    }
    match fields.get("type").and_then(Value::as_str) {
        Some("reasoning.text") => {
            match fields.get("text") {
                Some(text) => text.is_string(),
                // Gemini can stream a signature without a text fragment.
                None => fields
                    .get("signature")
                    .and_then(Value::as_str)
                    .is_some_and(|signature| !signature.is_empty()),
            }
        }
        Some("reasoning.summary") => fields.get("summary").is_some_and(Value::is_string),
        Some("reasoning.encrypted") => fields.get("data").is_some_and(Value::is_string),
        _ => false,
    }
}

fn valid_openrouter_details(value: &Value) -> bool {
    value
        .as_array()
        .is_some_and(|details| !details.is_empty() && details.iter().all(valid_openrouter_detail))
}

#[cfg(test)]
mod tests;
