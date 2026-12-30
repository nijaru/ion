//! Live shell commands belong to one open session, never to a shared tool
//! catalog or a journal PID. Only the process driver can report settlement.
use crate::{Policy, ToolContext, ToolError, ToolOutcome, ToolOutput};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

type Outcome = Result<ToolOutput, ToolError>;
type Input = (String, oneshot::Sender<Result<(), String>>);

#[derive(Clone, Default)]
pub(super) struct Commands(Arc<Mutex<Table>>);

/// A process snapshot carries no control token or process identifier.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManagedCommand {
    pub id: Uuid,
    pub state: CommandState,
    pub label: Option<String>,
    pub tail: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandState {
    Running,
    Collecting,
    Stopping,
    /// The driver returned. Only collection establishes its outcome.
    Finished,
}

// Do not extend task ownership if the actor disappears unexpectedly.
pub(crate) struct CommandView(std::sync::Weak<Mutex<Table>>);

impl CommandView {
    pub(crate) fn snapshot(&self) -> Vec<ManagedCommand> {
        let Some(table) = self.0.upgrade().map(Commands) else {
            return Vec::new();
        };
        let mut rows = Vec::new();
        for (&id, cmd) in &table.lock().entries {
            let label = match &cmd.origin {
                Origin::Direct { label, .. } => Some(label.clone()),
                _ => None,
            };
            let tail = cmd.tail.lock().unwrap_or_else(|e| e.into_inner());
            let start = tail.ceil_char_boundary(tail.len().saturating_sub(1024));
            rows.push(ManagedCommand {
                id,
                label,
                state: cmd.state(),
                tail: tail[start..].to_owned(),
            });
        }
        rows.sort_unstable_by_key(|c| c.id);
        rows
    }

    pub(crate) fn request_stop(&self, id: Uuid) -> bool {
        let Some(table) = self.0.upgrade().map(Commands) else {
            return false;
        };
        let Some(cmd) = table.lock().entries.get(&id).cloned() else {
            return false;
        };
        if matches!(cmd.state(), CommandState::Finished | CommandState::Stopping) {
            return false;
        }
        cmd.stop.cancel();
        true
    }
}

#[derive(Default)]
struct Table {
    closed: bool,
    entries: HashMap<Uuid, Arc<Command>>,
}

impl Table {
    // Keep room for another batch while the previous results await collection.
    // Never evict a result: even a finished task may carry a cleanup failure.
    fn admit(&self, policy: &Policy) -> Result<(), ToolError> {
        const LIVE: usize = 8;
        if self.entries.len() < LIVE {
            return Ok(());
        }
        let mut live = 0;
        let mut ids = Vec::new();
        for (id, cmd) in &self.entries {
            // A collector holds the command’s task lock while waiting.
            // Count that slot as active until its state is observable.
            let finished = cmd.state() == CommandState::Finished;
            if !finished {
                live += 1;
            }
            if cmd.origin.model() && &cmd.policy == policy {
                ids.push((!finished, id));
            }
        }
        if live < LIVE && self.entries.len() < 2 * LIVE {
            return Ok(());
        }
        let advice = if ids.is_empty() {
            "No model commands are accessible under the current policy. Ask the operator to free a command slot."
        } else {
            "Poll with command_id to collect a result before launching another command."
        };
        ids.sort_unstable();
        let mut msg = format!(
            "Command limit reached ({live} active, {} uncollected). {advice}",
            self.entries.len() - live
        );
        for (running, id) in ids {
            let status = if running { "active" } else { "finished" };
            msg.push_str(&format!("\n{status}: {id}"));
        }
        Err(ToolError::Failed(msg))
    }
}

