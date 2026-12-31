use ion_session::{LiveTail, Seq, TurnId};

use super::{Cursor, Entry, LiveRows, Record};

impl Cursor {
    pub(super) fn record(&mut self, rec: &Record) {
        if rec.seq <= self.rev {
            return;
        }
        if let Some(turn) = rec.entry.turn() {
            self.turn = (!matches!(rec.entry, Entry::TurnEnded { .. })).then_some(turn);
        }
        self.rev = rec.seq;
    }
}

impl super::TuiApp {
    pub(super) fn live(
        &mut self,
        turn: TurnId,
        rev: Seq,
        live: impl Into<std::sync::Arc<LiveTail>>,
    ) {
        let stamp = (turn, rev);
        if self.session.active != Some(turn)
            || rev < self.session.transcript.rev()
            || self.session.live_stamp.is_some_and(|old| old > stamp)
        {
            return;
        }
        let live = live.into();
        let old = self.session.transcript.live();
        self.session.live_append &= self.session.live_stamp == Some(stamp)
            && live.text.starts_with(&old.text)
            && live.reasoning.starts_with(&old.reasoning);
        self.session.live_stamp = Some(stamp);
        if !live
            .active_tools
            .iter()
            .map(|t| (t.occ, &t.label))
            .eq(old.active_tools.iter().map(|t| (t.occ, &t.label)))
        {
            self.session.live_dirty = true;
            self.session.scheduler.immediate();
        }
        self.session.transcript.set_live(live);
        self.session.scheduler.stream();
    }

    pub(super) fn clear_live(&mut self) {
        self.session.transcript.set_live(LiveTail::default());
        self.session.live_stamp = None;
        self.session.live_append = false;
        self.session.live_dirty = false;
        self.session.live_rows = LiveRows::default();
        if let Some(search) = &mut self.session.search {
            search.live_changed();
        }
        self.session.viewport.clear_live();
    }

    pub(super) fn sync_status(&mut self, st: &ion_agent::SessionStatus) {
        // A snapshot describes execution, not the disposition of a pending submission.
        self.set_compacting(st.compacting);
        if let Some(turn) = st.active_turn() {
            self.activate(turn);
        } else if let Some(turn) = self.session.active {
            self.settle(turn);
        }
        self.session.operator = st.operator();
        self.session.passive = st.passive();
        if let Some(turn) = st.stopping_turn() {
            self.observe_stop(turn);
        }
    }
}
