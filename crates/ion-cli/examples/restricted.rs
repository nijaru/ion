//! Credential-free non-coding consumer of the same shared lifecycle as the CLI.
//! Run with a fresh state directory: `cargo run -p ion --example restricted -- STATE`.
use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use anyhow::{Context, Result, anyhow, ensure};
use ion_ai::{
    BoxFuture, Content, Message, ModelRef, ModelResponse, ModelStreamEvent, ResponseTermination,
    Role, Script, ScriptedModelService, ToolCall, ToolSpec, Usage,
};
use ion_app::{
    Application, ApplicationRuntime, ControlUpdate, OperationOutcome, RequestAdmission, Resources,
    SessionCatalog, SessionControl, SessionOptions, SessionSetup, SessionTarget, TurnResult,
};
use ion_core::{
    Agent, AuthorityScope, RequestKey, Session, SessionEntry, ToolDefinition, ToolExecutor,
    ToolOutcome, ToolOutput, ToolRegistration, ToolSource, TurnEndReason, UnfinishedWork,
};
use serde_json::json;
use tokio_util::sync::CancellationToken;

const INSTRUCTIONS: &str =
    "Count the characters using count_chars. No workspace or native tools are available.";

#[derive(Default)]
struct CharacterCounter {
    effects: AtomicUsize,
    pause_after_effect: bool,
    origins: Mutex<Vec<ion_core::ToolOrigin>>,
}
impl ToolSource for CharacterCounter {
    fn registrations(self: Arc<Self>) -> Vec<ToolRegistration> {
        vec![ToolRegistration::new(
            ToolDefinition::external(ToolSpec {
                name: "count_chars".into(),
                description: "Count Unicode scalar values in text.".into(),
                input_schema: json!({"type":"object","additionalProperties":false,"required":["text"],"properties":{"text":{"type":"string"}}}),
            }),
            self,
        )]
    }
}
impl ToolExecutor for CharacterCounter {
    fn execute<'a>(
        &'a self,
        invocation: ion_core::ToolInvocation<'a>,
    ) -> BoxFuture<'a, ToolOutput> {
        let call = invocation.call();
        let stop = invocation.stop().clone();
        let origin = invocation
            .origin()
            .expect("shared control must supply provenance");
        Box::pin(async move {
            match call.arguments.get("text").and_then(|value| value.as_str()) {
                Some(text) => {
                    self.origins.lock().expect("counter origins").push(origin);
                    self.effects.fetch_add(1, Ordering::SeqCst);
                    if self.pause_after_effect {
                        // Owned crash fixture: Core has the intent, not this result.
                        writeln!(std::io::stdout(), "COUNTER_EFFECT")
                            .expect("qualification marker");
                        stop.cancelled().await;
                    }
                    ToolOutput::success(json!(text.chars().count()))
                }
                None => ToolOutput {
                    value: json!("text must be a string"),
                    images: Vec::new(),
                    artifacts: Vec::new(),
                    is_error: true,
                },
            }
        })
    }
}

struct CounterApplication {
    service: Arc<ScriptedModelService>,
    counter: Arc<CharacterCounter>,
}
impl Application for CounterApplication {
    fn resources(&self, cwd: Option<&Path>) -> Result<Resources> {
        ensure!(cwd.is_none(), "counter application needs no workspace");
        Ok(Resources::new(INSTRUCTIONS.into()))
    }
    fn runtime(
        &self,
        _cwd: Option<&Path>,
        model: Option<&ModelRef>,
        _questions: Option<Arc<ion_app::QuestionCustody>>,
    ) -> Result<ApplicationRuntime> {
        let identity = ModelRef {
            provider: "synthetic".into(),
            model: "counter".into(),
        };
        ensure!(
            model.is_none_or(|model| model == &identity),
            "unknown model"
        );
        Ok(ApplicationRuntime::new(Arc::new(
            Agent::new(self.service.clone(), self.counter.clone(), identity).with_recovery_scope(
                AuthorityScope::new("counter-app/principal/environment/routes-v1")?,
            ),
        )))
    }
}
fn response(content: Vec<Content>) -> Script {
    Script::Stream(vec![ModelStreamEvent::Completed(ModelResponse {
        message: Message {
            role: Role::Assistant,
            content,
            provider_replay: None,
        },
        usage: Usage::unknown(),
        termination: ResponseTermination::Completed,
        returned_model: None,
    })])
}

