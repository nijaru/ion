pub(super) struct Parsed<'a> {
    pub meta: Meta,
    pub body: &'a str,
}

#[derive(Default)]
pub(super) struct Meta {
    name: Option<String>,
    description: Option<String>,
    pub disabled: bool,
}

impl Meta {
    pub(super) fn get(&self, key: &str) -> Option<&String> {
        match key {
            "name" => self.name.as_ref(),
            "description" => self.description.as_ref(),
            _ => None,
        }
    }
}

pub(super) fn parse(src: &str) -> Option<Parsed<'_>> {
    let src = src.trim_start_matches('\u{feff}');
    let mut lines = src
        .split_inclusive('\n')
        .scan(0, |end, raw| {
            *end += raw.len();
            let line = raw.strip_suffix('\n').unwrap_or(raw);
            Some((*end, line.strip_suffix('\r').unwrap_or(line)))
        })
        .peekable();
    if lines.next()?.1.trim_end() != "---" {
        return None;
    }
    let mut meta = Meta::default();
    while let Some((end, line)) = lines.next() {
        if matches!(line.trim_end(), "---" | "...") {
            return Some(Parsed {
                meta,
                body: &src[end..],
            });
        }
        if line.starts_with(char::is_whitespace) {
            continue;
        }
        let Some((key, val)) = line.split_once(':') else {
            continue;
        };
        let val = val.trim();
        match key.trim_end() {
            "disable-model-invocation" => meta.disabled = plain(val) == "true",
            "name" | "description" => {
                let value = if matches!(plain(val), "|" | "|-" | "|+" | ">" | ">-" | ">+") {
                    let mut block = Vec::new();
                    while let Some((_, line)) =
                        lines.next_if(|(_, s)| s.is_empty() || s.starts_with(' '))
                    {
                        block.push(line);
                    }
                    let indent = block
                        .iter()
                        .filter(|s| !s.trim().is_empty())
                        .map(|s| s.len() - s.trim_start_matches(' ').len())
                        .min()
                        .unwrap_or(0);
                    let mut value = String::new();
                    let mut previous = "";
                    for (i, line) in block.into_iter().enumerate() {
                        let line = line.get(indent..).unwrap_or("");
                        if i != 0 {
                            value.push(
                                if val.starts_with('>')
                                    && !previous.is_empty()
                                    && !line.is_empty()
                                    && !previous.starts_with(' ')
                                    && !line.starts_with(' ')
                                {
                                    ' '
                                } else {
                                    '\n'
                                },
                            );
                        }
                        value.push_str(line);
                        previous = line;
                    }
                    Some(value.trim_end().to_owned())
                } else {
                    scalar(val)
                };
                if key.trim_end() == "name" {
                    meta.name = value;
                } else {
                    meta.description = value;
                }
            }
            _ => {}
        }
    }
    None
}

fn plain(val: &str) -> &str {
    val.split_once(" #").map_or(val, |(s, _)| s).trim_end()
}

fn scalar(val: &str) -> Option<String> {
    if let Some(body) = val.strip_prefix('\'') {
        let mut iter = body.chars().peekable();
        let mut out = String::new();
        while let Some(c) = iter.next() {
            if c == '\'' && iter.next_if_eq(&'\'').is_none() {
                return Some(out);
            }
            out.push(c);
        }
        None
    } else if val.starts_with('"') {
        serde_json::Deserializer::from_str(val)
            .into_iter::<String>()
            .next()?
            .ok()
    } else {
        let val = plain(val);
        if val.is_empty()
            || val.starts_with(['[', '{', '&', '*', '!'])
            || matches!(
                val.to_ascii_lowercase().as_str(),
                "~" | "null" | "true" | "false"
            )
            || val.parse::<f64>().is_ok()
        {
            return None;
        }
        Some(val.to_owned())
    }
}
