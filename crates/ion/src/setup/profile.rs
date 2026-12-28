use std::{
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
    sync::Arc,
};

use ion_agent::{CompactionPolicy, Runtime, RuntimeError};
use ion_harness::prompt::WorkspaceResources;
use ion_harness::{
    CodingHarness, SubagentRoutes, SubagentTool, ToolSelection, config::CompactionSettings,
    mcp::McpManager, prompt::WorkspacePrompt,
};

use super::{Setup, input};
use crate::args::{Cli, Tuning};

const PROMPT_LIMIT: u64 = 256 * 1024;

#[derive(Clone)]
pub(super) struct Options {
    pub(super) tuning: Tuning,
    pub(super) worktree: Option<bool>,
    pub(super) worktree_dir: Option<PathBuf>,
    pub(super) access: ion_harness::Access,
    pub(super) effort: Option<ion_ai::Effort>,
    peer_group: Option<String>,
    pub(super) inbox: Option<ion_agent::DecisionInbox>,
    pub(super) live: super::peer::Live,
    review_bash: bool,
    no_instructions: bool,
    pub(super) warn_instructions: bool,
    compaction: CompactionPolicy,
}

impl Options {
    pub(super) fn new(cli: &Cli, default_access: ion_harness::Access) -> Self {
        use ion_harness::Access;
        Self {
            tuning: cli.tuning.clone(),
            worktree: if cli.worktree {
                Some(true)
            } else if cli.no_worktree {
                Some(false)
            } else {
                None
            },
            worktree_dir: cli.worktree_dir.clone(),
            access: if cli.read_only {
                Access::ReadOnly
            } else if cli.workspace_write {
                Access::WorkspaceWrite
            } else if cli.full_access {
                Access::FullAccess
            } else {
                default_access
            },
            effort: cli.tuning.thinking.map(crate::args::Thinking::effort),
            peer_group: cli.peer_group.clone(),
            inbox: None,
            live: Default::default(),
            review_bash: cli.review_bash,
            no_instructions: cli.no_instructions,
            warn_instructions: !cli.json,
            compaction: CompactionPolicy::default(),
        }
    }

    pub(super) fn tool_selection<'a>(&'a self, defaults: Option<&'a str>) -> ToolSelection<'a> {
        let t = &self.tuning;
        ToolSelection {
            defaults,
            tools: t.tools.as_deref(),
            exclude_tools: t.exclude_tools.as_deref(),
            no_tools: t.no_tools,
            access: self.access,
            compact: !t.no_compaction,
        }
    }

    pub(super) fn peer_restriction(&self) -> Option<&'static str> {
        (self.review_bash || !self.tool_selection(None).allows_agent())
            .then_some("ACP peer requires full access")
    }

    pub(super) fn check_peer(&self) -> io::Result<()> {
        if self.peer_restriction().is_some() {
            return Err(input(
                "ACP peers run their own tools and require full access without --no-tools, --review-bash, tool allowlists or exclusions",
            ));
        }
        Ok(())
    }

    pub(super) fn external_tools(&self) -> bool {
        self.tool_selection(None).allows_external()
    }

    pub(super) fn worktree_enabled(&self, saved: &ion_harness::config::WorktreeSettings) -> bool {
        self.worktree.unwrap_or(saved.enabled)
    }

    pub(super) fn prepare(
        &mut self,
        cfg: &CompactionSettings,
        route_window: Option<u64>,
        routes: Option<Arc<dyn SubagentRoutes>>,
    ) -> io::Result<()> {
        let t = &mut self.tuning;
        t.system_prompt = t.system_prompt.take().map(prompt_text).transpose()?;
        t.append_system_prompt = t.append_system_prompt.take().map(prompt_text).transpose()?;
        self.prepare_compaction(cfg, route_window, routes)
    }

    pub(super) fn prepare_compaction(
        &mut self,
        cfg: &CompactionSettings,
        route_window: Option<u64>,
        routes: Option<Arc<dyn SubagentRoutes>>,
    ) -> io::Result<()> {
        let window = context_window(self.tuning.context_window, route_window, cfg);
        let t = &self.tuning;
        // Auto-compaction is a live toggle. Keep the native summarizer ready
        // even when initially off. External agents own their context instead.
        let enabled = routes.is_some() && cfg.enabled && !t.no_compaction;
        let (source, model) = match &t.compaction_model {
            Some(spec) => ("--compaction-model", Some(spec)),
            None => (
                "config.json: compaction.model",
                cfg.model.as_ref().filter(|_| !t.no_compaction),
            ),
        };
        self.compaction = CompactionPolicy {
            enabled,
            hints: routes.is_some()
                && !t.no_compaction
                && !t.no_tools
                && !t.no_compaction_hints
                && (t.compaction_hints || cfg.hints),
            context_window: window,
            reserve_tokens: cfg.reserve_tokens,
            keep_recent_tokens: cfg.keep_recent_tokens,
            summarizer: model
                .zip(routes)
                .map(|(spec, routes)| {
                    routes
                        .resolve(spec)
                        .map_err(|err| input(format!("{source}: {spec:?}: {err}")))
                })
                .transpose()?,
        };
        Ok(())
    }
}

