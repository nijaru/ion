use crate::{
    Admission, CloseMode, InterruptReport, RuntimeError, RuntimeProfile, SessionStatus, TurnSummary,
};
use ion_ai::{Message, ModelRef};
use ion_session::{Authority, OperatorCall, Record, RecoveryProof, RequestKey, Seq, TurnId};
use std::sync::Arc;
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;
pub(crate) type Reply<T> = oneshot::Sender<Result<T, RuntimeError>>;
pub(super) type ResultSlot<T = TurnSummary> = Option<Result<Arc<T>, RuntimeError>>;
pub(crate) type Settlement<T = TurnSummary> = watch::Receiver<ResultSlot<T>>;
pub(super) type StopReply = watch::Sender<ResultSlot<InterruptReport>>;

pub(crate) enum Command {
    Input {
        target: Option<TurnId>,
        guard: Option<CancellationToken>,
        key: Option<RequestKey>,
        input: Message,
        tx: Reply<Admission>,
    },
    Operator {
        call: OperatorCall,
        tx: Reply<Admission>,
    },
    Resume {
        proof: RecoveryProof,
        cancel: CancellationToken,
        tx: Reply<Option<crate::Run>>,
    },
    Wait {
        task: bool,
        turn: TurnId,
        tx: Reply<Settlement>,
    },
    PassiveAuthority {
        tx: Reply<Option<Authority>>,
    },
    ReopenState {
        tx: Reply<ion_session::sqlite::ReopenState>,
    },
    Name {
        tx: Reply<Option<String>>,
    },
    SetName {
        name: Option<String>,
        tx: Reply<()>,
    },
    Status {
        tx: Reply<SessionStatus>,
    },
    Observe {
        tx: Reply<(crate::Observer, SessionStatus)>,
    },
    Settings {
        tx: Reply<crate::SessionSettings>,
    },
    RefreshProviders {
        active: Option<(Arc<dyn crate::ModelProvider>, ModelRef)>,
        summary: Option<(Arc<dyn crate::ModelProvider>, ModelRef)>,
        tx: Reply<()>,
    },
    SetModel {
        provider: Arc<dyn crate::ModelProvider>,
        model: ModelRef,
        context_window: Option<u64>,
        effort: Option<ion_ai::Effort>,
        tools: Option<crate::ToolUpdate>,
        tx: Reply<()>,
    },
    SetCompactionProvider {
        summarizer: Option<(Arc<dyn crate::ModelProvider>, ModelRef)>,
        tools: Option<crate::ToolUpdate>,
        tx: Reply<()>,
    },
    ReloadProfile {
        profile: Arc<RuntimeProfile>,
        tx: Reply<()>,
    },
    SetToolsEnabled {
        tools: Vec<Arc<dyn crate::Tool>>,
        enabled: bool,
        tx: Reply<()>,
    },
    SetAutoCompact {
        enabled: bool,
        tx: Reply<()>,
    },
    SetEffort {
        effort: Option<ion_ai::Effort>,
        tx: Reply<()>,
    },
    Compact {
        instructions: Option<String>,
        cancel: CancellationToken,
        tx: Reply<crate::CompactOutcome>,
    },
    MemoryArtifact {
        id: ion_session::ArtifactId,
        offset: u64,
        len: usize,
        tx: Reply<Vec<u8>>,
    },
    Page {
        after: Seq,
        limit: usize,
        tx: Reply<Vec<Record>>,
    },
}

pub(crate) enum Control {
    Interrupt(StopReply),
    Close(CloseMode),
}
