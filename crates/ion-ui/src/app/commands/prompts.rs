use ion_tui::composer::HistoryEntry;

use super::{Choice, MenuKind, PickerRow, TuiApp, navigation::Target};

impl TuiApp {
    pub(in crate::app) fn search_prompts(&mut self) {
        // Snapshot identities, not ring offsets: commits and queue restoration
        // can append or evict entries while the picker is on screen.
        let rows = self
            .composer
            .history()
            .map(|entry| recall(entry, 0))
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
            // Keep branch identifiers and tip/revision labels searchable.
            if matches!(item.id, Choice::Navigate(Target::Tree(_)))
                && item.label.to_lowercase().contains(&query)
            {
                return Some(item.clone());
            }
            let text = match &item.id {
                Choice::Recall(entry) => entry.text(),
                Choice::Navigate(Target::Fork(t)) => &t.text,
                Choice::Navigate(Target::Tree(t)) => &t.text,
                _ => return None,
            }
            .trim();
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
            if let Choice::Recall(entry) = &item.id {
                return Some(recall(entry, start));
            }
            let mut result = item.clone();
            let mut label = String::new();
            // Keep the fork origin or tree branch visible on a shifted match.
            if matches!(item.id, Choice::Navigate(_))
                && let Some((branch, _)) = item.label.split_once(" · ")
            {
                label.push_str(branch);
                label.push_str(" · ");
            }
            result.label = preview(label, text, start);
            Some(result)
        })
        .collect()
}

fn recall(entry: &HistoryEntry, start: usize) -> PickerRow<Choice> {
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
        id: Choice::Recall(entry.clone()),
        available: true,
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
