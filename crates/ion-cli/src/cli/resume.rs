//! Construct a copyable resume hint from the launch policy, never from raw argv.

use std::ffi::{OsStr, OsString};

use ion_app::{ResourceSelection, SessionCatalog};
use ion_core::{CompletionDelivery, Session};

use super::Invocation;
use crate::terminal_client::TuiMode;

#[derive(Default)]
pub(crate) struct Options {
    args: Vec<OsString>,
}

impl Options {
    pub(crate) fn capture(cli: &Invocation) -> Self {
        let mut options = Self::default();
        if cli.read_only {
            options.flag("--read-only");
        } else {
            if let Some(patterns) = cli.tool_selection.included_patterns() {
                options.option("--tools", patterns.join(","));
            }
            let exclude = cli.tool_selection.excluded_patterns();
            if !exclude.is_empty() {
                options.option("--exclude-tools", exclude.join(","));
            }
        }
        if cli.code_mode {
            options.flag("--code-mode");
        }
        if cli.completion_delivery != CompletionDelivery::default() {
            options.option("--completion-delivery", cli.completion_delivery.as_str());
        }
        if let Some(scope) = &cli.model_scope {
            options.option("--models", scope.join(","));
        }
        if cli.tui_mode != TuiMode::default() {
            options.option("--tui-mode", cli.tui_mode.label());
        }
        if cli.dedicated_pane {
            options.flag("--dedicated-pane");
        }
        if let Some(theme) = &cli.use_theme {
            options.option("--use-theme", theme);
        }
        // Session state supplies model and reasoning. Never repeat a selector,
        // prompt, piped input, or attachment from the original launch.
        options
    }

    pub(crate) fn add_resources(&mut self, selection: &ResourceSelection) {
        for (paths, no_defaults, add_path) in [
            (&selection.skills, "--no-skills", "--skill"),
            (
                &selection.prompt_templates,
                "--no-prompt-templates",
                "--prompt-template",
            ),
        ] {
            if !paths.includes_defaults() {
                self.flag(no_defaults);
            }
            // Reopen may start in a different workspace. Reuse the anchored
            // paths used by the live Host, not the originally typed spelling.
            for path in paths.explicit_paths() {
                self.option(add_path, path);
            }
        }
    }

    fn flag(&mut self, name: &str) {
        self.args.push(name.into());
    }

    fn option(&mut self, name: &str, value: impl AsRef<OsStr>) {
        let mut arg = OsString::from(name);
        arg.push("=");
        arg.push(value);
        self.args.push(arg);
    }

    pub(crate) fn command(&self, catalog: &SessionCatalog, session: &Session) -> Option<String> {
        let path = session.file_path().ok()?;
        let selector = if catalog.is_managed_path(path) {
            OsString::from(session.id().to_string())
        } else {
            // Custom saves outside the catalog need their absolute database path.
            std::path::absolute(path).ok()?.into_os_string()
        };
        let prefix = [
            OsStr::new("ion"),
            OsStr::new("--session"),
            selector.as_os_str(),
            OsStr::new("chat"),
        ];
        let mut command = String::new();
        for arg in prefix
            .into_iter()
            .chain(self.args.iter().map(OsString::as_os_str))
        {
            let arg = arg.to_str()?;
            if arg.chars().any(char::is_control) {
                // Do not print a partial hint with some options missing.
                return None;
            }
            if !command.is_empty() {
                command.push(' ');
            }
            command.push_str(&shlex::try_quote(arg).ok()?);
        }
        Some(command)
    }
}
