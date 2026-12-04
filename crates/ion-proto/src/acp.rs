mod factory;
mod input;
mod prompt;
mod update;
mod wire;

pub use factory::SessionFactory;

use std::path::PathBuf;

use ion_runtime::{CloseMode, Session};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufRead, AsyncWrite, BufReader},
    sync::mpsc,
};
use tokio_util::sync::CancellationToken;

use crate::{
    ProtoError,
    framing::{QUEUE, finish, pump},
};

use input::Input;
use update::Updates;
use wire::{Call, Fault, Load, Prompt, Request, Setup, answer};

pub async fn serve_stdio(factory: SessionFactory) -> Result<(), ProtoError> {
    serve(
        factory,
        BufReader::new(tokio::io::stdin()),
        tokio::io::stdout(),
    )
    .await
}

pub async fn serve(
    factory: SessionFactory,
    reader: impl AsyncBufRead + Unpin,
    writer: impl AsyncWrite + Unpin,
) -> Result<(), ProtoError> {
    let mut server = Server {
        factory,
        bound: None,
        initialized: false,
    };
    let (tx, rx) = mpsc::channel(QUEUE);
    let stop = CancellationToken::new();
    let mut out = std::pin::pin!(pump(writer, rx));
    let end = {
        let mut input = Input::new(reader, stop.clone());
        let mut run = std::pin::pin!(server.run(&mut input, &tx));
        tokio::select! {
            biased;
            out = &mut out => {
                stop.cancel();
                (Some(out), run.await)
            }
            end = &mut run => (None, end),
        }
    };
    server.close().await?;
    drop(tx);
    disconnected(end.1)?;
    disconnected(match end.0 {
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
    session: Session,
}

impl Server {
    async fn run(
        &mut self,
        input: &mut Input<impl AsyncBufRead + Unpin>,
        tx: &mpsc::Sender<Vec<u8>>,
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
                        "loadSession": true, "promptCapabilities": {"image": true}
                    }
                }))
            }
            Call::New(params) => {
                self.setup(&params)?;
                let cwd = params.cwd;
                let (id, session) = self
                    .factory
                    .create(cwd.clone())
                    .await
                    .map_err(Fault::runtime)?;
                let res = json!({"sessionId": id});
                self.replace(Bound { id, cwd, session }).await?;
                Ok(res)
            }
            _ => Err(Fault::method()),
        }
    }

    async fn prompt(
        &self,
        params: Prompt,
        input: &mut Input<impl AsyncBufRead + Unpin>,
        tx: &mpsc::Sender<Vec<u8>>,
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
        tx: &mpsc::Sender<Vec<u8>>,
    ) -> Result<Result<Value, Fault>, ProtoError> {
        if let Err(err) = self.setup(&params.setup) {
            return Ok(Err(err));
        }
        let id = params.target.session_id;
        let cwd = params.setup.cwd;
        if let Some(bound) = self.bound.as_ref().filter(|b| b.id == id) {
            if bound.cwd != cwd {
                return Ok(Err(Fault::params("cwd must match the bound session")));
            }
            return replay_load(bound, input, tx).await;
        }
        let session = match self.factory.load(&id, cwd.clone()).await {
            Ok(session) => session,
            Err(err) => return Ok(Err(Fault::runtime(err))),
        };
        let candidate = Bound { id, cwd, session };
        match replay_load(&candidate, input, tx).await {
            Ok(Ok(res)) => Ok(self.replace(candidate).await.map(|()| res)),
            err => {
                candidate.session.close_with(CloseMode::StopAndJoin).await?;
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
        if let Some(prev) = self.bound.replace(bound) {
            prev.session
                .close_with(CloseMode::StopAndJoin)
                .await
                .map_err(Fault::runtime)?;
        }
        Ok(())
    }

    async fn close(&mut self) -> Result<(), ProtoError> {
        if let Some(bound) = self.bound.take() {
            bound.session.close_with(CloseMode::StopAndJoin).await?;
        }
        Ok(())
    }
}

async fn replay_load(
    bound: &Bound,
    input: &mut Input<impl AsyncBufRead + Unpin>,
    tx: &mpsc::Sender<Vec<u8>>,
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
