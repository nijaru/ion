mod recent;
mod routes;
pub use routes::set_route;
use routes::{check_effort, known_provider, model_ref, qualified_route, select};
mod discover;
mod profile;
mod reopen;
mod startup;
use reopen::Target;
mod terminal;
pub(crate) use reopen::resolve_inspect_arg;
pub use terminal::Host;

use std::{
    env, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};

use ion_agent::{HttpProvider, ModelProvider, RuntimeError, Session};
use ion_ai::{ModelId, ModelRef, ProviderId, http::WireFormat};
use ion_harness::prompt::WorkspaceResources;
use ion_harness::routes::unavailable_route;
use ion_harness::{
    ChildEnv, RouteResolver,
    auth::{AuthStore, CodexProvider, OAuthEndpoints, codex_endpoint_override},
    config::{Config, IonHome, Route},
    mcp::{McpConfig, McpManager},
    resources::{ToolScope, credential_names, manager},
    worktree::Worktree,
};
use ion_proto::acp::SessionFactory;
use uuid::Uuid;

use crate::{Result, args::Cli, setup::profile::Options};

#[derive(Clone)]
pub struct Setup {
    home: IonHome,
    client: Arc<dyn ModelProvider>,
    model: ModelRef,
    cfg: Arc<Config>,
    temporary_model: bool,
    opts: Options,
    env: ChildEnv,
    mcp_cfg: McpConfig,
    worktrees: Arc<Mutex<Vec<PathBuf>>>,
}

pub struct Launch {
    pub setup: Setup,
    pub cli: Cli,
    pub open: Open,
    pub notice: Option<String>,
    pub hold_prompt: bool,
}

pub struct Open {
    cwd: Option<PathBuf>,
    target: Target,
}

impl Launch {
    pub async fn prepare(cli: Cli, interactive: bool) -> Result<Self> {
        tokio::task::spawn_blocking(move || {
            let home = IonHome::resolve()?;
            let (cwd, target, notice) = if cli.continue_session {
                let (cwd, target, notice) =
                    Target::recent(&home, workspace(cli.cwd.clone())?, interactive)?;
                (Some(cwd), target, notice)
            } else {
                let target = match cli.session.clone() {
                    Some(path) => Target::named(&home, path, cli.recover_turn)?,
                    None if cli.resume => Target::Picker,
                    None if cli.no_session => Target::Memory,
                    None => Target::New(None),
                };
                (cli.cwd.clone(), target, None)
            };
            let saved = target.saved();
            if cli.worktree && saved.is_some() {
                return Err(input(
                    "--worktree requires a new session; the selected journal already exists",
                )
                .into());
            }
            let mode = if interactive {
                startup::Mode::Terminal
            } else if cli.recover_turn && saved.is_some_and(|s| s.cut == reopen::Cut::Operator) {
                startup::Mode::SettleOperator
            } else {
                startup::Mode::Headless
            };
            let (setup, route_notice) = Setup::load(home, &cli, mode, saved)?;
            // A paused command needs /recover, not provider setup, even when
            // the session has never used a model.
            let hold_prompt =
                route_notice.is_some() || saved.is_some_and(|s| s.cut == reopen::Cut::Operator);
            let notice = match (notice, route_notice) {
                (Some(a), Some(b)) => Some(format!("{a} · {b}")),
                (Some(a), None) => Some(a.to_owned()),
                (None, b) => b,
            };
            Ok(Self {
                setup,
                cli,
                open: Open { cwd, target },
                notice,
                hold_prompt,
            })
        })
        .await?
    }
}

impl Setup {
    fn load(
        home: IonHome,
        cli: &Cli,
        mode: startup::Mode,
        saved: Option<&reopen::Saved>,
    ) -> Result<(Self, Option<String>)> {
        LaunchPolicy::load(home, cli)?.resolve(mode, saved)
    }
}

