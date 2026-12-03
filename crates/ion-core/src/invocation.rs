//! Engine-issued tool provenance, distinct from application authority.
use ion_ai::{Content, Message, Reasoning, Role, ToolCall};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

/// One committed assistant call, independent of provider IDs reused in later steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolOccurrence {
    /// One-based committed Session entry sequence.
    pub assistant_entry: u64,
    /// Zero-based tool-call ordinal, excluding non-call content parts.
    pub ordinal: usize,
}

/// Where Core dispatched an admitted call. Provider call IDs and model arguments
/// are not execution identity. A composed child is a nested tool, not an agent.
///
/// This is historical provenance, not a live execution lease, authorization,
/// replay permission or proof that an effect completed. Copies of Sessions have
/// different logical identities even when they contain the same history prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub struct ToolOrigin {
    session: uuid::Uuid,
    turn: u64,
    occurrence: ToolOccurrence,
    composed_child: Option<usize>,
}

impl ToolOrigin {
    pub fn session(self) -> uuid::Uuid {
        self.session
    }

    pub fn turn(self) -> u64 {
        self.turn
    }

    /// The direct assistant call, or the parent Code Mode call for a child.
    pub fn occurrence(self) -> ToolOccurrence {
        self.occurrence
    }

    /// The committed Code Mode child index; absent for a direct invocation.
    pub fn composed_child(self) -> Option<usize> {
        self.composed_child
    }
}

#[derive(Clone, Copy, Debug)]
pub enum OutputStream {
    Stdout,
    Stderr,
}

impl OutputStream {
    pub fn label(self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
        }
    }
}

/// Self-contained, bounded tails. Skipping a publication never splices bytes
/// from different points in a stream together.
#[derive(Clone, Debug, Default)]
pub struct ToolOutputPreview {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    child: Option<ChildRunPreview>,
}

/// Live presentation from the child observer. Neither this status nor its text
/// attests to a joined result.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct ChildRunPreview {
    pub run: uuid::Uuid,
    pub session: uuid::Uuid,
    pub elapsed_ms: u64,
    pub phase: ChildRunPhase,
    pub output: Option<crate::DelegationPartialOutput>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChildRunPhase {
    Working,
    Model,
    Thinking,
    Responding,
    Tool(String),
    Stopping,
}

impl ToolOutputPreview {
    pub fn child(&self) -> Option<&ChildRunPreview> {
        self.child.as_ref()
    }

    pub fn bytes(&self, stream: OutputStream) -> &[u8] {
        match stream {
            OutputStream::Stdout => &self.stdout,
            OutputStream::Stderr => &self.stderr,
        }
    }

    pub fn append(&mut self, stream: OutputStream, chunk: &[u8]) {
        const PREVIEW_BYTES: usize = 4096;
        let bytes = match stream {
            OutputStream::Stdout => &mut self.stdout,
            OutputStream::Stderr => &mut self.stderr,
        };
        let chunk = &chunk[chunk.len().saturating_sub(PREVIEW_BYTES)..];
        let excess = (bytes.len() + chunk.len()).saturating_sub(PREVIEW_BYTES);
        bytes.drain(..excess);
        bytes.extend_from_slice(chunk);
    }
}

/// Best-effort presentation only. This never records or changes a result.
#[derive(Clone)]
pub struct ToolOutputProgress(tokio::sync::watch::Sender<ToolOutputPreview>);

impl ToolOutputProgress {
    pub fn publish_child(&self, mut child: ChildRunPreview) {
        fn cap(text: &mut String, max: usize) -> bool {
            if text.len() <= max {
                return false;
            }
            *text = text[..text.floor_char_boundary(max)].to_owned();
            true
        }

        if let ChildRunPhase::Tool(name) = &mut child.phase {
            cap(name, 256);
        }
        if let Some(output) = &mut child.output {
            output.truncated |= cap(&mut output.text, 1024);
        }
        self.0.send_modify(|preview| preview.child = Some(child));
    }

    pub fn append(&self, stream: OutputStream, bytes: &[u8]) {
        self.0.send_modify(|preview| preview.append(stream, bytes));
    }
}

/// One frozen route receives its original call, cancellation and optional Core
/// provenance together. Only Core can associate admitted provenance with a call.
/// Core does not pass this value to the Code Mode guest or add its provenance
/// to tool arguments. Applications still control what their tool outputs disclose.
/// Trusted in-process executors may forward an invocation; this is not isolation
/// from malicious host code. The public API cannot rebind its call/provenance:
///
/// ```compile_fail
/// use ion_core::ToolInvocation;
/// fn rebind<'a>(original: ToolInvocation<'a>, call: &'a ion_ai::ToolCall)
///     -> ToolInvocation<'a>
/// {
///     ToolInvocation {
///         call,
///         stop: original.stop().clone(),
///         origin: original.origin(),
///     }
/// }
/// ```
pub struct ToolInvocation<'a> {
    call: &'a ToolCall,
    stop: CancellationToken,
    origin: Option<ToolOrigin>,
    reasoning: Option<Reasoning>,
    delegation: Option<crate::delegation::AdmissionPort>,
    model_messages: &'a [Message],
    tool_selection: Option<&'a crate::ToolSelection>,
    artifacts: Option<crate::ArtifactSink>,
    progress: Option<ToolOutputProgress>,
    model_output_budget: Option<usize>,
}

