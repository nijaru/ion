use std::{
    io::{self, IsTerminal},
    path::PathBuf,
    process::ExitCode,
    sync::Arc,
    time::Duration,
};

use clap::Parser;
use ion_coding::{ChildEnv, prompt::WorkspacePrompt};
use ion_proto::stdio;
use ion_runtime::{
    Agent, CompactTool, Endpoint, HttpProvider, Input, ModelId, ModelRef, Notice, Outcome,
    ProviderId, RequestKey, Runtime, TurnOutcome, WireFormat,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
use url::Url;

#[path = "../terminal_text.rs"]
mod terminal_text;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Experimental local coding agent. Uses a loopback Chat Completions server.
#[derive(Parser)]
struct Args {
    #[arg(long, default_value = "http://127.0.0.1:8080/v1")]
    endpoint: Url,
    #[arg(long, default_value = "local")]
    model: String,
    /// Without this option, history lives only in memory.
    #[arg(long)]
    session: Option<PathBuf>,
    /// Resume interrupted work instead of starting a new prompt.
    #[arg(long,requires="session",conflicts_with_all=["prompt","key"])]
    recover_turn: bool,
    /// Use inspection tools only. The default also permits edits and shell commands.
    #[arg(long)]
    read_only: bool,
    #[arg(short = 'p', long)]
    print: bool,
    /// Emit newline-delimited journal records, live previews and the final result.
    #[arg(long)]
    json: bool,
    /// Stable submission key. A retry returns the original receipt without replay.
    #[arg(long,requires_all=["session","json"])]
    key: Option<String>,
    prompt: Option<String>,
}

#[tokio::main]
async fn main() -> ExitCode {
    match run(Args::parse()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!(
                "ion-next: {}",
                terminal_text::Filter::default().strip(&err.to_string())
            );
            ExitCode::FAILURE
        }
    }
}

async fn run(args: Args) -> Result<()> {
    match args.endpoint.host() {
        Some(url::Host::Ipv4(ip)) if ip.is_loopback() => {}
        Some(url::Host::Ipv6(ip)) if ip.is_loopback() => {}
        Some(url::Host::Domain("localhost")) => {}
        _ => return Err("--endpoint must be a loopback URL".into()),
    }
    let provider = HttpProvider::new(Endpoint {
        wire: WireFormat::ChatCompletions,
        base_url: args.endpoint,
        api_key: None,
        headers: vec![],
        chat_token_field: None,
    })?;
    let model = ModelRef {
        provider: ProviderId("local".into()),
        model: ModelId(args.model),
    };
    let mut tools = if args.read_only {
        ion_coding::read_only_tools()
    } else {
        ion_coding::base_tools_with_env(ChildEnv::default())
    };
    tools.push(Arc::new(CompactTool));
    let mut runtime = Runtime::builder(provider, model).tools(tools).build()?;
    let cfg = runtime.profile();
    let (system, warnings) = WorkspacePrompt::default().render(cfg.cwd(), &cfg.tools)?;
    for warning in warnings {
        eprintln!("{}", terminal_text::Filter::default().strip(&warning));
    }
    let mut profile = (**cfg).clone();
    profile.system = vec![system];
    runtime = Runtime::new(profile);
    let interactive = !args.print
        && !args.json
        && !args.recover_turn
        && args.prompt.is_none()
        && io::stdin().is_terminal()
        && io::stdout().is_terminal();
    let mut agent = match args.session {
        Some(path) if args.recover_turn => Agent::existing(&runtime, path).await?,
        Some(path) => Agent::saved(&runtime, path).await?,
        None => Agent::memory(&runtime).await?,
    };
    if interactive {
        let session = agent.into_session().map_err(|_| "agent already running")?;
        let result = ion_tui::run_terminal_with_mode(&session, ion_tui::Mode::Fullscreen).await;
        let report = session
            .close_with(ion_runtime::CloseMode::StopAndJoin)
            .await?;
        if !report.cleanup_errors.is_empty() {
            return Err(report.cleanup_errors.join("\n").into());
        }
        return Ok(result?);
    }
    let result = tokio::select! {
        biased;
        stop = shutdown() => {stop?; Err("interrupted".into())},
        out = print(&mut agent,args.prompt,args.key,args.json,args.recover_turn) => out,
    };
    agent.close().await?;
    result
}

async fn shutdown() -> io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate())?;
        tokio::select! { _ = term.recv() => Ok(()), out = tokio::signal::ctrl_c() => out }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}

async fn print(
    agent: &mut Agent,
    prompt: Option<String>,
    key: Option<String>,
    json: bool,
    recover: bool,
) -> Result<()> {
    let input = if recover {
        let Some(proof) = agent.recovery().await? else {
            return Ok(());
        };
        Input::Recover(proof)
    } else {
        let mut text = prompt.unwrap_or_default();
        const LIMIT: u64 = 1024 * 1024;
        if text.is_empty() && !io::stdin().is_terminal() {
            stdio::stdin()?
                .take(LIMIT + 1)
                .read_to_string(&mut text)
                .await?;
        }
        if text.trim().is_empty() || text.len() as u64 > LIMIT {
            return Err("expected a prompt up to 1 MiB".into());
        }
        Input::prompt(text, key.map(RequestKey))
    };
    let mut out = stdio::stdout()?;
    let mut feed = agent.follow(agent.revision().await?);
    agent.start(input)?;
    let end = loop {
        tokio::select! {
            biased;
            end = agent.join() => break end?,
            note = feed.next(), if json => event(&mut out,note?).await?,
        }
    };
    if json {
        let through = agent.revision().await?;
        while feed.revision() < through {
            event(&mut out, feed.next().await?).await?;
        }
    }
    match end {
        Outcome::Existing(r) => {
            // A physical receipt may be complete while its continuation is paused.
            let paused = agent.recovery().await?.is_some();
            line(
                &mut out,
                json!({"type":"existing","turn":r.turn,"seq":r.seq,"outcome":r.ended,
                    "session_needs_recovery":paused}),
            )
            .await?
        }
        Outcome::Finished(end) => {
            if json {
                line(&mut out,json!({"type":"finished","turn":end.turn,"outcome":end.outcome,"usage":end.usage})).await?;
            } else if !end.text.is_empty() {
                let text = if io::stdout().is_terminal() {
                    terminal_text::Filter::default().strip(&end.text)
                } else {
                    end.text
                };
                write(&mut out, text.as_bytes()).await?;
            }
            if end.outcome != TurnOutcome::Completed {
                return Err(format!("task ended: {:?}", end.outcome).into());
            }
        }
    }
    Ok(())
}

async fn event(out: &mut (impl AsyncWrite + Unpin), note: Notice) -> Result<()> {
    let value = match note {
        Notice::Committed(record) => json!({"type":"committed","record":record.into_public()}),
        Notice::Live { rev, turn, tail } => {
            json!({"type":"live","rev":rev,"turn":turn,"text":tail.text})
        }
        Notice::Compacting(active) => json!({"type":"compacting","active":active}),
        _ => return Ok(()),
    };
    line(out, value).await
}

async fn line(out: &mut (impl AsyncWrite + Unpin), value: Value) -> Result<()> {
    write(out, &serde_json::to_vec(&value)?).await
}

async fn write(out: &mut (impl AsyncWrite + Unpin), data: &[u8]) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(3), async {
        out.write_all(data).await?;
        if !data.ends_with(b"\n") {
            out.write_all(b"\n").await?;
        }
        out.flush().await
    })
    .await??;
    Ok(())
}
