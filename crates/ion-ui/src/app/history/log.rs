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

use super::{
    TuiApp,
    shortcuts::{self, Shortcut},
};

mod find;
mod selection;
pub(crate) use find::Matches;
use find::{Cursor, Find, Hit, Point};

pub(crate) const PAGE: u64 = 16 * 1024;

#[derive(Clone, Eq, PartialEq)]
pub(crate) struct Request {
    pub artifact: ArtifactRef,
    pub start: u64,
}

#[derive(Clone, Eq, PartialEq)]
pub(crate) struct FindRequest {
    pub artifact: ArtifactRef,
    query: String,
    cursor: Cursor,
}

pub(crate) struct Log {
    req: Request,
    label: String,
    page: Page,
    top: usize,
    // Keep the requested byte through reflow. Near EOF the first visible
    // row is padding above the target, not the position the user chose.
    anchor: Option<usize>,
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
        let mut label = crate::app::commands::bash_result(item).unwrap_or_else(|| {
            let flag = if a.complete { "" } else { " · partial" };
            format!("#{}{flag}", item.id.seq.0)
        });
        label.push(' ');
        let command = transcript.operator_input(item.id);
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
            req: Request {
                artifact: a.clone(),
                start: 0,
            },
            label,
            page: Page::Loading,
            top: 0,
            anchor: None,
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

    pub(in crate::app) fn editing_query(&self) -> bool {
        self.find.is_some()
    }

    pub fn find_request(&self) -> Option<FindRequest> {
        let find = self.find.as_ref()?;
        let at = match &self.page {
            Page::Text { rows, .. } => rows.starts.get(self.top).copied().unwrap_or(0),
            _ => 0,
        };
        let (query, cursor) = find.pending(
            Instant::now(),
            Point {
                page: self.req.start,
                at,
            },
        )?;
        Some(FindRequest {
            artifact: self.req.artifact.clone(),
            query: query.into(),
            cursor,
        })
    }

    pub fn found(&mut self, req: &FindRequest, out: Result<Matches, String>) {
        if self.find_request().as_ref() != Some(req) {
            return;
        }
        let last = self.last_page();
        if let Some(hit) = self.find.as_mut().and_then(|s| s.found(out, last)) {
            self.go_to(hit);
        }
    }

    fn go_to(&mut self, hit: Hit) {
        self.selection = None;
        self.go_to_page(hit.start.page);
        self.anchor = Some(hit.start.at);
    }

    fn last_page(&self) -> u64 {
        (self.req.artifact.bytes - 1) / PAGE * PAGE
    }

    fn go_to_page(&mut self, start: u64) {
        if self.req.start != start {
            self.req.start = start;
            self.top = 0;
            self.selection = None;
            self.page = Page::Loading;
        }
    }

    pub(super) fn discard_search_paste(&mut self) -> bool {
        if self.find.is_none() {
            return false;
        }
        self.feedback = Some("Search unchanged · paste discarded");
        true
    }

    fn paste(&mut self, text: &str) -> bool {
        let Some(find) = &mut self.find else {
            return false;
        };
        self.feedback = find.paste(text).err();
        true
    }

    pub fn take_copy(&mut self) -> Option<String> {
        let text = self.copy.take()?;
        self.feedback = Some("Clipboard copy requested");
        Some(text)
    }

