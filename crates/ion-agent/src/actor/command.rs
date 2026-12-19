use crate::{
    Admission, CloseMode, InterruptReport, RuntimeError, RuntimeProfile, SessionStatus, TurnSummary,
};
use ion_ai::{Message, ModelRef};
use ion_session::{Authority, ExecutionId, OperatorCall, Record, RequestKey, Seq, TurnId};
use std::sync::Arc;
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;
pub(crate) type Reply<T> = oneshot::Sender<Result<T, RuntimeError>>;
pub(super) type ResultSlot<T = TurnSummary> = Option<Result<Arc<T>, RuntimeError>>;
pub(crate) type Settlement<T = TurnSummary> = watch::Receiver<ResultSlot<T>>;
pub(super) type StopReply = watch::Sender<ResultSlot<InterruptReport>>;

// Direct session guards expire at admission. An SDK ticket instead hands
// the same stop signal to the fresh run before publishing its receipt.
pub(crate) enum AdmissionReply<T> {
    Direct(Reply<T>),
    Scheduled {
        stop: CancellationToken,
        tx: watch::Sender<ResultSlot<Admission>>,
    },
}

impl<T> AdmissionReply<T> {
    pub(super) fn send(
        self,
        actor: &mut super::SessionActor,
        out: Result<T, RuntimeError>,
        convert: impl FnOnce(T) -> Result<Admission, RuntimeError>,
    ) -> Result<(), RuntimeError> {
        match self {
            Self::Direct(tx) => super::reply(tx, out),
            Self::Scheduled { stop, tx } => {
                let result = out.and_then(convert);
                if matches!(result, Ok(Admission::Started(_))) {
                    let task = actor.task.as_mut().ok_or_else(|| {
                        ion_session::MachineError::InvalidEvent("missing scheduled run".into())
                    })?;
                    task.scheduled = Some(stop);
                }
                let status = super::check_commit(&result);
                tx.send_replace(Some(result.map(Arc::new)));
                status
            }
        }
    }
}

pub(crate) enum Command {
    LookupSubmission {
        key: RequestKey,
        input: Message,
        tx: Reply<Option<Admission>>,
    },
    Input {
        target: Option<TurnId>,
        guard: Option<CancellationToken>,
        key: Option<RequestKey>,
        input: Message,
        tx: AdmissionReply<Admission>,
    },
    Image {
        model: ModelRef,
        input: Message,
        tx: Reply<crate::Run>,
    },
    Operator {
        call: OperatorCall,
        tx: Reply<Admission>,
    },
    Resume {
        target: ExecutionId,
        cancel: CancellationToken,
        tx: AdmissionReply<Option<crate::Run>>,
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
