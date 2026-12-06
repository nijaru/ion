use std::{fs, path::Path};

pub(super) fn workspace_files(cwd: &Path) -> Vec<String> {
    const FILES: usize = 2_000;
    const ENTRIES: usize = 16_000;
    const DEPTH: usize = 32;
    const SKIP: &[&str] = &[
        ".git",
        "target",
        "node_modules",
        ".venv",
        "__pycache__",
        "dist",
        "build",
    ];

    let mut files = Vec::new();
    let Ok(root) = fs::read_dir(cwd) else {
        return files;
    };
    let mut dirs = vec![(String::new(), root)];
    for _ in 0..ENTRIES {
        let depth = dirs.len();
        let Some((prefix, entries)) = dirs.last_mut() else {
            break;
        };
        let Some(entry) = entries.next() else {
            dirs.pop();
            continue;
        };
        let Ok(entry) = entry else { continue };
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if SKIP.contains(&name.as_str()) || name.chars().any(char::is_control) {
            continue;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = format!("{prefix}{name}");
        if kind.is_file() {
            files.push(path);
            if files.len() == FILES {
                break;
            }
        } else if kind.is_dir()
            && depth < DEPTH
            && let Ok(dir) = fs::read_dir(entry.path())
        {
            dirs.push((format!("{path}/"), dir));
        }
    }
    files.sort_unstable();
    files
}
