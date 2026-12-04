mod factory;
mod input;
mod output;
mod prompt;
mod update;
mod wire;

pub use factory::SessionFactory;

use std::{future::pending, path::PathBuf};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufRead, AsyncWrite, BufReader},
    sync::mpsc,
};
use tokio_util::sync::CancellationToken;

use crate::{
    ProtoError,
    framing::{QUEUE, finish},
    stdio,
};

use factory::Opened;
use input::Input;
use update::Updates;
use wire::{Call, Fault, Load, Prompt, Request, Setup, answer};

pub async fn serve_stdio(factory: SessionFactory) -> Result<(), ProtoError> {
    let stop = stdio::shutdown()?;
    serve_until(
        factory,
        BufReader::new(stdio::stdin()?),
        stdio::stdout()?,
        stop,
    )
    .await
}

pub async fn serve(
    factory: SessionFactory,
    reader: impl AsyncBufRead + Unpin,
    writer: impl AsyncWrite + Unpin,
) -> Result<(), ProtoError> {
    serve_until(factory, reader, writer, pending()).await
}

async fn serve_until(
    factory: SessionFactory,
    reader: impl AsyncBufRead + Unpin,
    writer: impl AsyncWrite + Unpin,
    shutdown: impl Future<Output = ()>,
) -> Result<(), ProtoError> {
    let mut server = Server {
        factory,
        bound: None,
        initialized: false,
    };
    let (tx, rx) = mpsc::channel(QUEUE);
    let stop = CancellationToken::new();
    let mut input = Input::new(reader, stop.clone());
    let mut out = std::pin::pin!(output::pump(writer, rx));
    let (outcome, end, stopped) = {
        let mut run = std::pin::pin!(server.run(&mut input, &tx));
        tokio::select! {
            biased;
            () = shutdown => {
                stop.cancel();
                (None, run.await, true)
            }
            out = &mut out => {
                stop.cancel();
                (Some(out), run.await, false)
            }
            end = &mut run => (None, end, false),
        }
    };
    server.close().await?;
    drop(tx);
    disconnected(end)?;
    if stopped {
        return Ok(());
    }
    disconnected(match outcome {
        Some(out) => out,
        None => finish(out).await,
    })
}

struct Server {
    factory: SessionFactory,
    bound: Option<Bound>,
    initialized: bool,
}

struct Bound {
    id: String,
    cwd: PathBuf,
    opened: Opened,
}

impl Server {
    async fn run(
        &mut self,
        input: &mut Input<impl AsyncBufRead + Unpin>,
        tx: &output::Sender,
    ) -> Result<(), ProtoError> {
        while let Some(req) = input.next().await? {
            let (id, res) = match req {
                Request::Call(id, call) => {
                    let res = match call {
                        Ok(Call::Load(p)) => self.load(p, input, tx).await?,
                        Ok(Call::Prompt(p)) => self.prompt(p, input, tx).await?,
                        Ok(call) => self.call(call).await,
                        Err(err) => Err(err),
                    };
                    (Some(id), res)
                }
                Request::Invalid(err) => (None, Err(err)),
                Request::Cancel(_) | Request::Ignore => continue,
            };
            input.during(None, answer(tx, id.as_deref(), res)).await??;
        }
        Ok(())
    }

    async fn call(&mut self, call: Call) -> Result<Value, Fault> {
        match call {
            Call::Initialize(init) => {
                if init.protocol_version == 0 {
                    return Err(Fault::params("invalid protocol version"));
                }
                self.initialized = true;
                Ok(json!({
                    "protocolVersion": 1,
                    "agentCapabilities": {
                        "loadSession": self.factory.saved(), "promptCapabilities": {"image": true}
                    }
                }))
            }
            Call::New(params) => {
                self.setup(&params)?;
                let (id, cwd, opened) = self
                    .factory
                    .create(params.cwd)
                    .await
                    .map_err(Fault::runtime)?;
                let res = json!({"sessionId": id});
                self.replace(Bound { id, cwd, opened }).await?;
                Ok(res)
            }
            _ => Err(Fault::method()),
        }
    }

    async fn prompt(
        &self,
        params: Prompt,
        input: &mut Input<impl AsyncBufRead + Unpin>,
        tx: &output::Sender,
    ) -> Result<Result<Value, Fault>, ProtoError> {
        let Some(bound) = self
            .bound
            .as_ref()
            .filter(|b| b.id == params.target.session_id)
        else {
            return Ok(Err(Fault::params("unknown session ID")));
        };
        let cancel = CancellationToken::new();
        input
            .during(
                Some((&bound.id, &cancel)),
                prompt::run(bound, params.message(), tx, &cancel),
            )
            .await?
    }

    async fn load(
        &mut self,
        params: Load,
        input: &mut Input<impl AsyncBufRead + Unpin>,
        tx: &output::Sender,
    ) -> Result<Result<Value, Fault>, ProtoError> {
        if let Err(err) = self.setup(&params.setup) {
            return Ok(Err(err));
        }
        if !self.factory.saved() {
            return Ok(Err(Fault::method()));
        }
        let id = params.target.session_id;
        let cwd = params.setup.cwd;
        if let Some(bound) = self.bound.as_ref().filter(|b| b.id == id) {
            match cwd.canonicalize() {
                Ok(cwd) if cwd == bound.cwd => {}
                _ => return Ok(Err(Fault::params("cwd must match the bound session"))),
            }
            return replay_load(bound, input, tx).await;
        }
        let (cwd, opened) = match self.factory.load(&id, cwd).await {
            Ok(session) => session,
            Err(err) => return Ok(Err(Fault::runtime(err))),
        };
        let candidate = Bound { id, cwd, opened };
        match replay_load(&candidate, input, tx).await {
            Ok(Ok(res)) => Ok(self.replace(candidate).await.map(|()| res)),
            err => {
                candidate.opened.close().await?;
                err
            }
        }
    }

    fn setup(&self, params: &Setup) -> Result<(), Fault> {
        if !self.initialized {
            return Err(Fault::runtime("initialize the connection first"));
        }
        if !params.cwd.is_absolute() {
            return Err(Fault::params("cwd must be an absolute path"));
        }
        if !params.mcp_servers.is_empty() {
            return Err(Fault::params("this factory does not configure MCP servers"));
        }
        Ok(())
    }

    async fn replace(&mut self, bound: Bound) -> Result<(), Fault> {
        if let Some(prev) = self.bound.take()
            && let Err(err) = prev.opened.close().await
        {
            let cleanup = bound.opened.close().await;
            return Err(Fault::runtime(cleanup.err().unwrap_or(err)));
        }
        self.bound = Some(bound);
        Ok(())
    }

    async fn close(&mut self) -> Result<(), ProtoError> {
        if let Some(bound) = self.bound.take() {
            bound.opened.close().await?;
        }
        Ok(())
    }
}

async fn replay_load(
    bound: &Bound,
    input: &mut Input<impl AsyncBufRead + Unpin>,
    tx: &output::Sender,
) -> Result<Result<Value, Fault>, ProtoError> {
    let cancel = CancellationToken::new();
    input
        .during(Some((&bound.id, &cancel)), async {
            let mut updates = Updates::default();
            tokio::select! {
                biased;
                () = cancel.cancelled() => Err(Fault::runtime("session load cancelled")),
                out = prompt::replay(bound, tx, &mut updates, true) => {
                    out.map(|_| json!({})).map_err(Fault::runtime)
                }
            }
        })
        .await
}

fn disconnected(out: Result<(), ProtoError>) -> Result<(), ProtoError> {
    match out {
        Err(err) if err.disconnected() => Ok(()),
        out => out,
    }
}
