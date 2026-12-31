mod recent;
mod routes;
use routes::known_provider;
pub use routes::set_route;
mod discover;
pub(crate) use discover::acp_catalogs;
mod peer;
mod prepare;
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

use ion_agent::{ExecutionBackend, RuntimeError, Session};
use ion_ai::ModelRef;
use ion_harness::prompt::WorkspaceResources;
use ion_harness::{
    ChildEnv, SubagentRoutes,
    config::{Config, ConfigError, IonHome},
    mcp::{McpConfig, McpManager},
    resources::{ToolScope, credential_names, manager},
    routes::ConfiguredRoutes,
    worktree::Worktree,
};
use ion_proto::acp::SessionFactory;
use ion_session::sqlite::{ReopenCut, ReopenIdentity};
use uuid::Uuid;

use crate::{Result, args::Cli, setup::profile::Options};

#[derive(Clone)]
pub struct Setup {
    home: IonHome,
    backend: ExecutionBackend,
    search: ion_harness::SearchModels,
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
            let operator = saved.is_some_and(|s| s.cut == ReopenCut::Operator);
            let mode = if interactive {
                startup::Mode::Terminal
            } else if cli.recover_turn && operator && cli.prompts.is_empty() {
                startup::Mode::SettleOperator
            } else {
                startup::Mode::Headless
            };
            let (setup, route_notice) = Setup::load(home, &cli, mode, saved)?;
            // A paused command needs /recover, not provider setup, even when
            // the session has never used a model.
            let hold_prompt = route_notice.is_some() || operator;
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
        saved: Option<&ReopenIdentity>,
    ) -> Result<(Self, Option<String>)> {
        LaunchPolicy::load(home, cli)?.resolve(
            mode,
            saved,
            cli.model
                .as_deref()
                .filter(|_| cli.allow_destination_change),
        )
    }
}

/// Freeze workspace authority at launch, but bind providers per session.
#[derive(Clone)]
struct LaunchPolicy {
    home: IonHome,
    model: Option<String>,
    agent: Option<String>,
    memory: bool,
    cfg: Config,
    opts: Options,
    mcp_cfg: McpConfig,
}

impl LaunchPolicy {
    fn load(home: IonHome, cli: &Cli) -> Result<Self> {
        let cfg = home.load()?;
        let opts = Options::new(cli, cfg.access);
        let mcp_cfg = if !opts.external_tools() {
            McpConfig::default()
        } else {
            McpConfig::load(&home)?
        };
        Ok(Self {
            home,
            model: cli.model.clone(),
            agent: cli.agent.clone(),
            memory: cli.no_session,
            cfg,
            opts,
            mcp_cfg,
        })
    }

    fn resolve(
        self,
        mode: startup::Mode,
        saved: Option<&ReopenIdentity>,
        explicit: Option<&str>,
    ) -> Result<(Setup, Option<String>)> {
        let Self {
            home,
            model,
            agent,
            memory,
            cfg,
            mut opts,
            mcp_cfg,
        } = self;
        // Delegated sessions reuse this callback after the TUI owns stderr.
        opts.warn_instructions &= mode != startup::Mode::Terminal;
        opts.inbox = (mode == startup::Mode::Terminal).then(ion_agent::DecisionInbox::default);
        let selected = startup::launch(
            &home,
            &cfg,
            agent.as_deref(),
            model.as_deref(),
            saved,
            mode,
            &opts,
        )?;
        let inferred = selected.inferred(&cfg);
        let resolved = selected.prepare(
            home,
            opts,
            cfg,
            ChildEnv::default(),
            prepare::Request::Launch(mode),
        )?;
        let mut setup = resolved.session(mcp_cfg, Default::default())?;
        if mode != startup::Mode::SettleOperator {
            setup.verify_resume(saved, explicit)?;
        }
        if let Some(route) = inferred {
            if memory {
                setup.temporary_model = true;
            } else {
                routes::remember_binding(&setup.home, route)?;
            }
        }
        Ok((setup, selected.notice))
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
            policy.clone().resolve(startup::Mode::Headless, saved.as_ref(), None).map(|(setup, _)| setup)
        }))
    }).await?
}

