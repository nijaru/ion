use std::{
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
    sync::Arc,
};

use ion_coding::{
    RouteResolver, SubagentTool, ToolSelection, code_mode::CodeExecTool,
    config::CompactionSettings, mcp::McpManager, prompt::WorkspacePrompt, select_tools,
};
use ion_runtime::{CompactionPolicy, Runtime, RuntimeError};

use super::{Setup, input};
use crate::args::{Cli, Tuning};

const PROMPT_LIMIT: u64 = 256 * 1024;

#[derive(Clone)]
pub(super) struct Options {
    pub(super) tuning: Tuning,
    pub(super) worktree: Option<bool>,
    pub(super) worktree_dir: Option<PathBuf>,
    pub(super) read_only: bool,
    pub(super) subagents: Option<bool>,
    pub(super) effort: Option<ion_wire::Effort>,
    code_mode: bool,
    no_instructions: bool,
    pub(super) warn_instructions: bool,
    compaction: CompactionPolicy,
}

impl From<&Cli> for Options {
    fn from(cli: &Cli) -> Self {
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
            read_only: cli.read_only,
            subagents: None,
            effort: cli.tuning.thinking.map(crate::args::Thinking::effort),
            code_mode: cli.code_mode,
            no_instructions: cli.no_instructions,
            warn_instructions: !cli.json,
            compaction: CompactionPolicy::default(),
        }
    }
}

impl Options {
    pub(super) fn worktree_enabled(&self, saved: &ion_coding::config::WorktreeSettings) -> bool {
        self.worktree.unwrap_or(saved.enabled)
    }

    pub(super) fn prepare(
        &mut self,
        cfg: &CompactionSettings,
        route_window: Option<u64>,
        resolve: RouteResolver,
    ) -> io::Result<()> {
        let t = &mut self.tuning;
        t.system_prompt = t.system_prompt.take().map(prompt_text).transpose()?;
        t.append_system_prompt = t.append_system_prompt.take().map(prompt_text).transpose()?;
        self.prepare_compaction(cfg, route_window, resolve)
    }

