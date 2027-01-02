use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use ion_ai::{CacheRetention, Effort, ModelContext, ModelRef, ReplaySource};
use ion_session::{Authority, Clock, ContextConfig};

use crate::{
    ExecutionBackend, HookPipeline, ModelProvider, Policy, RuntimeError, SystemClock, Tool,
    ToolCatalog, ToolSurface,
};

#[derive(Clone)]
pub struct CompactionPolicy {
    /// Enable automatic threshold and overflow compaction.
    pub enabled: bool,
    /// Include informational context usage reminders.
    pub hints: bool,
    pub context_window: Option<u64>,
    pub reserve_tokens: u64,
    pub keep_recent_tokens: u64,
    pub summarizer: Option<crate::ResolvedModel>,
}

impl Default for CompactionPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            hints: false,
            context_window: None,
            reserve_tokens: 16_384,
            keep_recent_tokens: 20_000,
            summarizer: None,
        }
    }
}

use crate::RetryPolicy;

type Render = dyn Fn(ToolSurface<'_>) -> String + Send + Sync;
type PromptLoader = dyn Fn(&Path) -> Result<Arc<Render>, RuntimeError> + Send + Sync;

#[derive(Clone)]
struct WorkspacePrompt {
    load: Arc<PromptLoader>,
    render: Arc<Render>,
}

#[derive(Clone)]
pub struct RuntimeProfile {
    pub backend: ExecutionBackend,
    pub model: ModelRef,
    pub system: Vec<String>,
    workspace_prompt: Option<WorkspacePrompt>,
    identify_model: bool,
    pub effort: Option<Effort>,
    pub cache_retention: CacheRetention,
    pub max_output: u32,
    pub context: ContextConfig,
    pub compaction: CompactionPolicy,
    pub retry: RetryPolicy,
    pub tools: ToolCatalog,
    pub(crate) reserved: std::collections::BTreeMap<String, ion_ai::ToolSpec>,
    pub(crate) restorer: Option<Arc<dyn crate::RestoreTools>>,
    pub hooks: HookPipeline,
    pub(crate) peer_group: Option<crate::AgentGroup>,
    pub(crate) cwd: PathBuf,
    pub clock: Arc<dyn Clock>,
    pub approval: Option<Arc<dyn crate::Approval>>,
    pub policy: Policy,
}

impl RuntimeProfile {
    pub(crate) fn context_policy(&self) -> crate::turn::ContextPolicy<'_> {
        crate::turn::ContextPolicy {
            context: &self.context,
            enabled: self.compaction.enabled,
            hints: self.compaction.hints,
            context_window: self.compaction.context_window,
            reserve_tokens: self.compaction.reserve_tokens,
        }
    }

    pub(crate) fn bind_tools(mut self) -> Self {
        self.tools = self.tools.for_policy(&self.policy);
        self
    }

    pub(crate) fn summarizer_available(&self) -> bool {
        self.backend.provider().is_some_and(|provider| {
            self.compaction
                .summarizer
                .as_ref()
                .map_or(provider, |route| route.provider.as_ref())
                .available()
        })
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    pub fn with_cwd(self, cwd: impl AsRef<Path>) -> Result<Self, RuntimeError> {
        let cwd = canonical_cwd(cwd.as_ref(), &self.policy)?;
        self.bind_workspace(cwd)
    }

    pub(crate) fn with_child_cwd(self, cwd: PathBuf) -> Result<Self, RuntimeError> {
        let cwd = canonical_cwd(&self.cwd.join(cwd), &self.policy)?;
        self.bind_child_workspace(cwd)
    }

    pub(crate) fn restore_child_cwd(self, saved: Option<&str>) -> Result<Self, RuntimeError> {
        let saved = saved.map(Path::new).ok_or_else(|| {
            RuntimeError::InvalidConfig("Worker workspace not recorded; specify cwd".into())
        })?;
        // Child journals record the resolved directory, not the caller's alias.
        // Reject a redirected path before loading instructions from its new target.
        let cwd = canonical_cwd(saved, &self.policy)?;
        if cwd != saved {
            return Err(RuntimeError::InvalidConfig(
                "Saved worker workspace changed; specify cwd".into(),
            ));
        }
        self.bind_child_workspace(cwd)
    }

    fn bind_child_workspace(self, cwd: PathBuf) -> Result<Self, RuntimeError> {
        if self.policy.permissions != crate::HostPermissions::Unsandboxed
            && !cwd.starts_with(&self.cwd)
        {
            return Err(RuntimeError::InvalidConfig(
                "child workspace exceeds its parent policy".into(),
            ));
        }
        self.bind_workspace(cwd)
    }

    fn bind_workspace(mut self, cwd: PathBuf) -> Result<Self, RuntimeError> {
        self.cwd = cwd;
        if let Some(prompt) = &mut self.workspace_prompt {
            prompt.render = (prompt.load)(&self.cwd)?;
        }
        Ok(self)
    }

    /// Load workspace resources on setup or directory change. The returned
    /// renderer must be pure: requests use it with the current tool catalog.
    pub fn with_workspace_prompt<F>(
        self,
        load: impl Fn(&Path) -> Result<F, RuntimeError> + Send + Sync + 'static,
    ) -> Result<Self, RuntimeError>
    where
        F: Fn(ToolSurface<'_>) -> String + Send + Sync + 'static,
    {
        self.with_workspace_resources(move |cwd| Ok((load(cwd)?, ())))
            .map(|(profile, ())| profile)
    }

    /// Return host metadata from the same load as the initial prompt. A child
    /// changing directories gets a fresh renderer, never the parent's UI state.
    pub fn with_workspace_resources<F, T>(
        mut self,
        load: impl Fn(&Path) -> Result<(F, T), RuntimeError> + Send + Sync + 'static,
    ) -> Result<(Self, T), RuntimeError>
    where
        F: Fn(ToolSurface<'_>) -> String + Send + Sync + 'static,
    {
        let (render, resources) = load(&self.cwd)?;
        self.workspace_prompt = Some(WorkspacePrompt {
            render: Arc::new(render),
            load: Arc::new(move |cwd| Ok(Arc::new(load(cwd)?.0))),
        });
        Ok((self, resources))
    }

    /// Preview a profile before activation, including its policy filter.
    pub fn system(&self) -> impl Iterator<Item = String> {
        let tools = self.tools.clone().for_policy(&self.policy);
        self.render(ToolSurface::new(&tools, &self.reserved))
    }

    /// Runtime profiles already hold the policy-bound, frozen attempt.
    pub(crate) fn surface(&self) -> ToolSurface<'_> {
        ToolSurface::new(&self.tools, &self.reserved)
    }

    fn render<'a>(&'a self, surface: ToolSurface<'_>) -> impl Iterator<Item = String> + use<'a> {
        let workspace = self
            .workspace_prompt
            .as_ref()
            .map(|prompt| (prompt.render)(surface));
        self.system.iter().cloned().chain(workspace)
    }

    pub fn authority(&self) -> Authority {
        self.authority_with(&self.tools.clone().for_policy(&self.policy))
    }

    pub(crate) fn authority_with(&self, tools: &ToolCatalog) -> Authority {
        use sha2::{Digest, Sha256};

        let (execution, primary) = self.backend.identities();
        let mut scope = serde_json::json!([
            "ion execution scope v2",
            self.cwd.as_os_str().as_encoded_bytes(),
            match &self.backend {
                ExecutionBackend::Model(_) => serde_json::json!(execution),
                ExecutionBackend::Agent(_) => serde_json::json!({"external_agent":execution}),
            },
            self.hooks.identities(),
            // A host can keep a review inbox ready for later backend switches.
            // Without hooks a native model cannot request approval, so attaching
            // that inbox must not invalidate an interrupted headless turn.
            self.approval
                .as_ref()
                .filter(|_| !self.hooks.is_empty()
                    || matches!(self.backend, ExecutionBackend::Agent(_)))
                .map(|a| a.execution_identity()),
            self.policy.execution_identity(),
        ]);
        if let Some(group) = &self.peer_group
            && let Some(scope) = scope.as_array_mut()
        {
            scope.push(serde_json::json!({"peer_group":group.name()}));
        }
        let mut summary = None;
        if let Some(route) = &self.compaction.summarizer
            && let Some(scope) = scope.as_array_mut()
        {
            let backend = ExecutionBackend::Model(route.provider.clone());
            let (id, recipient) = backend.identities();
            scope.push(serde_json::json!([id, route.model]));
            if self.backend.provider().is_some() && route.provider.available() {
                summary = Some(recipient);
            }
        }
        let auth = tools
            .scoped_authority(self.model.clone(), Sha256::digest(scope.to_string()).into())
            .with_destination(ion_session::Destinations { primary, summary });
        match self.cwd.to_str() {
            Some(cwd) => auth.with_cwd(cwd),
            None => auth,
        }
    }

    pub(crate) fn validate_effort(
        provider: &dyn ModelProvider,
        model: &ModelRef,
        effort: Option<Effort>,
    ) -> Result<(), RuntimeError> {
        if let Some(level) = effort
            && !provider.supports_effort(&model.model.0, level)
        {
            return Err(RuntimeError::InvalidConfig(format!(
                "Thinking level {} is unsupported by this model",
                level.label()
            )));
        }
        Ok(())
    }

    pub(crate) fn validate(&self) -> Result<(), RuntimeError> {
        self.backend
            .validate(&self.model, self.effort, &self.policy)?;
        if let Some(route) = &self.compaction.summarizer {
            Self::validate_effort(route.provider.as_ref(), &route.model, route.effort)?;
        }
        if self.reserved.contains_key("") {
            return Err(RuntimeError::InvalidConfig(
                "empty reserved tool name".into(),
            ));
        }
        if self.model.model.0.is_empty()
            || self.model.provider.0.is_empty()
            || self.max_output == 0
            || self.compaction.context_window == Some(0)
            || self.compaction.summarizer.as_ref().is_some_and(|route| {
                route.model.model.0.is_empty()
                    || route.model.provider.0.is_empty()
                    || route.context_window == Some(0)
                    || route.max_output == Some(0)
            })
            || self.context.input_bytes() == 0
        {
            return Err(RuntimeError::InvalidConfig(
                "invalid model or context limits".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn replay_source(&self) -> ReplaySource {
        ReplaySource {
            model: self.model.clone(),
            api: self.backend.provider().and_then(ModelProvider::wire_format),
            scope: self
                .backend
                .provider()
                .and_then(ModelProvider::replay_scope),
        }
    }

    pub(crate) fn identify(&self, model: &ModelRef, system: &mut Vec<String>) {
        if !self.identify_model {
            return;
        }
        let id = serde_json::json!(model.model.0)
            .to_string()
            .replace('<', "\\u003c");
        let provider = serde_json::json!(model.provider.0)
            .to_string()
            .replace('<', "\\u003c");
        let section =
            format!("<model>\nYou are powered by the model {id} (provider: {provider}).\n</model>");
        // Some chat templates consume only the initial system message.
        if let Some(first) = system.first_mut() {
            first.push_str("\n\n");
            first.push_str(&section);
        } else {
            system.push(section);
        }
    }

    pub(crate) fn model_context(&self) -> ModelContext {
        let surface = self.surface();
        let mut system = self.render(surface).collect();
        self.identify(&self.model, &mut system);
        let source = self.replay_source();
        let provider = self.backend.provider();
        let (tools, disabled, mask) =
            provider.map_or_else(Default::default, |p| surface.declarations(&source, p));
        let inline_settings = matches!(
            source.api,
            Some(ion_ai::WireFormat::Responses | ion_ai::WireFormat::Anthropic)
        ) && source.scope.is_some()
            && provider.is_some_and(|p| p.supports_inline_settings(&self.model.model.0));
        ModelContext {
            inline_settings,
            inline_tools: match source.api {
                Some(ion_ai::WireFormat::Anthropic) => mask.is_some(),
                Some(ion_ai::WireFormat::Responses) => {
                    inline_settings
                        && provider.is_some_and(|p| p.supports_tool_mask(&self.model.model.0))
                }
                _ => false,
            },
            validated_tools: mask == Some(ion_ai::WireFormat::Gemini),
            source,
            system,
            tools,
            nested: Vec::new(),
            disabled,
            max_output: self.max_output,
            effort: self.effort,
        }
    }
}

pub struct RuntimeBuilder {
    profile: RuntimeProfile,
    tools: Option<Vec<Arc<dyn Tool>>>,
}

impl RuntimeBuilder {
    pub fn new(backend: ExecutionBackend, model: ModelRef) -> Self {
        Self {
            profile: RuntimeProfile {
                backend,
                model,
                system: Vec::new(),
                workspace_prompt: None,
                identify_model: false,
                effort: None,
                cache_retention: CacheRetention::default(),
                max_output: 16_384,
                compaction: CompactionPolicy::default(),
                retry: RetryPolicy::default(),
                context: ContextConfig {
                    max_input_bytes: 512 * 1024,
                    reply_reserve_bytes: 32 * 1024,
                    keep_recent_turns: 2,
                },
                tools: ToolCatalog::default(),
                reserved: Default::default(),
                restorer: None,
                hooks: HookPipeline::default(),
                peer_group: None,
                cwd: PathBuf::new(),
                clock: Arc::new(SystemClock::default()),
                approval: None,
                policy: Policy::default(),
            },
            tools: None,
        }
    }

    pub fn system(mut self, system: Vec<String>) -> Self {
        self.profile.system = system;
        self
    }

    /// Add the selected model's identity to each model-facing request.
    pub fn identify_model(mut self, enabled: bool) -> Self {
        self.profile.identify_model = enabled;
        self
    }

    pub fn cache_retention(mut self, retention: CacheRetention) -> Self {
        self.profile.cache_retention = retention;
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

    pub fn compaction(mut self, policy: CompactionPolicy) -> Self {
        self.profile.compaction = policy;
        self
    }

    pub fn compaction_hints(mut self, hints: bool) -> Self {
        self.profile.compaction.hints = hints;
        self
    }

    pub fn context_window(mut self, tokens: u64) -> Self {
        self.profile.compaction.context_window = Some(tokens);
        self
    }

    pub fn retry(mut self, policy: RetryPolicy) -> Self {
        self.profile.retry = policy;
        self
    }

    /// Keep a root-only declaration stable on routes with native tool masks.
    /// This never registers an implementation or enables the tool.
    pub fn reserve_tool(mut self, mut spec: ion_ai::ToolSpec) -> Self {
        spec.schema.sort_all_objects();
        self.profile.reserved.insert(spec.name.clone(), spec);
        self
    }

    pub fn catalog(mut self, catalog: ToolCatalog) -> Self {
        self.tools = None;
        self.profile.tools = catalog;
        self
    }

    pub fn tools(mut self, tools: Vec<Arc<dyn Tool>>) -> Self {
        self.tools = Some(tools);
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

    pub fn approval(mut self, approval: impl crate::Approval + 'static) -> Self {
        self.profile.approval = Some(Arc::new(approval));
        self
    }

    pub fn policy(mut self, policy: Policy) -> Self {
        self.profile.policy = policy;
        self
    }

    pub fn build(self) -> Result<crate::Runtime, RuntimeError> {
        self.build_profile().map(crate::Runtime::new)
    }

    pub fn build_profile(mut self) -> Result<RuntimeProfile, RuntimeError> {
        let p = &mut self.profile;
        p.validate()?;
        p.cwd = canonical_cwd(&p.cwd, &p.policy)?;
        if let Some(tools) = self.tools.take() {
            p.tools = ToolCatalog::new(tools)?;
        }
        Ok(self.profile)
    }
}

fn canonical_cwd(path: &Path, policy: &Policy) -> Result<PathBuf, RuntimeError> {
    let cwd = std::fs::canonicalize(if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path
    })?;
    if policy.permissions != crate::HostPermissions::Unsandboxed
        && (cwd.parent().is_none() || cwd.to_str().is_none())
    {
        return Err(RuntimeError::InvalidConfig(
            "sandbox requires a non-root UTF-8 workspace directory".into(),
        ));
    }
    if !cwd.is_dir() {
        return Err(RuntimeError::InvalidConfig(
            "cwd must be a directory".into(),
        ));
    }
    Ok(cwd)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::ScriptedProvider;
    use ion_ai::{ModelId, ProviderId};

    fn profile(system: Vec<String>, policy: Policy) -> RuntimeProfile {
        crate::Runtime::builder(
            ScriptedProvider::default(),
            ModelRef {
                provider: ProviderId("p".into()),
                model: ModelId("m".into()),
            },
        )
        .system(system)
        .policy(policy)
        .build_profile()
        .unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn only_explicit_child_selection_can_follow_a_redirected_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let link = root.join("saved");
        let other = root.join("other");
        std::fs::create_dir(&other).unwrap();
        std::os::unix::fs::symlink(&other, &link).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let profile = profile(vec![], Policy::default())
            .with_cwd(&root)
            .unwrap()
            .with_workspace_prompt(move |cwd| {
                tx.send(cwd.to_owned()).unwrap();
                Ok(|_: ToolSurface<'_>| String::new())
            })
            .unwrap();
        assert_eq!(rx.try_recv().unwrap(), root);
        assert!(profile.clone().restore_child_cwd(None).is_err());
        assert!(profile.clone().restore_child_cwd(link.to_str()).is_err());
        assert!(rx.try_recv().is_err());
        let selected = profile.with_child_cwd(link).unwrap();
        assert_eq!(selected.cwd(), other);
        assert_eq!(rx.try_recv().unwrap(), other);
    }

    /// Instruction prose is context provenance, never authority: changing
    /// every system string must leave the executed authority untouched.
    #[test]
    fn authority_ignores_prompt_prose() {
        let a = profile(
            vec!["Follow AGENTS.md strictly; never edit tests.".into()],
            Policy::default(),
        );
        let b = profile(
            vec!["Completely different instructions.".into()],
            Policy::default(),
        );
        assert_eq!(a.authority(), b.authority());
    }

    #[test]
    fn model_context_tracks_the_request_route_without_changing_sdk_defaults() {
        let mut p = profile(vec!["custom".into()], Policy::default());
        assert_eq!(p.model_context().system, ["custom"]);
        let authority = p.authority();
        p.identify_model = true;
        assert_eq!(p.authority(), authority);
        assert!(p.model_context().system[0].contains(r#""m""#));
        p.model.model = ModelId("other".into());
        let req = p.model_context();
        assert_eq!(req.system.len(), 1);
        assert!(req.system[0].starts_with("custom\n\n<model>"));
        assert!(req.system[0].contains(r#""other""#));
        assert!(!req.system[0].contains(r#""m""#));
    }

    #[test]
    fn gemini_reservations_fall_back_before_dispatch_for_incompatible_schemas() {
        let mut p = profile(vec![], Policy::default());
        p.backend = ExecutionBackend::Model(Arc::new(
            crate::HttpProvider::new(crate::Endpoint {
                base_url: "https://generativelanguage.googleapis.com/v1beta"
                    .parse()
                    .unwrap(),
                wire: ion_ai::WireFormat::Gemini,
                api_key: None,
                headers: vec![],
                chat_token_field: None,
                chat_reasoning: None,
            })
            .unwrap(),
        ));
        p.model.model = ModelId("gemini-4-hydrogen".into());
        assert!(!p.model_context().validated_tools);
        p.reserved.insert(
            "optional".into(),
            ion_ai::ToolSpec {
                name: "optional".into(),
                description: String::new(),
                schema: serde_json::json!({"type":"object"}),
            },
        );
        let masked = p.model_context();
        assert!(masked.validated_tools);
        assert_eq!(masked.disabled, ["optional"]);
        p.reserved.get_mut("optional").unwrap().schema = serde_json::json!({"type":"string"});
        let ordinary = p.model_context();
        assert!(!ordinary.validated_tools);
        assert!(ordinary.tools.is_empty());
        assert!(matches!(
            ordinary.reconcile(Some(&masked)),
            Some((_, Some(ion_ai::ContextChange::Checkpoint(_))))
        ));
    }

    #[test]
    fn approval_affects_native_recovery_only_with_hooks() {
        struct Review;
        impl crate::Hook for Review {}
        let mut p = profile(vec![], Policy::default());
        let native = p.authority();
        p.approval = Some(Arc::new(crate::DecisionInbox::default().sender()));
        assert_eq!(native, p.authority());
        p.hooks = HookPipeline::new(vec![Arc::new(Review)]);
        let reviewed = p.authority();
        p.approval = None;
        assert_ne!(reviewed, p.authority());
    }

    #[test]
    fn authority_tracks_structured_policy() {
        let a = profile(vec![], Policy::default());
        let b = profile(
            vec![],
            Policy {
                permissions: crate::HostPermissions::Seatbelt,
                worktree: false,
            },
        );
        assert_ne!(a.authority(), b.authority());
    }
}
