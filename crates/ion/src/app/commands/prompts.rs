use std::collections::HashSet;

use ion_tui::composer::HistoryEntry;

use super::{Choice, MenuKind, PickerRow, TuiApp};

impl TuiApp {
    pub(in crate::app) fn search_prompts(&mut self) {
        // Snapshot identities, not ring offsets: commits and queue restoration
        // can append or evict entries while the picker is on screen.
        let mut seen = HashSet::new();
        let rows = self
            .composer
            .history()
            .filter(|entry| seen.insert(*entry))
            .map(|entry| row(entry, 0))
            .collect();
        self.open_menu(MenuKind::Prompts, rows, None);
    }
}

pub(super) fn filter(rows: &[PickerRow<Choice>], query: &str) -> Vec<PickerRow<Choice>> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return rows.to_vec();
    }
    rows.iter()
        .filter_map(|item| {
            let Choice::Recall(entry) = &item.id else {
                return None;
            };
            let text = entry.text().trim();
            let folded = text.to_lowercase();
            let mut tail = folded.as_str();
            let mut start = 0;
            // Match words in order, including across hard line breaks. Never scan
            // the entire history again for each word of a pasted query.
            for word in query.split_whitespace() {
                let at = tail.find(word)?;
                start = folded.len() - tail.len() + at;
                tail = &tail[at + word.len()..];
            }
            // Case mapping need not preserve byte offsets. Walk original scalars
            // only for non-ASCII matches that need a shifted preview.
            if !text.is_ascii() && start != 0 {
                let mut bytes = 0;
                start = text
                    .char_indices()
                    .find_map(|(i, c)| {
                        bytes += c.to_lowercase().map(char::len_utf8).sum::<usize>();
                        (bytes > start).then_some(i)
                    })
                    .unwrap_or(0);
            }
            Some(row(entry, start))
        })
        .collect()
}

fn row(entry: &HistoryEntry, start: usize) -> PickerRow<Choice> {
    let text = entry.text().trim();
    let mut label = String::new();
    if !entry.literal() && text.starts_with('!') {
        label.push_str("Shell · ");
    }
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
    PickerRow {
        id: Choice::Recall(entry.clone()),
        label,
        available: true,
    }
}
