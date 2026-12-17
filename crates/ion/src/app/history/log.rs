use std::time::Instant;

use ion_session::{ArtifactRef, Item, ItemKind};

use crate::{
    Anchor, Frame, Key,
    display::clip,
    view::{
        Row, Rows,
        style::{BRAND, DIM, ERR},
    },
};

use super::{FIND_KEY, TuiApp, direction};

mod find;
mod selection;
use find::{Find, Hit};
pub(crate) use find::{Matches, Scan};

pub(crate) const PAGE: u64 = 16 * 1024;

#[derive(Clone, Eq, PartialEq)]
pub(crate) struct Request {
    pub artifact: ArtifactRef,
    pub start: u64,
}

#[derive(Clone, Eq, PartialEq)]
pub(crate) struct FindRequest {
    pub artifact: ArtifactRef,
    pub query: String,
}

pub(crate) struct Log {
    item: ion_session::ItemId,
    req: Request,
    label: String,
    page: Page,
    top: usize,
    jump: Option<usize>,
    find: Option<Find>,
    selection: Option<selection::Selection>,
    copy: Option<String>,
    feedback: Option<&'static str>,
}

#[derive(Default)]
enum Page {
    #[default]
    Loading,
    Text {
        text: String,
        w: u16,
        rows: Rows,
    },
    Error(String),
}

impl Log {
    fn captured(item: &Item) -> bool {
        matches!(&item.kind, ItemKind::Tool { artifact: Some(a), .. } if a.bytes > 0)
    }

    fn from_item(item: &Item, transcript: &ion_session::Transcript) -> Option<Self> {
        let ItemKind::Tool {
            tool,
            target,
            artifact: Some(a),
            ..
        } = &item.kind
        else {
            return None;
        };
        if a.bytes == 0 {
            return None;
        }
        let mut label = format!("#{} ", item.id.seq.0);
        let command = transcript.operator_input(item.id.seq);
        if command.is_none() {
            label.push_str(tool);
            if target.is_some() {
                label.push(' ');
            }
        }
        if let Some(line) = command.or(target.as_deref()).and_then(|s| s.lines().next()) {
            label.extend(line.chars().take(180));
        }
        Some(Self {
            item: item.id,
            req: Request {
                artifact: a.clone(),
                start: 0,
            },
            label,
            page: Page::Loading,
            top: 0,
            jump: None,
            find: None,
            selection: None,
            copy: None,
            feedback: None,
        })
    }

    pub fn request(&self) -> Option<&Request> {
        matches!(self.page, Page::Loading).then_some(&self.req)
    }

    pub fn loaded(&mut self, req: &Request, out: Result<String, String>) {
        if self.request() != Some(req) {
            return;
        }
        self.page = match out {
            Ok(text) => Page::Text {
                text,
                w: 0,
                rows: Rows::default(),
            },
            Err(err) => Page::Error(err),
        };
    }

    pub fn find_request(&self) -> Option<FindRequest> {
        let query = self.find.as_ref()?.pending(Instant::now())?;
        Some(FindRequest {
            artifact: self.req.artifact.clone(),
            query: query.into(),
        })
    }

    pub fn found(&mut self, req: &FindRequest, out: Result<Matches, String>) {
        if self.find_request().as_ref() != Some(req) {
            return;
        }
        let at = match &self.page {
            Page::Text { rows, .. } => rows.starts.get(self.top).copied().unwrap_or(0),
            _ => 0,
        };
        if let Some(hit) = self
            .find
            .as_mut()
            .and_then(|s| s.found(out, (self.req.start, at)))
        {
            self.go_to(hit);
        }
    }

    fn go_to(&mut self, hit: Hit) {
        self.selection = None;
        self.go_to_page(hit.page);
        self.jump = Some(hit.at);
    }

    fn go_to_page(&mut self, start: u64) {
        if self.req.start != start {
            self.req.start = start;
            self.top = 0;
            self.selection = None;
            self.page = Page::Loading;
        }
    }

    fn paste(&mut self, text: &str) -> bool {
        self.find.as_mut().is_some_and(|s| s.paste(text))
    }

    pub fn take_copy(&mut self) -> Option<String> {
        let text = self.copy.take()?;
        self.feedback = Some("Clipboard copy requested");
        Some(text)
    }

    fn key(&mut self, key: Key, h: usize) {
        self.feedback = None;
        if let Some(find) = &mut self.find {
            if let Some(by) = direction(key) {
                if let Some(hit) = find.step(by) {
                    self.go_to(hit);
                }
                return;
            }
            if find.input(key) {
                return;
            }
        }
        let last = (self.req.artifact.bytes - 1) / PAGE * PAGE;
        let start = match key {
            Key::Left => self.req.start.saturating_sub(PAGE),
            Key::Right => self.req.start.saturating_add(PAGE).min(last),
            Key::CtrlHome => 0,
            Key::CtrlEnd => last,
            Key::Up | Key::Down | Key::PageUp | Key::PageDown => {
                let by = match key {
                    Key::Up => -1,
                    Key::Down => 1,
                    Key::PageUp => -(h as isize),
                    _ => h as isize,
                };
                self.scroll(by, h);
                return;
            }
            _ => return,
        };
        self.go_to_page(start);
        self.jump = match key {
            Key::CtrlHome => Some(0),
            Key::CtrlEnd => Some(usize::MAX),
            _ => None,
        };
        self.selection = None;
    }

    pub fn cancel_drag(&mut self) {
        self.selection = None;
    }

