use ion_wire::Effort;

/// Exact identities in the caller's catalog. Availability only matters after matching.
pub struct ModelQuery<'a> {
    pub provider: Option<&'a str>,
    pub name: &'a str,
    pub effort: Option<Effort>,
    pub matches: Vec<usize>,
}

impl<'a> ModelQuery<'a> {
    pub fn resolve<'b>(spec: &'a str, ids: impl Iterator<Item = &'b str> + Clone) -> Self {
        // A provider prefix reserves its namespace even if a proxy exposes the same ID.
        let provider = spec.split_once('/').map(|(p, _)| p).filter(|p| {
            ids.clone().any(|id| {
                id.split_once('/')
                    .is_some_and(|(provider, _)| provider.eq_ignore_ascii_case(p))
            })
        });
        let literal = |name: &str| {
            let mut found = Vec::new();
            for (i, id) in ids.clone().enumerate() {
                let candidate = if provider.is_some() {
                    if id == name {
                        return vec![i];
                    }
                    id
                } else if let Some((_, model)) = id.split_once('/') {
                    model
                } else {
                    continue;
                };
                if candidate.eq_ignore_ascii_case(name) {
                    found.push(i);
                }
            }
            found
        };
        let matches = literal(spec);
        if matches.is_empty()
            && let Some((name, suffix)) = spec.rsplit_once(':')
            && !name.is_empty()
            && let Some(level) = std::iter::once(Effort::Off)
                .chain(Effort::ALL.iter().copied())
                .find(|e| e.label().eq_ignore_ascii_case(suffix))
        {
            return Self {
                provider,
                name,
                effort: Some(level),
                matches: literal(name),
            };
        }
        Self {
            provider,
            name: spec,
            effort: None,
            matches,
        }
    }
}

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

#[test]
fn literal_identity_precedes_suffixes_and_availability() {
    let ids = [
        "local/Test",
        "local/test",
        "proxy/vendor/model:high",
        "proxy/vendor/model",
        "other/test",
    ];
    let resolve = |spec| ModelQuery::resolve(spec, ids.iter().copied());
    assert_eq!(resolve("test").matches, [0, 1, 4]);
    assert_eq!(resolve("local/Test").matches, [0]);
    assert_eq!(resolve("LOCAL/TEST").matches, [0, 1]);
    let literal = resolve("vendor/model:high");
    assert_eq!(literal.matches, [2]);
    assert_eq!(literal.effort, None);
    let shorthand = resolve("vendor/model:high:off");
    assert_eq!(shorthand.matches, [2]);
    assert_eq!(shorthand.effort, Some(Effort::Off));
}
