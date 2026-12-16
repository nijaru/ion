use crate::{
    Span, Style,
    view::style::{ACCENT, BRAND, CODE, OK, THINK},
};
use std::ops::Range;

const BLOCK: usize = 64 * 1024;
const LINE: usize = 2048;

#[derive(Clone)]
pub(in crate::view) struct Syntax {
    words: &'static str,
    comment: &'static str,
    block: bool,
    rust: bool,
    ticks: bool,
}

impl Syntax {
    pub fn oversized(bytes: usize) -> bool {
        bytes > BLOCK
    }

    pub fn new(tag: &str, bytes: usize) -> Option<Self> {
        if Self::oversized(bytes) || tag.len() > 8 {
            return None;
        }
        let tag = tag.to_ascii_lowercase();
        let (comment, words) = match tag.as_str() {
            "rust" | "rs" => (
                "//",
                "as async await break const continue crate dyn else enum extern fn for if impl in let loop match mod move mut pub ref return self static struct super trait type unsafe use where while",
            ),
            "ts" | "tsx" | "js" | "jsx" => (
                "//",
                "as async await break case catch class const continue default else enum export extends finally for from function if implements import in instanceof interface let new of private public readonly return static switch this throw try type typeof undefined var while yield",
            ),
            "python" | "py" => (
                "#",
                "and as assert async await break class continue def del elif else except False finally for from global if import in is lambda None not or pass raise return True try while with yield",
            ),
            "go" => (
                "//",
                "break case chan const continue default defer else fallthrough for func go goto if import interface map nil package range return select struct switch type var",
            ),
            "zig" => (
                "//",
                "align and asm break catch comptime const continue defer else enum errdefer error export extern fn for if inline noreturn or orelse pub return struct switch test try union var while",
            ),
            "bash" | "sh" | "zsh" => (
                "#",
                "case do done echo elif else esac exit export fi for function if in local printf read return then until while",
            ),
            "json" => ("", ""),
            "toml" | "yaml" | "yml" => ("#", ""),
            "sql" => (
                "--",
                "alter and as asc by case create delete desc distinct drop else end from group having in insert into is join left limit not on or order right select set table then union update values when where with",
            ),
            "c" | "cpp" | "h" => (
                "//",
                "auto break case class const constexpr continue default delete do else enum extern for if inline namespace new private protected public return sizeof static struct switch template typedef typename union unsigned using virtual volatile while",
            ),
            _ => return None,
        };
        Some(Self {
            words,
            comment,
            block: false,
            rust: matches!(tag.as_str(), "rust" | "rs"),
            ticks: matches!(
                tag.as_str(),
                "ts" | "tsx" | "js" | "jsx" | "go" | "sh" | "bash" | "zsh" | "sql"
            ),
        })
    }

    fn word(&self, s: &str) -> Style {
        let sql = self.comment == "--";
        if self
            .words
            .split_ascii_whitespace()
            .chain(["true", "false", "null"])
            .any(|w| w == s || sql && w.eq_ignore_ascii_case(s))
        {
            BRAND
        } else if s.starts_with(char::is_uppercase)
            || matches!(
                s,
                "bool"
                    | "char"
                    | "double"
                    | "float"
                    | "int"
                    | "long"
                    | "short"
                    | "str"
                    | "string"
                    | "number"
                    | "boolean"
                    | "void"
                    | "usize"
                    | "isize"
                    | "u8"
                    | "u16"
                    | "u32"
                    | "u64"
                    | "i8"
                    | "i16"
                    | "i32"
                    | "i64"
                    | "f32"
                    | "f64"
            )
        {
            ACCENT
        } else {
            Style::default()
        }
    }

    pub fn line(
        &mut self,
        line: &str,
        at: Range<usize>,
        spans: &mut Vec<Span>,
        offsets: &mut Vec<Range<usize>>,
    ) {
        if line.len() > LINE {
            if self.block && line.contains("*/") {
                self.block = false;
            }
            spans.push(Span::new(line, Style::default()));
            offsets.push(at);
            return;
        }
        let mut i = 0;
        let mut start = 0;
        let mut style = Style::default();
        while i < line.len() {
            let s = &line[i..];
            let c = s.as_bytes()[0];
            let (n, next) =
                if self.block || (matches!(self.comment, "//" | "--") && s.starts_with("/*")) {
                    let skip = if self.block { 0 } else { 2 };
                    let end = s[skip..].find("*/");
                    self.block = end.is_none();
                    (end.map_or(s.len(), |n| skip + n + 2), THINK)
                } else if !self.comment.is_empty() && s.starts_with(self.comment) {
                    (s.len(), THINK)
                } else if c == b'"'
                    || self.ticks && c == b'`'
                    || c == b'\'' && (!self.rust || !lifetime(s))
                {
                    (quoted(s, c), OK)
                } else if self.rust && s.starts_with("#[") {
                    let name = s[2..]
                        .bytes()
                        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
                        .count();
                    (2 + name, ACCENT)
                } else if c.is_ascii_digit() {
                    let n = s
                        .bytes()
                        .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.'))
                        .count();
                    (n, CODE)
                } else if c.is_ascii_alphabetic() || matches!(c, b'_' | b'@' | b'#') {
                    let n = 1 + s[1..]
                        .bytes()
                        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
                        .count();
                    let attr = matches!(c, b'@' | b'#')
                        || self.words.is_empty() && s[n..].trim_start().starts_with([':', '=']);
                    (n, if attr { ACCENT } else { self.word(&s[..n]) })
                } else {
                    (s.chars().next().map_or(1, char::len_utf8), Style::default())
                };
            if next != style && i > start {
                spans.push(Span::new(&line[start..i], style));
                offsets.push((at.start + start).min(at.end)..(at.start + i).min(at.end));
                start = i;
            }
            style = next;
            i += n;
        }
        if start < i {
            spans.push(Span::new(&line[start..], style));
            offsets.push((at.start + start).min(at.end)..at.end);
        }
    }
}

