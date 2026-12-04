//! Observed tool output and its separate, durable model-context projection.
use std::borrow::Cow;

use ion_ai::{Content, Message, Role, ToolResult};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{AgentLimits, json_size::encoded_len, request::calibration::bytes_to_tokens};

const RESULT_RETRIEVAL: &str = "The original observation is saved. If available, use history action read with this entry and a small limit. Do not rerun a tool just to recover its output.";
const ARTIFACT_RETRIEVAL: &str = "Retained Session bytes. Use history action artifact with this result entry and zero-based artifact index; Code Mode children use inspectSaved kind artifact. Offsets and next_offset are raw bytes; data_bytes is this page's original raw byte count, not JS string or encoded length; page encoding is utf8 for readable text or base64 for other bytes. Consume the final page's data before treating null next_offset as EOF; follow nonnull next_offset.";

#[derive(Serialize)]
struct ArtifactModelOutput<'a> {
    entry: u64,
    output: &'a Value,
    artifacts: &'a [crate::ArtifactRef],
    retrieval: &'static str,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ToolOutput {
    pub value: Value,
    pub images: Vec<ion_ai::ImageContent>,
    pub artifacts: Vec<crate::ArtifactRef>,
    pub is_error: bool,
}

/// Durable execution truth. Synthetic recovery/rejection notices are generated
/// for consumers, never persisted as if a host returned them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ToolOutcome {
    Observed {
        output: ToolOutput,
        projection: ToolResultProjection,
    },
    NotDispatched {
        reason: String,
    },
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSettlement {
    pub call_id: String,
    pub name: String,
    pub outcome: ToolOutcome,
}

/// The recorded disposition, independent of success and model delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolEffectState {
    Observed,
    NotDispatched,
    Unknown,
}

/// Read-only presentation of a direct or composed tool outcome. Only an
/// observed result borrows host output. Other output is a synthetic diagnostic,
/// not an observation. Only direct observations have a model projection.
#[non_exhaustive]
pub struct ToolResultView<'a> {
    pub state: ToolEffectState,
    pub output: Cow<'a, ToolOutput>,
    pub projection: Option<ToolResultProjection>,
}

impl<'a> ToolResultView<'a> {
    fn observed(output: &'a ToolOutput, projection: Option<ToolResultProjection>) -> Self {
        Self {
            state: ToolEffectState::Observed,
            output: Cow::Borrowed(output),
            projection,
        }
    }

    fn diagnostic(state: ToolEffectState, error: impl Into<String>) -> Self {
        Self {
            state,
            output: Cow::Owned(ToolOutput {
                artifacts: Vec::new(),
                value: serde_json::json!({"error": error.into()}),
                images: Vec::new(),
                is_error: true,
            }),
            projection: None,
        }
    }
}

impl ToolOutcome {
    pub fn evidence(&self) -> ToolResultView<'_> {
        match self {
            Self::Observed { output, projection } => {
                ToolResultView::observed(output, Some(projection.clone()))
            }
            Self::NotDispatched { reason } => ToolResultView::diagnostic(
                ToolEffectState::NotDispatched,
                format!("Tool call was not dispatched: {reason}"),
            ),
            Self::Unknown => ToolResultView::diagnostic(
                ToolEffectState::Unknown,
                "The tool result was not committed. Its external effect is unknown; inspect the working directory before retrying.",
            ),
        }
    }
}

impl crate::ChildOutcome {
    pub fn evidence(&self) -> ToolResultView<'_> {
        match self {
            Self::Observed { output } => ToolResultView::observed(output, None),
            Self::NotDispatched { reason } => ToolResultView::diagnostic(
                ToolEffectState::NotDispatched,
                format!("Child tool was not dispatched: {reason}"),
            ),
            Self::Unknown => ToolResultView::diagnostic(
                ToolEffectState::Unknown,
                "The child tool result was not committed. Its external effect is unknown; inspect the working directory before retrying.",
            ),
        }
    }
}

impl ToolSettlement {
    #[cfg(test)]
    pub(crate) fn observed(result: ToolResult, projection: ToolResultProjection) -> Self {
        Self {
            call_id: result.call_id,
            name: result.name,
            outcome: ToolOutcome::Observed {
                output: ToolOutput {
                    artifacts: Vec::new(),
                    value: result.result,
                    images: result.images,
                    is_error: result.is_error,
                },
                projection,
            },
        }
    }

