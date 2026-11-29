//! Literal arguments for prompt templates and explicit user commands.
//! Both support quoting and escapes, not variable, glob or command
//! substitution. Only executable argv recognizes quotes inside an argument.

use anyhow::{Result, anyhow};

/// Tokenize literal executable arguments without consulting a shell or filesystem.
pub fn parse_args(input: &str) -> Result<Vec<String>> {
    parse(input, QuotePosition::Anywhere)
}

/// Prompt arguments often contain natural prose; quotes only open a new argument.
pub(crate) fn parse_prompt_args(input: &str) -> Result<Vec<String>> {
    parse(input, QuotePosition::ArgumentStart)
}

#[derive(Clone, Copy)]
enum QuotePosition {
    Anywhere,
    ArgumentStart,
}

fn parse(input: &str, position: QuotePosition) -> Result<Vec<String>> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    let mut started = false;
    let mut chars = input.chars();
    while let Some(ch) = chars.next() {
        match (quote, ch) {
            (None, '\'' | '"') if !started || matches!(position, QuotePosition::Anywhere) => {
                quote = Some(ch);
                started = true;
            }
            (Some(open), close) if open == close => quote = None,
            (None, ch) if ch.is_whitespace() => {
                if started {
                    args.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            (Some('\''), ch) => {
                current.push(ch);
                started = true;
            }
            (_, '\\') => {
                current.push(
                    chars
                        .next()
                        .ok_or_else(|| anyhow!("trailing escape in arguments"))?,
                );
                started = true;
            }
            (_, ch) => {
                current.push(ch);
                started = true;
            }
        }
    }
    if quote.is_some() {
        return Err(anyhow!("unclosed quote in arguments"));
    }
    if started {
        args.push(current);
    }
    Ok(args)
}

/// Quote one argv value so a POSIX shell passes it through unchanged.
pub(crate) fn quote(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(ch);
        }
    }
    quoted.push('\'');
    quoted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_literal_quotes_and_escapes_without_expansion() {
        assert_eq!(
            parse_args(r#"one "two words" 'three $HOME' four\ five"#).unwrap(),
            ["one", "two words", "three $HOME", "four five"]
        );
        assert_eq!(parse_args("\"; rm -rf nope\"").unwrap(), ["; rm -rf nope"]);
        assert_eq!(
            parse_args("--label='two words'").unwrap(),
            ["--label=two words"]
        );
        assert!(parse_args("'unclosed").is_err());
        assert!(parse_args("trailing\\").is_err());
    }

    #[test]
    fn quotes_every_argv_value_for_one_shell_launch() {
        assert_eq!(quote("plain"), "'plain'");
        assert_eq!(quote("a b"), "'a b'");
        assert_eq!(quote("'; echo nope; '"), "''\\''; echo nope; '\\'''");
        assert_eq!(quote("$()\n*?~"), "'$()\n*?~'");
    }
}
