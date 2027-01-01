//! Shared ranking for the bounded workspace scan and the editor's cached results.

/// Split a workspace reference into its case-sensitive directory and folded leaf.
pub fn file_query(query: &str) -> (&str, String) {
    let query = query.strip_prefix("./").unwrap_or(query);
    let (base, leaf) = query.split_at(query.rfind('/').map_or(0, |i| i + 1));
    (base, leaf.to_lowercase())
}

/// Number of characters skipped while matching a subsequence.
pub fn gap(text: &str, query: &str) -> Option<usize> {
    let mut chars = text.chars();
    query
        .chars()
        .try_fold(0, |n, c| Some(n + chars.position(|p| p == c)?))
}

/// Rank a path relative to the query directory against the lowercase leaf.
/// Lower scores win, with the original path breaking ties.
pub fn file_score(path: &str, query: &str) -> Option<(u8, usize, usize)> {
    let len = path.len();
    let path = path.trim_end_matches('/');
    let depth = path.matches('/').count();
    if query.is_empty() {
        return Some((0, depth, len));
    }
    let path = path.to_lowercase();
    let skipped = gap(&path, query)?;
    let base = path.rsplit('/').next()?;
    if base == query {
        return Some((0, depth, len));
    }
    if base.rsplit_once('.').is_some_and(|(stem, _)| stem == query) {
        return Some((1, depth, len));
    }
    if base.starts_with(query) {
        return Some((2, depth, len));
    }
    if path.starts_with(query) {
        return Some((3, depth, len));
    }
    if let Some(at) = base.find(query) {
        return Some((4, depth, at));
    }
    if let Some(at) = path.find(query) {
        return Some((5, depth, at));
    }
    if let Some(n) = gap(base, query) {
        return Some((6, n, depth));
    }
    Some((7, skipped, depth))
}