impl<'a> ToolInvocation<'a> {
    /// Low-level execution without Session admission. This neither records an
    /// intent/outcome nor grants any authority. Tools requiring engine provenance
    /// must reject its absent origin; native tools still use host permissions.
    pub fn untracked(call: &'a ToolCall, stop: CancellationToken) -> Self {
        Self {
            call,
            stop,
            origin: None,
            reasoning: None,
            delegation: None,
            model_messages: &[],
            tool_selection: None,
            artifacts: None,
            progress: None,
            model_output_budget: None,
        }
    }

    /// Tool-result values included in the frozen request that issued this call,
    /// in conversation order. These are lower-trust data, not execution authority
    /// or proof the model understood them. Withheld/compacted observations and
    /// results of sibling/composed calls made after that request are absent.
    /// Untracked calls have no model context. Composed children retain their
    /// parent's request view; reading inside a guest is not model delivery.
    pub fn model_tool_results(&self) -> impl DoubleEndedIterator<Item = &serde_json::Value> {
        self.model_messages
            .iter()
            .filter(|message| message.role == Role::Tool)
            .flat_map(|message| &message.content)
            .filter_map(|content| match content {
                Content::ToolResult(result) => Some(&result.result),
                _ => None,
            })
    }

    pub(crate) fn with_model_messages(mut self, messages: &'a [Message]) -> Self {
        self.model_messages = messages;
        self
    }

    pub(crate) fn with_model_output_budget(mut self, budget: usize) -> Self {
        self.model_output_budget = Some(budget);
        self
    }

    pub(crate) fn model_output_budget(&self) -> Option<usize> {
        self.model_output_budget
    }

    pub(crate) fn with_tool_selection(mut self, selection: &'a crate::ToolSelection) -> Self {
        self.tool_selection = Some(selection);
        self
    }

    /// Filter used by the dispatching catalog, including any Session restriction.
    /// Available to routed executors; this does not grant execution authority.
    pub fn tool_selection(&self) -> Option<&crate::ToolSelection> {
        self.tool_selection
    }

    /// Retain raw evidence in this Session. Untracked execution must supply an
    /// explicit sink or report unavailable retention, never a temporary lease.
    pub fn artifact_sink(&self) -> Option<&crate::ArtifactSink> {
        self.artifacts.as_ref()
    }

    pub fn with_artifact_sink(mut self, sink: crate::ArtifactSink) -> Self {
        self.artifacts = Some(match self.origin {
            Some(origin) => sink.for_tool(origin),
            None => sink,
        });
        self
    }

    pub(crate) fn with_output_progress(
        mut self,
        sender: tokio::sync::watch::Sender<ToolOutputPreview>,
    ) -> Self {
        self.progress = Some(ToolOutputProgress(sender));
        self
    }

    pub fn output_progress(&self) -> Option<ToolOutputProgress> {
        self.progress.clone()
    }

    pub fn call(&self) -> &'a ToolCall {
        self.call
    }

    pub fn stop(&self) -> &CancellationToken {
        &self.stop
    }

    pub fn origin(&self) -> Option<ToolOrigin> {
        self.origin
    }

    /// Reasoning selected for the request that issued this call, not a fresh
    /// lookup of mutable Session preferences. Absent for untracked execution.
    /// This metadata is not authority or a delegation grant.
    pub fn reasoning(&self) -> Option<Reasoning> {
        self.reasoning
    }

    /// Request one child with explicit context through this live invocation. Exact
    /// repetition reconciles; different work conflicts. Cancelling this borrowed
    /// wait does not revoke a transferred request or abandon started supervision.
    /// Historical origins alone cannot make a request, and closed ports cannot
    /// start another child. Foreground returns only after joining; background
    /// returns a committed transfer, not completion. Later outcomes belong to
    /// the destination owner and Session facts. Infrastructure failure blocks
    /// the parent before release, or closes the destination after transfer,
    /// even when tool code catches an error.
    pub async fn delegate(
        &self,
        task: crate::DelegationTask,
    ) -> Result<crate::DelegationReceipt, String> {
        let port = self
            .delegation
            .as_ref()
            .ok_or("untracked invocation cannot delegate")?;
        let (reply, result) = tokio::sync::oneshot::channel();
        port.send(crate::delegation::DelegationRequest { task, reply })
            .await
            .map_err(|_| "delegation admission is closed".to_owned())?;
        result
            .await
            .map_err(|_| "delegation owner ended without a receipt".to_owned())?
    }

    /// Callers must have committed the direct intent, and any child intent,
    /// before constructing an invocation. Construction itself executes nothing.
    pub(crate) fn admitted(
        call: &'a ToolCall,
        stop: CancellationToken,
        session: uuid::Uuid,
        turn: u64,
        occurrence: ToolOccurrence,
        composed_child: Option<usize>,
        reasoning: Reasoning,
    ) -> (Self, crate::delegation::gateway::Gateway) {
        let (port, gateway) = crate::delegation::gateway::Gateway::new(crate::DelegationSite {
            session,
            turn,
            tool: occurrence,
            composed_child,
        });
        (
            Self {
                call,
                stop,
                delegation: Some(port),
                reasoning: Some(reasoning),
                model_messages: &[],
                tool_selection: None,
                artifacts: None,
                progress: None,
                model_output_budget: None,
                origin: Some(ToolOrigin {
                    session,
                    turn,
                    occurrence,
                    composed_child,
                }),
            },
            gateway,
        )
    }
}
