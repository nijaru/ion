//! Capacity estimates from a committed exchange plus newly appended messages.
//!
//! Retained JSON is not the provider wire: it can duplicate visible content in
//! opaque replay and omit adapter-specific context encoding. Do not scale usage
//! by that representation. Instead retain the last known input + assistant output
//! baseline and estimate only messages appended after that assistant, as Pi does.
//! Byte limits and the replay-free fallback remain independent.
use std::{
    io::{self, Write},
    sync::{Arc, Weak},
};

#[cfg(test)]
use ion_ai::Content;
use ion_ai::{
    GenerationControls, Message, ModelRef, ModelRequest, ModelRoute, ModelService,
    PromptCacheIntent, Reasoning, ToolSpec, Usage,
};
use serde::Serialize;
use sha2::{Digest, Sha256};

#[cfg(test)]
use crate::prompt_size::NeutralMessages;
use crate::{json_size::encoded_len, prompt_size::MessageBytes};

const IMAGE_INPUT_ALLOWANCE_TOKENS: u64 = 16_384;

/// Borrowed non-message fields of one candidate request for capacity measurement.
#[derive(Clone, Copy)]
pub(crate) struct RequestHead<'a> {
    pub route: &'a ModelRoute,
    pub provider_session_id: Option<&'a str>,
    pub instructions: Option<&'a str>,
    pub tools: &'a [ToolSpec],
    pub prompt_cache: PromptCacheIntent,
    pub controls: &'a GenerationControls,
}

impl<'a> RequestHead<'a> {
    pub(crate) fn from_request(request: &'a ModelRequest) -> Self {
        Self {
            route: &request.route,
            provider_session_id: request.provider_session_id.as_deref(),
            instructions: request.instructions.as_deref(),
            tools: &request.tools,
            prompt_cache: request.prompt_cache,
            controls: &request.controls,
        }
    }
}

/// Byte-bound surrogate and input-token estimates for one frozen request.
#[derive(Clone)]
pub(crate) struct RequestMeasurement {
    retained_bytes: usize,
    fallback_input_tokens: u64,
    fixed_input_tokens: u64,
    message_count: usize,
    image_identity: Option<[u8; 32]>,
    trailing_input_tokens: Option<u64>,
}

impl RequestMeasurement {
    pub(crate) fn measure(
        request: &ModelRequest,
        calibration: Option<&RequestCalibration>,
        context_overhead: usize,
    ) -> Result<Self, serde_json::Error> {
        let messages = request
            .messages
            .iter()
            .map(MessageBytes::measure)
            .collect::<Result<Vec<_>, _>>()?;
        Self::from_parts(
            RequestHead::from_request(request),
            &messages,
            calibration,
            context_overhead,
        )
    }

    pub(crate) fn from_parts(
        head: RequestHead<'_>,
        messages: &[MessageBytes],
        calibration: Option<&RequestCalibration>,
        context_overhead: usize,
    ) -> Result<Self, serde_json::Error> {
        let fixed_bytes = encoded_len(&LatestRequest::from_head(head, &[] as &[Message]))?;
        let retained_bytes =
            fixed_bytes.saturating_add(array_payload_bytes(messages, MessageBytes::retained));
        let neutral_bytes =
            fixed_bytes.saturating_add(array_payload_bytes(messages, |bytes| bytes.neutral));
        let fixed_input_tokens = bytes_to_tokens(fixed_bytes);
        let images = measure_images_from_bytes(messages);
        let fallback_input_tokens = bytes_to_tokens(
            neutral_bytes
                .saturating_sub(images.encoded_bytes)
                .saturating_add(context_overhead),
        )
        .saturating_add(images.count.saturating_mul(IMAGE_INPUT_ALLOWANCE_TOKENS));
        let trailing_input_tokens = calibration
            .filter(|sample| sample.image_identity == images.identity)
            .and_then(|sample| messages.get(sample.after_message..))
            // Known usage already includes the baseline's replay. New opaque
            // suffix items can't be priced by their neutral text alone.
            .filter(|trailing| trailing.iter().all(|message| message.replay.is_none()))
            .map(|trailing| {
                if trailing.is_empty() {
                    0
                } else {
                    let bytes = array_payload_bytes(trailing, |bytes| bytes.neutral);
                    bytes_to_tokens(bytes.saturating_add(b"[]".len()))
                }
            });
        Ok(Self {
            retained_bytes: retained_bytes.saturating_add(context_overhead),
            fallback_input_tokens,
            fixed_input_tokens,
            message_count: messages.len(),
            image_identity: images.identity,
            trailing_input_tokens,
        })
    }

