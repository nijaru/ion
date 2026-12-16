use std::io;

#[derive(serde::Deserialize)]
pub(super) struct Metadata {
    // A String target coerces plain YAML booleans and numbers into text.
    #[serde(default)]
    pub name: serde_json::Value,
    #[serde(default)]
    pub description: serde_json::Value,
    #[serde(default, rename = "disable-model-invocation")]
    pub disabled: bool,
}

pub(super) fn parse(src: &str) -> io::Result<(Metadata, &str)> {
    let invalid = |msg| io::Error::new(io::ErrorKind::InvalidData, msg);
    let src = src.trim_start_matches('\u{feff}');
    let (_, rest) = src
        .split_once('\n')
        .filter(|(line, _)| line.trim_end() == "---")
        .ok_or_else(|| invalid("missing skill YAML frontmatter"))?;
    let mut end = 0;
    for line in rest.split_inclusive('\n') {
        if matches!(line.trim_end(), "---" | "...") {
            let options = serde_saphyr::options! {
                with_snippet: false,
                budget: serde_saphyr::budget! {
                    max_depth: 32,
                    max_aliases: 64,
                    max_events: 8192,
                    max_total_scalar_bytes: super::MANIFEST_LIMIT as usize,
                },
            };
            let meta = serde_saphyr::from_str_with_options(&rest[..end], options)
                .map_err(|_| invalid("invalid skill YAML frontmatter"))?;
            return Ok((meta, &rest[end + line.len()..]));
        }
        end += line.len();
    }
    Err(invalid("unterminated skill YAML frontmatter"))
}
