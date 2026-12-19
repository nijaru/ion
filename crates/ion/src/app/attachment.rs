use super::{Action, TuiApp};
use crate::app::keys::*;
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

pub(super) const REVIEW_WIDTH: u16 = 32;

impl Attachment {
    pub(super) fn label(&self, w: u16) -> String {
        let room = |fixed: &str| w.saturating_sub(crate::display::width(fixed, w) as u16);
        match self {
            Self::Path(path) => {
                let mut tail = format!("▏ · {} attach · {} cancel", label(ACCEPT), label(BACK));
                if room(&tail) < 20 {
                    tail = format!("▏ · {}", label(BACK));
                }
                let prefix = if room(&tail) >= 20 || path.is_empty() {
                    "Image path: "
                } else {
                    ""
                };
                let left = room(&tail).saturating_sub(prefix.len() as u16);
                format!("{prefix}{}{tail}", clip_left(path, left))
            }
            Self::Ready { .. } if w < REVIEW_WIDTH => format!("{} remove · widen", label(IMAGE)),
            Self::Ready { path, image, .. } => {
                // Leave enough of the reviewed name visible even on a phone.
                let mut tail = format!(" · {} send · {} remove", label(SEND_IMAGE), label(IMAGE));
                if room(&tail) < 9 {
                    tail = format!(" · {} · {} remove", label(SEND_IMAGE), label(IMAGE));
                }
                let detail = format!(" · {}{tail}", image.media_type);
                let name = room(&detail).saturating_sub("Attached: ".len() as u16);
                if name >= 9 {
                    format!("Attached: {}{detail}", clip_middle(path, name))
                } else {
                    format!("{}{tail}", clip_middle(path, room(&tail)))
                }
            }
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
        if matches!(key, BACK | CANCEL | IMAGE) {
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
                CLEAR => path.clear(),
                ACCEPT if !path.is_empty() => self.actions.push_back(Action::AttachImage),
                _ => {
                    self.status = Some(format!(
                        "Enter a local image path · {} clear · {} cancel",
                        label(CLEAR),
                        label(BACK)
                    ))
                }
            },
            Some(Attachment::Ready { review, .. }) => match key {
                SEND_IMAGE => {
                    let text = self.composer.text().trim_start();
                    if review.visible().is_none() {
                        self.status =
                            Some("Wait for the image label or enlarge the terminal".into());
                    } else if text.is_empty() || text.starts_with(['/', '!']) {
                        self.status = Some(format!(
                            "Add a plain text prompt · {} removes the image",
                            label(IMAGE)
                        ));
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
        self.status = Some(format!(
            "Image attached · {} to send · {} to remove before other actions",
            label(SEND_IMAGE),
            label(IMAGE)
        ));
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
                self.status = Some(format!(
                    "Image not sent: {err} · {} to remove",
                    label(IMAGE)
                ));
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
            Ok(Err(err)) => {
                self.status = Some(format!("Cannot attach: {err} · {} clear", label(CLEAR)))
            }
            Err(err) => self.status = Some(format!("Cannot attach: {err}")),
        }
        self.scheduler.immediate();
    }
}