/// Freeze workspace authority at launch, but bind providers per session.
#[derive(Clone)]
struct LaunchPolicy {
    home: IonHome,
    model: Option<String>,
    memory: bool,
    cfg: Arc<Config>,
    opts: Options,
    mcp_cfg: McpConfig,
}

impl LaunchPolicy {
    fn load(home: IonHome, cli: &Cli) -> Result<Self> {
        let cfg = Arc::new(home.load()?);
        let opts = Options::new(cli, cfg.access);
        let mcp_cfg = if !opts.external_tools() {
            McpConfig::default()
        } else {
            McpConfig::load(&home)?
        };
        Ok(Self {
            home,
            model: cli.model.clone(),
            memory: cli.no_session,
            cfg,
            opts,
            mcp_cfg,
        })
    }

    fn resolve(
        self,
        mode: startup::Mode,
        saved: Option<&reopen::Saved>,
    ) -> Result<(Setup, Option<String>)> {
        let Self {
            home,
            model,
            memory,
            cfg,
            mut opts,
            mcp_cfg,
        } = self;
        // Delegated sessions reuse this callback after the TUI owns stderr.
        opts.warn_instructions &= mode != startup::Mode::Terminal;
        opts.inbox = (mode == startup::Mode::Terminal).then(ion_agent::DecisionInbox::default);
        let binding = saved.and_then(|s| s.model.as_ref());
        let startup::Selection {
            route,
            provider: (client, model),
            effort,
            notice,
        } = startup::resolve(&home, &cfg, model.as_deref(), binding, mode)?;
        let route = route.as_ref();
        let route_window = route.and_then(Route::effective_context_window);
        opts.effort = routes::resolve_effort(opts.effort, effort, route, None)?;
        let mut env = ChildEnv::default();
        env.deny(credential_names(&cfg, route));
        let mut setup = Setup {
            home,
            client,
            model,
            cfg,
            temporary_model: false,
            opts,
            env,
            mcp_cfg,
            worktrees: Default::default(),
        };
        setup.opts.prepare(
            &setup.cfg.compaction,
            route_window,
            setup.resolver(mode != startup::Mode::Headless),
        )?;
        if let Some(route) = route
            && setup
                .cfg
                .bound_route(&route.provider, &route.model)
                .is_none()
        {
            if memory {
                setup.temporary_model = true;
            } else {
                routes::remember_binding(&setup.home, route)?;
            }
            Arc::make_mut(&mut setup.cfg).update_route(route.clone());
        }
        Ok((setup, notice))
    }
}

pub async fn acp(cli: Cli) -> Result<SessionFactory> {
    tokio::task::spawn_blocking(move || {
        let policy = LaunchPolicy::load(IonHome::resolve()?, &cli)?;
        if policy.opts.worktree_enabled(&policy.cfg.worktree) {
            return Err(input("ACP uses the client workspace; disable worktree.enabled in config.json or pass --no-worktree to start ACP").into());
        }
        let limit = cli.cwd.as_deref().map(Path::canonicalize).transpose()?;
        let dir = (!policy.memory).then(|| policy.home.sessions());
        Ok(acp_factory(dir, limit, move |saved| {
            policy.clone().resolve(startup::Mode::Headless, saved.as_ref()).map(|(setup, _)| setup)
        }))
    }).await?
}

