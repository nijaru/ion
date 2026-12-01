//! Display snapshot. Unlike SessionView, this does not hydrate model messages or
//! decode inactive branches. Editor recall is indexed separately at commit.
use super::*;
use crate::{
    ToolOccurrence, TranscriptActivity, TranscriptActivityIdentity, TranscriptItem,
    TranscriptProjection, TranscriptSource, UsageTotals,
};
use std::num::NonZeroUsize;

const PAGE_RECORDS: usize = 96;
const PAGE_BYTES: usize = 256 * 1024;
const EVIDENCE_RECORDS: usize = 256;
const EVIDENCE_BYTES: usize = 16 * 1024 * 1024;

/// An older page in the same committed selection. Appends do not change its
/// cut, and switching away and back creates a new selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TranscriptCursor {
    session: uuid::Uuid,
    selection: u64,
    cut: u64,
    root: u64,
}

/// A stable tool ordering and journal cut for one selected conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolEvidenceCursor {
    session: uuid::Uuid,
    selection: u64,
    cut: u64,
    head: u64,
}

impl ToolEvidenceCursor {
    fn is_current(self, session: uuid::Uuid, selection: u64, revision: u64) -> bool {
        self.session == session && self.selection == selection && self.cut <= revision
    }
}

pub enum ToolEvidenceTarget {
    Latest,
    Number(NonZeroUsize),
    Occurrence(ToolOccurrence),
}

pub struct ToolEvidence {
    pub cursor: ToolEvidenceCursor,
    pub number: NonZeroUsize,
    pub total: usize,
    pub activity: TranscriptActivity,
}

#[derive(Debug)]
pub struct ToolCapturePage {
    pub capture: ArtifactRef,
    pub page: ArtifactPage,
}

pub struct TranscriptPage {
    pub cursor: TranscriptCursor,
    pub projection: TranscriptProjection,
    pub older: Option<TranscriptCursor>,
    /// Global number of the first tool in each included assistant response.
    /// Includes omitted bundles so opening them does not renumber their calls.
    pub tool_starts: BTreeMap<u64, usize>,
}

struct DisplayBundle {
    root: u64,
    parent: u64,
    records: Vec<u64>,
    first_tool: Option<usize>,
}

fn encoded_len(size: &mut rusqlite::Statement<'_>, record: u64) -> Result<usize, SessionError> {
    let key = i64::try_from(record).map_err(|_| SessionError::InvalidHistory)?;
    let len: i64 = size.query_row([key], |row| row.get(0))?;
    usize::try_from(len).map_err(|_| SessionError::InvalidHistory)
}

