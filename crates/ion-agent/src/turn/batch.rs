use ion_session::{
    ArtifactRef, CompactRequest, DispatchedCall, Event, MachineError, ToolStatus, WallMs,
    batch_allowance,
};
use std::collections::VecDeque;

// Bound worker fan-out even when a provider emits a long run of tool calls.
const MAX_PARALLEL: usize = 16;

pub struct Batch {
    calls: VecDeque<DispatchedCall>,
    admission: Admission,
    pub room: Room,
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

    pub fn observe(&mut self, call: Call, result: Observation, wall_ms: WallMs) -> Event {
        let images = image_bytes(&result.images);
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

pub(crate) fn image_bytes(images: &[ion_ai::ImageData]) -> usize {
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

pub struct Group {
    pub calls: Vec<(Call, serde_json::Value)>,
    pub budget: usize,
    pub bytes: usize,
    pub images: usize,
}

pub enum Dispatch {
    Skip(Call),
    Run(Group),
}

impl Batch {
    pub fn new(calls: Vec<DispatchedCall>, admission: Admission, room: Room) -> Self {
        Self {
            calls: calls.into(),
            admission,
            room,
        }
    }

    pub fn has_calls(&self) -> bool {
        !self.calls.is_empty()
    }

    /// Request another group only after joining the last one. Reserve output
    /// before dispatch so completion order cannot decide what fits.
    pub fn next_group(
        &mut self,
        stopping: bool,
        group: impl Fn(&str) -> Option<&'static str>,
    ) -> Result<Dispatch, MachineError> {
        let slots = self.calls.len();
        let first = self
            .calls
            .pop_front()
            .ok_or_else(|| MachineError::InvalidEvent("empty tool group".into()))?;
        if stopping {
            return Ok(Dispatch::Skip(describe(first, self.admission).0));
        }
        let n = group(&first.tool).map_or(0, |key| {
            self.calls
                .iter()
                .take(MAX_PARALLEL - 1)
                .take_while(|call| group(&call.tool) == Some(key))
                .count()
        });
        let calls = std::iter::once(first)
            .chain(self.calls.drain(..n))
            .map(|call| describe(call, self.admission))
            .collect();
        let bytes = self.room.bytes / slots;
        Ok(Dispatch::Run(Group {
            calls,
            budget: batch_allowance(self.room.bytes, slots, super::VIEW_LIMIT),
            bytes,
            images: (self.room.images / slots).min(bytes),
        }))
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