fn acp_factory(
    dir: Option<PathBuf>,
    limit: Option<PathBuf>,
    resolve: impl Fn(Option<ReopenIdentity>) -> Result<Setup> + Send + Sync + 'static,
) -> SessionFactory {
    SessionFactory::with_runtime_cleanup(dir, move |cwd, saved| {
        if limit.as_ref().is_some_and(|path| path != &cwd) {
            return Err(input("ACP session cwd must match --cwd").into());
        }
        let setup = resolve(saved.map(|state| state.identity())).map_err(|err| {
            if matches!(
                err.downcast_ref::<ConfigError>(),
                Some(
                    ConfigError::NoRoute
                        | ConfigError::Credential(_)
                        | ConfigError::Wire(ion_ai::WireError::Auth(_))
                )
            ) {
                io::Error::other(format!(
                    "ACP model unavailable: {err}; run ion login or ion use PROVIDER MODEL"
                ))
            } else {
                io::Error::other(err)
            }
        })?;
        let mcp = setup.mcp();
        let (runtime, _) = setup.runtime(cwd, mcp.as_ref(), &setup.web())?;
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
        self.backend.provider().is_some_and(|p| !p.available())
            && self
                .cfg
                .acp
                .iter()
                .all(|p| self.opts.peer_restriction(p).is_some())
    }

    pub fn fullscreen(&self) -> bool {
        self.cfg.ui.fullscreen
    }

    pub fn tool_scope(&self) -> ToolScope {
        ToolScope::new(
            self.cfg.clone(),
            self.env.clone(),
            self.mcp_cfg.clone(),
            self.search.clone(),
        )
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
        let result = self
            .open_with(open, mcp.as_ref(), scope.current().web.clone())
            .await;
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
        self.open_with(open, mcp, self.web()).await
    }

    async fn open_with(
        &self,
        open: Open,
        mcp: Option<&Arc<McpManager>>,
        web: ion_harness::WebTools,
    ) -> Result<(Session, WorkspaceResources)> {
        let setup = self.clone();
        let mcp = mcp.cloned();
        let ((rt, docs), target, worktree) = tokio::task::spawn_blocking(move || -> Result<_> {
            let Open { cwd, target } = open;
            let cwd = match (cwd, target.saved()) {
                (None, Some(saved)) => reopen::recorded_cwd(saved)?,
                (cwd, _) => cwd,
            };
            let cwd = workspace(cwd)?;
            if matches!(target, Target::New(None)) {
                ion_session::sqlite::create_private_dir_all(&setup.home.sessions())?;
            }
            let managed = matches!(target, Target::New(_) | Target::Memory)
                && setup.opts.worktree_enabled(&setup.cfg.worktree);
            if !managed {
                return Ok((setup.runtime(cwd, mcp.as_ref(), &web)?, target, None));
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
            let harness = setup.harness(mcp.as_ref(), &web)?;
            let wt = setup.enter_worktree(&cwd)?;
            let path = wt.path().to_owned();
            let (rt, mut docs) = setup
                .bind_workspace(wt.cwd().to_owned(), harness)
                .map_err(|err| kept_worktree(err, &path))?;
            if wt.cwd_fell_back() {
                let warning = format!(
                    "using worktree root {} for relative paths because {} is unavailable in HEAD",
                    path.display(),
                    cwd.display()
                );
                if setup.opts.inbox.is_some() {
                    // The terminal owns stderr and shows the first workspace warning.
                    docs.warnings.insert(0, warning);
                } else {
                    crate::diagnostic(format_args!("warning: {warning}"));
                }
            }
            Ok(((rt, docs), target, Some(path)))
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
                let id = saved.session.clone();
                let path =
                    tokio::task::spawn_blocking(move || reopen::fork_journal(&src, &dir, id, &cut))
                        .await??;
                (path, saved)
            }
        };
        let out = match rt.open_expected(&path, &saved).await {
            Ok(session) => Ok(session),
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

    async fn workspace_notice(session: &Session) -> Result<Option<String>> {
        if session.history_path().is_none() {
            return Ok(None);
        }
        let cwd = session.settings().await?.cwd;
        // Read the current binding through the actor, including after /reload.
        let saved = session.reopen_state().await?;
        Ok(match saved.workspace {
            Some(old) if Path::new(&old) != cwd => Some(format!(
                "Session last used {old}; active workspace is {}",
                cwd.display()
            )),
            None if saved.head.rev > ion_session::Seq(0) => Some(format!(
                "Session workspace was not recorded; active workspace is {}",
                cwd.display()
            )),
            _ => None,
        })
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

    fn routes(&self, allow_unavailable: bool) -> Arc<dyn SubagentRoutes> {
        Arc::new(ConfiguredRoutes {
            home: self.home.clone(),
            cfg: self.cfg.clone(),
            active: self.model.clone(),
            window: self.opts.tuning.context_window,
            max_output: self.opts.tuning.max_output,
            allow_unavailable,
        })
    }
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
