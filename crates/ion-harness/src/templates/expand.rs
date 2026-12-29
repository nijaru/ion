use std::{ops::Range, sync::LazyLock};

use regex::Regex;

use super::Template;

const LIMIT: usize = 1024 * 1024;

// Keep one copy of the joined arguments. Even a repeated slice is a borrowed
// substring whose size we can check before appending anything to the output.
#[derive(Default)]
struct Args {
    joined: String,
    words: Vec<Range<usize>>,
}

fn quoted<'a>(input: &'a str, out: &mut String) -> Option<&'a str> {
    let quote = &input[..1];
    let mut tail = &input[1..];
    loop {
        let (part, after) = tail.split_once(quote)?;
        let Some(escaped) = part.strip_suffix('\\') else {
            out.push_str(part);
            return Some(after);
        };
        out.push_str(escaped);
        out.push_str(quote);
        tail = after;
    }
}

impl Args {
    fn parse(mut rest: &str) -> Self {
        let mut args = Self::default();
        loop {
            rest = rest.trim_start();
            if rest.is_empty() {
                break;
            }
            if !args.words.is_empty() {
                args.joined.push(' ');
            }
            let start = args.joined.len();
            // Only an initial quote with a matching end groups whitespace.
            // An unmatched opener is ordinary text, including its backslashes.
            if rest.starts_with(['\'', '"']) {
                match quoted(rest, &mut args.joined) {
                    Some(tail) => rest = tail,
                    None => args.joined.truncate(start),
                }
            }
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            args.joined.push_str(&rest[..end]);
            args.words.push(start..args.joined.len());
            rest = &rest[end..];
        }
        args
    }

    fn value(&self, target: &str) -> &str {
        match target {
            "@" | "ARGUMENTS" => &self.joined,
            _ => self
                .words
                .get(number(target).wrapping_sub(1))
                .map_or("", |r| &self.joined[r.clone()]),
        }
    }

    fn slice(&self, start: usize, len: usize) -> &str {
        let start = start.saturating_sub(1).min(self.words.len());
        let end = start.saturating_add(len).min(self.words.len());
        if start == end {
            ""
        } else {
            &self.joined[self.words[start].start..self.words[end - 1].end]
        }
    }
}

fn number(digits: &str) -> usize {
    digits.parse().unwrap_or(usize::MAX)
}

impl Template {
    /// Pi placeholders match only the original Markdown, never substituted text.
    pub fn expand(&self, input: &str) -> Result<String, &'static str> {
        static SLOT: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(concat!(
                r"\$\{(?<default>[0-9]+|ARGUMENTS|@):-",
                r"|\$\{@:(?<start>[0-9]+)(?::(?<len>[0-9]+))?\}",
                r"|\$(?<simple>ARGUMENTS|@|[0-9]+)",
            ))
            .unwrap_or_else(|_| unreachable!())
        });
        if input.len() > LIMIT {
            return Err("Template arguments exceed 1 MiB");
        }
        let args = Args::parse(input);
        let mut out = String::new();
        let mut append = |s: &str| {
            if out.len() + s.len() > LIMIT {
                return Err("Expanded prompt exceeds 1 MiB");
            }
            out.push_str(s);
            Ok(())
        };
        let mut rest = self.body.as_str();
        let mut defaults = true;
        while let Some(captures) = SLOT.captures(rest) {
            let Some(slot) = captures.get(0) else {
                unreachable!()
            };
            append(&rest[..slot.start()])?;
            rest = &rest[slot.end()..];
            if let Some(target) = captures.name("default") {
                // Don't rescan the entire suffix for each unterminated default.
                if defaults && let Some((fallback, tail)) = rest.split_once('}') {
                    let value = args.value(target.as_str());
                    append(if value.is_empty() { fallback } else { value })?;
                    rest = tail;
                } else {
                    defaults = false;
                    append(slot.as_str())?;
                }
            } else if let Some(start) = captures.name("start") {
                let len = captures
                    .name("len")
                    .map_or(usize::MAX, |m| number(m.as_str()));
                append(args.slice(number(start.as_str()), len))?;
            } else {
                append(args.value(&captures["simple"]))?;
            }
        }
        append(rest)?;
        if out.trim().is_empty() {
            return Err("Expanded prompt is empty");
        }
        Ok(out)
    }
}