#[tokio::test]
async fn command_limits_preserve_finished_results_and_only_expose_model_handles() {
    let mut table = Table::default();
    let policy = Policy::default();
    for i in 0..16 {
        assert!(table.admit(&policy).is_ok());
        let task = tokio::spawn(async { Ok(ToolOutput::default()) });
        while !task.is_finished() {
            tokio::task::yield_now().await;
        }
        table.entries.insert(
            Uuid::from_u128(i.into()),
            Arc::new(Command {
                origin: match i {
                    0 | 8 => Origin::Operator,
                    2 => Origin::Indirect,
                    _ => Origin::Direct {
                        at: ion_session::Seq(i),
                        label: String::new(),
                    },
                },
                policy: Policy {
                    worktree: matches!(i, 1 | 8),
                    ..policy.clone()
                },
                stop: CancellationToken::new(),
                tail: Arc::default(),
                input: mpsc::channel(1).0,
                task: tokio::sync::Mutex::new(Some(task)),
            }),
        );
    }
    let Err(ToolError::Failed(message)) = table.admit(&policy) else {
        panic!("unbounded results")
    };
    assert!(message.contains(&format!("finished: {}", Uuid::from_u128(2))));
    for i in 0..2 {
        assert!(!message.contains(&Uuid::from_u128(i).to_string()));
    }
    table.entries.retain(|id, _| id.as_u128() >= 8);
    let mut collectors = Vec::new();
    for cmd in table.entries.values() {
        collectors.push(cmd.task.lock().await);
    }
    let Err(ToolError::Failed(message)) = table.admit(&policy) else {
        panic!("unbounded active commands")
    };
    assert!(message.contains("Poll with command_id"));
    let changed = Policy {
        worktree: true,
        ..policy.clone()
    };
    let Err(ToolError::Failed(message)) = table.admit(&changed) else {
        panic!("policy change bypassed the command limit")
    };
    assert!(
        message.contains("8 active") && message.contains("operator"),
        "{message}"
    );
    assert!(!message.contains("command_id"));
    for id in table.entries.keys() {
        assert!(!message.contains(&id.to_string()));
    }
    drop(collectors);
    assert!(table.admit(&policy).is_ok());
}

enum Action {
    Launch(oneshot::Receiver<()>),
    Wait,
    Input(String),
    Stop,
}

// A script can throw or suppress its result after yielding a command. The
// session still owes collection, even though the computed arguments and
// output are private to the script.
enum Origin {
    Operator,
    Direct { at: ion_session::Seq, label: String },
    Indirect,
}

impl Origin {
    fn model(&self) -> bool {
        !matches!(self, Self::Operator)
    }

    fn from_scope(scope: &super::Scope) -> Self {
        if scope.operator {
            Self::Operator
        } else if scope.tool_depth == 0
            && let Some(label) = &scope.command
        {
            Self::Direct {
                at: scope.occ.seq,
                label: label.clone(),
            }
        } else {
            Self::Indirect
        }
    }
}

struct Command {
    origin: Origin,
    policy: Policy,
    stop: CancellationToken,
    tail: Arc<Mutex<String>>,
    input: mpsc::Sender<Input>,
    task: tokio::sync::Mutex<Option<JoinHandle<Outcome>>>,
}

impl Command {
    fn state(&self) -> CommandState {
        let task = self.task.try_lock();
        if task
            .as_ref()
            .is_ok_and(|slot| slot.as_ref().is_some_and(JoinHandle::is_finished))
        {
            CommandState::Finished
        } else if self.stop.is_cancelled() {
            CommandState::Stopping
        } else if task.is_err() {
            CommandState::Collecting
        } else {
            CommandState::Running
        }
    }

    async fn join(&self) -> Option<String> {
        let task = self.task.lock().await.take()?;
        match task.await {
            Err(e) => Some(e.to_string()),
            Ok(Err(ToolError::Cleanup(e))) => Some(e),
            _ => None,
        }
    }

    async fn join_settlement(
        &self,
        already_stopped: bool,
    ) -> Option<(crate::CommandDisposition, Option<String>)> {
        use crate::CommandDisposition;
        let task = self.task.lock().await.take()?;
        let out = match task.await {
            Ok(Ok(out)) => {
                let disposition = match out.outcome {
                    ToolOutcome::Success => CommandDisposition::Exited,
                    ToolOutcome::Failure => CommandDisposition::Failed,
                    ToolOutcome::Interrupted => {
                        if already_stopped {
                            CommandDisposition::PreviouslyStopped
                        } else {
                            CommandDisposition::InterruptedOnClose
                        }
                    }
                    ToolOutcome::Yielded(_) | ToolOutcome::StopRequested(_) => {
                        CommandDisposition::Unknown
                    }
                };
                (disposition, None)
            }
            Ok(Err(ToolError::Cleanup(e))) => (CommandDisposition::Unknown, Some(e)),
            Ok(Err(ToolError::Unknown(_))) => (CommandDisposition::Unknown, None),
            Ok(Err(ToolError::Cancelled)) => {
                let disposition = if already_stopped {
                    CommandDisposition::PreviouslyStopped
                } else {
                    CommandDisposition::InterruptedOnClose
                };
                (disposition, None)
            }
            Ok(Err(_)) => (CommandDisposition::Failed, None),
            Err(e) => (CommandDisposition::Unknown, Some(e.to_string())),
        };
        Some(out)
    }
}

// Until the caller receives a command ID there is no later collector.
// A dropped launch must retain tool custody through process settlement.
struct Launch<'a> {
    commands: &'a Commands,
    id: Uuid,
    guard: Option<super::EffectGuard>,
    runtime: tokio::runtime::Handle,
}

