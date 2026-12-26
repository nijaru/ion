// Catalogs don't consistently publish release dates. Keep families together
// and compare digit runs without assuming they fit in a machine integer.
pub(crate) fn compare(
    a: &str,
    b: &str,
    facts: &std::collections::BTreeMap<String, crate::ModelFacts>,
) -> std::cmp::Ordering {
    use std::cmp::Reverse;
    #[derive(Eq, Ord, PartialEq, PartialOrd)]
    enum Part<'a> {
        Minor,
        End,
        Number(Reverse<(usize, &'a str)>),
        Text(char),
    }
    fn parts(mut id: &str) -> impl Iterator<Item = Part<'_>> {
        std::iter::from_fn(move || {
            let c = id.chars().next()?;
            if c.is_ascii_digit() {
                let n = id.bytes().take_while(u8::is_ascii_digit).count();
                let digits = id[..n].trim_start_matches('0');
                id = &id[n..];
                return Some(Part::Number(Reverse((digits.len(), digits))));
            }
            id = &id[c.len_utf8()..];
            // 6.1 precedes both 6 and 6-mini.
            Some(
                if c == '.' && id.starts_with(|c: char| c.is_ascii_digit()) {
                    Part::Minor
                } else {
                    Part::Text(c.to_ascii_lowercase())
                },
            )
        })
        .chain(std::iter::once(Part::End))
    }
    let (ap, am) = a.split_once('/').unwrap_or((a, ""));
    let (bp, bm) = b.split_once('/').unwrap_or((b, ""));
    let date = |id: &str| facts.get(id).and_then(|m| m.released.as_deref());
    ap.cmp(bp)
        .then_with(|| date(b).cmp(&date(a)))
        .then_with(|| parts(am).cmp(parts(bm)))
        .then_with(|| a.cmp(b))
}
