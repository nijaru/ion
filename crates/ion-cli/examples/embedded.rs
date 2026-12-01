//! A single-prompt SDK client using Ion's shared session-control owner.

use std::{io::Write, path::PathBuf, sync::Arc};

use anyhow::{Context, Result};
use clap::Parser;
use ion_app::{
    CodingApplication, Delivery, Host, OperationOutcome, ReturnReason, SessionControl,
    SessionOptions, SessionTarget, TurnResult, UserInput,
};
use tokio_util::sync::CancellationToken;

#[derive(Parser)]
#[command(about = "Submit one prompt through Ion's embedded SDK; Ctrl-C stops and joins")]
struct Args {
    #[arg(long, default_value = ".")]
    cwd: PathBuf,
    #[arg(long)]
    session: PathBuf,
    #[arg(long)]
    provider: String,
    #[arg(long)]
    model: String,
    prompt: String,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let cwd = args.cwd;
    let host = Arc::new(Host::from_environment()?);
    let selected = host.models().choose(
        Some(ion_ai::ModelRef {
            provider: args.provider,
            model: args.model,
        }),
        None,
        host.credentials(),
    )?;
    let resources = host.resources(&cwd)?;
    let application = CodingApplication::new(host, None);
    let mut preparation = application.open_session(
        SessionTarget::OpenOrCreate(args.session),
        cwd,
        selected,
        SessionOptions::default(),
        resources,
        CancellationToken::new(),
    );
    let setup = preparation.join().await?;
    let mut control = setup.into_application_control::<()>();
    let mut outcome = prompt(&mut control, args.prompt).await;
    match control.begin_close().join().await {
        Ok(report) => {
            for error in report.cleanup_errors {
                outcome = cleanup(outcome, error.into());
            }
        }
        Err(error) => outcome = cleanup(outcome, error),
    }
    let answer = outcome?;
    // A blocking publisher cannot delay joining application-owned work.
    let mut output = std::io::stdout().lock();
    writeln!(output, "{answer}").context("publish committed answer")?;
    output.flush().context("flush committed answer")
}

fn cleanup<T>(outcome: Result<T>, error: anyhow::Error) -> Result<T> {
    match outcome {
        Ok(_) => Err(error),
        Err(primary) => Err(primary.context(format!("shutdown also failed: {error:#}"))),
    }
}

async fn prompt(control: &mut SessionControl, text: String) -> Result<String> {
    // Registration is fallible before admission, not a detached listener task.
    let mut signal = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let id = control
        .submit(
            Delivery::Start,
            UserInput::Prompt {
                text,
                attachments: Vec::new(),
            },
            (),
        )
        .map_err(|rejected| rejected.reason)?;
    let (result, interrupted) = tokio::select! {
        _ = signal.recv() => {
            control.request_stop();
            (control.wait_turn(id).await?, true)
        }
        result = control.wait_turn(id) => (result?, false),
    };
    let answer = match result {
        TurnResult::Settled(settlement) => turn_answer(settlement.outcome),
        TurnResult::Returned { input, settlement } => {
            let reason = match input.reason {
                ReturnReason::Preparation(error) => error,
                ReturnReason::Stopped => ion_core::AgentError::Cancelled.into(),
                reason => anyhow::anyhow!("input not accepted: {reason:?}"),
            };
            let cause = settlement
                .and_then(|settlement| turn_answer(settlement.outcome).err())
                .or(input.preparation_error);
            Err(cause.unwrap_or(reason))
        }
        TurnResult::Unresolved { input, settlement } => {
            let reason = format!(
                "input commit unresolved in Session {}; inspect before retrying",
                input.session
            );
            match turn_answer(settlement.outcome) {
                Ok(_) => Err(anyhow::anyhow!(reason)),
                Err(cause) => Err(cause.context(reason)),
            }
        }
    };
    if answer.is_ok()
        && let Some(owner) = control.owner()
    {
        tokio::select! {
            _ = signal.recv(), if !interrupted => {
                control.request_shutdown();
                return Err(ion_core::AgentError::Cancelled.into());
            }
            result = owner.background().drain() => result?,
        }
    }
    answer
}

fn turn_answer(outcome: OperationOutcome) -> Result<String> {
    match outcome {
        OperationOutcome::Turn(result) => result.map_err(Into::into),
        OperationOutcome::NotDispatched(error) => Err(error),
        _ => anyhow::bail!("expected a coding Turn"),
    }
}
