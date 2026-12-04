use crate::{
    ActiveTurnSummary, Entry, JournalError, OccurrenceId, Seq, ToolStatus,
    journal::{ChildIntent, transition},
};

pub(super) fn apply(
    active: &mut ActiveTurnSummary,
    seq: Seq,
    entry: &Entry,
) -> Result<(), JournalError> {
    match entry {
        Entry::ChildToolIntent {
            generation,
            parent,
            tool,
            args,
            replay,
            ..
        } => {
            if active.stopping
                || *generation != active.generation
                || active.policy(tool) != Some(*replay)
                || !args.is_object()
            {
                return Err(transition("invalid child tool dispatch custody"));
            }
            let root = if let Some(p) = active
                .children
                .get(parent)
                .filter(|p| p.generation == *generation)
            {
                p.root
            } else if active
                .pending_intents
                .get(parent)
                .is_some_and(|p| p.generation == *generation)
            {
                *parent
            } else {
                return Err(transition("child tool requires a live parent intent"));
            };
            active.nested_roots.insert(root);
            active.children.insert(
                OccurrenceId { seq, idx: 0 },
                ChildIntent {
                    parent: *parent,
                    root,
                    generation: *generation,
                },
            );
        }
        Entry::ChildToolObserved { occ, status, .. } => {
            if active.children.values().any(|child| child.parent == *occ) {
                return Err(transition("child tool still owns pending calls"));
            }
            let child = active
                .children
                .remove(occ)
                .ok_or_else(|| transition("child observation requires a pending intent"))?;
            if child.generation != active.generation {
                if *status != ToolStatus::Unknown {
                    return Err(transition(
                        "old child intent can only be resolved as unknown",
                    ));
                }
                active.unrecovered -= 1;
            }
        }
        _ => return Err(transition("unexpected child custody record")),
    }
    Ok(())
}
