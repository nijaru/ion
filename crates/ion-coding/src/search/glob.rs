use regex::{Regex, RegexBuilder};

pub(crate) struct Glob {
    re: Regex,
    basename: bool,
}

#[derive(PartialEq)]
enum Mode {
    Find,
    Relative,
    Ignore,
}

impl Glob {
    pub(crate) fn find(pattern: &str) -> Result<Self, regex::Error> {
        Self::build(pattern.trim_start_matches("./"), Mode::Find)
    }

    pub(crate) fn relative(pattern: &str) -> Result<Self, regex::Error> {
        Self::build(pattern, Mode::Relative)
    }

    pub(super) fn ignore(pattern: &str) -> Result<Self, regex::Error> {
        Self::build(pattern, Mode::Ignore)
    }

    fn build(pattern: &str, mode: Mode) -> Result<Self, regex::Error> {
        let basename = !pattern.contains('/');
        let ignore_case = mode == Mode::Find && !pattern.chars().any(char::is_uppercase);
        let pattern = match mode {
            Mode::Find => pattern,
            _ => pattern.strip_prefix('/').unwrap_or(pattern),
        };
        let mut re = String::from(r"\A");
        let mut chars = pattern.chars().peekable();
        let mut braces = 0;
        let mut start = true;
        while let Some(c) = chars.next() {
            let boundary = start;
            start = c == '/';
            match c {
                '*' if chars.next_if_eq(&'*').is_some() => {
                    let mut count = 2;
                    while chars.next_if_eq(&'*').is_some() {
                        count += 1;
                    }
                    if mode == Mode::Ignore
                        && (!boundary || count != 2 || !matches!(chars.peek(), None | Some('/')))
                    {
                        re.push_str("[^/]*");
                    } else if chars.next_if_eq(&'/').is_some() {
                        start = true;
                        re.push_str("(?:.*/)?");
                    } else {
                        re.push_str(".*");
                    }
                }
                '*' => re.push_str("[^/]*"),
                '?' => re.push_str("[^/]"),
                '[' => {
                    let mut class = String::new();
                    while let Some(c) = chars.next_if(|&c| c != ']') {
                        class.push(c);
                    }
                    if chars.next_if_eq(&']').is_some() && !class.is_empty() {
                        re.push_str("[[");
                        if let Some(rest) = class.strip_prefix('!') {
                            re.push('^');
                            re.push_str(rest);
                        } else {
                            re.push_str(&class);
                        }
                        re.push_str("]&&[^/]]");
                    } else {
                        re.push_str(&regex::escape(&format!("[{class}")));
                    }
                }
                '{' if mode != Mode::Ignore => {
                    re.push_str("(?:");
                    braces += 1;
                }
                '}' if braces != 0 => {
                    re.push(')');
                    braces -= 1;
                }
                ',' if braces != 0 => re.push('|'),
                '\\' => {
                    if let Some(c) = chars.next() {
                        re.push_str(&regex::escape(&c.to_string()));
                    }
                }
                c => re.push_str(&regex::escape(&c.to_string())),
            }
        }
        re.push_str(r"\z");
        Ok(Self {
            re: RegexBuilder::new(&re)
                .case_insensitive(ignore_case)
                .dot_matches_new_line(true)
                .size_limit(512 * 1024)
                .build()?,
            basename,
        })
    }

    pub(crate) fn matches(&self, rel: &str) -> bool {
        let name = if self.basename {
            rel.rsplit('/').next().unwrap_or(rel)
        } else {
            rel
        };
        self.re.is_match(name)
    }
}
