use std::sync::{Arc, OnceLock};

use ion_tui::composer::HistoryEntry;

use super::{Choice, MenuScreen, PickerRow, TuiApp, navigation::Target};

pub(super) const EDITED_RECALL: &str =
    "Send or undo the edited recall (Ctrl+-) before choosing another";

// Filtered rows share the picker's immutable entry. Opening the picker or
// browsing without typing never allocates a second copy of a large draft.
#[derive(Debug, Eq)]
pub(in crate::app) struct Recall {
    pub(super) entry: HistoryEntry,
    // An initialized None means the trimmed entry is already lowercase.
    folded: OnceLock<Option<String>>,
}

impl PartialEq for Recall {
    fn eq(&self, other: &Self) -> bool {
        self.entry == other.entry
    }
}

impl super::Menu {
    pub(in crate::app) fn recalls_prompt(&self) -> bool {
        matches!(self.picker.painted_selection().map(|row| &row.id),
            Some(Choice::Recall(recall)) if recall.entry.is_prompt())
    }
}

impl TuiApp {
    pub(in crate::app) fn search_prompts(&mut self) {
        if self.ui.composer.edited_recall() {
            self.ui.status = Some(EDITED_RECALL.into());
            return;
        }
        // Snapshot identities, not ring offsets: commits and queue restoration
        // can append or evict entries while the picker is on screen.
        let rows = self
            .ui
            .composer
            .history()
            .map(|entry| {
                recall(
                    Arc::new(Recall {
                        entry: entry.clone(),
                        folded: OnceLock::new(),
                    }),
                    0,
                )
            })
            .collect();
        self.open_menu(MenuScreen::Prompts, rows, None);
    }
}

pub(super) fn filter(rows: &[PickerRow<Choice>], query: &str) -> Vec<PickerRow<Choice>> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return rows.to_vec();
    }
    rows.iter()
        .filter_map(|item| {
            // Keep branch identifiers and tip/revision labels searchable.
            if matches!(&item.id, Choice::Navigate(target) if matches!(target.as_ref(), Target::Tree(_)))
                && item.label.to_lowercase().contains(&query)
            {
                return Some(item.clone());
            }
            let navigation;
            let (text, lower) = match &item.id {
                Choice::Recall(recall) => {
                    let text = recall.entry.text().trim();
                    let folded = recall.folded.get_or_init(|| {
                        let lower = text.to_lowercase();
                        (lower != text).then_some(lower)
                    });
                    (text, folded.as_deref())
                }
                Choice::Navigate(target) => {
                    let text = target.text().trim();
                    navigation = text.to_lowercase();
                    (text, Some(navigation.as_str()))
                }
                _ => return None,
            };
            let folded = lower.unwrap_or(text);
            let mut tail = folded;
            let mut start = 0;
            // Match words in order, including across hard line breaks. Never scan
            // the entire history again for each word of a pasted query.
            for word in query.split_whitespace() {
                let at = tail.find(word)?;
                start = folded.len() - tail.len() + at;
                tail = &tail[at + word.len()..];
            }
            // Only a changed, non-ASCII prefix can shift the preview offset.
            if lower.is_some()
                && text.get(..start) != Some(&folded[..start])
                && !text.as_bytes()[..start.min(text.len())].is_ascii()
            {
                let mut bytes = 0;
                start = text
                    .char_indices()
                    .find_map(|(i, c)| {
                        bytes += c.to_lowercase().map(char::len_utf8).sum::<usize>();
                        (bytes > start).then_some(i)
                    })
                    .unwrap_or(0);
            }
            match &item.id {
                Choice::Recall(entry) => Some(recall(entry.clone(), start)),
                Choice::Navigate(target) => Some(PickerRow {
                    label: target.preview(start),
                    id: item.id.clone(),
                    available: item.available,
                }),
                _ => None,
            }
        })
        .collect()
}

fn recall(recall: Arc<Recall>, start: usize) -> PickerRow<Choice> {
    let entry = &recall.entry;
    let text = entry.text().trim();
    let prefix = if entry.literal() {
        "Literal · "
    } else if text.starts_with('!') {
        "Shell · "
    } else {
        ""
    };
    PickerRow {
        label: preview(prefix.into(), text, start),
        id: Choice::Recall(recall),
        available: true,
    }
}

#[test]
fn unchanged_recall_search_reuses_the_entry_across_keystrokes() {
    let mut app = TuiApp::new(40, 12);
    let text = format!("  {} marker original  ", "界".repeat(1000));
    app.ui.composer.remember(text.clone()).unwrap();
    app.search_prompts();
    let rows = &app.session.menu.as_ref().unwrap().all_rows;
    for query in ["m", "MARKER", "marker orig"] {
        let result = filter(rows, query);
        let Choice::Recall(found) = &result[0].id else {
            panic!()
        };
        assert!(matches!(found.folded.get(), Some(None)));
        assert_eq!(found.entry.text(), text);
        assert!(result[0].label.contains("marker original"));
    }
}

#[test]
fn recall_folds_once_and_keeps_the_original_preview_and_identity() {
    let mut app = TuiApp::new(40, 12);
    let text = format!("  {}\nBOOKMARK original", "İ".repeat(1000));
    app.ui.composer.remember(text.clone()).unwrap();
    app.search_prompts();
    let rows = &app.session.menu.as_ref().unwrap().all_rows;
    let Choice::Recall(initial) = &rows[0].id else {
        panic!()
    };
    assert!(initial.folded.get().is_none());
    for query in ["boo", "bookmark", "BOOK original"] {
        let result = filter(rows, query);
        let Choice::Recall(found) = &result[0].id else {
            panic!()
        };
        assert!(Arc::ptr_eq(initial, found));
        assert!(matches!(found.folded.get(), Some(Some(_))));
        assert_eq!(found.entry.text(), text);
        assert!(result[0].label.contains("BOOKMARK original"));
    }
}

pub(super) fn preview(mut label: String, text: &str, start: usize) -> String {
    let offset = text.floor_char_boundary(start.saturating_sub(18));
    if offset != 0 {
        label.push('…');
    }
    let mut chars = text[offset..].chars();
    for c in chars.by_ref().take(240) {
        label.push(if c.is_whitespace() || c.is_control() {
            ' '
        } else {
            c
        });
    }
    if chars.next().is_some() {
        label.push('…');
    }
    label
}
