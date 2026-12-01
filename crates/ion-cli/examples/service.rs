//! Credential-free, owner-retained service embedding. No network/auth framework.
//! Run: cargo run -p ion --example service -- STATE_DIRECTORY
use anyhow::{Context, Result, ensure};
use ion_ai::{
    BoxFuture, Content, Message, ModelRef, ModelRequest, ModelResponse, ModelService, ModelStream,
    ModelStreamEvent, ProviderError, ResponseTermination, Role, Script, ScriptedModelService,
    Usage,
};
use ion_app::{
    Application, ApplicationRuntime, ControlObserver, ControlSnapshot, ControlUpdate, Delivery,
    Resources, SessionCatalog, SessionControl, SessionSetup, UpdateSnapshot, UserInput,
};
use ion_core::{Agent, Session, ToolSet, TurnEndReason};
use serde::Serialize;
use std::{
    cell::Cell,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

// Deliberately not Clone/Sync/Deserialize. Snapshots project, never reconstruct it.
#[derive(Serialize)]
struct Metadata {
    correlation: String,
    marker: Cell<u8>,
}
fn metadata(correlation: &str) -> Metadata {
    Metadata {
        correlation: correlation.into(),
        marker: Cell::new(7),
    }
}
fn input(text: &str) -> UserInput {
    UserInput::Message(Message::user_input(text.into(), []))
}
fn identity() -> ModelRef {
    ModelRef {
        provider: "synthetic".into(),
        model: "service".into(),
    }
}

struct Model {
    calls: AtomicUsize,
    permits: Semaphore,
}
impl ModelService for Model {
    fn stream<'a>(
        &'a self,
        request: &'a ModelRequest,
    ) -> BoxFuture<'a, Result<ModelStream, ProviderError>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.permits
                .acquire()
                .await
                .expect("fixture gate stays open")
                .forget();
            let text = "x".repeat(300);
            let mut events = vec![
                ModelStreamEvent::TextDelta {
                    block: 0,
                    text: "x".into()
                };
                300
            ];
            events.push(ModelStreamEvent::Completed(ModelResponse {
                message: Message {
                    role: Role::Assistant,
                    content: vec![Content::Text(text)],
                    provider_replay: None,
                },
                usage: Usage::unknown(),
                termination: ResponseTermination::Completed,
                returned_model: None,
            }));
            ScriptedModelService::new([Script::Stream(events)])
                .stream(request)
                .await
        })
    }
}
struct App(Arc<Model>);
impl Application for App {
    fn resources(&self, cwd: Option<&Path>) -> Result<Resources> {
        ensure!(cwd.is_none(), "workspace-free application");
        Ok(Resources::new(
            "Synthetic service qualification, no tools.".into(),
        ))
    }
    fn runtime(
        &self,
        _cwd: Option<&Path>,
        selected: Option<&ModelRef>,
        _questions: Option<Arc<ion_app::QuestionCustody>>,
    ) -> Result<ApplicationRuntime> {
        ensure!(
            selected.is_none_or(|model| model == &identity()),
            "unknown model"
        );
        Ok(ApplicationRuntime::new(Arc::new(Agent::with_tool_set(
            self.0.clone(),
            Arc::new(ToolSet::new([])),
            identity(),
        ))))
    }
}

// A grant supplied by the trusted embedding AFTER authenticating its caller.
// It is not accepted/deserialized from client payloads. This fixture tests scope
// enforcement, not network authentication. Readers get no control capability.
#[derive(Clone, Copy)]
struct ReadGrant {
    session: uuid::Uuid,
    allowed: bool,
}
struct Query {
    grant: ReadGrant,
    reply: oneshot::Sender<Reply>,
    credit: OwnedSemaphorePermit,
}
struct Reply {
    result: Result<(ControlSnapshot<String>, ControlObserver)>,
    _credit: OwnedSemaphorePermit,
}
#[derive(Clone)]
struct Connection {
    grant: ReadGrant,
    requests: mpsc::Sender<Query>,
    credits: Arc<Semaphore>,
}
impl Connection {
    fn snapshot(&self) -> Result<oneshot::Receiver<Reply>> {
        // One full view may be queued, materializing or held by a stalled reader.
        // No task is spawned per query, and no deferred view/reply list exists.
        let credit = self.credits.clone().try_acquire_owned()?;
        let (reply, receive) = oneshot::channel();
        self.requests
            .try_send(Query {
                grant: self.grant,
                reply,
                credit,
            })
            .map_err(|_| anyhow::anyhow!("inspection queue unavailable"))?;
        Ok(receive)
    }
}

