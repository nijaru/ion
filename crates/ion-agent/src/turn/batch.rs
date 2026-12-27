use ion_session::{
    ArtifactRef, CompactRequest, DispatchedCall, Event, ToolStatus, WallMs, batch_allowance,
};
use std::{collections::VecDeque, sync::Arc};

// Bound worker fan-out even when a provider emits a long run of tool calls.
pub(crate) const MAX_PARALLEL: usize = 16;

pub(super) struct Batch {
    calls: VecDeque<(DispatchedCall, Option<&'static str>)>,
    admission: Admission,
    pub(super) room: Room,
}

pub struct Room {
    bytes: usize,
    images: usize,
}

impl Room {
    pub fn new(bytes: usize) -> Self {
        Self {
            bytes,
            images: super::TOOL_IMAGE_BYTES,
        }
    }

    // Serialized replay includes provider metadata that isn't billed as input.
    // Use the byte budget only when we can't account against a model window.
    pub(crate) fn remaining(
        context: &ion_session::ContextConfig,
        bytes: usize,
        usage: Option<(u64, u64)>,
    ) -> Option<Self> {
        let remaining = match usage {
            Some((limit, tokens)) => {
                ion_session::context::bytes_for_tokens(limit.checked_sub(tokens)?)
            }
            None => context
                .max_input_bytes
                .saturating_sub(context.reply_reserve_bytes)
                .checked_sub(bytes)?,
        };
        Some(Self::new(remaining))
    }

    pub(crate) fn admit(
        &self,
        status: &mut ToolStatus,
        view: &mut String,
        truncated: &mut bool,
        images: &mut Vec<ion_ai::ImageData>,
    ) -> usize {
        const OMITTED: &str = "[Tool output omitted: context budget exhausted.]";
        const TRUNCATED: &str = "\n[Tool output truncated.]";
        let mut n = image_bytes(images);
        if n > self.images.min(self.bytes) {
            images.clear();
            *truncated = true;
            n = 0;
            *view = "Tool attachments omitted: image budget exceeded. Retry with smaller images."
                .into();
            if !status.is_error() {
                *status = ToolStatus::Error;
            }
        }
        // A tool may already have applied its allowance before admission.
        if *truncated && view.is_empty() {
            *view = OMITTED.into();
            return n;
        }
        let mut limit = (self.bytes - n).min(super::VIEW_LIMIT);
        if *status != ToolStatus::Ok {
            // Preserve diagnostics and command handles even in an exhausted batch.
            limit = limit.max(512);
            if view.trim().is_empty() {
                *view = "Tool failed without a diagnostic.".into();
            }
        }
        if view.len() <= limit {
            return n;
        }
        *truncated = true;
        let prefix = view.floor_char_boundary(limit.saturating_sub(TRUNCATED.len()));
        if prefix == 0 {
            // A successful command with omitted output isn't a silent command.
            // The omission notice may be longer than the content it replaces.
            *view = OMITTED.into();
        } else {
            view.truncate(prefix);
            view.push_str(TRUNCATED);
        }
        n
    }

    pub(super) fn observe(
        &mut self,
        slot: &Room,
        call: CallInfo,
        mut result: Observation,
        wall_ms: WallMs,
    ) -> Event {
        let images = slot.admit(
            &mut result.status,
            &mut result.model_view,
            &mut result.truncated,
            &mut result.images,
        );
        // Image admission can turn a successful result into a failure. The
        // journal only accepts a compaction request on a successful result.
        if result.status != ToolStatus::Ok {
            result.compact = None;
            result.scratch = None;
        }
        self.bytes = self
            .bytes
            .saturating_sub(result.model_view.len())
            .saturating_sub(images);
        self.images = self.images.saturating_sub(images);
        Event::ToolObserved {
            generation: call.generation,
            occ: call.occ,
            call_id: call.call_id,
            tool: call.tool,
            compact: result.compact,
            scratch: result.scratch,
            evidence: result.evidence,
            status: result.status,
            model_view: result.model_view,
            artifact: result.artifact,
            images: result.images,
            wall_ms,
        }
    }
}

fn image_bytes(images: &[ion_ai::ImageData]) -> usize {
    images.iter().fold(0usize, |total, image| {
        total
            .saturating_add(image.media_type.len())
            .saturating_add(image.data_b64.len())
    })
}

pub struct Observation {
    pub evidence: ion_session::ToolEvidence,
    pub status: ToolStatus,
    pub model_view: String,
    /// Whether the host clipped the model view, even down to zero bytes.
    pub truncated: bool,
    pub images: Vec<ion_ai::ImageData>,
    pub compact: Option<CompactRequest>,
    pub scratch: Option<ion_session::Scratchpad>,
    pub artifact: Option<ArtifactRef>,
}

/// A single launch. Only the driver can issue calls for a group.
pub struct Call {
    info: CallInfo,
    args: serde_json::Value,
    slot: Arc<Room>,
}

impl Call {
    pub fn info(&self) -> &CallInfo {
        &self.info
    }

