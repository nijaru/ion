use std::{
    env, io,
    path::{Path, PathBuf},
    sync::LazyLock,
};

use regex::Regex;
use unicode_normalization::UnicodeNormalization;

pub fn resolve(root: &Path, cwd: &Path, raw: &str) -> io::Result<PathBuf> {
    Ok(deferred(root, cwd, raw)?())
}

// Probe aliases on the blocking worker that also canonicalizes the queue key.
pub(super) fn deferred(
    root: &Path,
    cwd: &Path,
    raw: &str,
) -> io::Result<impl FnOnce() -> PathBuf + use<>> {
    let raw = raw.strip_prefix('@').unwrap_or(raw);
    let (literal, path) = if raw.starts_with("file://") {
        (None, file_url(raw)?)
    } else {
        let normalized = spaces(raw);
        let literal = (raw != normalized).then(|| join(root, cwd, raw));
        (literal, join(root, cwd, &normalized))
    };
    Ok(move || literal.filter(|p| present(p)).unwrap_or(path))
}

pub fn resolve_read(root: &Path, ctx_cwd: &Path, raw: &str) -> io::Result<PathBuf> {
    let path = resolve(root, ctx_cwd, raw)?;
    let raw = raw.strip_prefix('@').unwrap_or(raw);
    if raw.starts_with("file://") || present(&path) {
        return Ok(path);
    }
    let normalized = spaces(raw);
    static SCREENSHOT: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r" (?i:(AM|PM))\.").ok());
    let screenshot = SCREENSHOT
        .as_ref()
        .map(|re| re.replace_all(&normalized, "\u{202f}${1}."));
    let nfd: String = normalized.nfd().collect();
    let curly = normalized.replace('\'', "\u{2019}");
    let both = nfd.replace('\'', "\u{2019}");
    Ok(
        [screenshot.as_deref(), Some(&nfd), Some(&curly), Some(&both)]
            .into_iter()
            .flatten()
            .filter(|s| *s != normalized)
            .map(|s| join(root, ctx_cwd, s))
            .find(|p| present(p))
            .unwrap_or(path),
    )
}

fn present(path: &Path) -> bool {
    !matches!(path.symlink_metadata(), Err(err) if err.kind() == io::ErrorKind::NotFound)
}

fn file_url(raw: &str) -> io::Result<PathBuf> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "invalid local file URL");
    // URL parsing silently strips tabs, newlines and trailing spaces.
    if raw.ends_with(' ') || raw.chars().any(|c| c.is_ascii_control()) {
        return Err(invalid());
    }
    let url = url::Url::parse(raw).map_err(|_| invalid())?;
    if url.host().is_some() {
        return Err(invalid());
    }
    // A URL segment must not turn into several filesystem components.
    for (i, _) in url.path().match_indices('%') {
        let hex = url.path().get(i + 1..i + 3).ok_or_else(invalid)?;
        if !hex.bytes().all(|b| b.is_ascii_hexdigit())
            || hex == "00"
            || hex.eq_ignore_ascii_case("2f")
            || cfg!(windows) && hex.eq_ignore_ascii_case("5c")
        {
            return Err(invalid());
        }
    }
    url.to_file_path().map_err(|_| invalid())
}

fn spaces(raw: &str) -> String {
    raw.replace(
        [
            '\u{a0}', '\u{2000}', '\u{2001}', '\u{2002}', '\u{2003}', '\u{2004}', '\u{2005}',
            '\u{2006}', '\u{2007}', '\u{2008}', '\u{2009}', '\u{200a}', '\u{202f}', '\u{205f}',
            '\u{3000}',
        ],
        " ",
    )
}

fn join(root: &Path, cwd: &Path, raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix('~')
        && (rest.is_empty() || rest.starts_with('/'))
        && let Some(home) = env::var_os("HOME").filter(|home| !home.is_empty())
    {
        return PathBuf::from(home).join(rest.trim_start_matches('/'));
    }
    cwd.join(root).join(raw)
}
