use std::ops::Range;

use unicode_normalization::char::{
    canonical_combining_class as class, compose, decompose_compatible,
};

pub(super) fn fold(c: char) -> char {
    match c {
        '\u{2018}'..='\u{201b}' => '\'',
        '\u{201c}'..='\u{201f}' => '"',
        '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
        '\u{a0}' | '\u{2002}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}' => ' ',
        c => c,
    }
}

pub(super) enum Map {
    Ascii,
    Unicode(Vec<(usize, Option<usize>)>),
}

impl Map {
    pub(super) fn new(src: &str) -> Self {
        if src.is_ascii() {
            return Self::Ascii;
        }

        let mut chars = Vec::new();
        let mut marks = 0;
        for (i, c) in src.char_indices() {
            decompose_compatible(c, |part| {
                if class(part) == 0 {
                    sort_marks(&mut chars[marks..]);
                    marks = chars.len() + 1;
                }
                chars.push((part, i..i + c.len_utf8()));
            });
        }
        sort_marks(&mut chars[marks..]);

        let mut composed: Vec<(char, Range<usize>)> = Vec::new();
        let mut starter: Option<usize> = None;
        let mut previous = 0;
        for (c, span) in chars {
            let ccc = class(c);
            if let Some(i) = starter
                && (previous == 0 || previous < ccc)
                && let Some(joined) = compose(composed[i].0, c)
            {
                let at = &mut composed[i].1;
                *at = at.start.min(span.start)..at.end.max(span.end);
                composed[i].0 = joined;
                continue;
            }
            if ccc == 0 {
                starter = Some(composed.len());
            }
            previous = ccc;
            composed.push((c, span));
        }
        while composed
            .last()
            .is_some_and(|(c, _)| fold(*c).is_whitespace())
        {
            composed.pop();
        }

        // A boundary inside a compatibility expansion or reordered combining sequence
        // cannot be used to replace a contiguous slice of the original file.
        let mut right = src.len();
        let mut map: Vec<_> = composed
            .iter()
            .rev()
            .map(|(_, span)| {
                right = right.min(span.start);
                (right, None)
            })
            .collect();
        map.reverse();
        let mut left = 0;
        let mut at = 0;
        for ((c, span), (right, raw)) in composed.into_iter().zip(&mut map) {
            *raw = (left <= *right).then_some(left);
            *right = at;
            at += fold(c).len_utf8();
            left = left.max(span.end);
        }
        map.push((at, Some(left)));
        Self::Unicode(map)
    }

    pub(super) fn at(&self, at: usize) -> Option<usize> {
        match self {
            Self::Ascii => Some(at),
            Self::Unicode(map) => map
                .binary_search_by_key(&at, |&(i, _)| i)
                .ok()
                .and_then(|i| map[i].1),
        }
    }
}

fn sort_marks(chars: &mut [(char, Range<usize>)]) {
    chars.sort_by_key(|&(c, _)| class(c));
}
