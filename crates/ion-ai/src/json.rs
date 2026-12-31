use std::io::{self, Write};

/// Compact JSON byte length, including escaping, without buffering the encoded value.
pub fn json_len(value: &(impl serde::Serialize + ?Sized)) -> serde_json::Result<usize> {
    struct Counter(usize);

    impl Write for Counter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0 = self.0.saturating_add(buf.len());
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut out = Counter(0);
    serde_json::to_writer(&mut out, value)?;
    Ok(out.0)
}

/// Longest UTF-8 prefix whose JSON escapes fit inside an existing string.
/// Returns the prefix and its encoded byte cost, excluding surrounding quotes.
pub fn json_prefix(text: &str, budget: usize) -> (&str, usize) {
    let mut used = 0;
    for (i, ch) in text.char_indices() {
        let cost = match ch {
            '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
            '\0'..='\u{1f}' => 6,
            _ => ch.len_utf8(),
        };
        if cost > budget - used {
            return (&text[..i], used);
        }
        used += cost;
    }
    (text, used)
}

/// Leave room for provider, journal and replay envelopes below serde_json's
/// 128-level recursion limit. Count containers, not scalar leaves.
pub fn validate_tool_args(args: &serde_json::Value) -> Result<(), &'static str> {
    use serde_json::Value;
    fn fits(value: &Value, remaining: usize) -> bool {
        match value {
            Value::Object(map) => remaining > 0 && map.values().all(|v| fits(v, remaining - 1)),
            Value::Array(items) => remaining > 0 && items.iter().all(|v| fits(v, remaining - 1)),
            _ => true,
        }
    }
    if !args.is_object() {
        return Err("tool arguments must be a JSON object");
    }
    if !fits(args, 64) {
        return Err("tool arguments exceed 64 levels of JSON nesting");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_accounts_for_escaping_and_never_splits_a_character() {
        let text = "a\n\0🦀\\\u{8}\r\t\u{c}\"";
        for budget in 0..=json_len(text).unwrap() {
            let (prefix, used) = json_prefix(text, budget);
            assert_eq!(json_len(prefix).unwrap(), used + 2);
            let n = prefix.len();
            assert!(json_len(&text[..n]).unwrap() <= budget + 2);
            if let Some(next) = text[n..].chars().next() {
                assert!(json_len(&text[..n + next.len_utf8()]).unwrap() > budget + 2);
            }
        }
    }

    #[test]
    fn counts_encoded_bytes_and_propagates_invalid_keys() {
        let value = serde_json::json!({"text": ["🦀\n", "\u{0}", "\\\""], "n": -7});
        assert_eq!(
            json_len(&value).unwrap(),
            serde_json::to_vec(&value).unwrap().len()
        );
        assert!(json_len(&std::collections::BTreeMap::from([((1, 2), 3)])).is_err());
    }
}
