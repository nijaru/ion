use std::{
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
    sync::Arc,
};

use ion_coding::{
    RouteResolver, SubagentTool, ToolSelection,
    code_mode::CodeExecTool,
    config::CompactionSettings,
    instructions,
    mcp::McpManager,
    prompt::{SystemPromptOptions, build_system_prompt},
    select_tools, skills,
};
use ion_runtime::{CompactionPolicy, Runtime, RuntimeError, RuntimeProfile};

use super::{Setup, input};
use crate::args::{Cli, Tuning};

const PROMPT_LIMIT: u64 = 256 * 1024;

#[derive(Clone)]
pub(super) struct Options {
    pub(super) tuning: Tuning,
    pub(super) read_only: bool,
    pub(super) effort: Option<ion_wire::Effort>,
    code_mode: bool,
    no_instructions: bool,
    json: bool,
    compaction: CompactionPolicy,
}

impl From<&Cli> for Options {
    fn from(cli: &Cli) -> Self {
        Self {
            tuning: cli.tuning.clone(),
            read_only: cli.read_only,
            effort: cli.tuning.thinking.map(Into::into),
            code_mode: cli.code_mode,
            no_instructions: cli.no_instructions,
            json: cli.json,
            compaction: CompactionPolicy::default(),
        }
    }
}

impl Options {
    pub(super) fn prepare(
        &mut self,
        cfg: &CompactionSettings,
        route_window: Option<u64>,
        resolve: RouteResolver,
    ) -> io::Result<()> {
        let window = self.context_window(cfg, route_window);
        let t = &mut self.tuning;
        t.system_prompt = t.system_prompt.take().map(prompt_text).transpose()?;
        t.append_system_prompt = t.append_system_prompt.take().map(prompt_text).transpose()?;
        let enabled = cfg.enabled && !t.no_compaction;
        let model = t.compaction_model.as_ref().or(cfg.model.as_ref());
        self.compaction = CompactionPolicy {
            enabled,
            hints: enabled
                && !t.no_tools
                && !t.no_compaction_hints
                && (t.compaction_hints || cfg.hints),
            context_window: window,
            reserve_tokens: cfg.reserve_tokens,
            keep_recent_tokens: cfg.keep_recent_tokens,
            summarizer: model
                .map(|spec| {
                    resolve(spec).map_err(|err| input(format!("compaction model {spec}: {err}")))
                })
                .transpose()?,
        };
        Ok(())
    }

    pub(super) fn context_window(
        &self,
        cfg: &CompactionSettings,
        route_window: Option<u64>,
    ) -> Option<u64> {
        self.tuning
            .context_window
            .or(route_window)
            .or(cfg.context_window)
    }

    pub(super) fn set_context_window(&mut self, window: Option<u64>) {
        self.compaction.context_window = window;
    }
}

impl Setup {
    pub(super) fn runtime(
        &self,
        cwd: PathBuf,
        mcp: Option<&Arc<McpManager>>,
    ) -> Result<Runtime, RuntimeError> {
        let cwd = cwd.canonicalize()?;
        let opts = &self.opts;
        let t = &opts.tuning;
        let docs = if opts.no_instructions {
            instructions::Discovery::default()
        } else {
            instructions::discover_with_warnings(&cwd, None, Some(self.home.path()))?
        };
        let skills = if t.no_skills {
            skills::Discovery::default()
        } else {
            skills::discover(skills::SkillOptions {
                cwd: &cwd,
                home: Some(self.home.path()),
                explicit: &t.skill,
            })
        };
        if !opts.json {
            for warn in docs.warnings.iter().chain(&skills.warnings) {
                eprintln!(
                    "ion: warning: {}",
                    crate::terminal_text::Filter::default().strip(warn)
                );
            }
        }

        let mut tools = select_tools(
            self.env.clone(),
            ToolSelection {
                tools: t.tools.as_deref(),
                exclude_tools: t.exclude_tools.as_deref(),
                no_tools: t.no_tools,
                read_only: opts.read_only,
            },
        )?;
        if !opts.read_only && !t.no_tools {
            tools.push(Arc::new(SubagentTool::with_resolver(self.resolver())));
        }
        if let Some(mcp) = mcp {
            tools = mcp.tools_with_discovery(tools);
        }
        if opts.code_mode {
            tools.push(Arc::new(CodeExecTool::default()));
        }
        let mut builder = RuntimeProfile::builder(self.client.clone(), self.model.clone())
            .cwd(&cwd)
            .tools(tools)
            .compaction(opts.compaction.clone());
        if let Some(level) = opts.effort {
            builder = builder.effort(level);
        }
        if let Some(n) = t.max_steps {
            builder = builder.max_steps(n);
        }
        if let Some(n) = t.max_output {
            builder = builder.max_output(n);
        }
        let mut profile = builder.build()?;
        let names: Vec<_> = profile
            .tools
            .specs()
            .map(|tool| tool.name.as_str())
            .collect();
        profile.system = vec![build_system_prompt(SystemPromptOptions {
            cwd: &cwd,
            active_tools: &names,
            custom_prompt: t.system_prompt.as_deref(),
            append_prompt: t.append_system_prompt.as_deref(),
            instructions: &docs.docs,
            skills: &skills.skills,
        })];
        Ok(Runtime::new(profile))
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
            Ok((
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
            assert_eq!(p.summarizer.unwrap().1.model.0, model);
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
            notice: None,
        };
        setup
            .opts
            .prepare(&setup.cfg.compaction, None, setup.resolver())
            .unwrap();
        let rt = setup.runtime(cwd.clone(), None).unwrap();
        let p = rt.profile();
        let names: Vec<_> = p.tools.specs().map(|tool| tool.name.as_str()).collect();
        assert_eq!(names, ["compact", "find", "grep", "read"]);
        assert_eq!(p.effort, Some(ion_wire::Effort::High));
        assert_eq!(p.max_output, 123);
        assert_eq!(p.max_steps, 4);
        assert_eq!(p.cwd(), cwd);
        let [system] = p.system.as_slice() else {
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
