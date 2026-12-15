use std::{
    env, io,
    path::{Path, PathBuf},
    sync::LazyLock,
};

use regex::Regex;
use unicode_normalization::UnicodeNormalization;

pub fn resolve(root: &Path, cwd: &Path, raw: &str) -> io::Result<PathBuf> {
    if raw.starts_with("file://") {
        file_url(raw)
    } else {
        Ok(join(&cwd.join(root), raw))
    }
}

pub fn resolve_read(root: &Path, cwd: &Path, raw: &str) -> io::Result<PathBuf> {
    Ok(deferred(root, cwd, raw)?())
}

// Edit probes the same spellings as read on the worker that canonicalizes the queue key.
pub(super) fn deferred(
    root: &Path,
    cwd: &Path,
    raw: &str,
) -> io::Result<impl FnOnce() -> PathBuf + use<>> {
    let literal = resolve(root, cwd, raw)?;
    // Vary only the supplied name, never Unicode in the workspace or home directory.
    let spelling = if raw.starts_with("file://") {
        literal.to_str().map(str::to_owned)
    } else {
        Some(raw.to_owned())
    };
    let base = cwd.join(root);
    Ok(move || {
        let Some(name) = spelling else { return literal };
        if name.is_ascii() && !name.contains([' ', '\'']) || present(&literal) {
            return literal;
        }
        if let Some(found) = variant(&base, &name) {
            return found;
        }
        let normalized = spaces(&name);
        if normalized != name {
            let path = join(&base, &normalized);
            if present(&path) {
                return path;
            }
            if let Some(found) = variant(&base, &normalized) {
                return found;
            }
        }
        literal
    })
}

fn variant(base: &Path, name: &str) -> Option<PathBuf> {
    static SCREENSHOT: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r" (?i:(AM|PM))\.").ok());
    let screenshot = SCREENSHOT
        .as_ref()
        .map(|re| re.replace_all(name, "\u{202f}${1}."));
    let nfd: String = name.nfd().collect();
    let curly = name.replace('\'', "\u{2019}");
    let both = nfd.replace('\'', "\u{2019}");
    [screenshot.as_deref(), Some(&nfd), Some(&curly), Some(&both)]
        .into_iter()
        .flatten()
        .filter(|s| *s != name)
        .map(|s| join(base, s))
        .find(|p| present(p))
}

fn present(path: &Path) -> bool {
    !matches!(path.symlink_metadata(), Err(err) if err.kind() == io::ErrorKind::NotFound)
}

fn file_url(raw: &str) -> io::Result<PathBuf> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid local file URL; use a plain path or percent-encode special characters",
        )
    };
    // URL-to-path conversion can silently drop or reinterpret filename characters.
    if raw.ends_with(' ')
        || raw.contains(['?', '#', '\\'])
        || raw.chars().any(|c| c.is_ascii_control())
    {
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

fn join(base: &Path, raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix('~')
        && (rest.is_empty() || rest.starts_with('/'))
        && let Some(home) = env::var_os("HOME").filter(|home| !home.is_empty())
    {
        return PathBuf::from(home).join(rest.trim_start_matches('/'));
    }
    base.join(raw)
}
