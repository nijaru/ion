//! Revision, live tail and subscriptions advance on the same serial queue as
//! commits. A catch-up reader must never subscribe between a page and its tail.
use std::sync::Arc;

use crate::{Notice, Observer};
use ion_session::{Entry, LiveTail, Record, Seq, TurnId};
use tokio::sync::broadcast;

pub(super) struct Publication {
    pub(super) notices: broadcast::Sender<Notice>,
    pub(super) rev: Seq,
    pub(super) turn: Option<TurnId>,
    pub(super) live: Arc<LiveTail>,
}

impl Publication {
    pub(super) fn replace(&mut self, turn: TurnId, tail: LiveTail) {
        if self.turn == Some(turn) {
            self.live = Arc::new(tail);
            self.publish_live();
        }
    }

    pub(super) fn progress(&mut self, turn: TurnId, mut tail: LiveTail) {
        // Dispatch fixes slot order. A sibling's progress must not revive a
        // finished call whose result has already been published.
        let mut active = self.live.active_tools.iter().peekable();
        tail.active_tools
            .retain(|tool| tool.occ.is_none() || active.next_if(|a| a.occ == tool.occ).is_some());
        self.replace(turn, tail);
    }

    pub(super) fn committed(&mut self, rec: &mut Record) {
        self.rev = rec.seq;
        let mut changed = false;
        match &rec.entry {
            Entry::AgentProgress { update, .. } => {
                LiveTail::agent_update(&mut self.live, update);
                changed = true;
            }
            Entry::ToolResult { occ, .. } => {
                changed = LiveTail::finish_tool(&mut self.live, *occ);
            }
            Entry::TurnStarted { turn, .. } | Entry::OperatorStarted { turn, .. } => {
                self.turn = Some(*turn)
            }
            Entry::TurnEnded { .. } => {
                self.turn = None;
                self.live = Arc::default();
            }
            Entry::TurnResumed { .. }
            | Entry::AssistantCommitted { .. }
            | Entry::AgentSetupFailed { .. }
            | Entry::AgentInterrupted { .. }
            | Entry::ModelAborted { .. } => self.live = Arc::default(),
            _ => {}
        }
        rec.redact();
        if self.notices.receiver_count() != 0 {
            let _ = self.notices.send(Notice::Committed(rec.clone()));
        }
        if changed {
            self.publish_live();
        }
    }

    fn publish_live(&self) {
        if self.notices.receiver_count() != 0 {
            let _ = self.notices.send(self.live_notice());
        }
    }

    pub(super) fn live_notice(&self) -> Notice {
        Notice::Live {
            rev: self.rev,
            turn: self.turn,
            tail: self.live.clone(),
        }
    }

    pub(super) fn observe(&self) -> Observer {
        Observer(self.notices.subscribe())
    }
}