impl Drop for Launch<'_> {
    fn drop(&mut self) {
        let Some(guard) = self.guard.take() else {
            return;
        };
        let cmd = self.commands.lock().entries.get(&self.id).cloned();
        if let Some(cmd) = cmd {
            cmd.stop.cancel();
            let commands = self.commands.clone();
            let id = self.id;
            self.runtime.spawn(async move {
                if let Some(err) = cmd.join().await {
                    guard.record_cleanup(err);
                }
                commands.lock().entries.remove(&id);
            });
        }
    }
}

impl Drop for Command {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

/// Process-side endpoints. Draining output must continue while input blocks.
pub struct CommandIo {
    pub stop: CancellationToken,
    tail: Arc<Mutex<String>>,
    input: mpsc::Receiver<Input>,
    ready: oneshot::Sender<()>,
}

impl CommandIo {
    /// Signal only after launch succeeded and the process group is owned.
    pub fn started(self) -> (mpsc::Receiver<Input>, impl Fn(String)) {
        let _ = self.ready.send(());
        (self.input, move |text| {
            *self.tail.lock().unwrap_or_else(|e| e.into_inner()) = text
        })
    }
}

impl Commands {
    pub(super) fn view(&self) -> CommandView {
        CommandView(Arc::downgrade(&self.0))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Table> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    // A checkpoint can drop the launch receipt while the session still owns
    // the command. Never reconstruct live handles from historical output.
    pub(super) fn reminder(
        &self,
        records: &[ion_session::Record],
        policy: &Policy,
        tool: &str,
    ) -> Option<[String; 2]> {
        // The index evicts only a covered prefix. A launch before the
        // first retained record no longer has its original tool exchange.
        let first = records.first()?.seq;
        let table = self.lock();
        let mut launches: Vec<_> = table
            .entries
            .iter()
            .filter_map(|(id, cmd)| {
                if &cmd.policy != policy {
                    return None;
                }
                match &cmd.origin {
                    Origin::Direct { at, label } if *at < first => Some((id, label.as_str())),
                    // There may never have been a model-visible launch receipt.
                    Origin::Indirect => Some((id, "via tool")),
                    _ => None,
                }
            })
            .collect();
        if launches.is_empty() {
            return None;
        }
        launches.sort_unstable();
        // Treat command previews as quoted data, never as new instructions.
        let mut labeled =
            format!("[Uncollected {tool} commands (command_id: preview). Poll before retrying.");
        let mut ids = Vec::new();
        for (id, label) in launches {
            labeled.push_str(&format!("\n{id}: {}", serde_json::json!(label)));
            ids.push(id.to_string());
        }
        labeled.push(']');
        Some([
            labeled,
            format!(
                "[Uncollected {tool} command IDs in this session: {}. Poll with command_id before retrying.]",
                ids.join(", ")
            ),
        ])
    }

    pub(super) async fn close(&self, report: &mut crate::CloseReport) {
        let commands = {
            let mut table = self.lock();
            table.closed = true;
            std::mem::take(&mut table.entries)
        };
        let mut tracked = Vec::with_capacity(commands.len());
        for (id, cmd) in commands {
            let already_stopped = cmd.stop.is_cancelled();
            cmd.stop.cancel();
            tracked.push((id, cmd, already_stopped));
        }
        tracked.sort_unstable_by_key(|(id, _, _)| *id);
        for (id, cmd, already_stopped) in tracked {
            if let Some((disposition, err)) = cmd.join_settlement(already_stopped).await {
                if let Some(err) = err {
                    report.cleanup_errors.push(err);
                }
                report.commands.push(crate::CommandSettlement {
                    id,
                    model_launched: cmd.origin.model(),
                    disposition,
                });
            }
        }
    }
}

impl ToolContext {
    fn command_scope(&self) -> Result<(&super::Scope, super::EffectGuard), ToolError> {
        let scope = self
            .scope
            .as_ref()
            .ok_or_else(|| ToolError::Denied("managed commands require an open session".into()))?;
        Ok((scope, scope.tracker.register()?))
    }

    pub async fn start_command<F, Fut>(&self, wait: Duration, run: F) -> Outcome
    where
        F: FnOnce(CommandIo) -> Fut + Send + 'static,
        Fut: Future<Output = Outcome> + Send + 'static,
    {
        let (scope, guard) = self.command_scope()?;
        let commands = &scope.commands;
        let id = Uuid::now_v7();
        let (ready, started) = oneshot::channel();
        let cmd = {
            let mut table = commands.lock();
            if table.closed {
                return Err(ToolError::Cancelled);
            }
            table.admit(&self.policy)?;
            if self.cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let (input, rx) = mpsc::channel(1);
            let stop = CancellationToken::new();
            let tail = Arc::default();
            let io = CommandIo {
                stop: stop.clone(),
                tail: Arc::clone(&tail),
                input: rx,
                ready,
            };
            let task = tokio::spawn(async move { run(io).await });
            let cmd = Arc::new(Command {
                origin: Origin::from_scope(scope),
                policy: self.policy.clone(),
                stop,
                tail,
                input,
                task: tokio::sync::Mutex::new(Some(task)),
            });
            table.entries.insert(id, cmd.clone());
            cmd
        };
        let mut launch = Launch {
            commands,
            id,
            guard: Some(guard),
            runtime: tokio::runtime::Handle::current(),
        };
        let result = commands
            .collect(id, cmd, wait, Action::Launch(started), &self.cancel)
            .await;
        match launch.guard.take() {
            Some(guard) => guard.finish(result),
            None => result,
        }
    }

