#![allow(clippy::unwrap_used)]
use super::*;
use crate::{Access, ToolSelection, select_tools};
use ion_agent::{ToolCatalog, ToolContext, ToolOutput};
use reqwest::Response;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::{Instant, advance};
mod documents;
mod html;
mod routing;
mod snapshots;

fn ctx(cap: usize) -> ToolContext {
    ToolContext::new(Default::default(), Default::default(), cap)
}

#[test]
fn restricted_sessions_cannot_inherit_or_enable_network_tools() {
    for access in [Access::ReadOnly, Access::WorkspaceWrite] {
        for name in ["web_search", "web_fetch"] {
            let opts = ToolSelection {
                access,
                defaults: Some("+web_search,+web_fetch"),
                ..Default::default()
            };
            assert!(opts.locks(name));
            let tools = select_tools(Default::default(), opts, vec![]).unwrap();
            assert!(!tools.iter().any(|t| t.spec().name == name));
            assert!(
                select_tools(
                    Default::default(),
                    ToolSelection {
                        tools: Some(name),
                        ..opts
                    },
                    vec![]
                )
                .is_err()
            );
        }
    }
}

#[test]
fn credential_exclusions_beat_explicit_allow_lists_even_before_config_acceptance() {
    let cfg: crate::config::Config = serde_json::from_value(json!({
        "search":{"providers":["parallel/fast",{"provider":"exa/lite","credential":"EXA_WORK_API_KEY"},
            {"provider":"brave","credential":"BRAVE_WORK_API_KEY"}]}
    }))
    .unwrap();
    let names = crate::resources::credential_names(&cfg, None).collect::<Vec<_>>();
    assert_eq!(
        names,
        ["PARALLEL_API_KEY", "EXA_WORK_API_KEY", "BRAVE_WORK_API_KEY"]
    );
    let mut allow = names.clone();
    allow.push("BRAVE_API_KEY".into());
    let env = crate::ChildEnv::new(allow, vec![]);
    assert!(!env.permits("BRAVE_API_KEY".as_ref()));
    for name in &names {
        assert!(!env.permits(name.as_ref()))
    }
    let mut scope = crate::resources::ToolScope::new(
        Default::default(),
        env.clone(),
        Default::default(),
        Default::default(),
    );
    let next = scope.prepare(cfg, Default::default(), Some(Default::default()));
    assert!(!next.env.same_binding(&env));
    assert!(scope.finish(next, false).is_none());
    assert!(!scope.current().env.latest().same_binding(&env));
}
