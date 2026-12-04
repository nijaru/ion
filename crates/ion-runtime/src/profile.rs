use std::{path::PathBuf, sync::Arc};

use ion_core::{Authority, Clock, ContextConfig};
use ion_wire::{Effort, ModelRef};

use crate::{HookPipeline, ModelProvider, RuntimeError, SystemClock, Tool, ToolCatalog};

pub struct RuntimeProfile {
    pub provider: Arc<dyn ModelProvider>,
    pub model: ModelRef,
    pub system: Vec<String>,
    pub effort: Option<Effort>,
    pub max_output: u32,
    pub context: ContextConfig,
    pub tools: ToolCatalog,
    pub hooks: HookPipeline,
    pub cwd: PathBuf,
    pub clock: Arc<dyn Clock>,
}

impl RuntimeProfile {
    pub fn builder(
        provider: impl ModelProvider + 'static,
        model: ModelRef,
    ) -> RuntimeProfileBuilder {
        RuntimeProfileBuilder::new(provider, model)
    }

    pub fn authority(&self) -> Authority {
        self.tools.authority(self.model.clone())
    }
}

pub struct RuntimeProfileBuilder {
    profile: RuntimeProfile,
    tools: Option<Vec<Arc<dyn Tool>>>,
}

impl RuntimeProfileBuilder {
    fn new(provider: impl ModelProvider + 'static, model: ModelRef) -> Self {
        Self {
            profile: RuntimeProfile {
                provider: Arc::new(provider),
                model,
                system: Vec::new(),
                effort: None,
                max_output: 4096,
                context: ContextConfig {
                    max_input_bytes: 512 * 1024,
                    reply_reserve_bytes: 32 * 1024,
                    keep_recent_turns: 2,
                },
                tools: ToolCatalog::default(),
                hooks: HookPipeline::default(),
                cwd: PathBuf::new(),
                clock: Arc::new(SystemClock::default()),
            },
            tools: None,
        }
    }

    pub fn system(mut self, system: Vec<String>) -> Self {
        self.profile.system = system;
        self
    }

    pub fn effort(mut self, effort: Effort) -> Self {
        self.profile.effort = Some(effort);
        self
    }

    pub fn max_output(mut self, max_output: u32) -> Self {
        self.profile.max_output = max_output;
        self
    }

    pub fn context(mut self, context: ContextConfig) -> Self {
        self.profile.context = context;
        self
    }

    pub fn tools(mut self, tools: Vec<Arc<dyn Tool>>) -> Self {
        self.tools = Some(tools);
        self
    }

    pub fn tool_catalog(mut self, tools: ToolCatalog) -> Self {
        self.tools = None;
        self.profile.tools = tools;
        self
    }

    pub fn hooks(mut self, hooks: HookPipeline) -> Self {
        self.profile.hooks = hooks;
        self
    }

    pub fn cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.profile.cwd = cwd.into();
        self
    }

    pub fn clock(mut self, clock: impl Clock + 'static) -> Self {
        self.profile.clock = Arc::new(clock);
        self
    }

    pub fn build(mut self) -> Result<RuntimeProfile, RuntimeError> {
        let p = &mut self.profile;
        if p.model.model.0.is_empty()
            || p.model.provider.0.is_empty()
            || p.max_output == 0
            || p.context.max_input_bytes <= p.context.reply_reserve_bytes
        {
            return Err(RuntimeError::InvalidConfig(
                "invalid model or context limits".into(),
            ));
        }
        p.cwd = std::path::absolute(if p.cwd.as_os_str().is_empty() {
            std::path::Path::new(".")
        } else {
            &p.cwd
        })?;
        if let Some(tools) = self.tools {
            p.tools = ToolCatalog::new(tools)?;
        }
        Ok(self.profile)
    }
}
