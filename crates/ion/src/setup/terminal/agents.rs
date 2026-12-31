use super::Host;
use crate::{
    Result,
    setup::{discover::acp, input, peer},
};
use ion_harness::config::{ANTIGRAVITY, AcpProvider};
use ion_ui::AgentChange;

pub(super) fn configuration(peer: &AcpProvider) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(serde_json::json!(peer).to_string()).into()
}

impl Host<'_> {
    pub(super) async fn edit_agent(
        &self,
        id: &str,
        change: AgentChange,
        expected: [u8; 32],
    ) -> Result<()> {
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
        if configuration(&selected) != expected {
            return Err(input("Agent configuration changed; reopen /agent").into());
        }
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
            // The cache is keyed by the complete peer. Don't report that a
            // replacement was refreshed when only the old command completed.
            if peer::provider(&self.load_config()?, id) != before {
                return Err(input("Agent configuration changed; reopen /agent").into());
            }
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
