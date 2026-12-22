use super::{Choice, PickerRow};

pub(in crate::app) fn resolve<'a>(
    rows: &[PickerRow<Choice>],
    query: &'a str,
) -> crate::ModelQuery<'a> {
    let ids = rows.iter().map(|r| match &r.id {
        Choice::Model(id) => id.as_str(),
        _ => "",
    });
    crate::ModelQuery::resolve(query.trim(), ids)
}

pub(in crate::app) fn rank_in(
    rows: &[PickerRow<Choice>],
    all: &[PickerRow<Choice>],
    query: &str,
) -> Vec<PickerRow<Choice>> {
    ranked(rows, resolve(all, query))
        .into_iter()
        .cloned()
        .collect()
}

// Completion needs only available IDs; the picker needs owned rows. Borrow
// candidates until each caller knows which fields it actually needs.
pub(in crate::app) fn ranked<'a>(
    rows: &'a [PickerRow<Choice>],
    resolved: crate::ModelQuery<'_>,
) -> Vec<&'a PickerRow<Choice>> {
    let literal = resolved.name;
    let folded = literal.to_lowercase();
    let query = folded.as_str();
    let qualified = resolved.provider;
    // Once the provider is fixed, it cannot also satisfy the model query.
    let search = if qualified.is_some() {
        query.split_once('/').map_or(query, |(_, model)| model)
    } else {
        query
    };
    let terms: Vec<_> = search
        .split(|c: char| c.is_whitespace() || c == '/')
        .filter(|s| !s.is_empty())
        .map(|term| (term, swapped(term)))
        .collect();
    if terms.is_empty() && qualified.is_none() {
        return rows.iter().collect();
    }
    let mut ranked: Vec<_> = rows
        .iter()
        .filter_map(|row| {
            let Choice::Model(id) = &row.id else {
                return None;
            };
            let exact_route = id == literal;
            let folded;
            let id = if id.bytes().all(|b| b.is_ascii() && !b.is_ascii_uppercase()) {
                id.as_str()
            } else {
                folded = id.to_lowercase();
                &folded
            };
            // Unresolved scope patterns may have no provider segment.
            let (provider, model) = id.split_once('/').unwrap_or(("", id));
            if qualified.is_some_and(|p| !provider.eq_ignore_ascii_case(p)) {
                return None;
            }
            let leaf = model.rsplit('/').next().unwrap_or(model);
            let priority = if id == query || provider == query {
                0
            } else if model == search || leaf == search {
                1
            } else if terms.iter().any(|(term, _)| *term == provider) {
                2
            } else {
                3
            };
            let mut total = (0, 0, 0);
            for (term, swap) in &terms {
                if qualified.is_none() && term == &provider {
                    continue;
                }
                // Match a term within one field. Otherwise "opus" can borrow
                // "op" from anthropic and "us" from claude-sonnet.
                let (kind, distance, pos) = qualified
                    .is_none()
                    .then_some(provider)
                    .into_iter()
                    .chain([model])
                    .chain((leaf != model).then_some(leaf))
                    .filter_map(|field| score(field, term, swap.as_deref()))
                    .min()?;
                total.0 += kind;
                total.1 += distance;
                total.2 += pos;
            }
            Some((
                (
                    !exact_route,
                    priority,
                    total.0,
                    !row.available,
                    total.1,
                    total.2,
                ),
                row,
            ))
        })
        .collect();
    ranked.sort_by_key(|(score, _)| *score);
    ranked.into_iter().map(|(_, row)| row).collect()
}

// Model names put the version on either side of the family (opus55, 52codex).
// Only swap two pure runs; punctuation and mixed IDs keep their literal order.
fn swapped(term: &str) -> Option<String> {
    let digit = term.as_bytes().first()?.is_ascii_digit();
    let split = term.bytes().position(|b| b.is_ascii_digit() != digit)?;
    let (first, second) = term.split_at(split);
    let (letters, digits) = if digit {
        (second, first)
    } else {
        (first, second)
    };
    (letters.bytes().all(|b| b.is_ascii_alphabetic()) && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| format!("{second}{first}"))
}

fn score(text: &str, query: &str, swap: Option<&str>) -> Option<(usize, usize, usize)> {
    if text == query {
        return Some((0, 0, 0));
    }
    if let Some(i) = text.find(query) {
        // A longer version or variant isn't a worse prefix match.
        if i == 0 {
            let numbered = text.as_bytes()[query.len()].is_ascii_digit();
            return Some((1, 0, usize::from(!numbered)));
        }
        // Keep catalog order for equally placed matches across variants.
        return Some((2, i, 0));
    }
    std::iter::once(query)
        .chain(swap)
        .enumerate()
        .filter_map(|(penalty, term)| {
            let (span, start) = subsequence(text, term)?;
            Some((3, span + penalty, start))
        })
        .min()
}

fn subsequence(text: &str, query: &str) -> Option<(usize, usize)> {
    let mut chars = text.char_indices();
    let mut end = 0;
    for c in query.chars() {
        end = chars.find(|&(_, ch)| ch == c)?.0;
    }
    // Tighten the first match backwards so "opus55" starts at "opus", not
    // the o in "anthropic.claude-opus-5-5". Both passes are linear.
    let mut before = text[..end].char_indices().rev();
    let mut start = end;
    for c in query.chars().rev().skip(1) {
        start = before.find(|&(_, ch)| ch == c)?.0;
    }
    Some((end - start, start))
}