fn acp_factory(
    dir: Option<PathBuf>,
    limit: Option<PathBuf>,
    resolve: impl Fn(Option<reopen::Saved>) -> Result<Setup> + Send + Sync + 'static,
) -> SessionFactory {
    SessionFactory::with_runtime_cleanup(dir, move |cwd, saved| {
        if limit.as_ref().is_some_and(|path| path != &cwd) {
            return Err(input("ACP session cwd must match --cwd").into());
        }
        let setup = resolve(saved.map(reopen::Saved::from)).map_err(|err| {
            if matches!(
                err.downcast_ref::<ion_harness::config::ConfigError>(),
                Some(
                    ion_harness::config::ConfigError::NoRoute
                        | ion_harness::config::ConfigError::Credential(_)
                )
            ) || matches!(
                err.downcast_ref::<ion_ai::WireError>(),
                Some(ion_ai::WireError::Auth(_))
            ) {
                io::Error::other(format!(
                    "ACP model unavailable: {err}; run ion login or ion use PROVIDER MODEL"
                ))
            } else {
                io::Error::other(err)
            }
        })?;
        let mcp = setup.mcp();
        let (runtime, _) = setup.runtime(cwd, mcp.as_ref())?;
        Ok((runtime, move || async move {
            if let Some(mcp) = mcp {
                mcp.close().await.map_err(RuntimeError::from)?;
            }
            Ok(())
        }))
    })
}

impl Setup {
    pub fn needs_login(&self) -> bool {
        !self.client.available()
    }

    pub fn fullscreen(&self) -> bool {
        self.cfg.ui.fullscreen
    }

    pub fn tool_scope(&self) -> ToolScope {
        ToolScope::new(self.cfg.clone(), self.env.clone(), self.mcp_cfg.clone())
    }

    pub async fn single(
        &self,
        open: Open,
        run: impl AsyncFnOnce(Session) -> Result<u8>,
    ) -> Result<u8> {
        let mcp = self.mcp();
        let out = match self.open(open, mcp.as_ref()).await {
            Ok((session, _)) => run(session).await,
            Err(err) => Err(err),
        };
        let mcp_err = match mcp {
            Some(mcp) => mcp.close().await.err(),
            None => None,
        };
        self.report_worktrees();
        match (out, mcp_err) {
            (Ok(0), Some(err)) => Err(err.into()),
            (Ok(code), Some(err)) => {
                crate::diagnostic(err);
                Ok(code)
            }
            (Err(run), Some(err)) => Err(io::Error::other(format!("{run}\n{err}")).into()),
            (out, None) => out,
        }
    }

    pub async fn open_scoped(
        &self,
        open: Open,
        scope: &ToolScope,
    ) -> Result<(Session, WorkspaceResources)> {
        let mcp = scope.current().mcp();
        let result = self.open(open, mcp.as_ref()).await;
        if result.is_err()
            && let Some(mcp) = mcp
        {
            return crate::with_cleanup(result, mcp.close().await.map_err(Into::into));
        }
        result
    }

    pub async fn open(
        &self,
        open: Open,
        mcp: Option<&Arc<McpManager>>,
    ) -> Result<(Session, WorkspaceResources)> {
        let setup = self.clone();
        let mcp = mcp.cloned();
        let ((rt, docs), target, worktree) = tokio::task::spawn_blocking(move || -> Result<_> {
            let Open { cwd, target } = open;
            let cwd = match (cwd, target.saved()) {
                (None, Some(saved)) => saved.recorded_cwd()?,
                (cwd, _) => cwd,
            };
            let cwd = workspace(cwd)?;
            if matches!(target, Target::New(None)) {
                ion_session::sqlite::create_private_dir_all(&setup.home.sessions())?;
            }
            let managed = matches!(target, Target::New(_) | Target::Memory)
                && setup.opts.worktree_enabled(&setup.cfg.worktree);
            if !managed {
                return Ok((setup.runtime(cwd, mcp.as_ref())?, target, None));
            }
            if let Target::New(Some(path)) = &target {
                if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                    workspace(Some(parent.to_owned()))?;
                }
                match path.symlink_metadata() {
                    Ok(_) => {
                        return Err(
                            input(format!("Session already exists: {}", path.display())).into()
                        );
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => return Err(err.into()),
                }
            }
            let harness = setup.harness(mcp.as_ref())?;
            let wt = setup.enter_worktree(&cwd)?;
            let path = wt.path().to_owned();
            let rt = setup
                .bind_workspace(wt.cwd().to_owned(), harness)
                .map_err(|err| kept_worktree(err, &path))?;
            Ok((rt, target, Some(path)))
        })
        .await??;
        let session = self.open_target(rt, target, worktree).await?;
        Ok((session, docs))
    }