    pub(crate) fn message(&self, entry: u64, display: bool) -> Message {
        let mut output = if let ToolOutcome::Observed { output, projection } = &self.outcome
            && !display
            && let Some(value) = projection.model_value(output, entry)
        {
            ToolOutput {
                artifacts: Vec::new(),
                value,
                images: Vec::new(),
                is_error: output.is_error,
            }
        } else {
            self.outcome.evidence().output.into_owned()
        };
        let images = std::mem::take(&mut output.images);
        let is_error = output.is_error;
        let result = ToolResult {
            call_id: self.call_id.clone(),
            name: self.name.clone(),
            result: output.into_model_value(entry),
            images,
            is_error,
        };
        Message {
            role: Role::Tool,
            content: vec![Content::ToolResult(result)],
            provider_replay: None,
        }
    }
}

/// A route limit changes model delivery, not the observed external outcome.
/// Persist the decision beside the raw result so reopen/compaction cannot
/// accidentally reintroduce withheld payloads into model context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolResultProjection {
    Observed,
    ImagesUnsupported,
    RequestLimitExceeded,
    ContextWindowExceeded,
    /// An earlier persisted model view. Do not regenerate it on reopen.
    Excerpt(Value),
    /// Text supplied and bounded by the executor, checked before settlement.
    Text(ToolModelText),
    /// Redact display-only fields while retaining the rest of the observation.
    WithoutFields(Vec<String>),
    /// A bounded structured page with continuation supplied by the executor.
    Page(serde_json::Map<String, Value>),
}

