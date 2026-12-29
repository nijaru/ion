use std::ops::Range;

use linkify::{LinkFinder, LinkKind};

use super::{CODE, LINK, Markdown, Style};

pub(super) fn destination(url: &str) -> Option<Style> {
    if url.chars().any(char::is_control) {
        return None;
    }
    if let Some((scheme, rest)) = url.split_once("://") {
        return (!rest.is_empty()
            && (scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")))
        .then_some(LINK);
    }
    let path = url.split_once('#').map_or(url, |(path, _)| path);
    looks_like_path(path).then_some(CODE)
}

impl Markdown {
    // Annotate source slices only. Never resolve a model-supplied path or turn
    // a URL into an active terminal escape sequence.
    pub(super) fn prose(&mut self, text: &str, at: Range<usize>) {
        let base = self.style();
        if !text.contains(['/', '.']) && !text.contains("Makefile") && !text.contains("Dockerfile")
        {
            self.add(text, base, at);
            return;
        }
        let mut start = 0;
        let mut highlight = |range: Range<usize>, role: Style| {
            let offset = |n: usize| (at.start + n).min(at.end);
            self.add(
                &text[start..range.start],
                base,
                offset(start)..offset(range.start),
            );
            self.add(
                &text[range.clone()],
                Style {
                    fg: role.fg,
                    underline: base.underline || role.underline,
                    ..base
                },
                offset(range.start)..offset(range.end),
            );
            start = range.end;
        };
        let mut finder = LinkFinder::new();
        finder.kinds(&[LinkKind::Url]);
        for part in finder.spans(text) {
            if part.kind().is_some() {
                if let Some(role) = destination(part.as_str()) {
                    highlight(part.start()..part.end(), role);
                }
                continue;
            }
            let mut pos = part.start();
            for token in part.as_str().split_inclusive(char::is_whitespace) {
                let word = token.trim_end().trim_start_matches(['(', '[', '"', '\'']);
                let file = word.trim_end_matches([')', ']', '"', '\'', ',', ';', '.', ':']);
                if looks_like_path(file) {
                    let i = pos + token.trim_end().len() - word.len();
                    highlight(i..i + file.len(), CODE);
                }
                pos += token.len();
            }
        }
        self.add(&text[start..], base, (at.start + start).min(at.end)..at.end);
    }
}

fn looks_like_path(s: &str) -> bool {
    if s.is_empty() || s.contains(['=', '@', '?', '#']) || s.contains("//") {
        return false;
    }
    // Only :line[:column] may contain colons. Reject schemes before
    // checking the basename (e.g. javascript:foo/main.rs).
    let mut s = s;
    for _ in 0..2 {
        let Some((base, number)) = s.rsplit_once(':') else {
            break;
        };
        if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        s = base;
    }
    if s.contains(':') {
        return false;
    }
    let (dir, name) = s.rsplit_once('/').unwrap_or(("", s));
    if ["./", "../", "~/"].iter().any(|p| s.starts_with(p))
        || (s.starts_with('/') && !dir.is_empty())
    {
        return true;
    }
    if name.is_empty() {
        return dir.chars().any(char::is_alphabetic);
    }
    if matches!(
        name,
        "Dockerfile" | "Makefile" | ".gitignore" | ".gitattributes"
    ) {
        return true;
    }
    let Some((stem, ext)) = name.rsplit_once('.') else {
        return false;
    };
    !stem.is_empty()
        && ext.bytes().any(|b| b.is_ascii_alphabetic())
        && (!dir.is_empty()
            || matches!(
                ext,
                "md" | "rs"
                    | "py"
                    | "js"
                    | "ts"
                    | "tsx"
                    | "css"
                    | "html"
                    | "go"
                    | "toml"
                    | "json"
                    | "yaml"
                    | "yml"
                    | "txt"
                    | "sh"
                    | "png"
                    | "jpg"
                    | "jpeg"
                    | "gif"
                    | "webp"
                    | "svg"
            ))
}
