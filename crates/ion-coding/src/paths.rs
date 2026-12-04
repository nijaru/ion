use std::{
    env, io,
    path::{Path, PathBuf},
    sync::LazyLock,
};

use regex::Regex;
use unicode_normalization::UnicodeNormalization;

pub fn resolve(root: &Path, ctx_cwd: &Path, raw: &str) -> PathBuf {
    join(root, ctx_cwd, &normalize(raw))
}

pub fn resolve_read(root: &Path, ctx_cwd: &Path, raw: &str) -> PathBuf {
    let raw = strip_prefixes(raw);
    let normalized = spaces(raw);
    let path = join(root, ctx_cwd, &normalized);
    if present(&path) {
        return path;
    }
    static SCREENSHOT: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r" (?i:(AM|PM))\.").ok());
    let screenshot = SCREENSHOT
        .as_ref()
        .map(|re| re.replace_all(&normalized, "\u{202f}${1}."));
    let nfd: String = normalized.nfd().collect();
    let curly = normalized.replace('\'', "\u{2019}");
    let both = nfd.replace('\'', "\u{2019}");
    [
        Some(raw),
        screenshot.as_deref(),
        Some(&nfd),
        Some(&curly),
        Some(&both),
    ]
    .into_iter()
    .flatten()
    .filter(|s| *s != normalized)
    .map(|s| join(root, ctx_cwd, s))
    .find(|p| present(p))
    .unwrap_or(path)
}

fn present(path: &Path) -> bool {
    !matches!(path.metadata(), Err(err) if err.kind() == io::ErrorKind::NotFound)
}

fn normalize(raw: &str) -> String {
    spaces(strip_prefixes(raw))
}

fn strip_prefixes(raw: &str) -> &str {
    let raw = raw.strip_prefix('@').unwrap_or(raw);
    let Some(path) = raw.strip_prefix("file://") else {
        return raw;
    };
    #[cfg(windows)]
    if matches!(path.as_bytes(), [b'/', drive, b':', ..] if drive.is_ascii_alphabetic()) {
        return &path[1..];
    }
    path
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
