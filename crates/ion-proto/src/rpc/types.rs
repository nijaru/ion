use ion_agent::CloseMode;
use ion_ai::ImageData;
use ion_session::{ArtifactId, Entry, LiveTail, Record, RequestKey, Seq, TurnId, TurnOutcome};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub id: Option<String>,
    #[serde(flatten)]
    pub cmd: Command,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Command {
    Submit {
        key: Option<RequestKey>,
        text: String,
        #[serde(default)]
        images: Vec<ImageData>,
    },
    /// Wait in FIFO order for task settlement. Only `Admitted` confirms custody.
    FollowUp {
        key: Option<RequestKey>,
        text: String,
        #[serde(default)]
        images: Vec<ImageData>,
    },
    Compact {
        #[serde(alias = "custom_instructions")]
        instructions: Option<String>,
    },
    Steer {
        turn: TurnId,
        key: Option<RequestKey>,
        text: String,
        #[serde(default)]
        images: Vec<ImageData>,
    },
    Interrupt,
    Resume {
        session_id: ion_session::SessionId,
        turn: TurnId,
        expected_generation: u64,
    },
    Entries {
        after: Seq,
        limit: usize,
        max_bytes: Option<usize>,
        #[serde(default)]
        summarize_oversized: bool,
    },
    SetThinking {
        #[serde(with = "effort", alias = "level")]
        effort: Option<ion_ai::Effort>,
    },
    SetName {
        #[serde(deserialize_with = "Option::deserialize")]
        name: Option<String>,
    },
    Status,
    Close {
        #[serde(with = "mode", default)]
        mode: Option<CloseMode>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    Admitted {
        turn: TurnId,
        existing: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<ion_agent::ReceiptStatus>,
    },
    Steered {
        turn: TurnId,
        existing: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<ion_agent::ReceiptStatus>,
    },
    Interrupted {
        cleanup_errors: Vec<String>,
    },
    Resumed {
        turn: Option<TurnId>,
    },
    Entries {
        records: Vec<Record>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        oversized: Vec<OversizedEntry>,
        next_after: Seq,
        truncated_frame: bool,
    },
    Compacted {
        outcome: CompactOutcome,
    },
    ThinkingSet,
    NameSet,
    Status {
        session_id: ion_session::SessionId,
        model: ion_ai::ModelRef,
        #[serde(with = "effort")]
        effort: Option<ion_ai::Effort>,
        name: Option<String>,
        rev: Seq,
        active_turn: Option<TurnId>,
        passive: bool,
        #[serde(default)]
        compacting: bool,
        generation: Option<u64>,
    },
    Closed {
        cleanup_errors: Vec<String>,
    },
    Error {
        code: ErrorCode,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        blocked_seq: Option<Seq>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min_bytes: Option<usize>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OversizedEntry {
    pub seq: Seq,
    pub kind: String,
    pub turn: Option<TurnId>,
    pub bytes: usize,
    pub artifact_id: Option<ArtifactId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactOutcome {
    Compacted,
    LocalFallback,
    NothingToCompact,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidRequest,
    Runtime,
    CommitUncertain,
    Fenced,
    FrameTooLarge,
    HistoryGap,
    EntryTooLarge,
    PageBudget,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reply {
    pub id: Option<String>,
    #[serde(flatten)]
    pub response: Response,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Notification {
    Fatal {
        code: ErrorCode,
        message: String,
    },
    Committed {
        seq: Seq,
        entry: Entry,
    },
    Live {
        /// Committed revision of this provisional snapshot. Equal revisions
        /// replace provisional state; discard only older revisions. Resync
        /// from `Status.rev` after `Lagged`.
        rev: Seq,
        turn: Option<TurnId>,
        #[serde(with = "live")]
        live: std::sync::Arc<LiveTail>,
    },
    Compacting {
        active: bool,
    },
    CompactionFailed {
        message: String,
    },
    TurnSettled {
        turn: TurnId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        continuation: Option<TurnId>,
        outcome: TurnOutcome,
        rev: Seq,
    },
    Lagged {
        dropped: u64,
    },
}

mod effort {
    use ion_ai::Effort;
    use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error};

    pub fn serialize<S: Serializer>(value: &Option<Effort>, s: S) -> Result<S::Ok, S::Error> {
        value.map(Effort::label).serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Effort>, D::Error> {
        Option::<String>::deserialize(d)?
            .map(|label| {
                Effort::levels()
                    .find(|e| e.label() == label)
                    .ok_or_else(|| D::Error::custom("invalid thinking effort"))
            })
            .transpose()
    }
}

mod mode {
    use ion_agent::CloseMode;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum Mode {
        Drain,
        StopAndJoin,
    }

    pub(super) fn serialize<S: Serializer>(
        mode: &Option<CloseMode>,
        ser: S,
    ) -> Result<S::Ok, S::Error> {
        mode.map(|m| match m {
            CloseMode::Drain => Mode::Drain,
            CloseMode::StopAndJoin => Mode::StopAndJoin,
        })
        .serialize(ser)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        de: D,
    ) -> Result<Option<CloseMode>, D::Error> {
        Ok(Option::<Mode>::deserialize(de)?.map(|m| match m {
            Mode::Drain => CloseMode::Drain,
            Mode::StopAndJoin => CloseMode::StopAndJoin,
        }))
    }
}

mod live {
    use ion_session::{ActiveTool, LiveTail};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize, Deserialize)]
    struct Tail<T, U> {
        text: T,
        reasoning: T,
        active_tools: U,
        preview_limited: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry: Option<ion_session::transcript::RetryProgress>,
    }

    pub(super) fn serialize<S: Serializer>(live: &LiveTail, ser: S) -> Result<S::Ok, S::Error> {
        Tail {
            retry: live.retry,
            preview_limited: live.preview_limited(),
            text: live.text.as_str(),
            reasoning: live.reasoning.as_str(),
            active_tools: live
                .active_tools
                .iter()
                .map(|t| t.label.as_str())
                .collect::<Vec<_>>(),
        }
        .serialize(ser)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        de: D,
    ) -> Result<std::sync::Arc<LiveTail>, D::Error> {
        let Tail {
            text,
            reasoning,
            active_tools,
            preview_limited,
            retry,
        } = Tail::<String, Vec<String>>::deserialize(de)?;
        Ok(LiveTail {
            retry,
            // RPC snapshots carry only the aggregate notice. Neither stream
            // can safely be extended from a truncated snapshot.
            text_limited: preview_limited,
            reasoning_limited: preview_limited,
            text,
            reasoning,
            active_tools: active_tools.into_iter().map(ActiveTool::new).collect(),
        }
        .into())
    }
}
