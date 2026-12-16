use regex::{Regex, RegexBuilder};

pub(crate) struct Glob {
    re: Regex,
    basename: bool,
}

#[derive(PartialEq)]
enum Mode {
    Find,
    Relative,
}

impl Glob {
    pub(crate) fn find(pattern: &str) -> Result<Self, regex::Error> {
        Self::build(pattern.trim_start_matches("./"), Mode::Find)
    }

    pub(crate) fn relative(pattern: &str) -> Result<Self, regex::Error> {
        Self::build(pattern, Mode::Relative)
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
        while let Some(c) = chars.next() {
            match c {
                '*' if chars.next_if_eq(&'*').is_some() => {
                    while chars.next_if_eq(&'*').is_some() {}
                    if chars.next_if_eq(&'/').is_some() {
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
                '{' => {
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