#[tokio::main]
async fn main() -> Result<()> {
    let root = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .context("usage: restricted STATE_DIRECTORY")?,
    );
    let mode = std::env::args_os().nth(2);
    let resume = mode.as_deref() == Some(std::ffi::OsStr::new("--resume"));
    let pause = mode.as_deref() == Some(std::ffi::OsStr::new("--pause-after-effect"));
    ensure!(mode.is_none() || resume || pause, "unknown example mode");
    let scripts = if resume {
        vec![response(vec![Content::Text("2 characters".into())])]
    } else {
        vec![
            response(vec![Content::ToolCall(ToolCall {
                id: "count".into(),
                name: "count_chars".into(),
                arguments: json!({"text":"🦀e"}),
                raw_arguments: None,
            })]),
            response(vec![Content::Text("2 characters".into())]),
        ]
    };
    let service = Arc::new(ScriptedModelService::new(scripts));
    let counter = Arc::new(CharacterCounter {
        pause_after_effect: pause,
        ..CharacterCounter::default()
    });
    let application = Arc::new(CounterApplication {
        service: service.clone(),
        counter: counter.clone(),
    });
    let catalog = SessionCatalog::new(root.clone(), None);
    let target = if resume {
        let saved = catalog.latest()?;
        SessionTarget::Open {
            path: saved.path,
            expected_id: Some(saved.id),
        }
    } else {
        SessionTarget::Create(catalog.new_path()?)
    };
    let key = RequestKey::new("counter-app".into(), "delivery-1".into())?;
    let literal = Message::user_input("Count 🦀e".into(), []);
    let mut control = SessionSetup::open(
        target,
        catalog.clone(),
        application.clone(),
        None,
        SessionOptions::default(),
        CancellationToken::new(),
    )
    .join()
    .await?
    .into_control::<()>();
    let path = control.session().file_path()?.to_owned();
    let session_id = control.session().id();
    let result: Result<()> = async {
        let settlement = if resume {
            // Passive inspection locates the missing result; it never grants
            // continuation. Only this host can attest its configured scope.
            let snapshot = control.snapshot(|_| ()).await?;
            let passive = Session::inspect(&path)?;
            ensure!(snapshot.session.unfinished == passive.unfinished, "inspection cuts disagree");
            let Some(UnfinishedWork::Turn { turn: 1, pending_tools: Some(tools) }) = passive.unfinished else {
                return Err(anyhow!("expected the original Turn with a missing tool result"));
            };
            let entry = usize::try_from(tools.first.assistant_entry.checked_sub(1)
                .context("invalid assistant entry")?)?;
            ensure!(tools.count.get() == 1 && tools.first.ordinal == 0 &&
                matches!(passive.entries.get(entry), Some(SessionEntry::Assistant { turn: 1, message, .. })
                    if message.content.iter().any(|part| matches!(part, Content::ToolCall(call) if call.id == "count"))),
                "inspection did not identify the original call"
            );
            ensure!(!snapshot.state.busy && service.requests().is_empty(), "inspection restarted work");
            let state = control.session().recovery_state()?.context("no recoverable Turn")?;
            let admission = control.resume_turn(state.point, ()).await.map_err(|failure| failure.reason)?;
            loop {
                match control.next().await {
                    ControlUpdate::Settled(result) if result.operation == admission.operation => break result,
                    ControlUpdate::Idle => return Err(anyhow!("continuation ended without settlement")),
                    _ => {}
                }
            }
        } else {
            let RequestAdmission::Started { id, .. } = control
                .submit_request(&key, literal.clone(), ()).await.map_err(|input| input.reason)?
            else {
                return Err(anyhow!("first delivery must start work"));
            };
            ensure!(
                matches!(
                    control.submit_request(&key, literal.clone(), ()).await.map_err(|input| input.reason)?,
                    RequestAdmission::Existing { .. }
                ),
                "redelivery started another operation"
            );
            match control.wait_turn(id).await? {
                TurnResult::Settled(result) => result,
                TurnResult::Returned { input, .. } => return Err(anyhow!("input returned: {:?}", input.reason)),
                TurnResult::Unresolved { input, .. } => return Err(anyhow!("inspect Session {} before retrying", input.session)),
            }
        };
        ensure!(settlement.turn == Some(1), "settled a different Turn");
        let OperationOutcome::Turn(answer) = settlement.outcome else {
            return Err(anyhow!("unexpected operation"));
        };
        ensure!(answer? == "2 characters", "unexpected answer");
        ensure!(control.session().view()?.unfinished.is_none(), "joined Turn still unfinished");
        ensure!(
            counter.effects.load(Ordering::SeqCst) == usize::from(!resume),
            "new work must execute once; continuation must not replay the old tool"
        );
        if !resume {
            let origins = counter.origins.lock().expect("counter origins");
            let origin = origins.first().context("missing executor provenance")?;
            ensure!(origins.len() == 1 && origin.session() == session_id && origin.turn() == 1 && origin.composed_child().is_none(), "incorrect executor identity");
            let view = control.session().view()?;
            ensure!(matches!(&view.entries[usize::try_from(origin.occurrence().assistant_entry.checked_sub(1).context("invalid entry sequence")?)?], SessionEntry::Assistant { turn: 1, message, .. } if message.content.iter().any(|part| matches!(part, Content::ToolCall(call) if call.id == "count"))), "origin does not identify the committed intent");
        }
        let requests = service.requests();
        ensure!(requests.len() == if resume { 1 } else { 2 }, "unexpected model dispatch");
        if resume {
            let view = control.session().view()?;
            ensure!(view.entries.iter().filter(|entry| matches!(entry, SessionEntry::TurnStarted { .. })).count() == 1, "continuation created another Turn");
            ensure!(view.entries.iter().any(|entry| matches!(entry, SessionEntry::ToolResult { result, .. } if matches!(result.outcome, ToolOutcome::Unknown))), "lost observation was not preserved as unknown");
            ensure!(view.entries.iter().any(|entry| matches!(entry, SessionEntry::TurnResumed { .. })), "continuation admission missing");
        }
        for request in requests {
            ensure!(
                request.instructions.as_deref() == Some(INSTRUCTIONS),
                "unexpected instruction inheritance"
            );
            ensure!(
                request.tools.len() == 1 && request.tools[0].name == "count_chars",
                "unexpected tool authority"
            );
        }
        ensure!(control.session().cwd().is_none(), "unexpected workspace");
        Ok(())
    }
    .await;
    close(control, result).await?;
    let mut control = SessionSetup::open(
        SessionTarget::Open {
            path,
            expected_id: Some(session_id),
        },
        catalog,
        application,
        None,
        SessionOptions::default(),
        CancellationToken::new(),
    )
    .join()
    .await?
    .into_control::<()>();
    let result = async {
        let admission = control
            .submit_request(&key, literal, ())
            .await
            .map_err(|input| input.reason)?;
        ensure!(
            matches!(admission, RequestAdmission::Existing { receipt, .. } if receipt.session == session_id && receipt.turn == 1 && receipt.end == Some(TurnEndReason::Completed)),
            "reopen did not reconcile the completed delivery"
        );
        ensure!(
            counter.effects.load(Ordering::SeqCst) == usize::from(!resume)
                && service.requests().len() == if resume { 1 } else { 2 },
            "redelivery executed model/tool work"
        );
        Ok(())
    }.await;
    close(control, result).await?;
    if resume {
        println!(
            "restricted application: explicit continuation completed the original Turn without old tool dispatch"
        );
    } else {
        println!(
            "restricted application: one custom tool effect; durable delivery reconciled after reopen; no coding defaults or workspace"
        );
    }
    Ok(())
}

async fn close(control: SessionControl, mut result: Result<()>) -> Result<()> {
    let mut closing = control.begin_close();
    match closing.join().await {
        Ok(report) => {
            for error in report.cleanup_errors {
                result = close_error(result, error.into());
            }
        }
        Err(error) => result = close_error(result, error),
    }
    result
}

fn close_error(result: Result<()>, error: anyhow::Error) -> Result<()> {
    match result {
        Ok(()) => Err(error),
        Err(primary) => Err(primary.context(format!("shutdown also failed: {error:#}"))),
    }
}