    pub(crate) fn retained_bytes(&self) -> usize {
        self.retained_bytes
    }

    pub(crate) fn fallback_input_tokens(&self) -> u64 {
        self.fallback_input_tokens
    }

    pub(crate) fn fixed_input_tokens(&self) -> u64 {
        self.fixed_input_tokens
    }
}

// The surrounding request was already measured with an empty array. Add
// only serialized items and their separators, never the brackets again.
fn array_payload_bytes(messages: &[MessageBytes], length: impl Fn(MessageBytes) -> usize) -> usize {
    messages
        .iter()
        .copied()
        .map(length)
        .fold(messages.len().saturating_sub(1), usize::saturating_add)
}

/// Runtime compatibility, not credentials or durable execution authority.
#[derive(Clone)]
pub(crate) struct RequestScope {
    service: Weak<dyn ModelService>,
    model: ModelRef,
    context: [u8; 32],
}

impl RequestScope {
    #[cfg(test)]
    pub(crate) fn new(
        service: &Arc<dyn ModelService>,
        request: &ModelRequest,
    ) -> Result<Self, serde_json::Error> {
        Self::from_head(service, RequestHead::from_request(request))
    }

    pub(crate) fn from_head(
        service: &Arc<dyn ModelService>,
        head: RequestHead<'_>,
    ) -> Result<Self, serde_json::Error> {
        #[derive(Serialize)]
        struct Context<'a> {
            instructions: Option<&'a str>,
            tools: &'a [ToolSpec],
            reasoning: Reasoning,
        }
        struct Sha256Writer(Sha256);
        impl Write for Sha256Writer {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.update(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut writer = Sha256Writer(Sha256::new());
        serde_json::to_writer(
            &mut writer,
            &Context {
                instructions: head.instructions,
                tools: head.tools,
                reasoning: head.controls.reasoning,
            },
        )?;
        Ok(Self {
            service: Arc::downgrade(service),
            model: head.route.effective.clone(),
            context: writer.0.finalize().into(),
        })
    }

    pub(crate) fn with_model(mut self, model: ModelRef) -> Self {
        self.model = model;
        self
    }

    fn matches(&self, current: &Self) -> bool {
        self.model == current.model
            && self.context == current.context
            // The current request already owns its live service. Compare weak
            // identities without creating a last strong reference whose Drop
            // could run application code while Session's Store is locked.
            && Weak::ptr_eq(&self.service, &current.service)
    }
}

/// A known context boundary immediately after one committed assistant message.
/// The prefix already observed by the model remains stable within a compatible
/// epoch; compaction, replay rebasing and configuration changes invalidate this
/// process-local boundary.
#[derive(Clone)]
pub(crate) struct RequestCalibration {
    scope: RequestScope,
    after_message: usize,
    context_tokens: u64,
    image_identity: Option<[u8; 32]>,
}

impl RequestCalibration {
    pub(crate) fn new(
        measurement: &RequestMeasurement,
        scope: RequestScope,
        usage: Usage,
    ) -> Option<Self> {
        let input = usage.input_tokens.filter(|tokens| *tokens != 0)?;
        let output = usage.output_tokens?;
        Some(Self {
            scope,
            after_message: measurement.message_count.checked_add(1)?,
            // Ion input already includes cache buckets. Output is added exactly
            // once for the baseline assistant, which trailing estimation skips.
            context_tokens: input.saturating_add(output),
            image_identity: measurement.image_identity,
        })
    }

    pub(crate) fn matches_scope(&self, scope: &RequestScope) -> bool {
        self.scope.matches(scope)
    }

    pub(crate) fn applies(&self, current: &RequestMeasurement, scope: &RequestScope) -> bool {
        self.matches_scope(scope)
            && self.image_identity == current.image_identity
            && current.trailing_input_tokens.is_some()
    }