    pub fn scroll(&mut self, by: isize, h: usize) {
        self.selection = None;
        if let Page::Text { rows, .. } = &self.page {
            let top = self
                .top
                .saturating_add_signed(by)
                .min(rows.rows.len().saturating_sub(h));
            if top == self.top {
                if by < 0 && self.req.start > 0 {
                    self.go_to_page(self.req.start.saturating_sub(PAGE));
                    self.jump = Some(usize::MAX);
                } else if by > 0 && self.req.start.saturating_add(PAGE) < self.req.artifact.bytes {
                    self.go_to_page(self.req.start + PAGE);
                    self.jump = None;
                }
            } else {
                self.top = top;
            }
        }
    }

    pub fn paint(&mut self, frame: &mut Frame) {
        let (w, h) = frame.size();
        let flag = if self.req.artifact.complete {
            ""
        } else {
            " · partial"
        };
        let title = format!(
            "Output {}/{}{flag} · {}",
            self.req.start / PAGE + 1,
            self.req.artifact.bytes.div_ceil(PAGE),
            self.label
        );
        frame.put_str(0, 0, &clip(&title, w), BRAND);
        if h > 1 {
            let footer = if let Some(msg) = self.feedback {
                clip(msg, w)
            } else if let Some(find) = &self.find {
                find.footer(w)
            } else {
                clip("Ctrl+Shift+F find · [] outputs · Esc back", w)
            };
            frame.put_str(0, h - 1, &footer, DIM);
        }
        if h <= 2 {
            return;
        }
        match &mut self.page {
            Page::Loading => frame.put_str(0, 1, "Loading output…", DIM),
            Page::Error(err) => {
                frame.put_str(0, 1, &clip(&format!("Output unavailable: {err}"), w), ERR)
            }
            Page::Text {
                text,
                w: measured,
                rows,
            } => {
                if *measured != w {
                    let at = rows.starts.get(self.top).copied().unwrap_or(0);
                    let empty = Row::default();
                    *rows = Rows::default();
                    rows.literal(text, Default::default(), &empty, &empty, w, 0);
                    self.top = rows
                        .starts
                        .partition_point(|&start| start <= at)
                        .saturating_sub(1);
                    *measured = w;
                }
                let row_at = |at| {
                    rows.starts
                        .partition_point(|&start| start <= at)
                        .saturating_sub(1)
                };
                if let Some(at) = self.jump.take() {
                    self.top = row_at(at)
                }
                self.top = self
                    .top
                    .min(rows.rows.len().saturating_sub(usize::from(h - 2)));
                let selected = self
                    .find
                    .as_ref()
                    .and_then(Find::hit)
                    .filter(|hit| hit.page == self.req.start)
                    .map(|hit| row_at(hit.at));
                let selection = self
                    .selection
                    .as_ref()
                    .and_then(selection::Selection::range);
                for (i, (y, row)) in (1..h - 1).zip(rows.rows.iter().skip(self.top)).enumerate() {
                    let i = self.top + i;
                    if let Some(spans) = selection
                        .as_ref()
                        .and_then(|r| selection::highlight(text, rows, i, r))
                    {
                        frame.put_spans(0, y, &spans, w);
                    } else if selected == Some(i) {
                        frame.put_str(
                            0,
                            y,
                            &row.text(),
                            crate::Style {
                                reverse: true,
                                ..Default::default()
                            },
                        );
                    } else {
                        frame.put_spans(0, y, &row.spans, w);
                    }
                }
            }
        }
    }
}

impl TuiApp {
    // A selected command without a capture must never open another command's log.
    pub(in crate::app) fn open_selected_log(&mut self, id: ion_session::ItemId) {
        let items = self.transcript.items();
        self.log = items
            .binary_search_by_key(&id, |item| item.id)
            .ok()
            .and_then(|i| Log::from_item(&items[i], &self.transcript));
    }

    pub(in crate::app) fn open_log(&mut self) {
        if let Some(Anchor::Item { id, .. }) = self.viewport.anchor() {
            self.open_selected_log(id);
        } else {
            self.log = self
                .transcript
                .items()
                .iter()
                .rev()
                .find_map(|item| Log::from_item(item, &self.transcript));
        }
        if self.log.is_none() {
            self.feedback("No captured output here · Esc then Alt+E for commands");
        }
    }

    pub(crate) fn log_key(&mut self, key: Key) -> bool {
        let Some(log) = &mut self.log else {
            return false;
        };
        match key {
            Key::Char('[' | ']') if log.find.is_none() => {
                let older = key == Key::Char('[');
                if let Some(item) = super::adjacent(
                    self.transcript.items(),
                    Some(log.item),
                    older,
                    Log::captured,
                ) {
                    // Browsing captures must not move the History return point.
                    self.open_selected_log(item.id);
                } else {
                    log.feedback = Some(if older {
                        "No earlier output"
                    } else {
                        "No later output"
                    });
                }
            }
            FIND_KEY if log.find.is_none() => {
                log.find = Some(Find::default());
                log.feedback = None;
            }
            FIND_KEY | Key::Escape | Key::Ctrl('c') if log.find.is_some() => {
                log.find = None;
                log.jump = None;
                log.feedback = None;
            }
            Key::Escape | Key::Ctrl('c' | 'o') => self.log = None,
            _ => log.key(key, usize::from(self.size.1.saturating_sub(2))),
        }
        true
    }

    pub(in crate::app) fn paste_log(&mut self, text: &str) -> bool {
        self.log.as_mut().is_some_and(|log| log.paste(text))
    }
}
