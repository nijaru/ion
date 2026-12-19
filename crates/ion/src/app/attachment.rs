use super::{Action, TuiApp};
use crate::{
    Key,
    display::{clip_left, clip_middle},
    screen::Presentation,
};
use ion_agent::{Run, RuntimeError, Session};
use ion_ai::{ImageData, ModelRef};

pub(super) enum Attachment {
    Path(String),
    Ready {
        path: String,
        image: ImageData,
        model: ModelRef,
        review: Presentation<()>,
    },
}

impl Attachment {
    pub(super) fn label(&self, width: u16) -> String {
        match self {
            Self::Path(path) => format!(
                "Image path: {}▏ · Enter attach · Esc cancel",
                clip_left(path, width.saturating_sub(41).max(8))
            ),
            Self::Ready { path, image, .. } => format!(
                "Attached: {} · {} · Alt+S send · Alt+I remove",
                clip_middle(path, width.saturating_sub(51).max(8)),
                image.media_type
            ),
        }
    }
}

impl TuiApp {
    pub(super) fn begin_image(&mut self) {
        if self.cancel_skill() {
            return;
        }
        if self.busy() {
            self.status = Some("Wait for the task to finish before attaching an image".into());
        } else if self.composer.browsing() {
            self.status = Some("Return to the draft before attaching an image".into());
        } else if self.can_submit_prompt(false) {
            self.dismiss_complete();
            self.status = None;
            self.attachment = Some(Attachment::Path(String::new()));
        }
    }

    pub(super) fn image_path(&mut self, text: &str) {
        let Some(Attachment::Path(path)) = &mut self.attachment else {
            return;
        };
        if path.len() + text.len() > 4096 || text.chars().any(char::is_control) {
            path.clear();
            self.status = Some("Invalid image path · use one line up to 4096 bytes".into());
        } else {
            path.push_str(text);
            self.status = None;
        }
    }

    // The path is a separate input. Once attached, ordinary edits still work,
    // but only an explicit image send can consume this draft. In particular,
    // Enter after a failed load must never submit the underlying text alone.
    pub(super) fn image_key(&mut self, key: Key) {
        self.status = None;
        if matches!(key, Key::Escape | Key::Ctrl('c') | Key::AltChar('i')) {
            self.status = Some(
                match self.attachment.take() {
                    Some(Attachment::Ready { .. }) => "Image removed · draft unchanged",
                    _ => "Attachment cancelled",
                }
                .into(),
            );
            return;
        }
        match &mut self.attachment {
            Some(Attachment::Path(path)) => match key {
                Key::Char(c) => self.image_path(c.encode_utf8(&mut [0; 4])),
                Key::Backspace => {
                    path.pop();
                }
                Key::Ctrl('u') => path.clear(),
                Key::Enter if !path.is_empty() => self.actions.push_back(Action::AttachImage),
                _ => {
                    self.status =
                        Some("Enter a local image path · Ctrl+U clear · Esc cancel".into())
                }
            },
            Some(Attachment::Ready { review, .. }) => match key {
                Key::AltChar('s') => {
                    let text = self.composer.text().trim_start();
                    if review.visible().is_none() {
                        self.status =
                            Some("Wait for the image label or enlarge the terminal".into());
                    } else if text.is_empty() || text.starts_with(['/', '!']) {
                        self.status =
                            Some("Add a plain text prompt · Alt+I removes the image".into());
                    } else if self.can_submit_prompt(false) {
                        self.actions.push_back(Action::SendImage);
                    }
                }
                Key::Up | Key::Down => self.remove_image_hint(),
                _ if self.composer.key(key) => {}
                _ => self.remove_image_hint(),
            },
            None => unreachable!(),
        }
    }

    fn remove_image_hint(&mut self) {
        self.status =
            Some("Image attached · Alt+S to send · Alt+I to remove before other actions".into());
    }

    // Keep the editor intact until the actor accepts the exact reviewed
    // pair. A lost commit acknowledgement is fatal, not a retryable refusal.
    pub(super) async fn send_image(
        &mut self,
        session: &Session,
    ) -> Result<Option<Run>, RuntimeError> {
        let Some(Attachment::Ready { model, image, .. }) = &self.attachment else {
            return Ok(None);
        };
        let text = self.composer.text().to_owned();
        match session
            .submit_image(model.clone(), text, image.clone())
            .await
        {
            Ok(run) => {
                self.attachment = None;
                let text = self.composer.take();
                if self.recall.is_some() {
                    self.remember_input(text, true);
                }
                self.admitted(run.turn());
                Ok(Some(run))
            }
            Err(
                err @ (RuntimeError::Machine(_)
                | RuntimeError::InvalidConfig(_)
                | RuntimeError::Compacting
                | RuntimeError::Wire(_)
                | RuntimeError::PassiveTurn(_)),
            ) => {
                self.status = Some(format!("Image not sent: {err} · Alt+I to remove"));
                Ok(None)
            }
            Err(err) => Err(err),
        }
    }

    pub(super) async fn attach_image(&mut self) {
        let Some(Attachment::Path(path)) = &self.attachment else {
            return;
        };
        let Some(settings) = &self.session.settings else {
            return;
        };
        let file = settings.cwd.join(path);
        let result =
            tokio::task::spawn_blocking(move || crate::PromptImages::default().read(&file)).await;
        match result {
            Ok(Ok(image)) => {
                self.attachment = Some(Attachment::Ready {
                    path: path.clone(),
                    image,
                    model: settings.model.clone(),
                    review: Presentation::default(),
                });
            }
            Ok(Err(err)) => self.status = Some(format!("Cannot attach: {err} · Ctrl+U clear")),
            Err(err) => self.status = Some(format!("Cannot attach: {err}")),
        }
        self.scheduler.immediate();
    }
}
