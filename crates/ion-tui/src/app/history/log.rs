use ion_core::{ArtifactRef, Item, ItemKind};

use crate::{
    Anchor, Frame, Key,
    display::clip,
    view::{
        Row, Rows,
        style::{BRAND, DIM, ERR},
    },
};

use super::TuiApp;

mod find;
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
    req: Request,
    label: String,
    page: Page,
    top: usize,
    jump: Option<usize>,
    find: Option<Find>,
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
    fn from_item(item: &Item) -> Option<Self> {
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
        Some(Self {
            req: Request {
                artifact: a.clone(),
                start: 0,
            },
            label: target.as_ref().map_or_else(
                || tool.clone(),
                |s| format!("{tool} {}", s.lines().next().unwrap_or_default()),
            ),
            page: Page::Loading,
            top: 0,
            jump: None,
            find: None,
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
        let Some(Find::Scan(query)) = &self.find else {
            return None;
        };
        Some(FindRequest {
            artifact: self.req.artifact.clone(),
            query: query.clone(),
        })
    }

    pub fn found(&mut self, req: &FindRequest, out: Result<Matches, String>) {
        if self.find_request().as_ref() != Some(req) {
            return;
        }
        let query = req.query.clone();
        self.find = Some(match out {
            Ok(found) => {
                let at = match &self.page {
                    Page::Text { rows, .. } => rows.starts.get(self.top).copied().unwrap_or(0),
                    _ => 0,
                };
                let mut i = found
                    .hits
                    .partition_point(|hit| (hit.page, hit.at) < (self.req.start, at));
                if i == found.hits.len() {
                    i = 0
                }
                if let Some(&hit) = found.hits.get(i) {
                    self.go_to(hit)
                }
                Find::Done { query, found, i }
            }
            Err(message) => Find::Error { query, message },
        });
    }

    fn go_to(&mut self, hit: Hit) {
        self.go_to_page(hit.page);
        self.jump = Some(hit.at);
    }

    fn go_to_page(&mut self, start: u64) {
        if self.req.start != start {
            self.req.start = start;
            self.top = 0;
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
        if self.find.as_mut().is_some_and(|s| s.key(key)) {
            return;
        }
        match key {
            Key::Char('/') => {
                let query = self
                    .find
                    .take()
                    .map_or_else(String::new, |s| s.query().to_owned());
                self.find = Some(Find::Edit(query));
                return;
            }
            Key::Char('n' | 'N') => {
                if let Some(hit) = self
                    .find
                    .as_mut()
                    .and_then(|s| s.step(key == Key::Char('N')))
                {
                    self.go_to(hit);
                }
                return;
            }
            Key::Char('y') => {
                if let Page::Text { text, .. } = &self.page
                    && !text.is_empty()
                {
                    self.copy = Some(
                        text.replace("\r\n", "\n")
                            .replace('\r', "\n")
                            .chars()
                            .filter(|&c| !c.is_control() || matches!(c, '\n' | '\t'))
                            .collect(),
                    );
                }
                if self.copy.as_ref().is_none_or(String::is_empty) {
                    self.copy = None;
                    self.feedback = Some("No page text to copy");
                }
                return;
            }
            _ => {}
        }
        let last = (self.req.artifact.bytes - 1) / PAGE * PAGE;
        let start = match key {
            Key::Left => self.req.start.saturating_sub(PAGE),
            Key::Right => self.req.start.saturating_add(PAGE).min(last),
            Key::Home => 0,
            Key::End => last,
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
        self.jump = None;
        self.go_to_page(start);
    }

    pub fn scroll(&mut self, by: isize, h: usize) {
        if let Page::Text { rows, .. } = &self.page {
            self.top = self
                .top
                .saturating_add_signed(by)
                .min(rows.rows.len().saturating_sub(h));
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
                clip("←/→ page · / find · y copy · Esc back", w)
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
                for (i, (y, row)) in (1..h - 1).zip(rows.rows.iter().skip(self.top)).enumerate() {
                    if selected == Some(self.top + i) {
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
    pub(in crate::app) fn open_log(&mut self) {
        let items = self.transcript.items();
        self.log = match self.viewport.anchor() {
            Some(Anchor::Item { id, .. }) => items
                .iter()
                .find(|item| item.id == id)
                .and_then(Log::from_item),
            _ => None,
        }
        .or_else(|| items.iter().rev().find_map(Log::from_item));
    }

    pub(crate) fn log_key(&mut self, key: Key) -> bool {
        let Some(log) = &mut self.log else {
            return false;
        };
        match key {
            Key::Escape | Key::Ctrl('c') if log.find.is_some() => {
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
