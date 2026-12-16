use ion_core::{LiveTail, Seq, TurnId};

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
        if self.active != Some(turn)
            || rev < self.transcript.rev()
            || self.live_stamp.is_some_and(|old| old > stamp)
        {
            return;
        }
        let live = live.into();
        let old = self.transcript.live();
        self.live_append &= self.live_stamp == Some(stamp)
            && live.text.starts_with(&old.text)
            && live.reasoning.starts_with(&old.reasoning);
        self.live_stamp = Some(stamp);
        if !live
            .active_tools
            .iter()
            .map(|t| &t.label)
            .eq(old.active_tools.iter().map(|t| &t.label))
        {
            if let Some(crate::view::Anchor::LiveTail { row }) = self.viewport.anchor()
                && self.live_rows.is_tool_row(row)
            {
                self.viewport.clear_live();
            }
            self.live_dirty = true;
            self.scheduler.immediate();
        }
        if !live.text.is_empty() {
            self.seal_open_group();
        }
        self.transcript.set_live(live);
        self.scheduler.stream();
    }

    pub(super) fn clear_live(&mut self) {
        self.transcript.set_live(LiveTail::default());
        self.live_stamp = None;
        self.live_append = false;
        self.live_dirty = false;
        self.live_rows = LiveRows::default();
        if let Some(search) = &mut self.search {
            search.live_changed();
        }
        self.viewport.clear_live();
    }

    pub(super) fn sync_status(&mut self, st: &ion_runtime::SessionStatus) {
        self.admission_failed();
        self.set_compacting(st.compacting);
        if let Some(turn) = st.active_turn() {
            self.activate(turn);
        } else if let Some(turn) = self.active {
            self.settle(turn);
        }
        self.operator = st.operator();
        self.passive = st.passive();
    }
}
