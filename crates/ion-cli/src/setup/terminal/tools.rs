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
        let mut tools = setup.tools(mcp.as_ref())?;
        if session.catalog().iter_specs().any(|s| s.name == "compact")
            && !tools.iter().any(|tool| tool.spec().name == "compact")
        {
            tools.push(Arc::new(ion_runtime::CompactTool));
        }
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