pub(super) fn context_window(
    explicit: Option<u64>,
    route: Option<u64>,
    cfg: &CompactionSettings,
) -> Option<u64> {
    explicit.or(route).or(cfg.context_window)
}

impl Setup {
    fn workspace_prompt(&self) -> WorkspacePrompt {
        let opts = &self.opts;
        let t = &opts.tuning;
        WorkspacePrompt {
            ion_home: Some(self.home.path().to_owned()),
            user_home: std::env::home_dir().filter(|p| p.is_absolute()),
            no_instructions: opts.no_instructions,
            no_skills: t.no_skills,
            explicit_skills: t.skill.clone(),
            custom_prompt: t.system_prompt.clone(),
            append_prompt: t.append_system_prompt.clone(),
        }
    }

    pub(super) fn subagent(&self) -> Arc<dyn ion_agent::Tool> {
        Arc::new(SubagentTool::with_routes(self.routes(false)))
    }

    pub(super) fn harness(
        &self,
        mcp: Option<&Arc<McpManager>>,
    ) -> Result<CodingHarness, RuntimeError> {
        let defaults = self.cfg.default_tools.join(",");
        CodingHarness::prepare(
            self.opts
                .tool_selection((!self.cfg.default_tools.is_empty()).then_some(defaults.as_str())),
            self.env.clone(),
            SubagentTool::with_routes(self.routes(false)),
            self.opts
                .inbox
                .as_ref()
                .map(ion_agent::DecisionInbox::sender),
            mcp.cloned(),
        )
    }

    pub(super) fn runtime(
        &self,
        cwd: PathBuf,
        mcp: Option<&Arc<McpManager>>,
    ) -> Result<(Runtime, WorkspaceResources), RuntimeError> {
        self.bind_workspace(cwd, self.harness(mcp)?)
    }

    pub(super) fn bind_workspace(
        &self,
        cwd: PathBuf,
        harness: CodingHarness,
    ) -> Result<(Runtime, WorkspaceResources), RuntimeError> {
        let opts = &self.opts;
        let t = &opts.tuning;
        let mut builder = ion_agent::RuntimeBuilder::new(self.backend.clone(), self.model.clone())
            .cwd(cwd)
            .cache_retention(t.cache_retention.unwrap_or(self.cfg.cache_retention))
            .compaction(opts.compaction.clone());
        if opts.review_bash {
            if opts.inbox.is_none() {
                return Err(RuntimeError::InvalidConfig(
                    "--review-bash requires an interactive terminal".into(),
                ));
            }
            builder = builder.hooks(ion_agent::HookPipeline::new(vec![Arc::new(
                ion_harness::ReviewBash,
            )]));
        }
        // External agents can request review even without Ion's Bash hook.
        if let Some(inbox) = &opts.inbox {
            builder = builder.approval(inbox.sender());
        }
        if let Some(level) = opts.effort {
            builder = builder.effort(level);
        }
        if let Some(n) = t.max_output {
            builder = builder.max_output(n);
        }
        let warn = opts.warn_instructions;
        let (runtime, resources) =
            harness.build(builder, self.workspace_prompt(), move |warning| {
                if warn {
                    eprintln!(
                        "ion: warning: {}",
                        crate::terminal_text::Filter::default().strip(warning)
                    );
                }
            })?;
        let Some(name) = &opts.peer_group else {
            return Ok((runtime, resources));
        };
        if runtime.profile().tools.spec("message").is_none() {
            return Err(RuntimeError::InvalidConfig(
                "--peer-group requires an active message tool; use --tools +message".into(),
            ));
        }
        let group = ion_agent::AgentGroup::local(name)?;
        Ok((runtime.with_agent_group(group), resources))
    }
}