/// An executor's proposed model view of a separately observed result.
#[derive(Clone, Debug)]
pub enum ToolModelOutput {
    Text(ToolModelText),
    /// The named top-level fields belong in evidence, not model context.
    WithoutFields(&'static [&'static str]),
    /// Structured model page of a successful, text-only observation. The
    /// executor owns the cursor and preserves any metadata needed to continue.
    Page(serde_json::Map<String, Value>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolModelText {
    pub text: String,
    pub truncated: bool,
}

impl AgentLimits {
    /// Encoded byte budget for a bounded model-facing result from an executor.
    pub fn model_tool_output_budget(self) -> usize {
        // At the cold estimate of three bytes per token, this leaves two
        // thirds of a known window for instructions, history and the reply.
        // Executors can impose a smaller presentation cap.
        (self.max_request_bytes / 2).min(
            self.context_window_tokens
                .map_or(usize::MAX, |window| window as usize),
        )
    }
}

impl ToolOutput {
    pub fn success(value: Value) -> Self {
        Self {
            value,
            images: Vec::new(),
            artifacts: Vec::new(),
            is_error: false,
        }
    }

    /// A model-facing envelope derived from typed metadata. Opaque tool JSON
    /// is never scanned for artifact authority or overwritten by reserved keys.
    pub(crate) fn into_model_value(self, entry: u64) -> Value {
        if self.artifacts.is_empty() {
            self.value
        } else {
            serde_json::json!({"entry":entry,"output":self.value,"artifacts":self.artifacts,
                "retrieval":ARTIFACT_RETRIEVAL})
        }
    }

    pub(crate) fn model_projection(
        &self,
        limits: AgentLimits,
        model_output: Option<ToolModelOutput>,
    ) -> Result<ToolResultProjection, serde_json::Error> {
        if !limits.image_input && !self.images.is_empty() {
            return Ok(ToolResultProjection::ImagesUnsupported);
        }
        let fields = match model_output {
            Some(ToolModelOutput::Text(text))
                if self.images.is_empty()
                    && encoded_len(&text.text)? <= limits.model_tool_output_budget() =>
            {
                return Ok(ToolResultProjection::Text(text));
            }
            Some(ToolModelOutput::Page(page))
                if !self.is_error
                    && self.images.is_empty()
                    && self.artifacts.is_empty()
                    && encoded_len(&page)? <= limits.model_tool_output_budget() =>
            {
                return Ok(ToolResultProjection::Page(page));
            }
            Some(ToolModelOutput::WithoutFields(fields)) => Some(fields),
            _ => None,
        };
        let mut projection = ToolResultProjection::Observed;
        // Do not discard typed images or artifact evidence with a field filter.
        let bytes = if self.images.is_empty()
            && self.artifacts.is_empty()
            && let Some(fields) = fields
            && let Some(value) = without_fields(&self.value, fields)
        {
            projection = ToolResultProjection::WithoutFields(
                fields.iter().map(|s| (*s).to_owned()).collect(),
            );
            encoded_len(&(&value, &self.images))?
        } else if self.artifacts.is_empty() {
            encoded_len(&(&self.value, &self.images))?
        } else {
            encoded_len(&(
                ArtifactModelOutput {
                    entry: u64::MAX,
                    output: &self.value,
                    artifacts: &self.artifacts,
                    retrieval: ARTIFACT_RETRIEVAL,
                },
                &self.images,
            ))?
        };
        if bytes > limits.max_request_bytes {
            return Ok(ToolResultProjection::RequestLimitExceeded);
        }
        // For an appended text-only result, both fallback and calibrated
        // planning charge its neutral bytes at the same rate. If the result
        // alone uses the window, no history cut can make the full result fit.
        if self.images.is_empty()
            && let Some(window) = limits.context_window_tokens
            && bytes_to_tokens(bytes) >= u64::from(window)
        {
            return Ok(ToolResultProjection::ContextWindowExceeded);
        }
        Ok(projection)
    }
}

fn without_fields(value: &Value, fields: &[impl AsRef<str>]) -> Option<Value> {
    let entries = value.as_object()?;
    Some(Value::Object(
        entries
            .iter()
            .filter(|(key, _)| !fields.iter().any(|field| field.as_ref() == *key))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    ))
}

/// A notice about the committed model view, not the tool's effect state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolResultNotice {
    Withheld(&'static str),
    Partial(&'static str),
}

impl ToolResultNotice {
    pub fn message(self) -> &'static str {
        match self {
            Self::Withheld(message) | Self::Partial(message) => message,
        }
    }
}

impl ToolResultProjection {
    pub fn notice(&self) -> Option<ToolResultNotice> {
        use ToolResultNotice::{Partial, Withheld};
        Some(match self {
            Self::ImagesUnsupported => {
                Withheld("Image result not shared with this text-only model")
            }
            Self::RequestLimitExceeded => {
                Withheld("Result not shared with model: exceeds request limit")
            }
            Self::ContextWindowExceeded => {
                Withheld("Result not shared with model: exceeds context window")
            }
            Self::Excerpt(_) => Partial("Model view is a bounded excerpt of this result"),
            Self::Page(_) => Partial("Model view is a partial page; original retained"),
            Self::Text(text) if text.truncated => {
                Partial("Model view is an output tail; original retained")
            }
            Self::Observed | Self::Text(_) | Self::WithoutFields(_) => return None,
        })
    }

    fn model_value(&self, output: &ToolOutput, entry: u64) -> Option<Value> {
        use serde_json::json;
        if let Self::WithoutFields(fields) = self {
            return without_fields(&output.value, fields);
        }
        if let Self::Page(page) = self {
            return Some(Value::Object(page.clone()));
        }
        if let Self::Text(text) = self {
            return Some(if text.truncated {
                json!({"output":text.text,"entry":entry,"notice":RESULT_RETRIEVAL})
            } else {
                json!(text.text)
            });
        }
        let notice = self.model_notice(entry)?;
        Some(match self {
            Self::Excerpt(value) => json!({"output_excerpt":value,"entry":entry,"notice":notice}),
            Self::ContextWindowExceeded => {
                json!({"output_withheld":self,"entry":entry,"notice":notice})
            }
            _ => json!({"output_withheld":self,"notice":notice}),
        })
    }

    fn model_notice(&self, entry: u64) -> Option<String> {
        match self {
            Self::Observed | Self::Text(_) | Self::WithoutFields(_) | Self::Page(_) => None,
            Self::ImagesUnsupported => Some(format!(
                "The observed tool output includes images unsupported by this route and was withheld from model context. Committed Session entry {entry} retains its original output. Withholding does not undo effects or authorize rerunning the tool."
            )),
            Self::RequestLimitExceeded => Some(format!(
                "The observed tool output exceeds this route's request bound and was withheld from model context. Committed Session entry {entry} retains its original output. Withholding does not undo effects or authorize rerunning the tool."
            )),
            Self::ContextWindowExceeded => Some(format!(
                "The observed output was withheld because its estimated size alone fills the configured context window. Committed Session entry {entry} retains the original output and outcome. If available, use history action read with this entry and a small limit, or inspect it outside the model. Do not rerun an effect to recover its output."
            )),
            Self::Excerpt(_) => Some(format!(
                "This is an excerpt because the full tool result would fill the context window. {RESULT_RETRIEVAL}"
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_result_must_consume_the_whole_estimated_window_to_be_withheld() {
        let output = ToolOutput::success(serde_json::json!({"text": "x".repeat(4096)}));
        let bytes = encoded_len(&(&output.value, &output.images)).unwrap();
        let tokens = u32::try_from(bytes_to_tokens(bytes)).unwrap();
        for (window, expected) in [
            (None, ToolResultProjection::Observed),
            (Some(tokens + 1), ToolResultProjection::Observed),
            (Some(tokens), ToolResultProjection::ContextWindowExceeded),
        ] {
            assert_eq!(
                output
                    .model_projection(
                        AgentLimits {
                            context_window_tokens: window,
                            ..AgentLimits::default()
                        },
                        None,
                    )
                    .unwrap(),
                expected
            );
        }
    }

    #[test]
    fn model_text_has_a_separate_encoded_bound() {
        let output = ToolOutput::success(serde_json::json!({"text": "x".repeat(20_000)}));
        let limits = AgentLimits {
            context_window_tokens: Some(4096),
            ..AgentLimits::default()
        };
        let too_large = ToolModelText {
            text: "x".repeat(4096),
            truncated: true,
        };
        assert_eq!(
            output
                .model_projection(limits, Some(ToolModelOutput::Text(too_large)))
                .unwrap(),
            ToolResultProjection::ContextWindowExceeded
        );
        let diagnostic = ToolModelText {
            text: "diagnostic".into(),
            truncated: true,
        };
        assert_eq!(
            output
                .model_projection(limits, Some(ToolModelOutput::Text(diagnostic.clone())))
                .unwrap(),
            ToolResultProjection::Text(diagnostic)
        );
    }

    #[test]
    fn structured_pages_are_bounded_and_do_not_replace_observed_failures() {
        let mut output = ToolOutput::success(serde_json::json!({"content": "x".repeat(20_000)}));
        let limits = AgentLimits {
            context_window_tokens: Some(4096),
            ..AgentLimits::default()
        };
        let propose = |content: String| {
            Some(ToolModelOutput::Page(serde_json::Map::from_iter([
                ("content".into(), Value::String(content)),
                ("next_line".into(), Value::from(7)),
            ])))
        };
        assert_eq!(
            output
                .model_projection(limits, propose("\\".repeat(3000)))
                .unwrap(),
            ToolResultProjection::ContextWindowExceeded,
        );
        let projection = output
            .model_projection(limits, propose("page".into()))
            .unwrap();
        assert_eq!(
            projection.model_value(&output, 1),
            Some(serde_json::json!({
                "content":"page", "next_line":7,
            }))
        );
        output.is_error = true;
        assert_eq!(
            output
                .model_projection(limits, propose("page".into()))
                .unwrap(),
            ToolResultProjection::ContextWindowExceeded,
        );
    }

    #[test]
    fn display_only_fields_do_not_count_against_the_model_window() {
        let value =
            serde_json::json!({"path":"large.txt","new_digest":"saved","diff":"x".repeat(30_000)});
        let output = ToolOutput::success(value.clone());
        let limits = AgentLimits {
            context_window_tokens: Some(4096),
            ..AgentLimits::default()
        };
        let select = || Some(ToolModelOutput::WithoutFields(&["diff"]));
        assert_eq!(
            output.model_projection(limits, None).unwrap(),
            ToolResultProjection::ContextWindowExceeded
        );
        let projection = output.model_projection(limits, select()).unwrap();
        assert_eq!(
            projection.model_value(&output, 1),
            Some(serde_json::json!({"path":"large.txt","new_digest":"saved"}))
        );
        assert_eq!(output.value, value);
        // Field selection cannot let an otherwise too large receipt through.
        let large_receipt = ToolOutput::success(
            serde_json::json!({"diff":"patch","project_instructions":"a".repeat(30_000)}),
        );
        assert_eq!(
            large_receipt.model_projection(limits, select()).unwrap(),
            ToolResultProjection::ContextWindowExceeded
        );
    }

    #[test]
    fn composed_evidence_borrows_the_observed_output() {
        let outcome = crate::ChildOutcome::Observed {
            output: ToolOutput::success(serde_json::json!({"content":"saved"})),
        };
        let crate::ChildOutcome::Observed { output } = &outcome else {
            unreachable!()
        };
        let evidence = outcome.evidence();
        assert!(std::ptr::eq(output, evidence.output.as_ref()));
        assert_eq!(evidence.state, ToolEffectState::Observed);
        assert_eq!(evidence.projection, None);
    }
}