    pub async fn interact_command(
        &self,
        id: &str,
        input: Option<String>,
        stop: bool,
        wait: Duration,
    ) -> Outcome {
        let (scope, guard) = self.command_scope()?;
        let commands = &scope.commands;
        let missing = || ToolError::Failed("No such command in this open session".into());
        let id = Uuid::try_parse(id).map_err(|_| missing())?;
        let cmd = commands
            .lock()
            .entries
            .get(&id)
            .cloned()
            .ok_or_else(missing)?;
        if !scope.operator && !cmd.origin.model() {
            return Err(missing());
        }
        if cmd.policy != self.policy {
            return Err(ToolError::Denied("command policy changed".into()));
        }
        if self.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let action = match (stop, input) {
            (true, None) => Action::Stop,
            (false, Some(text)) => Action::Input(text),
            (false, None) => Action::Wait,
            (true, Some(_)) => {
                return Err(ToolError::InvalidArgs(
                    "cannot stop and send input together".into(),
                ));
            }
        };
        guard.finish(commands.collect(id, cmd, wait, action, &self.cancel).await)
    }
}

impl Commands {
    async fn collect(
        &self,
        id: Uuid,
        cmd: Arc<Command>,
        wait: Duration,
        action: Action,
        cancel: &CancellationToken,
    ) -> Outcome {
        let mut slot = cmd
            .task
            .try_lock()
            .map_err(|_| ToolError::Failed("Command already being collected".into()))?;
        let task = slot
            .as_mut()
            .ok_or_else(|| ToolError::Failed("Command already collected".into()))?;
        // Claim the sole collector before touching stdin. Cancellation of a
        // poll releases the slot, not the command. An interrupted launch has
        // not returned an ID yet, so it must stop and join instead.
        let mut ready = None;
        match action {
            Action::Launch(started) => ready = Some(started),
            Action::Wait => {}
            Action::Stop => cmd.stop.cancel(),
            Action::Input(text) => {
                let (tx, rx) = oneshot::channel();
                cmd.input
                    .try_send((text, tx))
                    .map_err(|_| ToolError::Failed("Command input busy or closed".into()))?;
                tokio::select! {
                    result = rx => result.map_err(|_| ToolError::Unknown("command exited during input".into()))?.map_err(ToolError::Failed)?,
                    () = cancel.cancelled() => return Err(ToolError::Unknown("command input delivery interrupted".into())),
                }
            }
        }
        let launching = ready.is_some();
        let result = tokio::select! {
            biased;
            result = &mut *task => result,
            () = cancel.cancelled() => {
                if !launching { return Err(ToolError::Cancelled); }
                cmd.stop.cancel();
                (&mut *task).await
            }
            // Readiness gates only the yield timer. A worker may need the
            // stop signal to finish startup, and a failed launch has no ID to yield.
            true = async {
                if let Some(started) = ready && started.await.is_err() {
                    return false;
                }
                tokio::time::sleep(wait).await;
                true
            } => {
                let (state, outcome) = if cmd.stop.is_cancelled() {
                    ("Stopping", ToolOutcome::StopRequested(id))
                } else {
                    ("Running", ToolOutcome::Yielded(id))
                };
                let tail = cmd.tail.lock().unwrap_or_else(|e| e.into_inner());
                let model_view = format!("{state}: command_id={id}\nLatest output:\n{tail}");
                let evidence = ion_session::ToolEvidence::command(ion_session::CommandReceipt {
                    id: Some(id.to_string()), ..Default::default()
                });
                return Ok(ToolOutput { model_view, outcome, evidence, ..Default::default() });
            }
        };
        slot.take();
        self.lock().entries.remove(&id);
        let mut out = result.map_err(|e| ToolError::Cleanup(e.to_string()))??;
        // Neither close nor an abandoned launch publishes a command result.
        if let Some(retain) = out.capture.as_mut().and_then(|c| c.on_collect.take()) {
            retain()?;
        }
        out.evidence.identify_command(id.to_string());
        Ok(out)
    }
}