async fn serve(
    mut control: SessionControl<Metadata>,
    mut queries: mpsc::Receiver<Query>,
    stop: CancellationToken,
    shutdown: CancellationToken,
    finish: CancellationToken,
) -> SessionControl<Metadata> {
    let mut completion_revision = 0;
    type Read = BoxFuture<'static, Result<(ControlSnapshot<String>, ControlObserver)>>;
    let mut inspection: Option<(Query, Read)> = None;
    loop {
        let state = control.state();
        let readiness = control.completion_changes();
        tokio::select! {
            _ = readiness.changed(completion_revision) => { completion_revision = readiness.revision(); }
            // Transport output is NEVER awaited here. Stop/closure are separate
            // supervisor capabilities, not queued behind inspection or publication.
            _ = shutdown.cancelled(), if !state.closed => control.request_shutdown(),
            _ = stop.cancelled(), if !state.stop_requested => control.request_stop(),
            _ = finish.cancelled(), if state.shutdown_complete && inspection.is_none() => return control,
            Some(query) = queries.recv(), if inspection.is_none() => {
                let prepared = if query.grant.allowed && query.grant.session == control.session().id() {
                    let observer = control.observe();
                    control.prepare_snapshot(|m| m.correlation.clone()).map(|read| {
                        Box::pin(async move { Ok((read.await?, observer)) }) as Read
                    })
                } else { Err(anyhow::anyhow!("inspection not authorized")) };
                match prepared {
                    Ok(read) => inspection = Some((query, read)),
                    Err(error) => { let _ = query.reply.send(Reply { result: Err(error), _credit: query.credit }); }
                }
            }
            result = async { inspection.as_mut().expect("enabled inspection").1.as_mut().await }, if inspection.is_some() => {
                let (query, _) = inspection.take().expect("completed inspection");
                let _ = query.reply.send(Reply { result, _credit: query.credit });
            }
            _ = async {
                if state.closed { control.join_shutdown().await; }
                else { control.maintain().await; }
            }, if state.busy || (state.closed && !state.shutdown_complete) => {}
        }
    }
}

async fn until(mut ready: impl FnMut() -> bool) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !ready() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .context("fixture did not reach expected boundary")
}

