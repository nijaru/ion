use super::Host;
use crate::{
    Result,
    setup::{discover::acp, input, peer},
};
use ion_harness::config::{ANTIGRAVITY, AcpProvider};
use ion_ui::AgentChange;

impl Host<'_> {
    pub(super) async fn edit_agent(&self, id: &str, change: AgentChange) -> Result<()> {
        let cfg = self.load_config()?;
        let before = peer::provider(&cfg, id);
        let selected = match change {
            AgentChange::EnableAntigravity if id == ANTIGRAVITY && before.is_none() => {
                AcpProvider::detect_antigravity()
                    .ok_or_else(|| input("Install agy and sign in with agy first"))?
            }
            AgentChange::EnableAntigravity => {
                return Err(input("Agent configuration changed; reopen /agent").into());
            }
            _ => before
                .clone()
                .ok_or_else(|| input("Agent is no longer configured"))?,
        };
        if change != AgentChange::Disable {
            if let Some(reason) = self.setup.opts.peer_restriction(&selected) {
                return Err(input(reason).into());
            }
            // Discovery runs outside the config lock with the same cumulative
            // credential exclusions as the interactive peer.
            let env = self.scope.borrow().current().env.clone();
            acp::refresh_peer(&self.setup.home, &selected, &env)
                .await
                .map_err(input)?;
        }
        if change == AgentChange::Refresh {
            return Ok(());
        }
        self.setup.home.update_config(|cfg| -> Result<()> {
            if peer::provider(cfg, id) != before {
                return Err(input("Agent configuration changed; reopen /agent").into());
            }
            if change == AgentChange::Disable {
                cfg.disable_acp(id);
            } else {
                cfg.acp.push(selected);
            }
            Ok(())
        })
    }
}
