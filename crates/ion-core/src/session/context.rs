//! Model context uses the resident, committed message projection, not raw audits.
use super::{
    CompactionPlan, CompactionPlanning, CompactionRetention, Session, SessionError,
    journal::WorkingJournal, summary_message,
};
use crate::prompt_size::MessageBytes;
use ion_ai::{Content, Message, ModelRef, Role};
use std::cell::Cell;

/// A model-visible message and its committed coordinate. Shell settlement
/// replaces the message at its admission coordinate; it never adds a new slot.
pub(super) struct ProjectedMessage {
    pub(super) entry: u64,
    pub(super) message: Message,
    bytes: Cell<Option<MessageBytes>>,
}

impl ProjectedMessage {
    pub(super) fn new(entry: u64, message: Message) -> Self {
        Self {
            entry,
            message,
            bytes: Cell::new(None),
        }
    }

    fn project(&self, replay: bool) -> Message {
        Message {
            role: self.message.role,
            content: self.message.content.clone(),
            provider_replay: if replay {
                self.message.provider_replay.clone()
            } else {
                None
            },
        }
    }

    fn size(&self, replay: bool) -> Result<MessageBytes, serde_json::Error> {
        // The selected projection owns immutable content. Cache only its size,
        // never an encoding or another copy of the content.
        let bytes = match self.bytes.get() {
            Some(bytes) => bytes,
            None => {
                let bytes = MessageBytes::measure(&self.message)?;
                self.bytes.set(Some(bytes));
                bytes
            }
        };
        Ok(if replay {
            bytes
        } else {
            MessageBytes {
                replay: None,
                ..bytes
            }
        })
    }
}

fn inputs_at<'a>(
    working: &'a WorkingJournal,
    entries: &'a [u64],
) -> impl Iterator<Item = &'a ProjectedMessage> {
    entries.iter().map(|entry| {
        let index = working
            .messages
            .binary_search_by_key(entry, |record| record.entry)
            .expect("input coordinates derive from messages on the selected path");
        &working.messages[index]
    })
}

// The summary is generated text, projected separately. Only these committed
// records contribute original content: pinned inputs followed by the cut's suffix.
fn selected_context_records(working: &WorkingJournal) -> impl Iterator<Item = &ProjectedMessage> {
    let through = working
        .state
        .compaction
        .as_ref()
        .map_or(0, |(through, _)| *through);
    let first = working
        .messages
        .partition_point(|record| record.entry <= through);
    inputs_at(working, &working.state.compaction_inputs).chain(working.messages[first..].iter())
}

pub(super) fn context_projection(
    working: &WorkingJournal,
    model: Option<&ModelRef>,
) -> Vec<Message> {
    projected_summary(working)
        .into_iter()
        .chain(routed_records(working, model).map(|(record, replay)| record.project(replay)))
        .collect()
}

pub(super) fn request_projection(
    working: &WorkingJournal,
    model: &ModelRef,
) -> Result<(Vec<Message>, Vec<MessageBytes>), serde_json::Error> {
    let mut messages = Vec::new();
    let mut sizes = Vec::new();
    if let Some(summary) = projected_summary(working) {
        sizes.push(MessageBytes::measure(&summary)?);
        messages.push(summary);
    }
    for (record, replay) in routed_records(working, Some(model)) {
        sizes.push(record.size(replay)?);
        messages.push(record.project(replay));
    }
    Ok((messages, sizes))
}

/// Passive capacity planning needs roles and cached byte/image measurements,
/// never cloned message payloads or opaque provider replay.
pub(super) fn report_projection(
    working: &WorkingJournal,
    model: &ModelRef,
) -> Result<(Vec<Role>, Vec<MessageBytes>), serde_json::Error> {
    let mut roles = Vec::new();
    let mut sizes = Vec::new();
    if let Some(summary) = projected_summary(working) {
        roles.push(summary.role);
        sizes.push(MessageBytes::measure(&summary)?);
    }
    for (record, replay) in routed_records(working, Some(model)) {
        roles.push(record.message.role);
        sizes.push(record.size(replay)?);
    }
    Ok((roles, sizes))
}

