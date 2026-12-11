use std::sync::Arc;

use ion_coding::{
    ChildEnv,
    config::{Config, Route},
    mcp::McpManager,
};
use ion_runtime::{RestoreTools, RuntimeError, Session, ToolCatalog, ToolError, ToolUpdate};

use super::{Host, credential_names};

pub(super) struct Replacement {
    pub(super) env: ChildEnv,
    pub(super) mcp: Option<Arc<McpManager>>,
}

impl Host<'_> {
    pub(super) async fn change_subagents(
        &self,
        session: &Session,
        enabled: bool,
    ) -> Result<(), String> {
        use ion_tui::TuiHost;

        if self.subagents_locked() {
            return Err("Subagents are fixed by invocation options".into());
        }
        let mut setup = self.setup.clone();
        setup.cfg = Arc::new(setup.home.load().map_err(|err| err.to_string())?);
        let tool = setup.subagent();
        let previous = session.catalog().iter_specs().any(|s| s.name == "subagent");
        session
            .set_tool_enabled(tool.clone(), enabled)
            .await
            .map_err(|err| err.to_string())?;
        let saved = setup
            .home
            .update_config::<_, ion_coding::config::ConfigError>(|cfg| {
                cfg.set_subagents(enabled);
                Ok(())
            });
        if let Err(err) = saved {
            let restored = session.set_tool_enabled(tool, previous).await;
            return Err(match restored {
                Ok(()) => err.to_string(),
                Err(restore) => {
                    format!("{err}; could not restore previous tool selection: {restore}")
                }
            });
        }
        Ok(())
    }

    pub(super) fn child_env(&self, cfg: &Config, route: Option<&Route>) -> ChildEnv {
        let mut scope = self.scope.borrow_mut();
        // An edit doesn't remove the old credential's value from the parent environment.
        scope.seen.deny(credential_names(cfg, route));
        scope.seen.clone()
    }

    pub(super) fn prepare_tools(
        &self,
        session: &Session,
        cfg: Config,
        route: Option<&Route>,
    ) -> Result<(Option<ToolUpdate>, Option<Replacement>), RuntimeError> {
        let env = self.child_env(&cfg, route);
        let mut setup = self.setup.clone();
        setup.cfg = Arc::new(cfg);
        if env == self.scope.borrow().env {
            let update = if session.catalog().iter_specs().any(|s| s.name == "subagent") {
                Some(ToolUpdate::Overlay(ToolCatalog::new([setup.subagent()])?))
            } else {
                None
            };
            return Ok((update, None));
        }
        setup.env = env.clone();
        let mcp = setup.mcp();
        let tools = setup.tools(mcp.as_ref())?;
        let restorer = mcp.clone().map(|m| m as Arc<dyn RestoreTools>);
        let update = ToolUpdate::Replace(ToolCatalog::new(tools)?, restorer);
        Ok((Some(update), Some(Replacement { env, mcp })))
    }

    pub(super) async fn retire(
        &self,
        next: Option<Replacement>,
        accepted: bool,
    ) -> Result<(), ToolError> {
        let Some(next) = next else { return Ok(()) };
        let old = if accepted {
            let mut scope = self.scope.borrow_mut();
            scope.env = next.env;
            std::mem::replace(&mut scope.mcp, next.mcp)
        } else {
            next.mcp
        };
        if let Some(old) = old {
            old.close().await?;
        }
        Ok(())
    }
}