    pub fn args(&self) -> &serde_json::Value {
        &self.args
    }

    #[cfg(feature = "native")]
    pub(crate) fn take_args(&mut self) -> serde_json::Value {
        self.args.take()
    }

    pub fn complete(self, result: Observation) -> Completion {
        Completion {
            info: self.info,
            slot: self.slot,
            result,
        }
    }
}

pub struct Completion {
    info: CallInfo,
    slot: Arc<Room>,
    result: Observation,
}

impl Completion {
    pub(super) fn accept(
        self,
        slot: &Arc<Room>,
    ) -> Result<(CallInfo, Observation), ion_session::JournalError> {
        // A fresh reservation per group distinguishes even identical replayed intents.
        if !Arc::ptr_eq(slot, &self.slot) {
            return Err(ion_session::JournalError::InvalidTransition(
                "tool completion belongs to another group".into(),
            ));
        }
        Ok((self.info, self.result))
    }
}

pub struct CallInfo {
    pub generation: u64,
    pub occ: ion_session::OccurrenceId,
    pub call_id: String,
    pub tool: String,
    pub admission: Admission,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    Approved,
    Operator,
    Recorded,
    Retry,
}

impl CallInfo {
    /// None means cancelled before execution. A refusal or cancellation of
    /// a retry tells us nothing about the effect of the original invocation.
    pub fn not_started(&self, failure: Option<(ToolStatus, String)>) -> Observation {
        let (status, model_view) = if self.admission == Admission::Retry {
            let reason = failure.map_or_else(|| "tool cancelled".into(), |(_, reason)| reason);
            (ToolStatus::Unknown, format!("Retry not run: {reason}"))
        } else {
            failure.unwrap_or_else(|| {
                (
                    ToolStatus::Skipped,
                    "Tool skipped because the turn was stopped.".into(),
                )
            })
        };
        Observation {
            evidence: Default::default(),
            status,
            model_view,
            truncated: false,
            images: vec![],
            compact: None,
            scratch: None,
            artifact: None,
        }
    }
}

pub struct Group {
    pub calls: Vec<Call>,
    pub budget: usize,
}

pub(super) enum Dispatch {
    Skip(CallInfo),
    Run(Group, Arc<Room>),
}

impl Batch {
    pub(super) fn new(
        calls: impl IntoIterator<Item = DispatchedCall>,
        admission: Admission,
        room: Room,
    ) -> Self {
        Self {
            calls: calls.into_iter().map(|call| (call, None)).collect(),
            admission,
            room,
        }
    }

    pub(super) fn recorded(calls: Vec<DispatchedCall>, estimate: Room) -> Self {
        Self::new(calls, Admission::Recorded, estimate)
    }

    /// Without a host concurrency key each call is a barrier.
    pub(super) fn group_by(&mut self, key: impl Fn(&str) -> Option<&'static str>) {
        for (call, group) in &mut self.calls {
            *group = key(&call.tool);
        }
    }

    pub(super) fn has_calls(&self) -> bool {
        !self.calls.is_empty()
    }

    /// Request another group only after joining the last one. Reserve output
    /// before dispatch so completion order cannot decide what fits.
    pub(super) fn next_group(&mut self, stopping: bool) -> Option<Dispatch> {
        let slots = self.calls.len();
        let (first, key) = self.calls.pop_front()?;
        if stopping {
            return Some(Dispatch::Skip(CallInfo::new(first, self.admission)));
        }
        let n = key.map_or(0, |key| {
            self.calls
                .iter()
                .take(MAX_PARALLEL - 1)
                .take_while(|(_, other)| *other == Some(key))
                .count()
        });
        let slot = Arc::new(Room {
            bytes: self.room.bytes / slots,
            images: self.room.images / slots,
        });
        let calls = std::iter::once(first)
            .chain(self.calls.drain(..n).map(|(call, _)| call))
            .map(|mut call| Call {
                args: call.args.take(),
                info: CallInfo::new(call, self.admission),
                slot: slot.clone(),
            })
            .collect();
        let budget = batch_allowance(self.room.bytes, slots, super::VIEW_LIMIT);
        Some(Dispatch::Run(Group { calls, budget }, slot))
    }
}

impl CallInfo {
    fn new(call: DispatchedCall, admission: Admission) -> Self {
        Self {
            generation: call.generation,
            occ: call.occ,
            call_id: call.call_id,
            tool: call.tool,
            admission: if call.retry {
                Admission::Retry
            } else {
                admission
            },
        }
    }
}
