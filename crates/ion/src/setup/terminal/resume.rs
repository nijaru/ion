use std::path::Path;

use ion_agent::Session;
use ion_harness::Access;
use ion_tui::screen::ResumeCommand;

use super::{Cli, Host};
use crate::setup::reopen;

impl Host<'_> {
    pub(super) async fn resume_command(
        &self,
        session: &Session,
        cwd: &Path,
    ) -> Option<ResumeCommand> {
        let binding = session.history_binding()?;
        let flags = launch_flags(self.cli, self.setup.opts.access)?;
        let home = self.setup.home.clone();
        let id = session.id().clone();
        let cancel = ion_agent::CancellationToken::new();
        let _guard = cancel.clone().drop_guard();
        let selector = tokio::task::spawn_blocking(move || {
            reopen::resume_selector(&home, &binding, &id, &cancel)
        })
        .await
        .ok()??;
        // Never trust argv[0], repeat a prompt or rely on a new shell's PATH.
        // --cwd overrides a journal's possibly different recorded workspace.
        let exe = std::env::current_exe().ok()?;
        if !exe.is_absolute() {
            return None;
        }
        let mut argv = vec![
            exe.to_str()?.to_owned(),
            "--session".into(),
            selector,
            "--cwd".into(),
            cwd.to_str()?.to_owned(),
        ];
        argv.extend(flags.into_iter().map(str::to_owned));
        Some(ResumeCommand {
            argv,
            cwd: Some(cwd.to_owned()),
        })
    }
}

/// Reconstruct only known switches. Never persist arbitrary option values
/// (including prompts, tool lists, model queries and credential profiles),
/// override a future access restriction with --full-access, or create a worktree.
fn launch_flags(cli: &Cli, access: Access) -> Option<Vec<&'static str>> {
    if cli.no_session
        || cli.full_access
        || cli.worktree
        || cli.peer_group.is_some()
        || cli.model.is_some()
        || cli.agent.is_some()
        || !cli.models.is_empty()
    {
        return None;
    }
    let mut flags = Vec::new();
    for (set, flag) in cli.tuning.flags() {
        if set {
            match flag {
                "--no-tools"
                | "--no-skills"
                | "--no-compaction"
                | "--compaction-hints"
                | "--no-compaction-hints" => flags.push(flag),
                _ => return None,
            }
        }
    }
    if !cli.tuning.no_tools {
        match access {
            Access::FullAccess => {}
            Access::ReadOnly => flags.push("--read-only"),
            Access::WorkspaceWrite => flags.push("--workspace-write"),
        }
    }
    for (set, flag) in [
        (cli.no_worktree, "--no-worktree"),
        (cli.review_bash, "--review-bash"),
        (cli.no_instructions, "--no-instructions"),
        (cli.fullscreen, "--fullscreen"),
        (cli.inline, "--inline"),
    ] {
        if set {
            flags.push(flag);
        }
    }
    Some(flags)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use clap::Parser;

    #[test]
    fn preserves_effective_restrictions_and_skips_unsupported_launches() {
        let cli = Cli::parse_from([
            "ion",
            "--review-bash",
            "--no-skills",
            "--no-instructions",
            "private prompt",
        ]);
        assert_eq!(
            launch_flags(&cli, Access::WorkspaceWrite).unwrap(),
            [
                "--no-skills",
                "--workspace-write",
                "--review-bash",
                "--no-instructions"
            ]
        );
        let cli = Cli::parse_from(["ion", "--no-tools"]);
        assert_eq!(
            launch_flags(&cli, Access::ReadOnly).unwrap(),
            ["--no-tools"]
        );
        for args in [
            vec!["--full-access"],
            vec!["--worktree"],
            vec!["--no-session"],
            vec!["--system-prompt", "secret"],
            vec!["--append-system-prompt", "secret"],
            vec!["--tools", "read"],
            vec!["--exclude-tools", "bash"],
            vec!["--model", "provider/custom"],
            vec!["--peer-group", "private"],
            vec!["--max-output", "128"],
        ] {
            let cli = Cli::parse_from(std::iter::once("ion").chain(args));
            assert!(launch_flags(&cli, Access::FullAccess).is_none());
        }
    }
}