fn projected_summary(working: &WorkingJournal) -> Option<Message> {
    working
        .state
        .compaction
        .as_ref()
        .map(|(through, summary)| summary_message(*through, summary))
}

fn routed_records<'a>(
    working: &'a WorkingJournal,
    model: Option<&ModelRef>,
) -> impl Iterator<Item = (&'a ProjectedMessage, bool)> + use<'a> {
    let compatible = model == working.state.last_effective_model.as_ref();
    let epoch = working.state.replay_epoch_start;
    selected_context_records(working)
        .map(move |record| (record, compatible && record.entry >= epoch))
}

impl Session {
    /// Match the request projection's top-level image semantics without cloning
    /// message content or opaque provider replay. Tool-result images are not
    /// top-level content and remain subject to request preparation's validation.
    pub(crate) fn context_has_images(&self) -> Result<bool, SessionError> {
        let store = self.lock_store()?;
        Ok(selected_context_records(&store.working).any(|record| {
            record
                .message
                .content
                .iter()
                .any(|part| matches!(part, Content::Image(_)))
        }))
    }

    /// Find the earliest settled cut that fits a useful recent suffix, or
    /// distinguish absent settled history from history that cannot fit the bounds.
    /// The planned prefix includes the previous summary, if any.
    pub(crate) fn compaction_plan(
        &self,
        instructions: Option<&str>,
        retention: CompactionRetention,
        max_summary_bytes: usize,
        summary_images: bool,
        max_through_entry: u64,
    ) -> Result<CompactionPlanning, SessionError> {
        let store = self.lock_store()?;
        let previous = store
            .working
            .state
            .compaction
            .as_ref()
            .map_or(0, |(through, _)| *through);
        let boundaries = store.working.settled.range((previous + 1)..);
        let Some(latest) = boundaries.clone().next_back().copied() else {
            return Ok(CompactionPlanning::NothingToCompact);
        };
        let first = store
            .working
            .messages
            .partition_point(|record| record.entry <= previous);
        let projected = &store.working.messages[first..];
        let before_active_batch = projected
            .iter()
            .rev()
            .find(|record| record.message.role == Role::Assistant)
            .filter(|record| {
                store
                    .working
                    .state
                    .active_inputs
                    .first()
                    .is_some_and(|&input| record.entry > input)
                    && record
                        .message
                        .content
                        .iter()
                        .any(|part| matches!(part, Content::ToolCall(_)))
            })
            // A returned cut is strictly after the previous compaction, so
            // it can safely cap the recent-bytes search below.
            .map(|call| {
                store
                    .working
                    .settled
                    .range((previous + 1)..call.entry)
                    .next_back()
                    .copied()
            });
        let suffix_target = match retention {
            CompactionRetention::LatestActiveBatch => match before_active_batch {
                // There is no new cut before the latest active tool batch.
                Some(None) => return Ok(CompactionPlanning::NothingToCompact),
                Some(Some(cut)) => cut,
                None => latest,
            },
            CompactionRetention::RecentBytes(keep_bytes)
            | CompactionRetention::ReserveOutput(keep_bytes) => {
                let reserve = matches!(retention, CompactionRetention::ReserveOutput(_));
                let latest = match before_active_batch {
                    Some(Some(cut)) if reserve || keep_bytes > 0 => cut,
                    Some(None) if reserve => return Ok(CompactionPlanning::NothingToCompact),
                    _ => latest,
                };
                let summary_bytes = store
                    .working
                    .state
                    .compaction
                    .as_ref()
                    .map(|(through, summary)| {
                        crate::json_size::encoded_len(&summary_message(*through, summary))
                    })
                    .transpose()?
                    .map_or(0, |bytes| bytes + 1);
                let suffix_budget = keep_bytes.saturating_sub(summary_bytes);
                let mut suffix_bytes = 2usize;
                for record in inputs_at(&store.working, &store.working.state.active_inputs) {
                    suffix_bytes = suffix_bytes
                        .saturating_add(record.size(false)?.neutral)
                        .saturating_add(1);
                }
                let mut through = None;
                let mut suffix = projected.iter().rev().peekable();
                for &boundary in store.working.settled.range((previous + 1)..=latest).rev() {
                    while let Some(record) = suffix.next_if(|record| record.entry > boundary) {
                        if store
                            .working
                            .state
                            .active_inputs
                            .binary_search(&record.entry)
                            .is_ok()
                        {
                            continue;
                        }
                        suffix_bytes = suffix_bytes
                            .saturating_add(record.size(false)?.neutral)
                            .saturating_add(1);
                    }
                    if suffix_bytes <= suffix_budget {
                        through = Some(boundary);
                    }
                }
                through.unwrap_or(latest)
            }
        };
        let first_removable = match retention {
            CompactionRetention::RecentBytes(_) => 0,
            CompactionRetention::LatestActiveBatch | CompactionRetention::ReserveOutput(_) => {
                // A settled coordinate can advance without reclaiming any
                // context. An output-reserve or retry cut must remove a message,
                // not summarize the same prefix or paraphrase active input.
                let Some(record) = projected
                    .iter()
                    .take_while(|record| record.entry <= suffix_target)
                    .find(|record| {
                        store
                            .working
                            .state
                            .active_inputs
                            .binary_search(&record.entry)
                            .is_err()
                    })
                else {
                    return Ok(CompactionPlanning::NothingToCompact);
                };
                record.entry
            }
        };
        let mut prefix_bytes = crate::summary::framing_bytes(instructions)?;
        if let Some((through, summary)) = &store.working.state.compaction {
            prefix_bytes = prefix_bytes.saturating_add(crate::summary::content_bytes(
                &summary_message(*through, summary),
                summary_images,
            )?);
        }
        for record in inputs_at(&store.working, &store.working.state.compaction_inputs) {
            prefix_bytes = prefix_bytes.saturating_add(crate::summary::content_bytes(
                &record.message,
                summary_images,
            )?);
        }
        let mut prefix_fits = Vec::new();
        let mut prefix = projected.iter().peekable();
        for &boundary in boundaries {
            if boundary > max_through_entry.min(suffix_target) || prefix_bytes > max_summary_bytes {
                break;
            }
            while let Some(record) = prefix.next_if(|record| record.entry <= boundary) {
                prefix_bytes = prefix_bytes.saturating_add(crate::summary::content_bytes(
                    &record.message,
                    summary_images,
                )?);
                if prefix_bytes > max_summary_bytes {
                    break;
                }
            }
            // Prefix size and coordinates only increase. Do not serialize later
            // prefixes once either bound rules out every remaining boundary.
            if prefix_bytes > max_summary_bytes {
                break;
            }
            if boundary >= first_removable {
                prefix_fits.push(boundary);
            }
        }
        let Some(&through_entry) = prefix_fits.last() else {
            return Ok(CompactionPlanning::CannotFitBounds);
        };
        let smaller_count = prefix_fits.partition_point(|&cut| cut < through_entry);
        let smaller_through_entry = smaller_count
            .checked_sub(1)
            .map(|last| prefix_fits[last / 2]);
        let mut messages = Vec::new();
        if let Some((through, summary)) = &store.working.state.compaction {
            messages.push(summary_message(*through, summary));
        }
        messages.extend(
            inputs_at(&store.working, &store.working.state.compaction_inputs)
                .map(|record| record.message.clone()),
        );
        let mut retained_input_bytes = 0usize;
        for record in inputs_at(&store.working, &store.working.state.active_inputs)
            .take_while(|record| record.entry <= through_entry)
        {
            retained_input_bytes = retained_input_bytes
                .saturating_add(record.size(false)?.neutral)
                .saturating_add(1);
        }
        messages.extend(
            projected
                .iter()
                .take_while(|record| record.entry <= through_entry)
                .map(|record| record.message.clone()),
        );
        Ok(CompactionPlanning::Plan(CompactionPlan {
            through_entry,
            messages,
            chunked: through_entry < suffix_target,
            smaller_through_entry,
            retained_input_bytes,
        }))
    }
}