    pub(super) fn prepare_compaction(
        &mut self,
        cfg: &CompactionSettings,
        route_window: Option<u64>,
        resolve: RouteResolver,
    ) -> io::Result<()> {
        let window = context_window(self.tuning.context_window, route_window, cfg);
        let t = &self.tuning;
        let enabled = cfg.enabled && !t.no_compaction;
        let (source, model) = match &t.compaction_model {
            Some(spec) => ("--compaction-model", Some(spec)),
            None => (
                "config.json: compaction.model",
                cfg.model.as_ref().filter(|_| enabled),
            ),
        };
        self.compaction = CompactionPolicy {
            enabled,
            hints: !t.no_compaction
                && !t.no_tools
                && !t.no_compaction_hints
                && (t.compaction_hints || cfg.hints),
            context_window: window,
            reserve_tokens: cfg.reserve_tokens,
            keep_recent_tokens: cfg.keep_recent_tokens,
            summarizer: model
                .map(|spec| {
                    resolve(spec)
                        .map(|route| (route.provider, route.model))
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
    pub(super) fn workspace_prompt(&self) -> WorkspacePrompt {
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

    pub(super) fn subagent(&self) -> Arc<dyn ion_runtime::Tool> {
        Arc::new(SubagentTool::with_resolver(self.resolver(false)))
    }

    pub(super) fn tools(
        &self,
        mcp: Option<&Arc<McpManager>>,
    ) -> Result<ion_runtime::ToolCatalog, RuntimeError> {
        let opts = &self.opts;
        let t = &opts.tuning;
        let defaults = self.cfg.default_tools.join(",");
        let subagent = self.subagent();
        let mut tools = select_tools(
            self.env.clone(),
            ToolSelection {
                defaults: (!self.cfg.default_tools.is_empty()).then_some(defaults.as_str()),
                tools: t.tools.as_deref(),
                exclude_tools: t.exclude_tools.as_deref(),
                no_tools: t.no_tools,
                read_only: opts.read_only,
                compact: !t.no_compaction,
            },
            vec![subagent.clone()],
        )?;
        if !opts.read_only
            && !t.no_tools
            && let Some(enabled) = opts.subagents
        {
            tools.retain(|tool| !Arc::ptr_eq(tool, &subagent));
            if enabled {
                tools.push(subagent);
            }
        }
        if t.no_compaction {
            tools.retain(|tool| tool.spec().name != "compact");
        }
        if let Some(mcp) = mcp {
            tools = mcp.tools_with_discovery(tools);
        }
        if opts.code_mode {
            tools.push(Arc::new(CodeExecTool::default()));
        }
        let catalog = ion_runtime::ToolCatalog::new(tools)?;
        if mcp.is_some() || self.reserve_subagent() {
            catalog.with_toolbox(mcp.map(|_| "mcp__"))
        } else {
            Ok(catalog)
        }
    }

    fn reserve_subagent(&self) -> bool {
        let t = &self.opts.tuning;
        !self.opts.read_only && !t.no_tools && t.tools.is_none() && t.exclude_tools.is_none()
    }

    pub(super) fn runtime(
        &self,
        cwd: PathBuf,
        mcp: Option<&Arc<McpManager>>,
    ) -> Result<Runtime, RuntimeError> {
        self.runtime_with_tools(cwd, mcp, self.tools(mcp)?)
    }

    pub(super) fn runtime_with_tools(
        &self,
        cwd: PathBuf,
        mcp: Option<&Arc<McpManager>>,
        tools: ion_runtime::ToolCatalog,
    ) -> Result<Runtime, RuntimeError> {
        let opts = &self.opts;
        let t = &opts.tuning;
        let mut builder = Runtime::builder(self.client.clone(), self.model.clone())
            .cwd(cwd)
            .identify_model(true)
            .cache_retention(t.cache_retention.unwrap_or(self.cfg.cache_retention))
            .catalog(tools)
            .compaction(opts.compaction.clone());
        if self.reserve_subagent() {
            builder = builder.reserve_tool(ion_runtime::Tool::spec(&SubagentTool::default()));
        }
        if let Some(level) = opts.effort {
            builder = builder.effort(level);
        }
        if let Some(n) = t.max_steps {
            builder = builder.max_steps(n);
        }
        if let Some(n) = t.max_output {
            builder = builder.max_output(n);
        }
        let prompt = self.workspace_prompt();
        let warn_instructions = opts.warn_instructions;
        let profile = builder
            .build_profile()?
            .with_workspace_prompt(move |cwd, tools| {
                let (text, warnings) = prompt.render(cwd, tools)?;
                if warn_instructions {
                    for warn in warnings {
                        eprintln!(
                            "ion: warning: {}",
                            crate::terminal_text::Filter::default().strip(&warn)
                        );
                    }
                }
                Ok(text)
            })?;
        let rt = Runtime::new(profile);
        Ok(match mcp {
            Some(mcp) => rt.with_tool_restorer(mcp.clone()),
            None => rt,
        })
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
    use ion_runtime::ScriptedProvider;
    use ion_wire::{ModelId, ModelRef, ProviderId};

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
        let resolve: RouteResolver = Arc::new(|spec| {
            let (provider, model) = spec.split_once('/').unwrap();
            Ok(ion_runtime::ResolvedModel::new(
                Arc::new(ScriptedProvider::new([])),
                ModelRef {
                    provider: ProviderId(provider.into()),
                    model: ModelId(model.into()),
                },
            ))
        });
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
            let mut opts = Options::from(&cli);
            opts.prepare(&cfg, route_window, resolve.clone()).unwrap();
            let p = opts.compaction;
            assert_eq!(p.context_window, Some(window));
            assert_eq!(
                p.summarizer.as_ref().map(|s| s.1.model.0.as_str()),
                enabled.then_some(model)
            );
            assert_eq!(p.reserve_tokens, 100);
            assert_eq!(p.keep_recent_tokens, 200);
            assert_eq!(p.enabled, enabled);
            assert_eq!(p.hints, hints);
        }
    }

    #[test]
    fn profile_publishes_only_selected_tools_with_prompt_context() {
        use ion_coding::{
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
            "-ls",
            "--skill",
            "guide.md",
            "--compaction-hints",
            "--cache-retention",
            "long",
            "--thinking",
            "high",
            "--max-output",
            "123",
            "--max-steps",
            "4",
            "--append-system-prompt",
            "Preserve the tests",
        ])
        .unwrap();
        let mut setup = Setup {
            home: IonHome::new(cwd.join("ion-home")),
            client: Arc::new(ScriptedProvider::new([])),
            model: ModelRef {
                provider: ProviderId("local".into()),
                model: ModelId("test".into()),
            },
            cfg: Arc::new(Config::default()),
            opts: Options::from(&cli),
            env: ChildEnv::default(),
            mcp_cfg: McpConfig::default(),
            worktrees: Default::default(),
        };
        setup
            .opts
            .prepare(&setup.cfg.compaction, None, setup.resolver(false))
            .unwrap();
        let rt = setup.runtime(cwd.clone(), None).unwrap();
        let p = rt.profile();
        let names: Vec<_> = p.tools.specs().map(|tool| tool.name.as_str()).collect();
        assert_eq!(names, ["compact", "find", "grep", "read"]);
        assert_eq!(p.cache_retention, ion_wire::CacheRetention::Long);
        assert_eq!(p.effort, Some(ion_wire::Effort::High));
        assert_eq!(p.max_output, 123);
        assert_eq!(p.max_steps, 4);
        assert_eq!(p.cwd(), cwd);
        let systems: Vec<_> = p.system().collect();
        let [system] = systems.as_slice() else {
            panic!("expected a single system prompt")
        };
        for text in [
            "expert coding assistant",
            "- compact:",
            "- grep:",
            "Keep public names",
            "Verify the workspace",
            "Preserve the tests",
        ] {
            assert!(system.contains(text), "{system}");
        }
        assert!(!system.contains("- ls:"));
    }
}
