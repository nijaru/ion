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

pub(crate) const PAGE: u64 = 16 * 1024;

#[derive(Clone, Eq, PartialEq)]
pub(crate) struct Request {
    pub artifact: ArtifactRef,
    pub start: u64,
}

pub(crate) struct Log {
    req: Request,
    label: String,
    page: Page,
    top: usize,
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

    fn key(&mut self, key: Key, h: usize) {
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
        if self.req.start != start {
            self.req.start = start;
            self.top = 0;
            self.page = Page::Loading;
        }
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
            frame.put_str(0, h - 1, &clip("←/→ pages · ↑↓ scroll · Esc back", w), DIM);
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
                self.top = self
                    .top
                    .min(rows.rows.len().saturating_sub(usize::from(h - 2)));
                for (y, row) in (1..h - 1).zip(rows.rows.iter().skip(self.top)) {
                    frame.put_spans(0, y, &row.spans, w);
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
            Key::Escape | Key::Ctrl('c' | 'o') => self.log = None,
            _ => log.key(key, usize::from(self.size.1.saturating_sub(2))),
        }
        true
    }
}
