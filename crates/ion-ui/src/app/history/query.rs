use unicode_segmentation::UnicodeSegmentation;

use super::shortcuts::Shortcut;
use crate::display::{clip_left, width};

pub(super) fn insert(query: &mut String, text: &str) -> bool {
    let before = query.len();
    for c in text.chars().take_while(|c| !c.is_control()) {
        if query.len() + c.len_utf8() > 1024 {
            break;
        }
        query.push(c);
    }
    before != query.len()
}

// Transcript and saved-log search have different scanners but the same
// editing surface. Drop hints before hiding the end of the query.
pub(super) fn bar(query: &str, status: &str, compact: &str, w: u16) -> String {
    let cols = width(query, w);
    let room = usize::from(w);
    let esc = Shortcut::Back.primary();
    let full = format!(
        " · {}/{} · {esc} close",
        Shortcut::NextMatch.primary(),
        Shortcut::PreviousMatch.primary()
    );
    for hint in [full, format!(" · {esc}"), String::new()] {
        let suffix = format!("_ · {status}{hint}");
        if "Search: ".len() + cols + width(&suffix, w) <= room {
            return format!("Search: {query}{suffix}");
        }
    }
    let with_count = "? ".len() + width(compact, w);
    let min_query = if cols + with_count <= room || cols <= 3 {
        cols
    } else {
        // Include the ellipsis and at least the final grapheme.
        1 + query
            .graphemes(true)
            .next_back()
            .map_or(0, |g| width(g, w))
            .max(2)
    };
    for hint in [format!(" {esc}"), String::new()] {
        let suffix = format!(" {compact}{hint}");
        let used = 1 + width(&suffix, w);
        if used + min_query <= room {
            return format!("?{}{suffix}", clip_left(query, w - used as u16));
        }
    }
    if w == 0 {
        return String::new();
    }
    format!("?{}", clip_left(query, w - 1))
}
