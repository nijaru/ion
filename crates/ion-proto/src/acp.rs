mod backend;
mod bridge;
pub use backend::{AcpBackend, PeerOptions};
pub mod client;
mod factory;
mod input;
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
    ProtoError, disconnected,
    framing::{QUEUE, finish, pump},
    stdio, with_cleanup,
};

use factory::Opened;
use input::Input;
use update::Updates;
use wire::{Call, Fault, Load, Prompt, Request, Setup, answer};

const MAX_SESSIONS: usize = 8;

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

pub async fn serve_until(
    factory: SessionFactory,
    reader: impl AsyncBufRead + Unpin,
    writer: impl AsyncWrite + Unpin,
    shutdown: impl Future<Output = ()>,
) -> Result<(), ProtoError> {
    let mut server = Server {
        factory,
        sessions: Vec::new(),
        initialized: false,
    };
    let (tx, rx) = mpsc::channel(QUEUE);
    let stop = CancellationToken::new();
    let mut input = Input::new(reader, stop.clone());
    let mut out = std::pin::pin!(pump(writer, rx));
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
    let cleanup = server.close().await;
    drop(tx);
    let result = match disconnected(end) {
        Err(err) => Err(err),
        Ok(()) if stopped => Ok(()),
        Ok(()) => disconnected(match outcome {
            Some(out) => out,
            None => finish(out).await,
        }),
    };
    with_cleanup(result, cleanup)
}

struct Server {
    factory: SessionFactory,
    sessions: Vec<Bound>,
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
        tx: &wire::Sender,
    ) -> Result<(), ProtoError> {
        while let Some(req) = input.next().await? {
            let (id, res) = match req {
                Request::Call(id, call) => {
                    let res = match call {
                        Ok(call) if !self.initialized && !matches!(call, Call::Initialize(_)) => {
                            Err(Fault::invalid("initialize the connection first"))
                        }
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
                    "agentInfo": {"name": "ion", "version": env!("CARGO_PKG_VERSION")},
                    "agentCapabilities": {
                        "loadSession": self.factory.saved(),
                        "promptCapabilities": {"image": self.factory.images()}
                    }
                }))
            }
            Call::New(params) => {
                self.setup(&params)?;
                self.check_capacity()?;
                let (id, cwd, opened) = self
                    .factory
                    .create(params.cwd)
                    .await
                    .map_err(Fault::runtime)?;
                let res = json!({"sessionId": id});
                self.sessions.push(Bound { id, cwd, opened });
                Ok(res)
            }
            _ => Err(Fault::method()),
        }
    }

    async fn prompt(
        &self,
        params: Prompt,
        input: &mut Input<impl AsyncBufRead + Unpin>,
        tx: &wire::Sender,
    ) -> Result<Result<Value, Fault>, ProtoError> {
        let Some(bound) = self
            .sessions
            .iter()
            .find(|b| b.id == params.target.session_id)
        else {
            return Ok(Err(Fault::params("unknown session ID")));
        };
        if !self.factory.images() && params.has_image() {
            return Ok(Err(Fault::params("image prompts are disabled")));
        }
        let cancel = CancellationToken::new();
        if params.cancelled || input.eof() {
            cancel.cancel();
        }
        input
            .during(
                Some((&bound.id, &cancel)),
                prompt::run(
                    &bound.id,
                    &bound.opened.session,
                    params.message(),
                    tx,
                    &cancel,
                ),
            )
            .await?
    }

    async fn load(
        &mut self,
        params: Load,
        input: &mut Input<impl AsyncBufRead + Unpin>,
        tx: &wire::Sender,
    ) -> Result<Result<Value, Fault>, ProtoError> {
        if let Err(err) = self.setup(&params.setup) {
            return Ok(Err(err));
        }
        if !self.factory.saved() {
            return Ok(Err(Fault::method()));
        }
        let id = params.target.session_id;
        let cwd = params.setup.cwd;
        if let Some(bound) = self.sessions.iter().find(|b| b.id == id) {
            match crate::blocking(move || Ok(cwd.canonicalize()?)).await {
                Ok(cwd) if cwd == bound.cwd => {}
                _ => return Ok(Err(Fault::params("cwd must match the bound session"))),
            }
            return replay_load(bound, input, tx).await;
        }
        if let Err(err) = self.check_capacity() {
            return Ok(Err(err));
        }
        let (cwd, opened) = match self.factory.load(&id, cwd).await {
            Ok(session) => session,
            Err(ProtoError::SessionNotFound) => return Ok(Err(Fault::session_not_found())),
            Err(ProtoError::InvalidRequest(msg)) => return Ok(Err(Fault::params(msg))),
            Err(err) => return Ok(Err(Fault::runtime(err))),
        };
        let candidate = Bound { id, cwd, opened };
        match replay_load(&candidate, input, tx).await {
            Ok(Ok(res)) => {
                self.sessions.push(candidate);
                Ok(Ok(res))
            }
            err => with_cleanup(err, candidate.opened.close().await),
        }
    }

    fn setup(&self, params: &Setup) -> Result<(), Fault> {
        if !params.cwd.is_absolute() {
            return Err(Fault::params("cwd must be an absolute path"));
        }
        if !params.mcp_servers.is_empty() {
            return Err(Fault::params("this factory does not configure MCP servers"));
        }
        Ok(())
    }

    fn check_capacity(&self) -> Result<(), Fault> {
        if self.sessions.len() >= MAX_SESSIONS {
            return Err(Fault::capacity(MAX_SESSIONS));
        }
        Ok(())
    }

    async fn close(self) -> Result<(), ProtoError> {
        // An idle session's resources must not delay stopping another session's tools.
        let closes = self.sessions.into_iter().map(|bound| bound.opened.close());
        futures_util::future::join_all(closes)
            .await
            .into_iter()
            .fold(Ok(()), with_cleanup)
    }
}

async fn replay_load(
    bound: &Bound,
    input: &mut Input<impl AsyncBufRead + Unpin>,
    tx: &wire::Sender,
) -> Result<Result<Value, Fault>, ProtoError> {
    let cancel = CancellationToken::new();
    input
        .during(Some((&bound.id, &cancel)), async {
            let mut updates = Updates::default();
            tokio::select! {
                biased;
                () = cancel.cancelled() => Err(Fault::runtime("session load cancelled")),
                out = prompt::replay(&bound.id, &bound.opened.session, tx, &mut updates, true) => {
                    out.map(|_| json!({})).map_err(Fault::runtime)
                }
            }
        })
        .await
}