fn prompt_text(value: String) -> io::Result<String> {
    let path = Path::new(&value);
    match fs::metadata(path) {
        Ok(meta) if meta.is_file() => {
            let mut text = String::new();
            File::open(path)?
                .take(PROMPT_LIMIT + 1)
                .read_to_string(&mut text)?;
            if text.len() as u64 > PROMPT_LIMIT {
                return Err(input(format!(
                    "{} exceeds {PROMPT_LIMIT} bytes",
                    path.display()
                )));
            }
            Ok(text)
        }
        Ok(_) | Err(_) => Ok(value),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use clap::Parser;
    use ion_agent::ScriptedProvider;
    use ion_ai::{ModelId, ModelRef, ProviderId};

    use super::*;

    #[test]
    fn compaction_keeps_config_defaults_and_applies_cli_overrides() {
        let cfg = CompactionSettings {
            hints: true,
            reserve_tokens: 100,
            keep_recent_tokens: 200,
            context_window: Some(300),
            model: Some("local/default".into()),
            ..Default::default()
        };
        struct Routes;
        impl SubagentRoutes for Routes {
            fn list(&self) -> Vec<ion_agent::SubagentModelInfo> {
                vec![]
            }
            fn resolve(&self, spec: &str) -> Result<ion_agent::ResolvedModel, String> {
                let (provider, model) = spec.split_once('/').unwrap();
                Ok(ion_agent::ResolvedModel {
                    provider: Arc::new(ScriptedProvider::new([])),
                    model: ModelRef {
                        provider: ProviderId(provider.into()),
                        model: ModelId(model.into()),
                    },
                    effort: Some(ion_ai::Effort::Low),
                    context_window: Some(8192),
                    max_output: Some(1024),
                })
            }
        }
        for (args, route_window, window, model, enabled, hints) in [
            (&["ion"][..], None, 300, "default", true, true),
            (&["ion"], Some(350), 350, "default", true, true),
            (
                &[
                    "ion",
                    "--context-window",
                    "400",
                    "--compaction-model",
                    "local/summary",
                    "--no-compaction-hints",
                ],
                Some(350),
                400,
                "summary",
                true,
                false,
            ),
            (&["ion", "--no-tools"], None, 300, "default", true, false),
            (
                &["ion", "--no-compaction"],
                None,
                300,
                "default",
                false,
                false,
            ),
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            let mut opts = Options::new(&cli, Default::default());
            opts.prepare(&cfg, route_window, Some(Arc::new(Routes)))
                .unwrap();
            let p = opts.compaction;
            assert_eq!(p.context_window, Some(window));
            assert_eq!(
                p.summarizer.as_ref().map(|s| s.model.model.0.as_str()),
                enabled.then_some(model)
            );
            if let Some(route) = p.summarizer {
                assert_eq!(route.effort, Some(ion_ai::Effort::Low));
                assert_eq!(route.context_window, Some(8192));
                assert_eq!(route.max_output, Some(1024));
            }
            assert_eq!(p.reserve_tokens, 100);
            assert_eq!(p.keep_recent_tokens, 200);
            assert_eq!(p.enabled, enabled);
            assert_eq!(p.hints, hints);
        }
    }

    #[test]
    fn profile_publishes_only_selected_tools_with_prompt_context() {
        use ion_harness::{
            ChildEnv,
            config::{Config, IonHome},
            mcp::McpConfig,
        };

        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        fs::write(cwd.join("AGENTS.md"), "Keep public names").unwrap();
        fs::write(
            cwd.join("guide.md"),
            "---\nname: verify\ndescription: Verify the workspace\n---\n",
        )
        .unwrap();
        let cli = Cli::try_parse_from([
            "ion",
            "--read-only",
            "--tools",
            "-ls,+codemode,+compact",
            "--skill",
            "guide.md",
            "--compaction-hints",
            "--cache-retention",
            "long",
            "--thinking",
            "high",
            "--max-output",
            "123",
            "--append-system-prompt",
            "Preserve the tests",
        ])
        .unwrap();
        let mut setup = Setup {
            home: IonHome::new(cwd.join("ion-home")),
            backend: ion_agent::ExecutionBackend::Model(Arc::new(ScriptedProvider::new([]))),
            model: ModelRef {
                provider: ProviderId("local".into()),
                model: ModelId("test".into()),
            },
            temporary_model: false,
            cfg: Arc::new(Config::default()),
            opts: Options::new(&cli, Default::default()),
            env: ChildEnv::default(),
            mcp_cfg: McpConfig::default(),
            worktrees: Default::default(),
        };
        setup
            .opts
            .prepare(&setup.cfg.compaction, None, Some(setup.routes(false)))
            .unwrap();
        let (rt, _) = setup.runtime(cwd.clone(), None).unwrap();
        let p = rt.profile();
        let names: Vec<_> = p.tools.specs().map(|tool| tool.name.as_str()).collect();
        assert_eq!(names, ["codemode", "compact", "find", "grep", "read"]);
        assert_eq!(p.cache_retention, ion_ai::CacheRetention::Long);
        assert_eq!(p.effort, Some(ion_ai::Effort::High));
        assert_eq!(p.max_output, 123);
        assert_eq!(p.cwd(), cwd);
        let systems: Vec<_> = p.system().collect();
        let [system] = systems.as_slice() else {
            panic!("expected a single system prompt")
        };
        for text in [
            "expert coding assistant",
            "bash tool is disabled",
            "Keep public names",
            "Verify the workspace",
            "Preserve the tests",
        ] {
            assert!(system.contains(text), "{system}");
        }
        assert!(!system.contains("command_id"));
    }
}
