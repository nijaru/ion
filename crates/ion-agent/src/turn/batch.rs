use ion_session::{
    ArtifactRef, CompactRequest, DispatchedCall, Event, ToolStatus, WallMs, batch_allowance,
};
use std::collections::VecDeque;

// Bound worker fan-out even when a provider emits a long run of tool calls.
const MAX_PARALLEL: usize = 16;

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

    pub fn remaining(context: &ion_session::ContextConfig, used: usize) -> Self {
        Self::new(
            context
                .max_input_bytes
                .saturating_sub(context.reply_reserve_bytes)
                .saturating_sub(used),
        )
    }

    pub(crate) fn admit(
        &self,
        status: &mut ToolStatus,
        view: &mut String,
        images: &mut Vec<ion_ai::ImageData>,
    ) -> usize {
        let mut n = image_bytes(images);
        if n > self.images.min(self.bytes) {
            images.clear();
            n = 0;
            *view = "Tool attachments omitted: image budget exceeded. Retry with smaller images."
                .into();
            if *status == ToolStatus::Ok {
                *status = ToolStatus::Error;
            }
        }
        let mut limit = (self.bytes - n).min(super::VIEW_LIMIT);
        if *status != ToolStatus::Ok {
            // Preserve failure and cancellation evidence even in an exhausted batch.
            limit = limit.max(512);
            if view.trim().is_empty() {
                *view = "Tool failed without a diagnostic.".into();
            }
        }
        view.truncate(view.floor_char_boundary(limit.min(view.len())));
        n
    }

    pub(super) fn observe(
        &mut self,
        slot: &Room,
        call: Call,
        mut result: Observation,
        wall_ms: WallMs,
    ) -> Event {
        let images = slot.admit(
            &mut result.status,
            &mut result.model_view,
            &mut result.images,
        );
        // Image admission can turn a successful result into a failure. The
        // journal only accepts a compaction request on a successful result.
        if result.status != ToolStatus::Ok {
            result.compact = None;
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
    pub status: ToolStatus,
    pub model_view: String,
    pub images: Vec<ion_ai::ImageData>,
    pub compact: Option<CompactRequest>,
    pub artifact: Option<ArtifactRef>,
}

pub struct Call {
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

impl Call {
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
            status,
            model_view,
            images: vec![],
            compact: None,
            artifact: None,
        }
    }
}

pub struct Group {
    pub calls: Vec<(Call, serde_json::Value)>,
    pub budget: usize,
}

pub(super) enum Dispatch {
    Skip(Call),
    Run(Group, Room),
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
            return Some(Dispatch::Skip(describe(first, self.admission).0));
        }
        let n = key.map_or(0, |key| {
            self.calls
                .iter()
                .take(MAX_PARALLEL - 1)
                .take_while(|(_, other)| *other == Some(key))
                .count()
        });
        let calls = std::iter::once(first)
            .chain(self.calls.drain(..n).map(|(call, _)| call))
            .map(|call| describe(call, self.admission))
            .collect();
        let slot = Room {
            bytes: self.room.bytes / slots,
            images: self.room.images / slots,
        };
        let budget = batch_allowance(self.room.bytes, slots, super::VIEW_LIMIT);
        Some(Dispatch::Run(Group { calls, budget }, slot))
    }
}

fn describe(call: DispatchedCall, admission: Admission) -> (Call, serde_json::Value) {
    (
        Call {
            generation: call.generation,
            occ: call.occ,
            call_id: call.call_id,
            tool: call.tool,
            admission: if call.retry {
                Admission::Retry
            } else {
                admission
            },
        },
        call.args,
    )
}