    pub(crate) fn estimate(&self, current: &RequestMeasurement) -> u64 {
        current.trailing_input_tokens.map_or_else(
            || current.fallback_input_tokens(),
            |trailing| self.context_tokens.saturating_add(trailing),
        )
    }
}

#[derive(Serialize)]
struct LatestRequest<'a, M> {
    route: &'a ModelRoute,
    provider_session_id: Option<&'a str>,
    instructions: Option<&'a str>,
    messages: M,
    tools: &'a [ToolSpec],
    context_timeline: Option<()>,
    prompt_cache: PromptCacheIntent,
    controls: &'a GenerationControls,
}

impl<'a, M> LatestRequest<'a, M> {
    fn from_head(head: RequestHead<'a>, messages: M) -> Self {
        Self {
            route: head.route,
            provider_session_id: head.provider_session_id,
            instructions: head.instructions,
            messages,
            tools: head.tools,
            context_timeline: None,
            prompt_cache: head.prompt_cache,
            controls: head.controls,
        }
    }

    #[cfg(test)]
    fn new(request: &'a ModelRequest, messages: M) -> Self {
        Self::from_head(RequestHead::from_request(request), messages)
    }
}

struct ImageMeasurement {
    encoded_bytes: usize,
    count: u64,
    identity: Option<[u8; 32]>,
}

fn measure_images_from_bytes(messages: &[MessageBytes]) -> ImageMeasurement {
    let mut encoded_bytes = 0usize;
    let mut count = 0u64;
    let mut identity: Option<Sha256> = None;
    for message in messages {
        if let Some(digest) = message.images.digest {
            identity.get_or_insert_with(Sha256::new).update(digest);
            encoded_bytes = encoded_bytes.saturating_add(message.images.encoded_bytes);
            count = count.saturating_add(message.images.count);
        }
    }
    ImageMeasurement {
        encoded_bytes,
        count,
        identity: identity.map(|hasher| hasher.finalize().into()),
    }
}

#[cfg(test)]
fn measure_images(messages: &[Message]) -> ImageMeasurement {
    let bytes = messages
        .iter()
        .map(|message| MessageBytes {
            neutral: 0,
            replay: None,
            images: crate::prompt_size::MessageImages::measure(message),
        })
        .collect::<Vec<_>>();
    measure_images_from_bytes(&bytes)
}

