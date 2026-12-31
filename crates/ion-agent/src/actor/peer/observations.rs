//! Peer observations have a separate budget from Ion-managed tool effects.
use std::collections::{BTreeMap, HashSet};

use ion_session::{AgentUpdate, OccurrenceId, Seq, ToolFacts, ToolStatus};

pub(super) struct Observations {
    next: OccurrenceId,
    remaining: usize,
    pending: BTreeMap<String, Pending>,
    completed: HashSet<String>,
}

#[derive(Clone)]
struct Pending {
    occ: OccurrenceId,
    tool: String,
    facts: Option<Box<ToolFacts>>,
    output: String,
    reserved: usize,
}

impl Pending {
    fn update(self, id: String, status: Option<ToolStatus>) -> AgentUpdate {
        AgentUpdate::Tool {
            occ: Some(self.occ),
            id,
            tool: self.tool,
            facts: self.facts,
            output: self.output,
            execution: None,
            status,
        }
    }
}

impl Observations {
    pub fn new(seq: Seq) -> Self {
        Self {
            next: OccurrenceId { seq, idx: 0 },
            remaining: 8 * 1024 * 1024,
            pending: BTreeMap::new(),
            completed: HashSet::new(),
        }
    }

    pub fn occurrence(&mut self) -> Option<OccurrenceId> {
        let occ = self.next;
        if occ.idx >= 4096 {
            return None;
        }
        self.next.idx += 1;
        Some(occ)
    }

    pub fn completed(&self, id: &str) -> bool {
        self.completed.contains(id)
    }

    pub fn admit(&mut self, update: &AgentUpdate) -> Option<()> {
        self.remaining = self.remaining.checked_sub(ion_ai::json_len(update).ok()?)?;
        Some(())
    }

    // Return the admitted update and whether clipping forced observation to stop.
    pub fn tool(
        &mut self,
        id: String,
        tool: Option<String>,
        facts: Option<ToolFacts>,
        output: Option<String>,
        success: Option<bool>,
    ) -> Option<(AgentUpdate, bool)> {
        let occ = match self.pending.get(&id) {
            Some(old) => old.occ,
            None if success.is_none() && self.pending.len() >= 256 => return None,
            None => self.occurrence()?,
        };
        let old = self.pending.get(&id);
        // A progress title is only a fallback, not a new path or command.
        let prior = old.and_then(|p| p.facts.as_deref());
        let facts = match facts {
            Some(ToolFacts::Label(_)) if !matches!(prior, None | Some(ToolFacts::Label(_))) => {
                prior.cloned()
            }
            other => other.or_else(|| prior.cloned()),
        };
        let mut snapshot = Pending {
            occ,
            tool: tool
                .or_else(|| old.map(|p| p.tool.clone()))
                .unwrap_or_else(|| "agent".into()),
            facts: facts.map(Box::new),
            output: String::new(),
            reserved: 0,
        };
        let mut output = output
            .or_else(|| old.map(|p| p.output.clone()))
            .unwrap_or_default();
        let room = self.remaining + old.map_or(0, |p| p.reserved);
        if let Some(ok) = success {
            let status = Some(if ok {
                ToolStatus::Ok
            } else {
                ToolStatus::Error
            });
            let mut update = snapshot.update(id.clone(), status);
            let mut base = ion_ai::json_len(&update).ok()?;
            let clipped = base > room;
            if clipped {
                // New metadata alone overflowed. The previous identity with Ok or
                // Error always fits its Unknown reservation. Never lose a known result.
                let mut previous = self.pending.remove(&id)?;
                previous.output.clear();
                update = previous.update(id.clone(), status);
                base = ion_ai::json_len(&update).ok()?;
            }
            self.remaining = room.checked_sub(base)?;
            let clipped = fit(&mut output, &mut self.remaining) || clipped;
            if let AgentUpdate::Tool { output: slot, .. } = &mut update {
                *slot = output;
            }
            self.pending.remove(&id);
            self.completed.insert(id);
            return Some((update, clipped));
        }

        // Before publishing progress, reserve an empty Unknown outcome. Replace
        // the previous snapshot only when both records fit.
        let empty = snapshot
            .clone()
            .update(id.clone(), Some(ToolStatus::Unknown));
        snapshot.reserved = ion_ai::json_len(&empty).ok()?;
        let room = room.checked_sub(snapshot.reserved)?;
        snapshot.output = output;
        let update = snapshot.clone().update(id.clone(), None);
        self.remaining = room.checked_sub(ion_ai::json_len(&update).ok()?)?;
        self.pending.insert(id, snapshot);
        Some((update, false))
    }

    pub fn unfinished(self) -> impl Iterator<Item = AgentUpdate> {
        let mut room = self.remaining;
        self.pending.into_iter().map(move |(id, mut p)| {
            fit(&mut p.output, &mut room);
            p.update(id, Some(ToolStatus::Unknown))
        })
    }
}

fn fit(output: &mut String, room: &mut usize) -> bool {
    let (prefix, used) = ion_ai::json_prefix(output, *room);
    let len = prefix.len();
    let clipped = len < output.len();
    output.truncate(len);
    *room -= used;
    clipped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_metadata_overflow_keeps_the_original_occurrence_and_known_status() {
        let mut obs = Observations::new(Seq(1));
        let (start, _) = obs
            .tool("t".into(), Some("read".into()), None, None, None)
            .unwrap();
        let AgentUpdate::Tool { occ, .. } = start else {
            panic!()
        };
        obs.remaining = 0;
        let (end, clipped) = obs
            .tool("t".into(), Some("x".repeat(4096)), None, None, Some(true))
            .unwrap();
        assert!(clipped);
        assert!(
            matches!(end, AgentUpdate::Tool { occ: end_occ, tool, status: Some(ToolStatus::Ok), .. } if end_occ == occ && tool == "read")
        );
        assert!(obs.completed("t"));
        assert_eq!(obs.unfinished().count(), 0);
    }

    #[test]
    fn refused_progress_does_not_spend_sibling_reservations() {
        let mut obs = Observations::new(Seq(1));
        for id in ["a", "b"] {
            obs.tool(id.into(), None, None, Some("漢\\\n🦀".into()), None)
                .unwrap();
        }
        obs.remaining = 7;
        let available = obs.remaining + obs.pending.values().map(|p| p.reserved).sum::<usize>();
        assert!(
            obs.tool("a".into(), None, None, Some("x".repeat(1000)), None)
                .is_none()
        );
        let ends: Vec<_> = obs.unfinished().collect();
        assert_eq!(
            ends.iter()
                .map(|u| ion_ai::json_len(u).unwrap())
                .sum::<usize>(),
            available
        );
        let previews: Vec<_> = ends
            .into_iter()
            .map(|u| {
                let AgentUpdate::Tool {
                    status: Some(ToolStatus::Unknown),
                    output,
                    ..
                } = u
                else {
                    panic!()
                };
                output
            })
            .collect();
        assert_eq!(previews, ["漢\\\n", ""]);
    }
}