fn lifetime(s: &str) -> bool {
    let mut chars = s[1..].chars();
    chars.next().is_some_and(|c| c.is_alphabetic() || c == '_') && chars.next() != Some('\'')
}

fn quoted(s: &str, quote: u8) -> usize {
    let mut escaped = false;
    for (i, c) in s.bytes().enumerate().skip(1) {
        if !escaped && c == quote {
            return i + 1;
        }
        escaped = !escaped && c == b'\\';
    }
    s.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::markdown::render;

    #[test]
    fn languages_and_aliases() {
        for (tags, token) in [
            ("rust rs zig", "fn"),
            ("ts tsx js jsx", "const"),
            ("python py", "def"),
            ("go", "func"),
            ("bash sh zsh", "echo"),
            ("json toml yaml yml", "true"),
            ("sql", "SELECT"),
            ("c cpp h", "return"),
        ] {
            for tag in tags.split_whitespace() {
                let rows = render(&format!("```{tag}\n{token}\n```"), 80);
                assert!(
                    rows.rows[1]
                        .spans
                        .iter()
                        .any(|s| s.text == token && s.style == BRAND),
                    "{tag}"
                );
            }
        }
    }

    #[test]
    fn escaped_quotes_and_comments() {
        let rows = render(
            r#"```rs
#[derive(Debug)]
let s = "\"//"; let c = '界'; // tail
/* fn
end */ let n: u32 = 42;
```"#,
            80,
        );
        for (text, style) in [
            (r#""\"//""#, OK),
            ("#[derive", ACCENT),
            ("'界'", OK),
            ("// tail", THINK),
            ("/* fn", THINK),
            ("end */", THINK),
            ("u32", ACCENT),
            ("42", CODE),
        ] {
            assert!(
                rows.rows
                    .iter()
                    .flat_map(|r| &r.spans)
                    .any(|s| s.text == text && s.style == style),
                "{text}"
            );
        }
    }

    #[test]
    fn oversized_line_preserves_an_open_comment() {
        let code = format!(
            "```rust\n/*\n{}\nlet x\n*/\nlet y\n```",
            "x".repeat(LINE + 1)
        );
        let rows = render(&code, 80);
        let spans: Vec<_> = rows.rows.iter().flat_map(|r| &r.spans).collect();
        assert!(
            spans
                .iter()
                .any(|s| s.text.contains("let x") && s.style == THINK)
        );
        assert!(spans.iter().any(|s| s.text == "let" && s.style != THINK));
    }

    #[test]
    fn unknown_and_oversized_code_stays_plain() {
        for (tag, tail) in [
            ("other", String::new()),
            ("rust", "x".repeat(LINE)),
            ("rust", "\nx".repeat(BLOCK / 2)),
        ] {
            let rows = render(&format!("```{tag}\nlet x = 1;{tail}\n```"), 80);
            assert!(
                rows.rows[1]
                    .spans
                    .iter()
                    .skip(1)
                    .all(|s| s.style == Style::default())
            );
        }
    }

    #[test]
    fn highlighting_preserves_wrap_and_source_offsets() {
        for w in [3, 7, 16, 80] {
            let code = "\nlet n: u32 = 42;\n\tlet s = \"界👩‍💻\"; // hi\n```";
            let a = render(&format!("```rust{code}"), w);
            let b = render(&format!("```none{code}"), w);
            assert_eq!(a.starts, b.starts);
            let label = a.starts.iter().take_while(|&&at| at < 8).count();
            for (a, b) in a.rows.iter().zip(&b.rows).skip(label) {
                assert_eq!((a.text(), a.wrap), (b.text(), b.wrap));
            }
        }
    }
}
