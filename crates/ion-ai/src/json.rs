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

#[cfg(test)]
mod tests {
    use super::*;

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