    async fn open_target(
        &self,
        rt: ion_agent::Runtime,
        target: Target,
        worktree: Option<PathBuf>,
    ) -> Result<Session> {
        let opened = |err: RuntimeError| -> Box<dyn std::error::Error + Send + Sync> {
            match &worktree {
                Some(path) => kept_worktree(err, path).into(),
                None => err.into(),
            }
        };
        let forking = matches!(target, Target::Fork(..));
        let (path, saved) = match target {
            Target::Picker | Target::Memory => return rt.open_memory().await.map_err(opened),
            Target::New(path) => {
                let (path, id) = match path {
                    Some(path) => (path, None),
                    None => {
                        let id = Uuid::now_v7().to_string();
                        let path = self.home.sessions().join(format!("{id}.db"));
                        (path, Some(ion_session::SessionId(id)))
                    }
                };
                let result = match id {
                    Some(id) => rt.open_new_with_id(&path, id).await,
                    None => rt.open_new(&path).await,
                };
                return result.map_err(|err| {
                    let err = opened(err);
                    io::Error::other(format!("{err}; journal destination: {}", path.display()))
                        .into()
                });
            }
            Target::Existing(path, saved) => (path, saved),
            Target::Fork(src, cut, saved) => {
                let dir = self.home.sessions();
                let id = saved.at.0.clone();
                let path =
                    tokio::task::spawn_blocking(move || reopen::fork_journal(&src, &dir, id, &cut))
                        .await??;
                (path, saved)
            }
        };
        let out = match rt.open_existing(&path).await {
            Ok(session) => Self::verify_saved(session, saved).await,
            Err(RuntimeError::Journal(ion_session::JournalError::LeaseHeld)) => {
                Err(crate::session_in_use())
            }
            Err(err) => Err(err.into()),
        };
        if forking {
            out.map_err(|err| {
                io::Error::other(format!("{err}; fork kept: {}", path.display())).into()
            })
        } else {
            out
        }
    }

    async fn verify_saved(session: Session, saved: reopen::Saved) -> Result<Session> {
        // The path may now name a divergent copy; compare the leased journal itself.
        let check = session
            .reopen_state()
            .await
            .map(|s| reopen::Saved::from(s) == saved);
        let err = match check {
            Ok(true) => return Ok(session),
            Ok(false) => {
                input("Session changed while opening; reopen to use the current session").into()
            }
            Err(err) => err.into(),
        };
        let closed = session
            .close()
            .await
            .map_err(Into::into)
            .and_then(crate::cleanup);
        crate::with_cleanup(Err(err), closed)
    }

    async fn workspace_notice(session: &Session) -> Result<Option<String>> {
        let Some(binding) = session.history_binding() else {
            return Ok(None);
        };
        let cwd = session.settings().await?.cwd;
        tokio::task::spawn_blocking(move || {
            let hdr = binding.open()?.header()?;
            let notice = match hdr.workspace {
                Some(old) if Path::new(&old) != cwd => Some(format!(
                    "Session last used {old}; active workspace is {}",
                    cwd.display()
                )),
                None if hdr.rev > ion_session::Seq(0) => Some(format!(
                    "Session workspace was not recorded; active workspace is {}",
                    cwd.display()
                )),
                _ => None,
            };
            Ok(notice)
        })
        .await?
    }

    /// Bind a fresh session to a managed worktree; reopened sessions stay put.
    fn enter_worktree(&self, cwd: &Path) -> Result<Worktree> {
        let config = &self.cfg.worktree;
        let parent = self
            .opts
            .worktree_dir
            .as_ref()
            .or(config.dir.as_ref())
            .cloned()
            .unwrap_or_else(|| self.home.path().join("worktrees"));
        let wt = Worktree::create(cwd, &parent)?;
        self.worktrees
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(wt.path().to_owned());
        Ok(wt)
    }

