#[derive(Default)]
pub(super) struct Paste {
    pub active: bool,
    pub matched: usize,
}

impl Paste {
    pub fn feed(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.push(b);
        }
    }

    fn push(&mut self, b: u8) {
        let marker = if self.active {
            b"\x1b[201~"
        } else {
            b"\x1b[200~"
        };
        if b == marker[self.matched] {
            self.matched += 1;
            if self.matched == marker.len() {
                self.active = !self.active;
                self.matched = 0;
            }
        } else {
            self.matched = usize::from(b == 27);
        }
    }
}

// Confirm the actual cursor with two same-row reports at known columns. A lone
// ANSI CPR is indistinguishable from some modified F3 keys and late reports.
pub(super) const QUERY: &[u8] = b"\x1b[6n\x1b7\x1b[1G\x1b[6n\x1b[2G\x1b[6n\x1b8";

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Reply {
    Pending,
    Ambiguous,
    Cursor(u16, u16),
}

fn number(s: &[u8]) -> Option<(u16, &[u8])> {
    let end = s.iter().take_while(|b| b.is_ascii_digit()).count();
    Some((
        std::str::from_utf8(&s[..end]).ok()?.parse().ok()?,
        &s[end..],
    ))
}

fn parse(s: &[u8]) -> Option<(u16, u16, &[u8])> {
    let (y, tail) = number(s.strip_prefix(b"\x1b[")?)?;
    let (x, tail) = number(tail.strip_prefix(b";")?)?;
    Some((x, y, tail.strip_prefix(b"R")?))
}

fn confirmed(s: &[u8], (w, h): (u16, u16)) -> Option<(u16, u16, usize)> {
    let (x, y, tail) = parse(s)?;
    let (a, row, tail) = parse(tail)?;
    let (b, next, tail) = parse(tail)?;
    (a == 1 && b == 2 && row == y && next == y && (1..=w).contains(&x) && (1..=h).contains(&y))
        .then(|| (x - 1, y - 1, s.len() - tail.len()))
}

pub(super) fn take(buf: &mut Vec<u8>, size: (u16, u16)) -> Reply {
    let mut paste = Paste::default();
    let mut found = None;
    for (i, &b) in buf.iter().enumerate() {
        if !paste.active
            && b == 27
            && let Some((x, y, n)) = confirmed(&buf[i..], size)
            && found.replace((i..i + n, x, y)).is_some()
        {
            return Reply::Ambiguous;
        }
        paste.push(b);
    }
    if paste.active {
        return Reply::Ambiguous;
    }
    if let Some((range, x, y)) = found {
        buf.drain(range);
        Reply::Cursor(x, y)
    } else {
        Reply::Pending
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Decoder, Key, TermEvent};

    #[test]
    fn split_confirmation_preserves_keys_and_ignores_stray_reports() {
        let mut buf = b"a\x1b[1;5R\x1b[23;4R\x1b[8;7R\x1b[8;1R\x1b[8;".to_vec();
        assert_eq!(take(&mut buf, (80, 24)), Reply::Pending);
        buf.extend_from_slice(b"2R\x1b[Db");
        assert_eq!(take(&mut buf, (80, 24)), Reply::Cursor(6, 7));
        assert_eq!(buf, b"a\x1b[1;5R\x1b[23;4R\x1b[Db");
        assert_eq!(
            Decoder::default().feed(&buf),
            [Key::Char('a'), Key::Left, Key::Char('b')].map(TermEvent::Key)
        );
    }

    #[test]
    fn paste_and_ambiguous_or_out_of_range_reports_are_not_consumed() {
        let bytes = b"\x1b[200~\x1b[8;1R\x1b[8;1R\x1b[8;2R";
        let mut buf = bytes.to_vec();
        assert_eq!(take(&mut buf, (80, 24)), Reply::Ambiguous);
        buf.extend_from_slice(b"\x1b[201~\x1b[25;1R\x1b[25;1R\x1b[25;2R");
        let original = buf.clone();
        assert_eq!(take(&mut buf, (80, 24)), Reply::Pending);
        assert_eq!(buf, original);
        buf.extend_from_slice(b"\x1b[8;1R\x1b[8;1R\x1b[8;2R\x1b[9;1R\x1b[9;1R\x1b[9;2R");
        assert_eq!(take(&mut buf, (80, 24)), Reply::Ambiguous);
    }
}
