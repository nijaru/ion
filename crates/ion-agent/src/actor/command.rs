use crate::{Admission, InterruptReport, RuntimeError, RuntimeProfile, SessionStatus, TurnSummary};
use ion_ai::{Message, ModelRef};
use ion_session::{Authority, ExecutionId, OperatorCall, Record, RequestKey, Seq, TurnId};
use std::sync::Arc;
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;
pub(crate) type Reply<T> = oneshot::Sender<Result<T, RuntimeError>>;
pub(super) type ResultSlot<T = TurnSummary> = Option<Result<Arc<T>, RuntimeError>>;
pub(crate) type Settlement<T = TurnSummary> = watch::Receiver<ResultSlot<T>>;
/// The result survives the sender and any cancelled wait. Copy only the Arc
/// under the watch lock, never a potentially large answer or child report.
pub(crate) async fn settled<T>(
    mut rx: Settlement<T>,
    closed: impl FnOnce() -> RuntimeError,
) -> Result<Arc<T>, RuntimeError> {
    let result = rx
        .wait_for(Option::is_some)
        .await
        .ok()
        .and_then(|slot| slot.clone());
    result.unwrap_or_else(|| Err(closed()))
}

pub(crate) type StopReply = watch::Sender<ResultSlot<InterruptReport>>;

pub(crate) enum Reconfigure {
    Providers {
        active: Option<(Arc<dyn crate::ModelProvider>, ModelRef)>,
        summary: Option<(Arc<dyn crate::ModelProvider>, ModelRef)>,
        tools: Option<crate::ToolUpdate>,
    },
    Model {
        backend: crate::ExecutionBackend,
        model: ModelRef,
        context_window: Option<u64>,
        effort: Option<ion_ai::Effort>,
        tools: Option<crate::ToolUpdate>,
    },
    Assignment(Arc<RuntimeProfile>, crate::CatalogHandle),
    Reload(Arc<RuntimeProfile>),
    Update(crate::ToolUpdate),
    Tools {
        tools: Vec<Arc<dyn crate::Tool>>,
        enabled: bool,
    },
}

pub(crate) enum AdmissionGuard {
    BeforeCommit(CancellationToken),
    StopRacingCommit(CancellationToken),
}

pub(crate) enum InputTarget {
    Fresh,
    Turn(TurnId),
    Run(uuid::Uuid),
}

pub(crate) enum Command {
    Message {
        mail: ion_session::Mail,
        text: String,
        closed: CancellationToken,
        cancel: CancellationToken,
        tx: Reply<()>,
    },
    LookupSubmission {
        key: RequestKey,
        input: Message,
        tx: Reply<Option<Admission>>,
    },
    Input {
        target: InputTarget,
        guard: Option<AdmissionGuard>,
        key: Option<RequestKey>,
        input: Message,
        tx: Reply<Admission>,
    },
    Image {
        model: ModelRef,
        text: String,
        image: ion_ai::ImageData,
        tx: Reply<crate::Run>,
    },
    Operator {
        call: OperatorCall,
        tx: Reply<Admission>,
    },
    Resume {
        target: ExecutionId,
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
    HandoffExcerpt {
        tx: Reply<Option<String>>,
    },
    BeginConversation {
        excerpt: Option<String>,
        tx: Reply<()>,
    },
    Settings {
        tx: Reply<crate::SessionSettings>,
    },
    Reconfigure {
        change: Reconfigure,
        tx: Reply<()>,
    },
    SetAutoCompact {
        enabled: bool,
        tx: Reply<()>,
    },
    SetEffort {
        run: Option<uuid::Uuid>,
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