    pub fn report_worktrees(&self) {
        for path in self.leave_worktrees() {
            crate::diagnostic(format_args!("worktree kept: {}", path.display()));
        }
    }

    fn leave_worktrees(&self) -> Vec<PathBuf> {
        // Saved sessions may still refer to these workspaces. Reclamation
        // requires a separate, explicit lifecycle operation.
        std::mem::take(
            &mut *self
                .worktrees
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }

    fn mcp(&self) -> Option<Arc<McpManager>> {
        manager(&self.mcp_cfg, &self.env)
    }

    fn resolver(&self, allow_unavailable: bool) -> RouteResolver {
        let window = self.opts.tuning.context_window;
        let max_output = self.opts.tuning.max_output;
        let (home, cfg) = (self.home.clone(), self.cfg.clone());
        Arc::new(move |spec| {
            // Background requests must never fall through to a different provider's raw ID.
            let (provider, model) = spec
                .split_once('/')
                .filter(|(p, m)| !p.is_empty() && !m.is_empty())
                .ok_or("model route must be PROVIDER/MODEL")?;
            let route = match qualified_route(&cfg, provider, model) {
                Ok(route) => route,
                Err(_) if allow_unavailable => {
                    let (client, model) = unavailable_route(Some(ModelRef {
                        provider: ProviderId(provider.into()),
                        model: ModelId(model.into()),
                    }));
                    return Ok(ion_agent::ResolvedModel::new(client, model));
                }
                Err(err) => return Err(err.to_string()),
            };
            let model = model_ref(&route);
            let provider = match build_provider(&home, &route) {
                Ok(client) => client,
                Err(_) if allow_unavailable => unavailable_route(Some(model.clone())).0,
                Err(err) => return Err(err.to_string()),
            };
            Ok(ion_agent::ResolvedModel {
                provider,
                model,
                effort: route.supported_default_effort(),
                // A primary window override cannot enlarge a separate route.
                context_window: route
                    .effective_context_window()
                    .or(window)
                    .or(cfg.compaction.context_window),
                max_output,
            })
        })
    }
}

pub(crate) fn build_provider(home: &IonHome, route: &Route) -> Result<Arc<dyn ModelProvider>> {
    provider_with_speed(home, route, route.fast && route.supports_priority())
}

fn provider_with_speed(
    home: &IonHome,
    route: &Route,
    fast: bool,
) -> Result<Arc<dyn ModelProvider>> {
    if fast && !route.supports_priority() {
        return Err(input("Fast mode is unavailable for this route").into());
    }
    let mut ep = home.resolve_endpoint(route)?;
    if ep.wire == WireFormat::CodexResponses {
        if let Some(url) = codex_endpoint_override()? {
            ep.base_url = url;
        }
        return Ok(Arc::new(
            CodexProvider::new(
                AuthStore::new(home.clone()),
                OAuthEndpoints::from_env()?,
                ep,
            )?
            .with_efforts(route.model.clone(), route.efforts())
            .with_priority(fast),
        ));
    }
    Ok(Arc::new(
        HttpProvider::new(ep)?.with_efforts(route.model.clone(), route.efforts()),
    ))
}

fn kept_worktree(err: impl std::fmt::Display, path: &Path) -> io::Error {
    io::Error::other(format!("{err}; worktree kept: {}", path.display()))
}

pub(crate) fn workspace(cwd: Option<PathBuf>) -> io::Result<PathBuf> {
    let cwd = match cwd {
        Some(path) => path.canonicalize()?,
        None => env::current_dir()?.canonicalize()?,
    };
    if !cwd.metadata()?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            "cwd is not a directory",
        ));
    }
    Ok(cwd)
}

pub fn input(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.into())
}

#[cfg(all(test, unix))]
mod acp_tests;