fn read_completed_answer(
    snapshot: &Connection,
    target: Option<(u64, u64)>,
) -> Result<Option<String>, SessionError> {
    let Some((entry, expected_turn)) = target else {
        return Ok(None);
    };
    let SessionEntry::Assistant { turn, message, .. } = read_entry(snapshot, entry)? else {
        return Err(SessionError::InvalidHistory);
    };
    if turn != expected_turn {
        return Err(SessionError::InvalidHistory);
    }
    let text = message
        .content
        .iter()
        .filter_map(|part| match part {
            Content::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    if text.trim().is_empty() {
        return Err(SessionError::InvalidHistory);
    }
    Ok(Some(text))
}

fn read_display_bundle(
    snapshot: &Connection,
    records: Vec<u64>,
) -> Result<TranscriptProjection, SessionError> {
    let mut projection = TranscriptProjection::from_selected(
        records
            .into_iter()
            .map(|entry| Ok::<_, SessionError>((entry, read_entry(snapshot, entry)?))),
    )?;
    // Historical bundles are immutable views of this cut, not live runs.
    for item in &mut projection.items {
        if let TranscriptItem::ActivityGroup(group) = item {
            group.open = false;
        }
    }
    Ok(projection)
}

fn read_bounded_evidence(
    snapshot: &Connection,
    records: Vec<u64>,
) -> Result<TranscriptProjection, SessionError> {
    let mut remaining = EVIDENCE_BYTES;
    let mut size = snapshot.prepare_cached("SELECT length(body) FROM entries WHERE seq=?1")?;
    for &record in &records {
        remaining = remaining
            .checked_sub(encoded_len(&mut size, record)?)
            .ok_or(SessionError::EntryTooLarge)?;
    }
    read_display_bundle(snapshot, records)
}

/// A committed cut at an idle boundary. No transcript group or unresolved
/// effect can extend from this cut into a later suffix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresentationCursor {
    session: uuid::Uuid,
    selection: u64,
    revision: u64,
    through: u64,
}

/// Unfinished foreground work at a committed cut. This describes missing
/// observations, not whether an executor is live or what actually ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnfinishedWork {
    Turn {
        turn: u64,
        pending_tools: Option<PendingToolEvidence>,
    },
    Shell {
        admission_entry: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingToolEvidence {
    pub count: NonZeroUsize,
    /// Number of the first unobserved call in this selection's tool inspector.
    pub first_number: NonZeroUsize,
}

/// The selected transcript (or a suffix) and display metadata at one committed cut.
/// Recent editor prompts and cumulative usage deliberately include inactive branches.
pub struct SessionPresentation {
    pub id: uuid::Uuid,
    pub revision: u64,
    pub selection: u64,
    pub head_entry: u64,
    pub name: Option<String>,
    pub reasoning: Reasoning,
    pub unfinished: Option<UnfinishedWork>,
    pub after: Option<PresentationCursor>,
    pub checkpoint: Option<PresentationCursor>,
    pub transcript: TranscriptProjection,
    pub prompts: Vec<String>,
    pub usage: UsageTotals,
}

impl Session {
    /// Return the newest nonblank assistant text on the selected path whose
    /// Turn completed anywhere in this journal cut. The closure need not be
    /// on the selected path. Read only the chosen assistant record.
    pub fn last_completed_answer(&self) -> Result<Option<String>, SessionError> {
        if self.journal().file.is_none() {
            let store = self.lock_store()?;
            return read_completed_answer(
                &store.connection,
                store.working.context_index.last_completed_answer(),
            );
        }

        let connection = self.open_file_reader()?;
        let (snapshot, target) = {
            let store = self.lock_store()?;
            let snapshot = connection.unchecked_transaction()?;
            self.check_read_snapshot(&snapshot, store.working.state.sequence)?;
            (
                snapshot,
                store.working.context_index.last_completed_answer(),
            )
        };
        read_completed_answer(&snapshot, target)
    }

    /// Read one bounded page of committed history; `None` means the cursor's
    /// selection is no longer current, not that the page is empty. Causal
    /// bundles can split an activity run between assistant responses, but
    /// never show a result under another response's call with the same ID.
    pub fn transcript_page(
        &self,
        before: Option<TranscriptCursor>,
    ) -> Result<Option<TranscriptPage>, SessionError> {
        let connection = self.open_file_reader()?;
        let (snapshot, cursor, bundles) = {
            let store = self.lock_store()?;
            let index = &store.working.context_index;
            let cursor = before.unwrap_or_else(|| TranscriptCursor {
                session: self.id(),
                selection: index.selection,
                cut: store.working.state.sequence,
                root: index.display_head(),
            });
            if cursor.session != self.id()
                || cursor.selection != index.selection
                || cursor.cut > store.working.state.sequence
            {
                return Ok(None);
            }
            let snapshot = connection.unchecked_transaction()?;
            self.check_read_snapshot(&snapshot, store.working.state.sequence)?;
            let mut bundles = Vec::new();
            let mut root = cursor.root;
            let mut available = PAGE_RECORDS;
            while root != 0 && available != 0 {
                let dependents = index.display_bundle(root, cursor.cut);
                let mut records = Vec::new();
                // An empty list marks an indivisible bundle above the count
                // limit. Do not copy a potentially huge list out of the index.
                let count = if dependents.len() >= PAGE_RECORDS {
                    1
                } else {
                    1 + dependents.len()
                };
                if count > available {
                    break;
                }
                if dependents.len() < PAGE_RECORDS {
                    records.push(root);
                    records.extend(dependents.iter().map(|fact| fact.entry));
                }
                available -= count;
                let parent = index.display_parent(root);
                bundles.push(DisplayBundle {
                    root,
                    parent,
                    records,
                    first_tool: index.first_tool_number(root),
                });
                root = parent;
            }
            (snapshot, cursor, bundles)
        };
        let mut budget = PAGE_BYTES;
        let mut older = cursor.root;
        let mut projected = Vec::new();
        let mut tool_starts = BTreeMap::new();
        let mut size = snapshot.prepare_cached("SELECT length(body) FROM entries WHERE seq=?1")?;
        for bundle in bundles {
            let mut bytes = 0usize;
            for &record in &bundle.records {
                bytes = bytes.saturating_add(encoded_len(&mut size, record)?);
                if bytes > PAGE_BYTES {
                    break;
                }
            }
            let items = if bundle.records.is_empty() || bytes > PAGE_BYTES {
                vec![TranscriptItem::Oversized {
                    source: TranscriptSource {
                        entry: bundle.root,
                        part: 0,
                    },
                }]
            } else {
                if bytes > budget {
                    break;
                }
                budget -= bytes;
                read_display_bundle(&snapshot, bundle.records)?.items
            };
            older = bundle.parent;
            if let Some(first) = bundle.first_tool {
                tool_starts.insert(bundle.root, first);
            }
            projected.extend(items.into_iter().rev());
        }
        projected.reverse();
        Ok(Some(TranscriptPage {
            cursor,
            projection: TranscriptProjection { items: projected },
            tool_starts,
            older: (older != 0).then_some(TranscriptCursor {
                root: older,
                ..cursor
            }),
        }))
    }

    /// Expand one source omitted by a transcript page. This uses the same
    /// committed cut as the page, with a larger, separate inspection budget.
    /// `None` means the cursor or source no longer belongs to the selection.
    pub fn transcript_evidence(
        &self,
        page: TranscriptCursor,
        source: TranscriptSource,
    ) -> Result<Option<TranscriptProjection>, SessionError> {
        let connection = self.open_file_reader()?;
        let (snapshot, records) = {
            let store = self.lock_store()?;
            let index = &store.working.context_index;
            if page.session != self.id()
                || page.selection != index.selection
                || page.cut > store.working.state.sequence
                || source.entry == 0
            {
                return Ok(None);
            }
            // A page can contain at most this many roots. Never traverse an
            // arbitrary prefix in response to a source supplied by a reader.
            let mut root = page.root;
            for _ in 1..PAGE_RECORDS {
                if root <= source.entry {
                    break;
                }
                root = index.display_parent(root);
            }
            if root != source.entry {
                return Ok(None);
            }
            let dependents = index.display_bundle(root, page.cut);
            if dependents.len() >= EVIDENCE_RECORDS {
                return Err(SessionError::EntryTooLarge);
            }
            let snapshot = connection.unchecked_transaction()?;
            self.check_read_snapshot(&snapshot, store.working.state.sequence)?;
            (
                snapshot,
                std::iter::once(root)
                    .chain(dependents.iter().map(|fact| fact.entry))
                    .collect::<Vec<_>>(),
            )
        };
        Ok(Some(read_bounded_evidence(&snapshot, records)?))
    }

    /// Read one top-level tool (including its children), using global numbering
    /// on the selected branch. Adjacent reads can reuse the same committed cut.
    pub fn tool_evidence(
        &self,
        cursor: Option<ToolEvidenceCursor>,
        target: ToolEvidenceTarget,
    ) -> Result<Option<ToolEvidence>, SessionError> {
        let connection = self.open_file_reader()?;
        let (snapshot, cursor, number, total, occurrence, records) = {
            let store = self.lock_store()?;
            let index = &store.working.context_index;
            let cursor = cursor.unwrap_or_else(|| ToolEvidenceCursor {
                session: self.id(),
                selection: index.selection,
                cut: store.working.state.sequence,
                head: index.tool_head(),
            });
            if !cursor.is_current(self.id(), index.selection, store.working.state.sequence) {
                return Ok(None);
            }
            let total = index.tool_count(cursor.head);
            let number = match target {
                ToolEvidenceTarget::Latest => NonZeroUsize::new(total),
                ToolEvidenceTarget::Number(number) => Some(number),
                ToolEvidenceTarget::Occurrence(occurrence) => index
                    .tool_number(cursor.head, occurrence)
                    .and_then(NonZeroUsize::new),
            };
            let Some(number) = number else {
                return Ok(None);
            };
            let Some(occurrence) = index.tool_at(cursor.head, number.get()) else {
                return Ok(None);
            };
            let mut records = vec![occurrence.assistant_entry];
            for fact in index
                .display_bundle(occurrence.assistant_entry, cursor.cut)
                .iter()
                .filter(|fact| fact.ordinal == Some(occurrence.ordinal))
            {
                if records.len() == EVIDENCE_RECORDS {
                    return Err(SessionError::EntryTooLarge);
                }
                records.push(fact.entry);
            }
            let snapshot = connection.unchecked_transaction()?;
            self.check_read_snapshot(&snapshot, store.working.state.sequence)?;
            (snapshot, cursor, number, total, occurrence, records)
        };
        let activity = read_bounded_evidence(&snapshot, records)?
            .items
            .into_iter()
            .flat_map(|item| match item {
                TranscriptItem::ActivityGroup(group) => group.activities.into_iter(),
                _ => Vec::new().into_iter(),
            })
            .find(|activity| activity.identity == TranscriptActivityIdentity::Tool(occurrence))
            .ok_or(SessionError::InvalidHistory)?;
        Ok(Some(ToolEvidence {
            cursor,
            number,
            total,
            activity,
        }))
    }

    pub(super) fn tool_capture_page(
        &self,
        cursor: ToolEvidenceCursor,
        occurrence: ToolOccurrence,
        index: usize,
        offset: u64,
    ) -> Result<ToolCapturePage, SessionError> {
        let connection = self.open_file_reader()?;
        let (snapshot, result_entry) = {
            let store = self.lock_store()?;
            let tools = &store.working.context_index;
            let revision = store.working.state.sequence;
            if !cursor.is_current(self.id(), tools.selection, revision) {
                return Err(SessionError::StaleToolEvidence);
            }
            if tools.tool_number(cursor.head, occurrence).is_none() {
                return Err(SessionError::ToolCaptureNotObserved);
            }
            let result_entry =
                tools.tool_batch(occurrence.assistant_entry).results[occurrence.ordinal];
            if result_entry == 0 || result_entry > cursor.cut {
                return Err(SessionError::ToolCaptureNotObserved);
            }
            let snapshot = connection.unchecked_transaction()?;
            self.check_read_snapshot(&snapshot, revision)?;
            (snapshot, result_entry)
        };
        let SessionEntry::Assistant {
            turn,
            message,
            tool_activities,
            ..
        } = read_entry(&snapshot, occurrence.assistant_entry)?
        else {
            return Err(SessionError::InvalidHistory);
        };
        let call = message
            .content
            .iter()
            .filter_map(|part| match part {
                Content::ToolCall(call) => Some(call),
                _ => None,
            })
            .nth(occurrence.ordinal)
            .ok_or(SessionError::InvalidHistory)?;
        let activity = tool_activities
            .get(occurrence.ordinal)
            .filter(|activity| activity.call_id == call.id)
            .ok_or(SessionError::InvalidHistory)?;
        if activity.activity.kind != crate::ToolActivityKind::Command {
            return Err(SessionError::ToolCaptureNotObserved);
        }
        let SessionEntry::ToolResult {
            turn: recorded,
            result,
        } = read_entry(&snapshot, result_entry)?
        else {
            return Err(SessionError::InvalidHistory);
        };
        if recorded != turn || result.call_id != call.id || result.name != call.name {
            return Err(SessionError::InvalidHistory);
        }
        let crate::ToolOutcome::Observed { output, .. } = result.outcome else {
            return Err(SessionError::ToolCaptureNotObserved);
        };
        let retained = output.artifacts.len();
        let capture = output
            .artifacts
            .into_iter()
            .nth(index)
            .ok_or(SessionError::ToolCaptureOutOfRange { index, retained })?;
        let page = artifacts::read_page(&snapshot, &capture, offset, artifacts::PAGE_BYTES)?;
        Ok(ToolCapturePage { capture, page })
    }

    /// Visit top-level tool summaries and saved results, newest first, at one
    /// committed cut. Each callback borrows one result; there is no transcript
    /// projection or raw capture/child scan. The callback runs outside Store
    /// locks and should retain only the data its caller needs.
    pub fn visit_committed_tools(
        &self,
        mut visit: impl FnMut(NonZeroUsize, &TranscriptActivity),
    ) -> Result<(), SessionError> {
        let connection = self.open_file_reader()?;
        let (snapshot, cut, mut head) = {
            let store = self.lock_store()?;
            let cut = store.working.state.sequence;
            let snapshot = connection.unchecked_transaction()?;
            self.check_read_snapshot(&snapshot, cut)?;
            (snapshot, cut, store.working.context_index.tool_head())
        };
        while head != 0 {
            // Batch links and already-committed results are immutable. An
            // append after the pinned WAL cut can fill a zero result slot;
            // never read that newer coordinate from this historical walk.
            let batch = self
                .lock_store()?
                .working
                .context_index
                .tool_batch(head)
                .clone();
            let SessionEntry::Assistant {
                turn,
                message,
                tool_activities,
                termination,
                ..
            } = read_entry(&snapshot, head)?
            else {
                return Err(SessionError::InvalidHistory);
            };
            if tool_activities.len() != batch.results.len() {
                return Err(SessionError::InvalidHistory);
            }
            let mut calls = message.content.iter().rev().filter_map(|part| match part {
                Content::ToolCall(call) => Some(call),
                _ => None,
            });
            for (ordinal, (&entry, stored)) in
                batch.results.iter().zip(&tool_activities).enumerate().rev()
            {
                let call = calls.next().ok_or(SessionError::InvalidHistory)?;
                if call.id != stored.call_id {
                    return Err(SessionError::InvalidHistory);
                }
                let mut activity = TranscriptActivity::admitted(
                    ToolOccurrence {
                        assistant_entry: head,
                        ordinal,
                    },
                    call,
                    stored,
                    &termination,
                );
                if entry != 0 && entry <= cut {
                    match read_entry(&snapshot, entry)? {
                        SessionEntry::ToolResult {
                            turn: recorded,
                            result,
                        } if recorded == turn
                            && result.call_id == call.id
                            && result.name == call.name =>
                        {
                            activity.observe_evidence(result.outcome.evidence())
                        }
                        _ => return Err(SessionError::InvalidHistory),
                    }
                }
                activity.mark_unobserved();
                visit(
                    NonZeroUsize::new(batch.first + ordinal).expect("one-based tool number"),
                    &activity,
                );
            }
            if calls.next().is_some() {
                return Err(SessionError::InvalidHistory);
            }
            head = batch.previous;
        }
        Ok(())
    }

    /// Bounded editable text observed from committed inputs across all branches.
    pub fn recent_prompts(&self) -> Result<Vec<String>, SessionError> {
        Ok(self
            .lock_store()?
            .working
            .context_index
            .prompt_recall
            .snapshot())
    }

    /// Anchor an uninterrupted observed turn without reading journal payloads.
    /// The caller owns event continuity. The index verifies the observed
    /// admission immediately follows the retained transcript and the observed
    /// closure is still the selected idle boundary.
    pub fn observed_turn_checkpoint(
        &self,
        prefix: PresentationCursor,
        admission: u64,
        closure: u64,
    ) -> Result<Option<PresentationCursor>, SessionError> {
        let store = self.lock_store()?;
        let index = &store.working.context_index;
        let revision = store.working.state.sequence;
        if prefix.session != self.id()
            || prefix.selection != index.selection
            || admission <= prefix.revision
            || closure <= admission
            || store.working.state.active.is_some()
            || store.working.state.pending_shell.is_some()
            || index.transcript_checkpoint() != Some(closure)
            || index.transcript_parent(admission) != prefix.through
        {
            return Ok(None);
        }
        Ok(Some(PresentationCursor {
            revision,
            through: closure,
            ..prefix
        }))
    }

    /// Read display facts after a prior idle cut, or rebuild for a different
    /// selection/session. The returned `after` tells which prefix to retain.
    pub fn presentation(
        &self,
        after: Option<PresentationCursor>,
    ) -> Result<SessionPresentation, SessionError> {
        let connection = self.open_file_reader()?;
        let (
            snapshot,
            header,
            revision,
            selection,
            head_entry,
            reasoning,
            unfinished,
            usage,
            selected,
            after,
            checkpoint,
            prompts,
        ) = {
            let store = self.lock_store()?;
            let snapshot = connection.unchecked_transaction()?;
            let header = self.check_read_snapshot(&snapshot, store.working.state.sequence)?;
            let revision = store.working.state.sequence;
            let index = &store.working.context_index;
            let state = &store.working.state;
            let unfinished = if let Some(turn) = state.active {
                let pending_tools = match NonZeroUsize::new(state.pending.len()) {
                    Some(count) => {
                        let first_number = index
                            .tool_number(index.tool_head(), state.pending[0].occurrence)
                            .and_then(NonZeroUsize::new)
                            .ok_or(SessionError::InvalidHistory)?;
                        Some(PendingToolEvidence {
                            count,
                            first_number,
                        })
                    }
                    None => None,
                };
                Some(UnfinishedWork::Turn {
                    turn,
                    pending_tools,
                })
            } else {
                state
                    .pending_shell
                    .as_ref()
                    .map(|shell| UnfinishedWork::Shell {
                        admission_entry: shell.admission_entry,
                    })
            };
            let after = after.filter(|cut| {
                cut.session == header.id
                    && cut.selection == index.selection
                    && cut.revision <= revision
            });
            let (after, selected) = match after.and_then(|cut| index.transcript_after(cut.through))
            {
                Some(selected) => (after, selected),
                None => (
                    None,
                    index
                        .transcript_after(0)
                        .expect("root terminates every ancestry"),
                ),
            };
            let checkpoint = if unfinished.is_some() {
                None
            } else {
                index
                    .transcript_checkpoint()
                    .map(|through| PresentationCursor {
                        session: header.id,
                        selection: index.selection,
                        revision,
                        through,
                    })
            };
            (
                snapshot,
                header,
                revision,
                index.selection,
                index.head(),
                store.working.state.reasoning,
                unfinished,
                index.usage.total(),
                selected,
                after,
                checkpoint,
                index.prompt_recall.snapshot(),
            )
        };
        let transcript = TranscriptProjection::from_selected(
            selected
                .into_iter()
                .map(|entry| Ok::<_, SessionError>((entry, read_entry(&snapshot, entry)?))),
        )?;
        Ok(SessionPresentation {
            id: header.id,
            revision,
            selection,
            head_entry,
            name: header.name,
            reasoning,
            unfinished,
            after,
            checkpoint,
            transcript,
            prompts,
            usage,
        })
    }
}