async fn qualify(
    connection: &Connection,
    session: &Session,
    model: &Model,
    stop: &CancellationToken,
    shutdown: &CancellationToken,
) -> Result<()> {
    let mut denied = connection.clone();
    denied.grant.allowed = false;
    ensure!(
        denied.snapshot()?.await?.result.is_err(),
        "unauthorized disclosure"
    );
    let mut early = connection.snapshot()?.await?;
    let (initial, observer) = early
        .result
        .as_mut()
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let first = initial.cursor;
    ensure!(
        initial.state.busy && initial.inputs.len() == 3,
        "missing live custody"
    );
    ensure!(
        matches!(
            observer.next().await,
            Some(ion_app::Observation::Gap { skipped: 0 })
        ),
        "initial resync missing"
    );
    ensure!(
        connection.snapshot().is_err(),
        "stalled reader did not retain inspection credit"
    );
    model.permits.add_permits(1);
    // An unread reply and observer cannot prevent Host follow-up dispatch.
    until(|| model.calls.load(Ordering::SeqCst) == 2).await?;
    ensure!(
        session.view()?.last_end == Some((1, TurnEndReason::Completed)),
        "first Turn failed"
    );
    ensure!(
        matches!(observer.next().await, Some(ion_app::Observation::Gap { skipped }) if skipped > 0),
        "slow observation did not report its gap"
    );
    drop(early); // Detach all external observers while the second Turn is live.
    let reconnected = connection.snapshot()?.await?;
    let (live, _) = reconnected
        .result
        .as_ref()
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    ensure!(
        live.cursor.owner == first.owner
            && matches!(
                live.session.unfinished,
                Some(ion_core::UnfinishedWork::Turn { turn: 2, .. })
            )
            && live.state.busy,
        "disconnect changed execution ownership"
    );
    stop.cancel();
    until(|| {
        session
            .view()
            .is_ok_and(|view| matches!(view.last_end, Some((2, TurnEndReason::Cancelled))))
    })
    .await?;
    drop(reconnected); // Read credit stayed occupied throughout stop/settlement.
    let late = loop {
        let reply = connection.snapshot()?.await?;
        if reply
            .result
            .as_ref()
            .map_err(|error| anyhow::anyhow!("{error}"))?
            .0
            .state
            .busy
        {
            drop(reply);
            tokio::task::yield_now().await;
        } else {
            break reply;
        }
    };
    let (view, _) = late
        .result
        .as_ref()
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    ensure!(
        view.cursor.owner == first.owner && view.cursor.read > first.read,
        "reconnect ordering changed"
    );
    ensure!(
        view.cursor.committed as usize == view.session.entries.len(),
        "invalid committed cut"
    );
    ensure!(view.updates.iter().any(|u| matches!(u, UpdateSnapshot::Returned { input: UserInput::Message(message), metadata, .. } if message == &Message::user_input("literal $ third".into(), []) && metadata == "third")), "returned original missing");
    // Joined shutdown is also independent of blocked snapshot/transport output.
    shutdown.cancel();
    until(|| {
        matches!(
            session.reserve_idle(),
            Err(ion_core::SessionError::Operation(
                ion_core::OperationError::Closed
            ))
        )
    })
    .await?;
    drop(late);
    // Shutdown completion, not just Core idle, is exposed by a replacement read.
    loop {
        let reply = connection.snapshot()?.await?;
        let (view, _) = reply
            .result
            .as_ref()
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        if view.state.shutdown_complete {
            ensure!(
                view.state.closed && !view.state.busy && view.cleanup_errors.is_empty(),
                "incomplete shutdown"
            );
            ensure!(
                view.updates
                    .iter()
                    .filter(|u| matches!(u, UpdateSnapshot::Settled { .. }))
                    .count()
                    == 2,
                "settlements not retained"
            );
            break;
        }
        drop(reply);
        tokio::task::yield_now().await;
    }
    ensure!(
        model.calls.load(Ordering::SeqCst) == 2,
        "stopped follow-up dispatched"
    );
    Ok(())
}

