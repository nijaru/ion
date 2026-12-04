use ion_wire::Message;

use crate::{ArtifactRef, Entry, Record, Seq, ToolStatus};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ItemId {
    pub seq: Seq,
    pub sub: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ItemKind {
    User(Message),
    Steer(Message),
    Assistant(Message),
    Tool {
        call_id: String,
        tool: String,
        status: ToolStatus,
        preview: String,
        artifact: Option<ArtifactRef>,
    },
    Compaction {
        covered_through: Seq,
        summary: String,
        pinned: Vec<String>,
    },
    Notice(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub id: ItemId,
    pub kind: ItemKind,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LiveTail {
    pub text: String,
    pub reasoning: String,
    pub active_tools: Vec<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Transcript {
    items: Vec<Item>,
    live: LiveTail,
    rev: Seq,
}

impl Transcript {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn items(&self) -> &[Item] {
        &self.items
    }

    pub fn live(&self) -> &LiveTail {
        &self.live
    }

    pub fn rev(&self) -> Seq {
        self.rev
    }

    pub fn set_live(&mut self, live: LiveTail) {
        self.live = live;
    }

    pub fn apply(&mut self, rec: &Record) -> bool {
        if rec.seq <= self.rev {
            return true;
        }
        if self.rev.0.checked_add(1) != Some(rec.seq.0) {
            return false;
        }

        let kind = match &rec.entry {
            Entry::TurnStarted { input, .. } => Some(ItemKind::User(input.clone())),
            Entry::SteerAdmitted { input, .. } => Some(ItemKind::Steer(input.clone())),
            Entry::AssistantCommitted { msg, .. } => {
                self.live = LiveTail::default();
                Some(ItemKind::Assistant(msg.clone()))
            }
            Entry::ToolResult {
                call_id,
                tool,
                status,
                model_view,
                artifact,
                ..
            } => Some(ItemKind::Tool {
                call_id: call_id.clone(),
                tool: tool.clone(),
                status: *status,
                preview: model_view.clone(),
                artifact: artifact.clone(),
            }),
            Entry::Compaction {
                covered_through,
                summary,
                pinned,
            } => Some(ItemKind::Compaction {
                covered_through: *covered_through,
                summary: summary.clone(),
                pinned: pinned.clone(),
            }),
            Entry::TurnStopRequested { .. } => Some(ItemKind::Notice("Stop requested".into())),
            Entry::TurnEnded { outcome, .. } => {
                self.live = LiveTail::default();
                match outcome {
                    crate::TurnOutcome::Completed => None,
                    crate::TurnOutcome::Stopped => Some(ItemKind::Notice("Turn stopped".into())),
                    crate::TurnOutcome::Failed(err) => Some(ItemKind::Notice(err.clone())),
                    crate::TurnOutcome::MaxTokens => {
                        Some(ItemKind::Notice("Output limit reached".into()))
                    }
                }
            }
            Entry::TurnResumed { .. } => {
                self.live = LiveTail::default();
                None
            }
            Entry::ToolIntent { .. }
            | Entry::ChildToolIntent { .. }
            | Entry::ChildToolObserved { .. }
            | Entry::AuthorityUpdated { .. }
            | Entry::ModelAborted { .. } => None,
        };
        if let Some(kind) = kind {
            self.items.push(Item {
                id: ItemId {
                    seq: rec.seq,
                    sub: 0,
                },
                kind,
            });
        }
        self.rev = rec.seq;
        true
    }
}