    fn key(&mut self, key: Key, action: Option<Shortcut>, h: usize) {
        self.feedback = None;
        let last = self.last_page();
        if let Some(find) = &mut self.find {
            if let Some(by) = Shortcut::direction(key) {
                if let Some(hit) = find.step(by, last) {
                    self.go_to(hit);
                }
                return;
            }
            if let Key::Char(c) = key
                && !c.is_control()
            {
                self.paste(c.encode_utf8(&mut [0; 4]));
                return;
            }
            if find.input(key) {
                return;
            }
        }
        use Shortcut::*;
        let start = match action {
            Some(Left) => self.req.start.saturating_sub(PAGE),
            Some(Right) => self.req.start.saturating_add(PAGE).min(last),
            Some(Top) => 0,
            Some(End) => last,
            Some(Up) => return self.scroll(-1, h),
            Some(Down) => return self.scroll(1, h),
            Some(PageUp) => return self.scroll(-(h as isize), h),
            Some(PageDown) => return self.scroll(h as isize, h),
            _ => return,
        };
        self.go_to_page(start);
        self.anchor = match action {
            Some(Top) => Some(0),
            Some(End) => Some(usize::MAX),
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
                    self.anchor = Some(usize::MAX);
                } else if by > 0 && self.req.start.saturating_add(PAGE) < self.req.artifact.bytes {
                    self.go_to_page(self.req.start + PAGE);
                    self.anchor = None;
                }
            } else {
                self.anchor = None;
                self.top = top;
            }
        }
    }

    pub fn paint(&mut self, frame: &mut Frame) {
        let (w, h) = frame.size();
        let title = format!(
            "Output {}/{} · {}",
            self.req.start / PAGE + 1,
            self.req.artifact.bytes.div_ceil(PAGE),
            self.label
        );
        frame.put_str(0, 0, &clip(&title, w), BRAND);
        if h > 1 {
            let footer = if let Some(msg) = self.feedback {
                clip(msg, w)
            } else if let Some(find) = &self.find {
                find.footer(w, self.last_page() != 0)
            } else {
                shortcuts::footer(w)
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
                let mut anchor = self.anchor;
                if *measured != w {
                    anchor = anchor.or_else(|| rows.starts.get(self.top).copied());
                    let empty = Row::default();
                    *rows = Rows::default();
                    rows.literal(text, Default::default(), &empty, &empty, w, 0);
                    *measured = w;
                }
                let row_at = |at| {
                    rows.starts
                        .partition_point(|&start| start <= at)
                        .saturating_sub(1)
                };
                if let Some(at) = anchor {
                    self.top = row_at(at)
                }
                self.top = self
                    .top
                    .min(rows.rows.len().saturating_sub(usize::from(h - 2)));
                let selected = self
                    .find
                    .as_ref()
                    .and_then(Find::hit)
                    .and_then(|hit| hit.on_page(self.req.start));
                let selection = self
                    .selection
                    .as_ref()
                    .and_then(selection::Selection::range);
                for (i, (y, row)) in (1..h - 1).zip(rows.rows.iter().skip(self.top)).enumerate() {
                    let i = self.top + i;
                    if let Some(spans) = selection
                        .as_ref()
                        .or(selected.as_ref())
                        .and_then(|r| selection::highlight(text, rows, i, r))
                    {
                        frame.put_spans(0, y, &spans, w);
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
        let items = self.session.transcript.items();
        self.session.log = items
            .binary_search_by_key(&id, |item| item.id)
            .ok()
            .and_then(|i| {
                let item = if matches!(items[i].kind, ItemKind::Operator(_)) {
                    items[i + 1..]
                        .iter()
                        .find(|item| self.session.transcript.operator_source(item.id) == Some(id))?
                } else {
                    &items[i]
                };
                Log::from_item(item, &self.session.transcript)
            });
    }

    pub(in crate::app) fn open_log(&mut self) {
        if let Some(Anchor::Item { id, .. }) = self.session.viewport.anchor() {
            self.open_selected_log(id);
        } else {
            self.session.log = self
                .session
                .transcript
                .items()
                .iter()
                .rev()
                .find_map(|item| Log::from_item(item, &self.session.transcript));
        }
        if self.session.log.is_none() {
            self.feedback(format!(
                "No captured output here · {} then Alt+E for commands",
                Shortcut::Back.primary()
            ));
        }
    }

    pub(crate) fn log_key(&mut self, key: Key) -> bool {
        let Some(log) = &mut self.session.log else {
            return false;
        };
        let action = Shortcut::log(key);
        match action {
            Some(Shortcut::Find) if log.find.is_none() => {
                log.find = Some(Find::default());
                log.feedback = None;
            }
            Some(Shortcut::Find | Shortcut::Back | Shortcut::Cancel) if log.find.is_some() => {
                log.find = None;
                log.anchor = None;
                log.feedback = None;
            }
            Some(Shortcut::Back | Shortcut::Cancel | Shortcut::Close) => self.session.log = None,
            _ => log.key(key, action, usize::from(self.ui.size.1.saturating_sub(2))),
        }
        true
    }

    pub(in crate::app) fn paste_log(&mut self, text: &str) -> bool {
        self.session.log.as_mut().is_some_and(|log| log.paste(text))
    }
}