pub(crate) fn bytes_to_tokens(bytes: usize) -> u64 {
    u64::try_from(bytes).unwrap_or(u64::MAX).div_ceil(3)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn service() -> Arc<dyn ModelService> {
        struct Service;
        impl ModelService for Service {
            fn stream<'a>(
                &'a self,
                _request: &'a ModelRequest,
            ) -> ion_ai::BoxFuture<'a, Result<ion_ai::ModelStream, ion_ai::ProviderError>>
            {
                Box::pin(async { unreachable!("measurement-only test service") })
            }
        }
        Arc::new(Service)
    }

    fn request() -> ModelRequest {
        ModelRequest {
            route: ModelRoute::direct(
                ModelRef {
                    provider: "fixture".into(),
                    model: "fixture".into(),
                },
                ion_ai::ModelRouteReason::UserRequest,
            ),
            provider_session_id: None,
            instructions: Some("instructions".into()),
            messages: Vec::new(),
            tools: Vec::new(),
            context_timeline: None,
            prompt_cache: PromptCacheIntent::Default,
            controls: GenerationControls {
                max_output_tokens: 100,
                temperature: None,
                top_p: None,
                reasoning: Reasoning::ProviderDefault,
                tool_choice: ion_ai::ToolChoice::Auto,
                parallel_tool_calls: true,
            },
        }
    }

    #[test]
    fn summed_message_bytes_match_serialization_with_controls_unicode_and_replay() {
        let mut request = request();
        request.instructions = Some("quoted \"prefix\" 🦀\n\u{0000}".into());
        request.tools.push(ToolSpec {
            name: "probe".into(),
            description: "Use a literal path".into(),
            input_schema: serde_json::json!({"type":"object", "default":{"field":"\\\n🦀"}}),
        });
        let cases = [
            Message::user_input("first\\line\n💬".into(), []),
            Message {
                role: ion_ai::Role::Assistant,
                content: vec![Content::Text("café".into())],
                provider_replay: Some(
                    ion_ai::ProviderReplay::new(
                        "fixture",
                        "opaque",
                        serde_json::json!({"nested":["\u{0000}",false,12.5]}),
                    )
                    .with_prefix_binding(true),
                ),
            },
            Message::user_input("last".into(), []),
        ];
        for end in 0..=cases.len() {
            request.messages = cases[..end].to_vec();
            let overhead = 71;
            let measurement = RequestMeasurement::measure(&request, None, overhead).unwrap();
            let retained = encoded_len(&LatestRequest::new(&request, &request.messages)).unwrap();
            let neutral = encoded_len(&LatestRequest::new(
                &request,
                NeutralMessages(&request.messages),
            ))
            .unwrap();
            assert_eq!(measurement.retained_bytes(), retained + overhead);
            assert_eq!(
                measurement.fallback_input_tokens(),
                bytes_to_tokens(neutral + overhead)
            );
        }
    }

    #[test]
    fn context_baseline_counts_output_once_and_cache_as_input_subsets() {
        let service = service();
        let request = request();
        let scope = RequestScope::new(&service, &request).unwrap();
        let mut measurement = RequestMeasurement::measure(&request, None, 0).unwrap();
        let sample = RequestCalibration::new(
            &measurement,
            scope.clone(),
            Usage::known_with_cache(100, 20, 80, 10),
        )
        .unwrap();
        measurement.trailing_input_tokens = Some(7);
        assert_eq!(sample.estimate(&measurement), 127);

        let extreme =
            RequestCalibration::new(&measurement, scope, Usage::known(u64::MAX, u64::MAX)).unwrap();
        measurement.trailing_input_tokens = Some(u64::MAX);
        assert_eq!(extreme.estimate(&measurement), u64::MAX);
    }

    #[test]
    fn historical_encoding_counts_for_cold_and_byte_limits_not_twice_in_known_usage() {
        let service = service();
        let mut request = request();
        let scope = RequestScope::new(&service, &request).unwrap();
        let base = RequestMeasurement::measure(&request, None, 0).unwrap();
        let overhead = 30_000;
        let initial = RequestMeasurement::measure(&request, None, overhead).unwrap();
        assert_eq!(initial.retained_bytes(), base.retained_bytes() + overhead);
        assert_eq!(
            initial.fallback_input_tokens(),
            base.fallback_input_tokens() + 10_000
        );
        assert_eq!(initial.fixed_input_tokens(), base.fixed_input_tokens());
        let sample =
            RequestCalibration::new(&initial, scope.clone(), Usage::known(11_000, 20)).unwrap();
        request.messages = vec![
            Message {
                role: ion_ai::Role::Assistant,
                content: vec![Content::Text("known".into())],
                provider_replay: None,
            },
            Message::user_input("new input".into(), []),
        ];
        let current = RequestMeasurement::measure(&request, Some(&sample), overhead).unwrap();
        let trailing =
            bytes_to_tokens(encoded_len(&NeutralMessages(&request.messages[1..])).unwrap());
        assert!(sample.applies(&current, &scope));
        assert_eq!(sample.estimate(&current), 11_020 + trailing);
        let limits = crate::AgentLimits {
            max_request_bytes: 20_000,
            ..crate::AgentLimits::default()
        };
        assert_eq!(
            limits.output_budget(current.retained_bytes(), sample.estimate(&current), 100),
            None
        );
        let saturated = RequestMeasurement::measure(&request, None, usize::MAX).unwrap();
        assert_eq!(saturated.retained_bytes(), usize::MAX);
    }

    #[test]
    fn incomplete_usage_does_not_create_a_context_baseline() {
        let service = service();
        let request = request();
        let scope = RequestScope::new(&service, &request).unwrap();
        let measurement = RequestMeasurement::measure(&request, None, 0).unwrap();
        for usage in [
            Usage::unknown(),
            Usage {
                output_tokens: None,
                ..Usage::known(100, 0)
            },
            Usage::known(0, 100),
        ] {
            assert!(RequestCalibration::new(&measurement, scope.clone(), usage).is_none());
        }
        assert!(RequestCalibration::new(&measurement, scope, Usage::known(100, 0)).is_some());
    }

    #[test]
    fn context_representation_changes_break_the_sample_scope() {
        let service = service();
        let base_request = request();
        let base_scope = RequestScope::new(&service, &base_request).unwrap();
        assert!(base_scope.matches(&base_scope));
        let mut changed = base_request.clone();
        changed.instructions = Some("different instructions".into());
        assert!(!base_scope.matches(&RequestScope::new(&service, &changed).unwrap()));
        changed = base_request.clone();
        changed.tools.push(ToolSpec {
            name: "different".into(),
            description: "different declaration".into(),
            input_schema: serde_json::json!({"type":"object"}),
        });
        assert!(!base_scope.matches(&RequestScope::new(&service, &changed).unwrap()));
        changed = base_request;
        changed.controls.reasoning = Reasoning::High;
        assert!(!base_scope.matches(&RequestScope::new(&service, &changed).unwrap()));
    }

    #[test]
    fn unmeasured_opaque_suffix_cannot_reuse_an_older_baseline() {
        let service = service();
        let mut request = request();
        let scope = RequestScope::new(&service, &request).unwrap();
        let measurement = RequestMeasurement::measure(&request, None, 0).unwrap();
        let sample =
            RequestCalibration::new(&measurement, scope.clone(), Usage::known(100, 20)).unwrap();
        request.messages = vec![
            Message {
                role: ion_ai::Role::Assistant,
                content: vec![Content::Text("known".into())],
                provider_replay: None,
            },
            Message {
                role: ion_ai::Role::Assistant,
                content: vec![Content::Text("unknown".into())],
                provider_replay: Some(ion_ai::ProviderReplay::new(
                    "fixture",
                    "opaque",
                    serde_json::json!({"hidden":"unmeasured"}),
                )),
            },
        ];
        let current = RequestMeasurement::measure(&request, Some(&sample), 0).unwrap();
        assert!(!sample.applies(&current, &scope));
        assert_eq!(sample.estimate(&current), current.fallback_input_tokens());
    }

    #[test]
    fn known_replay_is_covered_by_usage_not_retained_json_growth() {
        let service = service();
        let mut request = request();
        let scope = RequestScope::new(&service, &request).unwrap();
        let prior = RequestMeasurement::measure(&request, None, 0).unwrap();
        let sample = RequestCalibration::new(&prior, scope.clone(), Usage::known(100, 20)).unwrap();
        request.messages = vec![
            Message {
                role: ion_ai::Role::Assistant,
                content: vec![Content::Text("known".into())],
                provider_replay: Some(ion_ai::ProviderReplay::new(
                    "fixture",
                    "opaque",
                    serde_json::json!({"duplicate":"known","signature":"s".repeat(20_000)}),
                )),
            },
            Message {
                role: ion_ai::Role::User,
                content: vec![Content::Text("new input".into())],
                provider_replay: None,
            },
        ];
        let expected_tail =
            bytes_to_tokens(encoded_len(&NeutralMessages(&request.messages[1..])).unwrap());
        let current = RequestMeasurement::measure(&request, Some(&sample), 0).unwrap();
        assert!(sample.applies(&current, &scope));
        assert_eq!(sample.estimate(&current), 120 + expected_tail);
    }

    #[test]
    fn image_identity_distinguishes_user_and_tool_result_images() {
        let image = ion_ai::ImageContent::from_bytes(&[
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1,
            8, 6, 0, 0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 248, 207,
            192, 240, 31, 0, 5, 0, 1, 255, 137, 153, 61, 29, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66,
            96, 130,
        ])
        .unwrap();
        let user = measure_images(&[ion_ai::Message {
            role: ion_ai::Role::User,
            content: vec![Content::Image(image.clone())],
            provider_replay: None,
        }]);
        let tool = measure_images(&[ion_ai::Message {
            role: ion_ai::Role::Tool,
            content: vec![Content::ToolResult(ion_ai::ToolResult {
                call_id: "image".into(),
                name: "read".into(),
                result: serde_json::json!({}),
                images: vec![image],
                is_error: false,
            })],
            provider_replay: None,
        }]);
        assert_eq!(user.count, 1);
        assert_eq!(tool.count, 1);
        assert_ne!(user.identity, tool.identity);
    }
}