async fn qualify_projection(root: PathBuf) -> Result<()> {
    let model = Arc::new(Model {
        calls: AtomicUsize::new(0),
        permits: Semaphore::new(0),
    });
    let catalog = SessionCatalog::new(root, None);
    let session = Arc::new(Session::create(catalog.new_path()?, None)?);
    let mut control = SessionSetup::new(
        session,
        catalog,
        Arc::new(App(model.clone())),
        None,
        None,
        None,
    )?
    .into_control();
    control
        .submit(Delivery::Start, input("root"), metadata("root"))
        .map_err(|error| error.reason)?;
    let result = async {
        until(|| model.calls.load(Ordering::SeqCst) == 1).await?;
        let steering = control.steering().context("live steering grant")?;
        let mut submitted = None;
        let captured = control
            .snapshot(|original| {
                // Application projection can reenter shared input custody. It still
                // borrows the original non-Clone/non-Sync value, not a reconstruction.
                original.marker.set(8);
                submitted = Some(steering.submit(
                    Message::user_input("from projection".into(), []),
                    metadata("guidance"),
                ));
                original.correlation.clone()
            })
            .await?;
        let receipt = submitted
            .context("root metadata projected")?
            .map_err(|error| error.reason)?;
        ensure!(
            captured.inputs.len() == 1,
            "projection changed its captured cut"
        );
        let next = control
            .snapshot(|original| original.correlation.clone())
            .await?;
        ensure!(
            next.inputs.iter().any(|input| input.id == receipt.id),
            "steering missing from next cut"
        );
        Ok::<_, anyhow::Error>(())
    }
    .await;
    let report = control.shutdown().await;
    let retirements = control.retirements();
    drop(control);
    let resources = retirements.join().await;
    result?;
    resources?;
    ensure!(
        report.cleanup_errors.is_empty(),
        "projection cleanup failed"
    );
    ensure!(
        report.updates.iter().any(|update| matches!(
            update, ControlUpdate::Settled(settlement) if settlement.accepted.iter().any(|input|
                input.metadata.correlation == "root" && input.metadata.marker.get() == 8)
        )),
        "projection did not borrow original metadata"
    );
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let root = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .context("usage: service STATE_DIRECTORY")?,
    );
    qualify_projection(root.join("projection")).await?;
    let model = Arc::new(Model {
        calls: AtomicUsize::new(0),
        permits: Semaphore::new(0),
    });
    let app = Arc::new(App(model.clone()));
    let catalog = SessionCatalog::new(root.clone(), None);
    let path = catalog.new_path()?;
    let session = Arc::new(Session::create(&path, None)?);
    let mut control =
        SessionSetup::new(session.clone(), catalog, app.clone(), None, None, None)?.into_control();
    control
        .submit(Delivery::Start, input("first"), metadata("first"))
        .map_err(|e| e.reason)?;
    control
        .submit(Delivery::FollowUp, input("second"), metadata("second"))
        .map_err(|e| e.reason)?;
    control
        .submit(
            Delivery::FollowUp,
            input("literal $ third"),
            metadata("third"),
        )
        .map_err(|e| e.reason)?;
    let retirements = control.retirements();
    let (requests, queries) = mpsc::channel(1);
    let connection = Connection {
        grant: ReadGrant {
            session: session.id(),
            allowed: true,
        },
        requests,
        credits: Arc::new(Semaphore::new(1)),
    };
    let stop = CancellationToken::new();
    let shutdown = CancellationToken::new();
    let finish = CancellationToken::new();
    let task = tokio::spawn(serve(
        control,
        queries,
        stop.clone(),
        shutdown.clone(),
        finish.clone(),
    ));
    let result = tokio::time::timeout(
        Duration::from_secs(20),
        qualify(&connection, &session, &model, &stop, &shutdown),
    )
    .await;
    // Even a failed/timed-out qualification explicitly stops and joins its owner.
    shutdown.cancel();
    finish.cancel();
    let mut control = task.await?;
    let before = control.snapshot(|_| ()).await?.cursor;
    let report = control.shutdown().await;
    drop(control);
    drop(session);
    let resources = retirements.join().await;
    result.context("service qualification timed out")??;
    resources?;
    ensure!(report.cleanup_errors.is_empty(), "cleanup failed");
    ensure!(report.updates.iter().any(|u| matches!(u, ControlUpdate::Returned(input) if input.metadata.correlation == "third" && input.metadata.marker.get() == 7)), "original metadata lost");
    let reopened = Arc::new(Session::open(path)?);
    let mut replacement = SessionSetup::new(
        reopened,
        SessionCatalog::new(root, None),
        app,
        None,
        None,
        None,
    )?
    .into_control::<Metadata>();
    let after = replacement.snapshot(|_| ()).await?.cursor;
    ensure!(
        after.session == before.session
            && after.owner != before.owner
            && after.committed == before.committed,
        "new owner reused an attachment epoch"
    );
    replacement.shutdown().await;
    let retirements = replacement.retirements();
    drop(replacement);
    retirements.join().await?;
    println!("service attachment smoke passed");
    Ok(())
}
