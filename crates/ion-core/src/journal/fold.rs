use std::collections::BTreeMap;

use ion_wire::{ContentPart, Message, StopReason};

use super::{ActiveTurnSummary, Entry, JournalHead, PendingIntent, QueuedCall, Record};
use crate::{AttemptId, OccurrenceId, Seq, SessionId, TurnId};

pub fn fold_head(session: SessionId, records: &[Record]) -> JournalHead {
    let mut head = JournalHead {
        session,
        rev: Seq(0),
        next_turn: TurnId(1),
        last_activity_ms: None,
        active: None,
        authority_hash: None,
    };
    let mut batch = Batch::default();
    let mut steered = false;
    for rec in records {
        head.rev = rec.seq;
        head.last_activity_ms = head.last_activity_ms.max(rec.entry.activity());
        if let Entry::TurnStarted { turn, .. } = rec.entry {
            head.next_turn = head.next_turn.max(TurnId(turn.0.saturating_add(1)));
            head.authority_hash = None;
            head.active = Some(ActiveTurnSummary {
                turn,
                next_attempt: AttemptId(1),
                stopping: false,
                pending_intents: Vec::new(),
                unstarted_calls: Vec::new(),
                in_flight_attempt: Some(AttemptId(1)),
            });
            batch = Batch::default();
            steered = false;
            continue;
        }
        let Some(active) = &mut head.active else {
            continue;
        };
        match &rec.entry {
            Entry::SteerAdmitted { turn, .. } if *turn == active.turn => {
                steered |= active.in_flight_attempt.is_some();
            }
            Entry::TurnResumed {
                turn,
                authority_hash,
                ..
            } if *turn == active.turn => {
                if !active.stopping
                    && head.authority_hash.is_some()
                    && active.in_flight_attempt.is_some()
                {
                    active.next_attempt = AttemptId(active.next_attempt.0.saturating_add(1));
                    active.in_flight_attempt = Some(active.next_attempt);
                }
                head.authority_hash = Some(*authority_hash);
                steered = false;
            }
            Entry::AssistantCommitted {
                turn,
                attempt,
                msg,
                stop,
                ..
            } if *turn == active.turn => {
                active.next_attempt = AttemptId(attempt.0.saturating_add(1));
                batch.queued = calls(rec.seq, msg).map(|call| (call.occ, call)).collect();
                active.in_flight_attempt = (!active.stopping
                    && steered
                    && *stop == StopReason::EndTurn
                    && batch.is_empty())
                .then_some(active.next_attempt);
                steered = false;
            }
            Entry::ToolIntent {
                turn,
                occ,
                call_id,
                tool,
                args,
                replay,
            } if *turn == active.turn => {
                batch.queued.remove(occ);
                batch.pending.insert(
                    *occ,
                    PendingIntent {
                        occ: *occ,
                        call_id: call_id.clone(),
                        tool: tool.clone(),
                        args: args.clone(),
                        replay: *replay,
                    },
                );
                active.in_flight_attempt = None;
            }
            Entry::ToolResult { turn, occ, .. } if *turn == active.turn => {
                let resolved =
                    batch.pending.remove(occ).is_some() | batch.queued.remove(occ).is_some();
                if resolved && batch.is_empty() && !active.stopping {
                    active.in_flight_attempt = Some(active.next_attempt);
                }
            }
            Entry::TurnStopRequested { turn, .. } if *turn == active.turn => {
                // The current attempt still has to report completion after cancellation.
                active.stopping = true;
            }
            Entry::TurnEnded { turn, .. } if *turn == active.turn => head.active = None,
            _ => {}
        }
    }
    if let Some(active) = &mut head.active {
        active.pending_intents = batch.pending.into_values().collect();
        active.unstarted_calls = batch.queued.into_values().collect();
    }
    head
}

#[derive(Default)]
struct Batch {
    pending: BTreeMap<OccurrenceId, PendingIntent>,
    queued: BTreeMap<OccurrenceId, QueuedCall>,
}

impl Batch {
    fn is_empty(&self) -> bool {
        self.pending.is_empty() && self.queued.is_empty()
    }
}

pub(crate) fn calls(seq: Seq, msg: &Message) -> impl Iterator<Item = QueuedCall> {
    msg.parts
        .iter()
        .filter_map(|part| match part {
            ContentPart::ToolCall { id, name, args } => Some((id, name, args)),
            _ => None,
        })
        .enumerate()
        .map_while(move |(idx, (id, name, args))| {
            Some(QueuedCall {
                occ: OccurrenceId {
                    seq,
                    idx: u16::try_from(idx).ok()?,
                },
                call_id: id.clone(),
                tool: name.clone(),
                args: args.clone(),
            })
        })
}
