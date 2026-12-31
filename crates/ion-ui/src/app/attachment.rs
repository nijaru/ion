use super::{Action, TuiApp};
use crate::app::keys::*;
use crate::{
    Frame, Key,
    display::{clip, clip_left, clip_middle, content_width, margin},
    screen::Presentation,
    view::style::BOLD,
};
use ion_agent::{Run, RuntimeError, SessionClient};
use ion_ai::{ImageData, ModelRef};

pub(super) enum Attachment {
    Path {
        text: String,
        // Keep rejected edits local to this field, not the underlying prompt.
        rejected: bool,
    },
    Ready {
        path: String,
        image: ImageData,
        model: ModelRef,
        review: Presentation<()>,
    },
}

impl Attachment {
    pub(super) fn paint(&self, frame: &mut Frame, y: u16) -> bool {
        let mut visible = false;
        let w = content_width(frame.size().0);
        let room = |fixed: &str| w.saturating_sub(crate::display::width(fixed, w) as u16);
        let text = match self {
            Self::Path { text: path, .. } => {
                frame.set_cursor(None);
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
            Self::Ready { path, image, .. } => {
                // Leave enough of the reviewed name visible even on a phone.
                let mut tail = format!(" · {} send · {} remove", label(SEND_IMAGE), label(IMAGE));
                if room(&tail) < 9 {
                    tail = format!(" · {} · {} remove", label(SEND_IMAGE), label(IMAGE));
                }
                if room(&tail) < 9 {
                    // Keep the reviewed identity and the explicit send action
                    // together even at 22 columns. Removal is also in Help.
                    tail = format!(" {} send", label(SEND_IMAGE));
                }
                let detail = format!(" · {}{tail}", image.media_type);
                let name = room(&detail).saturating_sub("Attached: ".len() as u16);
                let (prefix, space, suffix) = if name >= 9 {
                    ("Attached: ", name, detail)
                } else {
                    ("", room(&tail), tail)
                };
                let identity = clip_middle(path, space);
                if space >= 9 && identity.chars().any(|c| !c.is_whitespace() && c != '…') {
                    visible = true;
                    format!("{prefix}{identity}{suffix}")
                } else {
                    format!("{} remove · widen", label(IMAGE))
                }
            }
        };
        frame.put_str(margin(frame.size().0), y, &clip(&text, w), BOLD);
        visible
    }

    pub(super) fn commit(&mut self, frame: &mut Frame, visible: bool) {
        if let Self::Ready { review, .. } = self {
            if visible {
                review.stage(frame, ());
            } else {
                review.invalidate();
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
            self.ui.status = Some("Wait for the task to finish before attaching an image".into());
        } else if self.ui.composer.browsing() {
            self.ui.status = Some("Return to the draft before attaching an image".into());
        } else if self.can_submit_prompt(false) {
            self.dismiss_complete();
            self.ui.status = None;
            self.session.attachment = Some(Attachment::Path {
                text: String::new(),
                rejected: false,
            });
        }
    }

    pub(super) fn image_path(&mut self, text: &str) {
        let Some(Attachment::Path {
            text: path,
            rejected,
        }) = &mut self.session.attachment
        else {
            return;
        };
        let text = text.trim_end_matches(['\r', '\n']);
        if text.is_empty() || path.len() + text.len() > 4096 || text.chars().any(char::is_control) {
            *rejected = true;
            self.ui.status = Some("Invalid image path · use one line up to 4096 bytes".into());
        } else {
            *rejected = false;
            path.push_str(text);
            self.ui.status = None;
        }
    }

    // The path is a separate input. Once attached, ordinary edits still work,
    // but only an explicit image send can consume this draft. In particular,
    // Enter after a failed load must never submit the underlying text alone.
    pub(super) fn image_key(&mut self, key: Key) {
        self.ui.status = None;
        if matches!(key, BACK | CANCEL | IMAGE) {
            self.ui.status = Some(
                match self.session.attachment.take() {
                    Some(Attachment::Ready { .. }) => "Image removed · draft unchanged",
                    _ => "Attachment cancelled",
                }
                .into(),
            );
            return;
        }
        match &mut self.session.attachment {
            Some(Attachment::Path {
                text: path,
                rejected,
            }) => match key {
                Key::Char(c) => self.image_path(c.encode_utf8(&mut [0; 4])),
                Key::Backspace => {
                    if backspace(path) {
                        *rejected = false;
                    }
                }
                CLEAR => {
                    path.clear();
                    *rejected = false;
                }
                ACCEPT if *rejected => {
                    self.ui.status =
                        Some("Edit the image path or paste again before attaching".into());
                }
                ACCEPT if !path.is_empty() => self.session.actions.push_back(Action::AttachImage),
                _ => {
                    self.ui.status = Some(format!(
                        "Enter a local image path · {} clear · {} cancel",
                        label(CLEAR),
                        label(BACK)
                    ))
                }
            },
            Some(Attachment::Ready { review, .. }) => match key {
                SEND_IMAGE => {
                    let text = self.ui.composer.text().trim_start();
                    if review.visible().is_none() {
                        self.ui.status =
                            Some("Wait for the image label or enlarge the terminal".into());
                    } else if text.is_empty() || text.starts_with(['/', '!']) {
                        self.ui.status = Some(format!(
                            "Add a plain text prompt · {} removes the image",
                            label(IMAGE)
                        ));
                    } else if self.can_submit_prompt(false) {
                        self.session.actions.push_back(Action::SendImage);
                    }
                }
                Key::Up | Key::Down => self.remove_image_hint(),
                _ if self.ui.composer.key(key) => {}
                _ => self.remove_image_hint(),
            },
            None => unreachable!(),
        }
    }

    fn remove_image_hint(&mut self) {
        self.ui.status = Some(format!(
            "Image attached · {} to send · {} to remove before other actions",
            label(SEND_IMAGE),
            label(IMAGE)
        ));
    }

    pub(super) fn send_image<'a>(
        &mut self,
        session: &'a SessionClient,
    ) -> impl Future<Output = (Action, Result<Option<Run>, RuntimeError>)> + use<'a> {
        let Some(Attachment::Ready { model, image, .. }) = &self.session.attachment else {
            unreachable!("only a reviewed image can be sent");
        };
        self.ui.status = Some("Sending image…".into());
        let receipt = session.submit_image(
            model.clone(),
            self.ui.composer.text().to_owned(),
            image.clone(),
        );
        async move { (Action::SendImage, receipt.await.map(Some)) }
    }

    pub(super) fn image_refused(&mut self, err: RuntimeError) {
        self.ui.status = Some(format!(
            "Image not sent: {err} · {} to remove",
            label(IMAGE)
        ));
    }

    pub(super) async fn attach_image(&mut self) {
        let Some(Attachment::Path {
            text: path,
            rejected: false,
        }) = &self.session.attachment
        else {
            return;
        };
        let Some(settings) = &self.session.snapshot.settings else {
            return;
        };
        let file = settings.cwd.join(path);
        let result =
            tokio::task::spawn_blocking(move || crate::PromptImages::default().read(&file)).await;
        match result {
            Ok(Ok(image)) => {
                self.session.attachment = Some(Attachment::Ready {
                    path: path.clone(),
                    image,
                    model: settings.model.clone(),
                    review: Presentation::default(),
                });
            }
            Ok(Err(err)) => {
                self.ui.status = Some(format!("Cannot attach: {err} · {} clear", label(CLEAR)))
            }
            Err(err) => self.ui.status = Some(format!("Cannot attach: {err}")),
        }
        self.session.scheduler.immediate();
    }
}
