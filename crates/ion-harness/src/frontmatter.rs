use std::io;

pub(crate) fn parse<T: serde::de::DeserializeOwned>(
    src: &str,
    limit: usize,
) -> io::Result<(Option<T>, &str)> {
    let invalid = |msg| io::Error::new(io::ErrorKind::InvalidData, msg);
    let src = src.trim_start_matches('\u{feff}');
    let Some((_, rest)) = src
        .split_once('\n')
        .filter(|(line, _)| line.trim_end() == "---")
    else {
        return Ok((None, src));
    };
    let mut end = 0;
    for line in rest.split_inclusive('\n') {
        if matches!(line.trim_end(), "---" | "...") {
            let options = serde_saphyr::options! {
                with_snippet: false,
                budget: serde_saphyr::budget! {
                    max_depth: 32,
                    max_aliases: 64,
                    max_events: 8192,
                    max_total_scalar_bytes: limit,
                },
            };
            let meta = serde_saphyr::from_str_with_options(&rest[..end], options)
                .map_err(|_| invalid("invalid YAML frontmatter"))?;
            return Ok((Some(meta), &rest[end + line.len()..]));
        }
        end += line.len();
    }
    Err(invalid("unterminated YAML frontmatter"))
}
