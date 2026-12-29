use super::TuiApp;

pub(super) fn parse(text: &str) -> Option<(&str, bool)> {
    let rest = text.trim_start().strip_prefix('!')?;
    let (command, include) = rest.strip_prefix('!').map_or((rest, true), |s| (s, false));
    Some((command.trim(), include))
}

impl TuiApp {
    pub(super) fn shell_draft(&self) -> Option<(&str, bool)> {
        let text = self.ui.composer.text();
        (!self.ui.composer.literal()).then(|| parse(text)).flatten()
    }

    pub(super) fn restore_shell(&mut self, text: String, reason: &str) {
        let detail = match self.ui.composer.restore_command(text) {
            Ok(()) => "Shell draft restored",
            Err(text) => match self.ui.composer.remember_refused(text, false) {
                Ok(()) => "Shell draft saved in history (↑ to recall)",
                Err(_) => "Shell draft exceeds history limit",
            },
        };
        self.ui.status = Some(format!("{detail} · {reason}"));
        self.dismiss_complete();
    }

    pub(super) fn submit_shell(&mut self, enter: bool) {
        let Some((command, _)) = self.shell_draft() else {
            return;
        };
        self.ui.status = if self.session.passive {
            Some("Turn paused; run /recover or /new".into())
        } else if self.busy() {
            Some("Wait for the current work to finish before running a shell command".into())
        } else if command.is_empty() || !enter {
            Some("Type a command after ! or !! and press Enter".into())
        } else if self.ui.composer.text().len() > 64 * 1024 {
            Some("Shell command exceeds 64 KiB".into())
        } else {
            let text = self.ui.composer.take();
            self.queue_shell(text);
            None
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Action, Intent, Key};

    #[test]
    fn replay_only_recalls_operators_the_host_can_reconstruct() {
        use ion_session::{Entry, OperatorCall, Record, Seq, TurnId, WallMs};

        struct Host;
        impl crate::TuiHost for Host {
            fn shell_call(&self, command: &str, include_in_context: bool) -> Option<OperatorCall> {
                let mut call = OperatorCall {
                    tool: "bash".into(),
                    args: Default::default(),
                    include_in_context,
                };
                call.args["command"] = command.into();
                Some(call)
            }
        }

        use crate::TuiHost;
        let mut app = TuiApp::new(80, 24);
        let shared = Host.shell_call("! false", true).unwrap();
        let other = OperatorCall {
            tool: "custom".into(),
            ..shared.clone()
        };
        for (n, call) in [(1, shared), (2, other)] {
            app.committed(
                &Record {
                    seq: Seq(n),
                    entry: Entry::OperatorStarted {
                        facts: None,
                        turn: TurnId(n),
                        call,
                        wall_ms: WallMs(1),
                    },
                },
                true,
                &Host,
            );
        }
        app.key(Key::Up);
        assert_eq!(app.shell_draft(), Some(("! false", true)));
    }

    #[test]
    fn retyping_a_recalled_prompt_prefix_never_executes_it() {
        for text in ["!echo hello", "/quit"] {
            let mut app = TuiApp::new(80, 24);
            app.ui.composer.remember_prompt(text.into()).unwrap();
            app.key(Key::Up);
            app.key(Key::Home);
            app.key(Key::Delete);
            app.key(Key::Char(text.chars().next().unwrap()));
            assert!(app.ui.composer.previewing());
            app.key(Key::End);
            app.key(Key::Char('?'));
            app.key(Key::Enter);
            assert_eq!(
                app.next_action(),
                Some(Action::Submit {
                    intent: Intent::Start,
                    text: format!("{text}?"),
                })
            );
        }
    }

    #[test]
    fn recalled_literal_bang_prompt_is_not_a_shell_command() {
        let mut app = TuiApp::new(80, 24);
        app.ui
            .composer
            .remember_prompt("!literal operator question".into())
            .unwrap();
        app.key(Key::Up);
        app.key(Key::End);
        app.key(Key::Char('?'));
        app.key(Key::Ctrl('-'));
        app.key(Key::Enter);
        assert_eq!(
            app.next_action(),
            Some(Action::Submit {
                intent: Intent::Start,
                text: "!literal operator question".into(),
            })
        );
    }

    #[test]
    fn refused_shell_preserves_an_undoable_deletion_and_can_be_recalled() {
        let mut app = TuiApp::new(80, 24);
        app.key(Key::Char('x'));
        app.key(Key::Backspace);
        app.restore_shell("!pwd".into(), "not run");
        assert!(app.ui.composer.text().is_empty());
        assert!(
            app.ui
                .status
                .as_deref()
                .unwrap()
                .contains("saved in history")
        );
        app.key(Key::Up);
        assert_eq!(app.shell_draft(), Some(("pwd", true)));
        app.key(Key::Down);
        app.key(Key::Ctrl('-'));
        assert_eq!(app.ui.composer.text(), "x");
    }

    #[test]
    fn alternate_enter_and_cancel_before_admission_do_not_run_a_shell_command() {
        let mut app = TuiApp::new(80, 24);
        let draft = "!!printf test";
        app.ui.composer.paste(draft);
        app.key(Key::AltEnter);
        assert_eq!(app.next_action(), None);
        app.key(Key::Enter);
        app.key(Key::Escape);
        assert_eq!(app.next_action(), None);
        assert_eq!(app.ui.composer.text(), draft);
        assert!(!app.busy());
        app.key(Key::Enter);
        assert_eq!(app.next_action(), Some(Action::Shell(draft.into())));
    }
}
