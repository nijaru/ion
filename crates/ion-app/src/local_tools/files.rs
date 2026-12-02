//! Native file validation, reads and coordinated exact replacements.
use std::{
    fs,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

use ion_ai::{ImageMime, MAX_SOURCE_BYTES, normalize_image};
use ion_core::ToolOutput;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use super::{error, present_input, success, text_read};

pub(super) const MAX_FILE_BYTES: usize = 8 * 1024 * 1024;

pub(super) fn path(cwd: &Path, raw: &str) -> Result<PathBuf, String> {
    if raw.is_empty() || raw.contains('\0') {
        return Err("invalid path".into());
    }
    Ok(cwd.join(raw))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadInput {
    path: String,
    #[serde(default, deserialize_with = "present_input")]
    offset: Option<u64>,
    #[serde(default, deserialize_with = "present_input")]
    limit: Option<usize>,
    #[serde(default, deserialize_with = "present_input")]
    byte_offset: Option<u64>,
    #[serde(default, deserialize_with = "present_input")]
    byte_limit: Option<usize>,
}

impl ReadInput {
    fn range(&self) -> Result<text_read::Range, String> {
        if self.byte_offset.is_some() || self.byte_limit.is_some() {
            if self.offset.is_some() || self.limit.is_some() {
                return Err("read byte ranges cannot be combined with line offset or limit".into());
            }
            let limit = self.byte_limit.unwrap_or(text_read::MAX_BYTES);
            if !(4..=text_read::MAX_BYTES).contains(&limit) {
                return Err("read byte_limit must be between 4 and 65536 bytes".into());
            }
            Ok(text_read::Range::Bytes {
                offset: self.byte_offset.unwrap_or(0),
                limit,
            })
        } else {
            let offset = self.offset.unwrap_or(1);
            let limit = self.limit.unwrap_or(text_read::MAX_LINES);
            if offset == 0 {
                return Err("read offset must be a one-based line number".into());
            }
            if !(1..=text_read::MAX_LINES).contains(&limit) {
                return Err("read limit must be between 1 and 2000 lines".into());
            }
            Ok(text_read::Range::Lines { offset, limit })
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditInput {
    path: String,
    edits: Vec<TextEdit>,
    #[serde(default, deserialize_with = "present_input")]
    base_digest: Option<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TextEdit {
    old_text: String,
    new_text: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteInput {
    path: String,
    content: String,
    #[serde(default, deserialize_with = "present_input")]
    base_digest: Option<String>,
    #[serde(default)]
    unconditional: bool,
}

pub(super) fn read(cwd: &Path, args: &Value, stop: &CancellationToken) -> ToolOutput {
    let input: ReadInput = match serde_json::from_value(args.clone()) {
        Ok(value) => value,
        Err(e) => return error(format!("invalid read arguments: {e}")),
    };
    let range = match input.range() {
        Ok(range) => range,
        Err(message) => return error(message),
    };
    let path = match path(cwd, &input.path) {
        Ok(path) => path,
        Err(e) => return error(e),
    };
    let mut file = match crate::file_io::open_regular(&path) {
        Ok(file) => file,
        Err(e) => return error(format!("read {}: {e}", input.path)),
    };
    let size = match file.metadata() {
        Ok(meta) if meta.is_file() => meta.len(),
        Ok(_) => return error("read target is not a regular file"),
        Err(e) => return error(e.to_string()),
    };
    let mut header = [0u8; 16];
    let header_len = match file.read(&mut header) {
        Ok(len) => len,
        Err(e) => return error(format!("read {}: {e}", input.path)),
    };
    if ImageMime::detect(&header[..header_len]).is_some() {
        if input.offset.is_some()
            || input.limit.is_some()
            || input.byte_offset.is_some()
            || input.byte_limit.is_some()
        {
            return error("image read does not accept line or byte ranges");
        }
        if size > MAX_SOURCE_BYTES as u64 {
            return error("image exceeds 32 MiB source bound");
        }
        if let Err(e) = file.seek(SeekFrom::Start(0)) {
            return error(e.to_string());
        }
        let mut bytes = Vec::new();
        if let Err(e) = file
            .take(MAX_SOURCE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
        {
            return error(format!("read {}: {e}", input.path));
        }
        let image = match normalize_image(&bytes) {
            Ok(image) => image,
            Err(e) => return error(format!("read image {}: {e}", input.path)),
        };
        return ToolOutput {
            artifacts: Vec::new(),
            value: json!({"path":input.path,"content":format!("Read image file [{}]", image.content.mime_type().as_str()),"note":image.note}),
            images: vec![image.content],
            is_error: false,
        };
    }
    match text_read::read(file, size, &input.path, range, stop) {
        Ok(value) => success(value),
        Err(message) => error(message),
    }
}

fn check_instructions(
    cwd: &Path,
    path: &Path,
    expected: Option<&crate::project_instructions::ScopedInstructions>,
    stop: &CancellationToken,
) -> Option<ToolOutput> {
    let expected = expected?;
    match crate::project_instructions::load_scoped(
        cwd,
        path,
        crate::project_instructions::TargetKind::File,
        stop,
    ) {
        Ok(current) if current.observation != expected.observation => {
            let mut output = error(
                "Scoped project instructions changed while acquiring the mutation lock. The target file was not changed; parent directories may already have been created. Review the new instruction context before reconsidering the change.",
            );
            output.value["project_instructions"] = current.observation;
            Some(output)
        }
        Ok(_) => None,
        Err(failure) => Some(error(format!(
            "instruction revalidation failed before target mutation (parent directories may already exist): {failure:#}"
        ))),
    }
}

pub(super) fn edit(
    cwd: &Path,
    args: &Value,
    stop: &CancellationToken,
    instructions: Option<&crate::project_instructions::ScopedInstructions>,
) -> ToolOutput {
    let input: EditInput = match serde_json::from_value(args.clone()) {
        Ok(value) => value,
        Err(e) => return error(format!("invalid edit arguments: {e}")),
    };
    if input.edits.is_empty() {
        return error("edits must contain at least one replacement");
    }
    let path = match path(cwd, &input.path) {
        Ok(path) => path,
        Err(e) => return error(e),
    };
    let path = instructions.map_or(path.as_path(), |scope| scope.target.as_path());
    let mutation = match crate::file_io::FileMutation::open(path, false, stop) {
        Ok(mutation) => mutation,
        Err(e) => return error(format!("edit {}: {e}", input.path)),
    };
    if let Some(output) = check_instructions(cwd, mutation.path(), instructions, stop) {
        return output;
    }
    let bytes = match crate::file_io::read_bounded(mutation.path(), MAX_FILE_BYTES) {
        Ok(bytes) => bytes,
        Err(e) => return error(format!("edit {}: {e}", input.path)),
    };
    if let Err(e) = mutation.ensure_writable() {
        return error(format!("edit {}: {e}", input.path));
    }
    let actual = hex_digest(&bytes);
    if input.base_digest.is_some_and(|expected| expected != actual) {
        return error("base_digest does not match current file; read again before changing it");
    }
    let text = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(_) => return error("edit target is not UTF-8"),
    };
    let replacement = match replace_text_preserving_format(&text, &input.edits) {
        Ok(replacement) => replacement,
        Err(message) => return error(message),
    };
    if replacement.len() > MAX_FILE_BYTES {
        return error("edited file exceeds 8 MiB");
    }
    let permissions = match fs::metadata(mutation.path()) {
        Ok(meta) => meta.permissions(),
        Err(e) => return error(e.to_string()),
    };
    let diff = crate::edit_diff::capture(&input.path, &text, &replacement);
    match mutation.replace(replacement.as_bytes(), Some(permissions)) {
        Ok(()) => success(
            json!({"path": input.path, "replacements": input.edits.len(), "base_digest": actual, "new_digest": hex_digest(replacement.as_bytes()), "diff": diff}),
        ),
        Err(e) => error(format!("edit write failed: {e}")),
    }
}

pub(super) fn write(
    cwd: &Path,
    args: &Value,
    stop: &CancellationToken,
    instructions: Option<&crate::project_instructions::ScopedInstructions>,
) -> ToolOutput {
    let input: WriteInput = match serde_json::from_value(args.clone()) {
        Ok(value) => value,
        Err(e) => return error(format!("invalid write arguments: {e}")),
    };
    if input.content.len() > MAX_FILE_BYTES {
        return error("content exceeds 8 MiB");
    }
    if input.base_digest.is_some() && input.unconditional {
        return error(
            "write accepts base_digest or unconditional, not both; use base_digest for a read-based replacement",
        );
    }
    let path = match path(cwd, &input.path) {
        Ok(path) => path,
        Err(e) => return error(e),
    };
    let path = instructions.map_or(path.as_path(), |scope| scope.target.as_path());
    let mutation = match crate::file_io::FileMutation::open(path, input.base_digest.is_none(), stop)
    {
        Ok(mutation) => mutation,
        Err(e) => return error(format!("write {}: {e}", input.path)),
    };
    if let Some(output) = check_instructions(cwd, mutation.path(), instructions, stop) {
        return output;
    }
    let previous = match fs::metadata(mutation.path()) {
        Ok(meta) if meta.is_file() => Some(meta.permissions()),
        Ok(_) => return error("write target is not a regular file"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return error(e.to_string()),
    };
    let created = previous.is_none();
    if !created && input.base_digest.is_none() && !input.unconditional {
        return error(
            "write replacement requires base_digest from read; read the file and retry with that digest",
        );
    }
    let mut previous_bytes = None;
    let mut diff_omitted = None;
    if !created {
        match crate::file_io::read_bounded(mutation.path(), MAX_FILE_BYTES) {
            Ok(bytes) => {
                if let Some(expected) = &input.base_digest
                    && expected != &hex_digest(&bytes)
                {
                    return error(
                        "base_digest does not match current file; read again before changing it",
                    );
                }
                previous_bytes = Some(bytes);
            }
            Err(e) if input.base_digest.is_some() => {
                return error(format!("read guarded write target: {e}"));
            }
            Err(e) => {
                diff_omitted = Some(format!("existing content could not be captured: {e}"));
            }
        }
    } else if input.base_digest.is_some() {
        return error("guarded write requires an existing file");
    }
    if previous.is_some()
        && let Err(e) = mutation.ensure_writable()
    {
        return error(format!("write {}: {e}", input.path));
    }
    let diff = if created {
        Some(crate::edit_diff::capture(&input.path, "", &input.content))
    } else {
        match previous_bytes {
            Some(bytes) => match String::from_utf8(bytes) {
                Ok(text) => Some(crate::edit_diff::capture(
                    &input.path,
                    &text,
                    &input.content,
                )),
                Err(_) => {
                    diff_omitted = Some("existing file is not UTF-8".into());
                    None
                }
            },
            None => None,
        }
    };
    let publication = if created {
        mutation.create(input.content.as_bytes())
    } else {
        mutation.replace(input.content.as_bytes(), previous)
    };
    match publication {
        Ok(()) => {
            let mut value = json!({"path": input.path, "created": created, "bytes": input.content.len(), "new_digest": hex_digest(input.content.as_bytes())});
            if let Some(diff) = diff {
                value["diff"] = serde_json::to_value(diff).expect("write diff is serializable");
            }
            if let Some(reason) = diff_omitted {
                value["diff_omitted"] = Value::String(reason);
            }
            success(value)
        }
        Err(e) if created && e.kind() == std::io::ErrorKind::AlreadyExists => error(
            "write target appeared before publication; Ion did not replace it. Read the file before attempting a replacement",
        ),
        Err(e) => error(format!("write failed: {e}")),
    }
}

pub(super) fn hex_digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn normalize_newlines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

fn advance_raw_offset(bytes: &[u8], raw: &mut usize, normalized: &mut usize, target: usize) {
    while *normalized < target {
        if bytes[*raw] == b'\r' && bytes.get(*raw + 1) == Some(&b'\n') {
            *raw += 2;
        } else {
            *raw += 1;
        }
        *normalized += 1;
    }
}

fn line_ending_at(source: &str, offset: usize) -> &'static str {
    // Use the target line's ending, or the preceding line's if it ends at
    // EOF. Only treat lone CR as the insertion style in files without LF.
    match source[offset..]
        .find('\n')
        .map(|index| offset + index)
        .or_else(|| source[..offset].rfind('\n'))
    {
        Some(index) if index > 0 && source.as_bytes()[index - 1] == b'\r' => "\r\n",
        None if source.contains('\r') => "\r",
        _ => "\n",
    }
}

fn append_edit_part(result: &mut String, part: &str) {
    // A lone CR and an LF from separate parts represent two line breaks.
    // Complete the CR as CRLF before appending the second break.
    if result.ends_with('\r') && part.starts_with('\n') {
        result.push('\n');
    }
    result.push_str(part);
}

fn ambiguous_edit(source: &str, old: &str, index: usize, first: usize, second: usize) -> String {
    const PREVIEW: usize = 4;
    let mut positions = [0; PREVIEW];
    positions[..2].copy_from_slice(&[first, second]);
    let mut count = 2;
    let mut last = second;
    let more = loop {
        // Advance by one character so overlapping matches count as well.
        let from = last + old.chars().next().expect("nonempty match").len_utf8();
        let Some(relative) = source[from..].find(old) else {
            break false;
        };
        if count == PREVIEW {
            break true;
        }
        last = from + relative;
        positions[count] = last;
        count += 1;
    };
    let mut line = 1;
    let mut previous = 0;
    let lines = positions[..count]
        .iter()
        .map(|&start| {
            line += source.as_bytes()[previous..start]
                .iter()
                .filter(|&&b| b == b'\n')
                .count();
            previous = start;
            line.to_string()
        })
        .collect::<Vec<_>>()
        .join(", ");
    let occurrences = if more {
        format!("at least {}", PREVIEW + 1)
    } else {
        count.to_string()
    };
    let preview = if more {
        "first start lines"
    } else {
        "start lines"
    };
    format!(
        "edits[{index}].oldText is ambiguous: found {occurrences} matches ({preview}: {lines}); include more surrounding text"
    )
}

// Like Pi and Codex, try a less strict match only after an exact miss.
// Use whole lines, as Codex does, so trimming cannot widen a substring edit.
fn trailing_whitespace_view(text: &str) -> String {
    let mut view = String::with_capacity(text.len() + 2);
    view.push('\n');
    for line in text.split_terminator('\n') {
        view.push_str(line.trim_end_matches([' ', '\t']));
        view.push('\n');
    }
    view
}

fn trailing_whitespace_match(
    source: &str,
    view: &str,
    old: &str,
) -> Result<Option<std::ops::Range<usize>>, ()> {
    if old.trim().is_empty() {
        return Ok(None);
    }
    let needle = trailing_whitespace_view(old);
    let has_final_newline = old.ends_with('\n');
    let next = |from| view[from..].find(&needle).map(|relative| from + relative);
    // Start one byte later to detect overlapping candidates as well. Both
    // needle boundaries are newlines; only the terminal sentinel can be fake.
    let mut candidates = std::iter::successors(next(0), |start| next(start + 1)).filter(|start| {
        !has_final_newline || source.ends_with('\n') || start + needle.len() != view.len()
    });
    let Some(start) = candidates.next() else {
        return Ok(None);
    };
    if candidates.next().is_some() {
        return Err(());
    }

    let first_line = view[..start].bytes().filter(|&byte| byte == b'\n').count();
    let lines = old.split_terminator('\n').count();
    // Translate back into the original LF view. Only the chosen span is
    // replaced; whitespace outside it is never normalized on disk.
    let mut offsets = std::iter::once(0)
        .chain(source.match_indices('\n').map(|(index, _)| index + 1))
        .chain(std::iter::once(source.len()))
        .skip(first_line);
    let start = offsets.next().expect("matched start line");
    let mut end = offsets.nth(lines - 1).expect("matched end line");
    if !has_final_newline && source[..end].ends_with('\n') {
        end -= 1;
    }
    Ok(Some(start..end))
}

fn replace_text_preserving_format(source: &str, edits: &[TextEdit]) -> Result<String, String> {
    struct Matched<'a> {
        start: usize,
        end: usize,
        replacement: &'a str,
        index: usize,
    }
    let normalized = normalize_newlines(source);
    let mut whitespace_view = None;
    let mut whitespace_view_without_bom = None;
    let mut matched = Vec::with_capacity(edits.len());
    for (index, edit) in edits.iter().enumerate() {
        let old = normalize_newlines(&edit.old_text);
        if old.is_empty() {
            return Err(format!("edits[{index}].oldText must not be empty"));
        }
        let span = if let Some(start) = normalized.find(&old) {
            // Advance one character so overlapping occurrences are ambiguous too.
            let next = start + old.chars().next().expect("nonempty match").len_utf8();
            if let Some(relative) = normalized[next..].find(&old) {
                return Err(ambiguous_edit(
                    &normalized,
                    &old,
                    index,
                    start,
                    next + relative,
                ));
            }
            start..start + old.len()
        } else {
            // Like Pi, don't require an invisible file marker in an edit to
            // the first line. A read-back needle can still name it explicitly.
            // The projection strips no newlines, so line spans map back to
            // the original snapshot and the splice preserves its marker.
            let view = if !old.starts_with('\u{feff}')
                && let Some(content) = normalized.strip_prefix('\u{feff}')
            {
                whitespace_view_without_bom.get_or_insert_with(|| trailing_whitespace_view(content))
            } else {
                whitespace_view.get_or_insert_with(|| trailing_whitespace_view(&normalized))
            };
            match trailing_whitespace_match(&normalized, view, &old) {
                Ok(Some(span)) => span,
                Ok(None) => {
                    return Err(format!(
                        "edits[{index}].oldText was not found; reread the target and copy the current text, including indentation and trailing spaces"
                    ));
                }
                Err(()) => {
                    return Err(format!(
                        "edits[{index}].oldText is ambiguous after ignoring trailing whitespace; include more surrounding text"
                    ));
                }
            }
        };
        matched.push(Matched {
            start: span.start,
            end: span.end,
            replacement: &edit.new_text,
            index,
        });
    }
    matched.sort_unstable_by_key(|item| item.start);
    for pair in matched.windows(2) {
        if pair[0].end > pair[1].start {
            return Err(format!(
                "edits[{}] and edits[{}] overlap; merge them into one replacement",
                pair[0].index, pair[1].index
            ));
        }
    }
    let mut result = String::with_capacity(source.len());
    let mut raw = 0;
    let mut normalized_offset = 0;
    let mut copied_through = 0;
    for item in matched {
        advance_raw_offset(
            source.as_bytes(),
            &mut raw,
            &mut normalized_offset,
            item.start,
        );
        let raw_start = raw;
        advance_raw_offset(
            source.as_bytes(),
            &mut raw,
            &mut normalized_offset,
            item.end,
        );
        let raw_end = raw;
        append_edit_part(&mut result, &source[copied_through..raw_start]);
        let style = line_ending_at(source, raw_start);
        // A read-back match can consume the format marker. Preserve it even
        // when the replacement omits it, without stripping literal interior BOMs.
        if raw_start == 0
            && source.starts_with('\u{feff}')
            && !item.replacement.starts_with('\u{feff}')
        {
            result.push('\u{feff}');
        }
        append_edit_part(
            &mut result,
            &normalize_newlines(item.replacement).replace('\n', style),
        );
        copied_through = raw_end;
    }
    append_edit_part(&mut result, &source[copied_through..]);
    if result == source {
        return Err("edit made no changes".into());
    }
    Ok(result)
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::LocalTools;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn scoped_mutations_revalidate_rules_and_keep_the_prepared_physical_target() {
        use crate::project_instructions::{TargetKind, load_scoped};
        use std::os::unix::fs::symlink;
        let root =
            std::env::temp_dir().join(format!("ion-scoped-mutation-{}", uuid::Uuid::now_v7()));
        fs::create_dir_all(root.join("sub")).unwrap();
        let root = root.canonicalize().unwrap();
        let target = root.join("sub/file");
        let rules = root.join("sub/AGENTS.md");
        fs::write(&target, "original").unwrap();
        fs::write(&rules, "INITIAL_RULE").unwrap();
        let stop = CancellationToken::new();
        let prepared = load_scoped(&root, &target, TargetKind::File, &stop).unwrap();
        fs::write(&rules, "CHANGED_RULE").unwrap();
        let output = write(
            &root,
            &json!({"path":"sub/file","content":"lost","base_digest":hex_digest(b"original")}),
            &stop,
            Some(&prepared),
        );
        assert!(output.is_error);
        assert!(
            output.value["project_instructions"]["text"]
                .as_str()
                .unwrap()
                .contains("CHANGED_RULE")
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), "original");

        fs::create_dir(root.join("elsewhere")).unwrap();
        fs::write(root.join("elsewhere/file"), "untouched").unwrap();
        let alias = root.join("sub/alias");
        symlink(&target, &alias).unwrap();
        let prepared = load_scoped(&root, &alias, TargetKind::File, &stop).unwrap();
        fs::remove_file(&alias).unwrap();
        symlink(root.join("elsewhere/file"), &alias).unwrap();
        let output = write(
            &root,
            &json!({"path":"sub/alias","content":"captured","base_digest":hex_digest(b"original")}),
            &stop,
            Some(&prepared),
        );
        assert!(!output.is_error, "{}", output.value);
        assert_eq!(fs::read_to_string(&target).unwrap(), "captured");
        assert_eq!(
            fs::read_to_string(root.join("elsewhere/file")).unwrap(),
            "untouched"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn guarded_write_checks_whole_file_without_creating_missing_targets() {
        let root = std::env::temp_dir().join(format!("ion-write-guard-{}", uuid::Uuid::now_v7()));
        fs::create_dir(&root).unwrap();
        let tools = LocalTools::new(&root).unwrap();
        let stop = CancellationToken::new();
        let source = "αβ🦀\n".repeat(4000);
        fs::write(root.join("file"), &source).unwrap();
        let read = read(
            &tools.cwd,
            &json!({"path":"file","limit":1}),
            &CancellationToken::new(),
        );
        assert_eq!(read.value["has_more"], true);
        assert_eq!(read.value["base_digest"], hex_digest(source.as_bytes()));
        let written = write(
            &tools.cwd,
            &json!({"path":"file","content":"first","base_digest":read.value["base_digest"]}),
            &stop,
            None,
        );
        assert!(!written.is_error, "{}", written.value);
        assert_eq!(written.value["created"], false);
        assert_eq!(written.value["new_digest"], hex_digest(b"first"));
        let stale = write(
            &tools.cwd,
            &json!({"path":"file","content":"lost","base_digest":read.value["base_digest"]}),
            &stop,
            None,
        );
        assert!(stale.is_error);
        assert_eq!(
            stale.value["error"],
            "base_digest does not match current file; read again before changing it"
        );
        assert_eq!(fs::read(root.join("file")).unwrap(), b"first");
        for guard in [Value::Null, json!(42), json!(hex_digest(b""))] {
            let rejected = write(
                &tools.cwd,
                &json!({"path":"missing/parents/file","content":"lost","base_digest":guard}),
                &stop,
                None,
            );
            assert!(rejected.is_error, "{}", rejected.value);
            assert!(!root.join("missing").exists());
        }
        let missing = write(
            &tools.cwd,
            &json!({"path":"absent","content":"lost","base_digest":hex_digest(b"")}),
            &stop,
            None,
        );
        assert!(missing.is_error && !root.join("absent").exists());
        let oversized = vec![b'x'; MAX_FILE_BYTES + 1];
        fs::write(root.join("large"), &oversized).unwrap();
        assert!(
            write(
                &tools.cwd,
                &json!({"path":"large","content":"lost","base_digest":hex_digest(&oversized)}),
                &stop,
                None,
            )
            .is_error
        );
        assert_eq!(fs::read(root.join("large")).unwrap(), oversized);
        let unguarded = write(
            &tools.cwd,
            &json!({"path":"large","content":"second"}),
            &stop,
            None,
        );
        assert!(unguarded.is_error);
        assert!(
            unguarded.value["error"]
                .as_str()
                .unwrap()
                .contains("requires base_digest")
        );
        assert_eq!(fs::read(root.join("large")).unwrap(), oversized);
        let unconditional = write(
            &tools.cwd,
            &json!({"path":"large","content":"second","unconditional":true}),
            &stop,
            None,
        );
        assert!(!unconditional.is_error, "{}", unconditional.value);
        assert_eq!(unconditional.value["new_digest"], hex_digest(b"second"));
        let conflicting = write(
            &tools.cwd,
            &json!({"path":"large","content":"third","base_digest":hex_digest(b"second"),"unconditional":true}),
            &stop,
            None,
        );
        assert!(conflicting.is_error);
        assert_eq!(fs::read(root.join("large")).unwrap(), b"second");
        let created = write(
            &tools.cwd,
            &json!({"path":"new/parents/file","content":"created"}),
            &stop,
            None,
        );
        assert!(!created.is_error && created.value["created"] == true);
        assert_eq!(created.value["new_digest"], hex_digest(b"created"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn write_records_bounded_diff_for_replacements_and_creations() {
        let root = std::env::temp_dir().join(format!("ion-write-diff-{}", uuid::Uuid::now_v7()));
        fs::create_dir(&root).unwrap();
        let tools = LocalTools::new(&root).unwrap();
        let stop = CancellationToken::new();
        fs::write(root.join("file"), "old\n").unwrap();
        let rejected = write(
            &tools.cwd,
            &json!({"path":"file","content":"lost\n"}),
            &stop,
            None,
        );
        assert!(rejected.is_error);
        assert_eq!(fs::read(root.join("file")).unwrap(), b"old\n");
        let replaced = write(
            &tools.cwd,
            &json!({"path":"file","content":"new\n","base_digest":hex_digest(b"old\n")}),
            &stop,
            None,
        );
        assert!(!replaced.is_error, "{}", replaced.value);
        let diff = replaced.value["diff"]["text"].as_str().unwrap();
        assert!(diff.contains("-old") && diff.contains("+new"), "{diff}");
        assert!(replaced.value.get("diff_omitted").is_none());
        assert_eq!(replaced.value["diff"]["truncated"], false);

        let created = write(
            &tools.cwd,
            &json!({"path":"created","content":"created\n"}),
            &stop,
            None,
        );
        assert!(!created.is_error, "{}", created.value);
        let diff = created.value["diff"]["text"].as_str().unwrap();
        assert!(diff.contains("+created"), "{diff}");
        assert_eq!(created.value["created"], true);

        fs::write(root.join("binary"), [0xff, 0xfe]).unwrap();
        let binary = write(
            &tools.cwd,
            &json!({"path":"binary","content":"text\n","base_digest":hex_digest(&[0xff,0xfe])}),
            &stop,
            None,
        );
        assert!(!binary.is_error, "{}", binary.value);
        assert!(binary.value.get("diff").is_none());
        assert_eq!(binary.value["diff_omitted"], "existing file is not UTF-8");

        let oversized = vec![b'x'; MAX_FILE_BYTES + 1];
        fs::write(root.join("large"), &oversized).unwrap();
        let large = write(
            &tools.cwd,
            &json!({"path":"large","content":"replacement","unconditional":true}),
            &stop,
            None,
        );
        assert!(!large.is_error, "{}", large.value);
        assert!(large.value.get("diff").is_none());
        assert!(
            large.value["diff_omitted"]
                .as_str()
                .unwrap()
                .contains("could not be captured"),
            "{}",
            large.value
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn guarded_mutations_preserve_symlinks_and_unix_permissions() {
        for mode in [0o751, 0o640] {
            let root =
                std::env::temp_dir().join(format!("ion-file-modes-{}", uuid::Uuid::now_v7()));
            fs::create_dir(&root).unwrap();
            let target = root.join("target.txt");
            let alias = root.join("link.txt");
            fs::write(&target, "old").unwrap();
            fs::set_permissions(&target, fs::Permissions::from_mode(mode)).unwrap();
            std::os::unix::fs::symlink("target.txt", &alias).unwrap();
            let tools = LocalTools::new(&root).unwrap();
            let stop = CancellationToken::new();
            let written = write(
                &tools.cwd,
                &json!({"path":"link.txt","content":"new","base_digest":hex_digest(b"old")}),
                &stop,
                None,
            );
            assert!(!written.is_error, "{}", written.value);
            assert_eq!(fs::read_to_string(&target).unwrap(), "new");
            assert_eq!(
                fs::metadata(&target).unwrap().permissions().mode() & 0o777,
                mode
            );
            assert!(
                fs::symlink_metadata(&alias)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );

            let edited = edit(
                &tools.cwd,
                &json!({"path":"link.txt","edits":[{"oldText":"new","newText":"edited"}],"base_digest":written.value["new_digest"]}),
                &stop,
                None,
            );
            assert!(!edited.is_error, "{}", edited.value);
            assert_eq!(fs::read_to_string(&target).unwrap(), "edited");
            assert_eq!(
                fs::metadata(&target).unwrap().permissions().mode() & 0o777,
                mode
            );
            assert!(
                fs::symlink_metadata(&alias)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );

            let stale = write(
                &tools.cwd,
                &json!({"path":"link.txt","content":"lost","base_digest":written.value["new_digest"]}),
                &stop,
                None,
            );
            assert!(stale.is_error, "{}", stale.value);
            assert_eq!(
                stale.value["error"],
                "base_digest does not match current file; read again before changing it"
            );
            assert_eq!(fs::read_to_string(&target).unwrap(), "edited");
            assert_eq!(
                fs::metadata(&target).unwrap().permissions().mode() & 0o777,
                mode
            );
            assert!(
                fs::symlink_metadata(&alias)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn edit_and_write_do_not_replace_read_only_files() {
        let root = std::env::temp_dir().join(format!("ion-readonly-{}", uuid::Uuid::now_v7()));
        fs::create_dir(&root).unwrap();
        let path = root.join("file.txt");
        fs::write(&path, "old").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
        let tools = LocalTools::new(&root).unwrap();
        let edit = edit(
            &tools.cwd,
            &json!({"path":"file.txt","edits":[{"oldText":"old","newText":"new"}],"base_digest":hex_digest(b"old")}),
            &CancellationToken::new(),
            None,
        );
        assert!(edit.is_error, "{}", edit.value);
        let write = write(
            &tools.cwd,
            &json!({"path":"file.txt","content":"new","base_digest":hex_digest(b"old")}),
            &CancellationToken::new(),
            None,
        );
        assert!(write.is_error, "{}", write.value);
        assert_eq!(fs::read_to_string(&path).unwrap(), "old");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn edit_matches_lf_text_in_crlf_file_and_preserves_bom() {
        let root = std::env::temp_dir().join(format!("ion-edit-crlf-{}", uuid::Uuid::now_v7()));
        fs::create_dir(&root).unwrap();
        let path = root.join("file.txt");
        let original = "\u{feff}one\r\ntwo\r\nthree\r\n";
        fs::write(&path, original).unwrap();
        let tools = LocalTools::new(&root).unwrap();
        let output = edit(
            &tools.cwd,
            &json!({
                "path":"file.txt",
                "edits":[{"oldText":"two\nthree","newText":"TWO\nthree"}],
                "base_digest": hex_digest(original.as_bytes()),
            }),
            &CancellationToken::new(),
            None,
        );
        assert!(!output.is_error, "{}", output.value);
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            "\u{feff}one\r\nTWO\r\nthree\r\n"
        );
        let patch = output.value["diff"]["text"].as_str().unwrap();
        assert!(patch.contains("-two\r\n+TWO\r\n"), "{patch:?}");
        assert_eq!(output.value["diff"]["truncated"], false);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn read_back_bom_prefix_can_guard_edit_without_losing_or_duplicating_it() {
        let root = std::env::temp_dir().join(format!("ion-edit-bom-{}", uuid::Uuid::now_v7()));
        fs::create_dir(&root).unwrap();
        let path = root.join("file.txt");
        let stop = CancellationToken::new();
        for (source, replacement, expected) in [
            (
                "\u{feff}const n = 1;\n",
                "\u{feff}const n = 2;\n",
                "\u{feff}const n = 2;\n",
            ),
            (
                "\u{feff}α = 1;\r\nunchanged\n",
                "\u{feff}α = 2;\n",
                "\u{feff}α = 2;\r\nunchanged\n",
            ),
            (
                "\u{feff}const n = 1;\n",
                "const n = 2;\n",
                "\u{feff}const n = 2;\n",
            ),
            ("\u{feff}", "\u{feff}new\n", "\u{feff}new\n"),
        ] {
            fs::write(&path, source).unwrap();
            let observed = read(&root, &json!({"path":"file.txt","limit":1}), &stop);
            assert!(!observed.is_error, "{}", observed.value);
            let output = edit(
                &root,
                &json!({
                    "path":"file.txt",
                    "base_digest":observed.value["base_digest"],
                    "edits":[{"oldText":observed.value["content"],"newText":replacement}],
                }),
                &stop,
                None,
            );
            assert!(!output.is_error, "{source:?}: {}", output.value);
            assert_eq!(fs::read_to_string(&path).unwrap(), expected);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn edit_matches_interior_bom_literally_and_keeps_original_ambiguity() {
        let source = "\u{feff}header\ninside:\u{feff}text\n";
        let output = replace_text_preserving_format(
            source,
            &[TextEdit {
                old_text: "\u{feff}text".into(),
                new_text: "changed".into(),
            }],
        )
        .unwrap();
        assert_eq!(output, "\u{feff}header\ninside:changed\n");
        assert!(
            replace_text_preserving_format(
                "\u{feff}text\ninside:\u{feff}text\n",
                &[TextEdit {
                    old_text: "\u{feff}text".into(),
                    new_text: "changed".into(),
                }],
            )
            .is_err()
        );
    }

    #[test]
    fn read_uses_image_signatures_not_filename_suffixes() {
        let root = std::env::temp_dir().join(format!("ion-read-kind-{}", uuid::Uuid::now_v7()));
        fs::create_dir(&root).unwrap();
        let stop = CancellationToken::new();
        for (name, text) in [("sample.PNG", "first\nsecond\n"), ("empty.jpg", "")] {
            fs::write(root.join(name), text).unwrap();
            let result = read(&root, &json!({"path":name,"offset":1,"limit":1}), &stop);
            assert!(!result.is_error, "{}", result.value);
            assert_eq!(
                result.value["content"],
                text.split_inclusive('\n').next().unwrap_or("")
            );
            assert!(result.images.is_empty());
        }
        fs::write(root.join("truncated.txt"), b"\x89PNG\r\n\x1a\n").unwrap();
        let result = read(&root, &json!({"path":"truncated.txt","limit":1}), &stop);
        assert!(result.is_error);
        assert_eq!(
            result.value["error"],
            "image read does not accept line or byte ranges"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn read_digest_covers_the_whole_file_and_can_guard_edit() {
        let root = std::env::temp_dir().join(format!("ion-read-digest-{}", uuid::Uuid::now_v7()));
        fs::create_dir(&root).unwrap();
        let path = root.join("file.txt");
        fs::write(&path, "alpha\nbeta\ngamma\n").unwrap();
        let tools = LocalTools::new(&root).unwrap();
        let read = read(
            &tools.cwd,
            &json!({"path":"file.txt","offset":2,"limit":1}),
            &CancellationToken::new(),
        );
        assert_eq!(read.value["content"], "beta\n");
        assert!(!read.is_error, "{}", read.value);
        let digest = read.value["base_digest"].as_str().unwrap();
        assert_eq!(digest, hex_digest(&fs::read(&path).unwrap()));
        let bytes = super::read(
            &tools.cwd,
            &json!({"path":"file.txt","byte_offset":0,"byte_limit":4}),
            &CancellationToken::new(),
        );
        assert!(!bytes.is_error, "{}", bytes.value);
        assert_eq!(bytes.value["content"], "alph");
        assert_eq!(bytes.value["base_digest"], digest);
        let digest = bytes.value["base_digest"].as_str().unwrap();
        let edit = edit(
            &tools.cwd,
            &json!({
                "path":"file.txt",
                "edits":[{"oldText":"beta","newText":"BETA"}],
                "base_digest":digest,
            }),
            &CancellationToken::new(),
            None,
        );
        assert!(!edit.is_error, "{}", edit.value);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn edit_preserves_unmatched_mixed_line_endings_and_rejects_ambiguity() {
        let result = replace_text_preserving_format(
            "first\r\nsecond\nthird\r\n",
            &[TextEdit {
                old_text: "second\nthird".into(),
                new_text: "SECOND\nthird".into(),
            }],
        )
        .unwrap();
        assert_eq!(result, "first\r\nSECOND\nthird\r\n");
        assert!(
            replace_text_preserving_format(
                "same\r\nsame\n",
                &[TextEdit {
                    old_text: "same".into(),
                    new_text: "new".into()
                }]
            )
            .is_err()
        );
    }

    #[test]
    fn rejected_edit_explains_how_to_retry_without_writing() {
        let root =
            std::env::temp_dir().join(format!("ion-edit-ambiguous-{}", uuid::Uuid::now_v7()));
        fs::create_dir(&root).unwrap();
        let path = root.join("file.txt");
        let source = "header\r\nααα\r\nαα\r\nαα\r\nαα\r\nαα\r\n";
        fs::write(&path, source).unwrap();
        let run = |old_text| {
            edit(
                &root,
                &json!({"path":"file.txt", "edits":[{"oldText":old_text, "newText":"updated"}]}),
                &CancellationToken::new(),
                None,
            )
        };
        let rejected = run("αα");
        assert!(rejected.is_error);
        assert_eq!(
            rejected.value["error"],
            "edits[0].oldText is ambiguous: found at least 5 matches (first start lines: 2, 2, 3, 4); include more surrounding text"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), source);
        let missing = run(" header\nααα");
        assert!(missing.is_error);
        assert_eq!(
            missing.value["error"],
            "edits[0].oldText was not found; reread the target and copy the current text, including indentation and trailing spaces"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), source);
        let retried = run("header\nααα");
        assert!(!retried.is_error, "{}", retried.value);
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            source.replacen("header\r\nααα", "updated", 1)
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn edit_fallback_recovers_trailing_whitespace_and_preserves_other_bytes() {
        let edit = |old: &str, new: &str| TextEdit {
            old_text: old.into(),
            new_text: new.into(),
        };
        assert_eq!(
            replace_text_preserving_format(
                "header \t\r\n  first \t\r\n  second\r\nfooter \t\n",
                &[edit("  first\n  second", "  FIRST\n  SECOND")],
            )
            .unwrap(),
            "header \t\r\n  FIRST\r\n  SECOND\r\nfooter \t\n"
        );
        assert_eq!(
            replace_text_preserving_format("line\t\nline  ", &[edit("line  ", "updated")]).unwrap(),
            "line\t\nupdated"
        );
        assert_eq!(
            replace_text_preserving_format("header\nline", &[edit("line  ", "updated")]).unwrap(),
            "header\nupdated"
        );
    }

    #[test]
    fn edit_fallback_preserves_the_bom_on_a_first_line_replacement() {
        let edit = |old: &str| TextEdit {
            old_text: old.into(),
            new_text: "updated\n".into(),
        };
        let source = "\u{feff}first \t\r\nuntouched \t\n";
        for old in ["first\n", "\u{feff}first\n"] {
            assert_eq!(
                replace_text_preserving_format(source, &[edit(old)]).unwrap(),
                "\u{feff}updated\r\nuntouched \t\n"
            );
        }
        assert!(
            replace_text_preserving_format("\u{feff}first \t\r\nfirst\t\n", &[edit("first\n")])
                .unwrap_err()
                .contains("ambiguous")
        );
        for source in ["\u{feff}first \t", "other\n\u{feff}first \t\n"] {
            assert!(
                replace_text_preserving_format(source, &[edit("first\n")])
                    .unwrap_err()
                    .contains("not found")
            );
        }
    }

    #[test]
    fn edit_fallback_rejects_ambiguity_overlap_and_non_line_matches() {
        let edit = |old: &str| TextEdit {
            old_text: old.into(),
            new_text: "updated".into(),
        };
        for (source, edits, message) in [
            (
                "line\t\nline\t\nline\t\n",
                vec![edit("line\nline\n")],
                "ambiguous",
            ),
            (
                "line \t\n  second\n",
                vec![edit("line\n  second"), edit("second")],
                "overlap",
            ),
            ("  line\t\n", vec![edit("line \n")], "not found"),
            ("prefix line\t\n", vec![edit("line \n")], "not found"),
            ("line\t", vec![edit("line\n")], "not found"),
            ("\t\n", vec![edit(" \n")], "not found"),
        ] {
            let error = replace_text_preserving_format(source, &edits).unwrap_err();
            assert!(error.contains(message), "{error}");
        }
    }

    #[test]
    fn multiline_edit_uses_the_target_lines_ending() {
        for (source, expected) in [
            ("first\r\ntarget\nlast\r\n", "first\r\nnew\nline\nlast\r\n"),
            ("first\ntarget\r\nlast\n", "first\nnew\r\nline\r\nlast\n"),
            ("first\r\nsecond\ntarget", "first\r\nsecond\nnew\nline"),
            ("first\rtarget\rlast", "first\rnew\rline\rlast"),
        ] {
            let actual = replace_text_preserving_format(
                source,
                &[TextEdit {
                    old_text: "target".into(),
                    new_text: "new\nline".into(),
                }],
            )
            .unwrap();
            assert_eq!(actual, expected, "source: {source:?}");
        }
    }

    #[test]
    fn edit_does_not_merge_line_breaks_at_replacement_boundaries() {
        let root = std::env::temp_dir().join(format!("ion-edit-seams-{}", uuid::Uuid::now_v7()));
        fs::create_dir(&root).unwrap();
        let path = root.join("file.txt");
        let source = "first\rremove\nlast";
        for (replacement, expected) in [("", "first\r\n\nlast"), ("\n", "first\r\n\n\nlast")] {
            fs::write(&path, source).unwrap();
            let output = edit(
                &root,
                &json!({"path":"file.txt", "edits":[{"oldText":"remove", "newText":replacement}],
                    "base_digest":hex_digest(source.as_bytes())}),
                &CancellationToken::new(),
                None,
            );
            assert!(!output.is_error, "{}", output.value);
            let actual = fs::read_to_string(&path).unwrap();
            assert_eq!(
                normalize_newlines(&actual),
                format!("first\n{replacement}\nlast")
            );
            assert_eq!(actual, expected);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn multi_edit_matches_one_original_snapshot_and_rejects_partial_changes() {
        let root = std::env::temp_dir().join(format!("ion-multi-edit-{}", uuid::Uuid::now_v7()));
        fs::create_dir(&root).unwrap();
        let path = root.join("file.txt");
        let tools = LocalTools::new(&root).unwrap();
        let original = "\u{feff}α\r\nfirst\nsecond\r\n";
        fs::write(&path, original).unwrap();
        let output = edit(
            &tools.cwd,
            &json!({
                "path":"file.txt",
                "edits":[
                    {"oldText":"second","newText":"SECOND"},
                    {"oldText":"α","newText":"β"}
                ],
                "base_digest":hex_digest(original.as_bytes()),
            }),
            &CancellationToken::new(),
            None,
        );
        assert!(!output.is_error, "{}", output.value);
        assert_eq!(output.value["replacements"], 2);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "\u{feff}β\r\nfirst\nSECOND\r\n"
        );

        for (source, edits) in [
            (
                "abcdef",
                json!([{"oldText":"bcd","newText":"B"},{"oldText":"cde","newText":"C"}]),
            ),
            ("aaa", json!([{"oldText":"aa","newText":"A"}])),
            (
                "abcdef",
                json!([{"oldText":"abc","newText":"ABC"},{"oldText":"missing","newText":"M"}]),
            ),
        ] {
            fs::write(&path, source).unwrap();
            let output = edit(
                &tools.cwd,
                &json!({"path":"file.txt","edits":edits}),
                &CancellationToken::new(),
                None,
            );
            assert!(output.is_error, "{}", output.value);
            assert_eq!(fs::read_to_string(&path).unwrap(), source);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn large_text_reads_skip_bounded_prefixes_and_honor_cancellation() {
        let root = std::env::temp_dir().join(format!("ion-read-large-{}", uuid::Uuid::now_v7()));
        fs::create_dir(&root).unwrap();
        let mut text = vec![b'x'; MAX_FILE_BYTES + 1];
        text.extend_from_slice(b"\nTAIL\n");
        fs::write(root.join("file.txt"), &text).unwrap();
        let tools = LocalTools::new(&root).unwrap();
        let output = read(
            &tools.cwd,
            &json!({"path":"file.txt","offset":2}),
            &CancellationToken::new(),
        );
        assert!(!output.is_error, "{}", output.value);
        assert_eq!(output.value["content"], "TAIL\n");
        assert_eq!(output.value["next_line"], 3);
        assert_eq!(output.value["base_digest"], Value::Null);
        assert_eq!(output.value["has_more"], false);
        let bytes = read(
            &tools.cwd,
            &json!({"path":"file.txt","byte_offset":MAX_FILE_BYTES + 2}),
            &CancellationToken::new(),
        );
        assert!(!bytes.is_error, "{}", bytes.value);
        assert_eq!(bytes.value["content"], "TAIL\n");
        assert_eq!(bytes.value["base_digest"], Value::Null);
        assert_eq!(bytes.value["has_more"], false);
        let stop = CancellationToken::new();
        stop.cancel();
        for args in [
            json!({"path":"file.txt","offset":2}),
            json!({"path":"file.txt","byte_offset":MAX_FILE_BYTES + 2}),
        ] {
            assert!(read(&tools.cwd, &args, &stop).is_error);
        }
        for args in [
            json!({"path":"file.txt","offset":0}),
            json!({"path":"file.txt","limit":0}),
            json!({"path":"file.txt","limit":2001}),
            json!({"path":"file.txt","byte_limit":3}),
            json!({"path":"file.txt","byte_limit":65537}),
            json!({"path":"file.txt","byte_offset":-1}),
            json!({"path":"file.txt","byte_offset":null}),
            json!({"path":"file.txt","byte_limit":null}),
            json!({"path":"file.txt","byte_offset":0,"limit":1}),
            json!({"path":"file.txt","byte_limit":4,"offset":1}),
        ] {
            assert!(read(&tools.cwd, &args, &CancellationToken::new()).is_error);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn read_image_returns_normalized_typed_content() {
        let root = std::env::temp_dir().join(format!("ion-read-image-{}", uuid::Uuid::now_v7()));
        fs::create_dir(&root).unwrap();
        let bytes = [
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1,
            8, 6, 0, 0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 248, 207,
            192, 240, 31, 0, 5, 0, 1, 255, 137, 153, 61, 29, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66,
            96, 130,
        ];
        fs::write(root.join("picture.png"), bytes).unwrap();
        let tools = LocalTools::new(&root).unwrap();
        let output = read(
            &tools.cwd,
            &json!({"path":"picture.png"}),
            &CancellationToken::new(),
        );
        assert!(!output.is_error, "{}", output.value);
        assert_eq!(output.images.len(), 1);
        assert_eq!(output.images[0].mime_type().as_str(), "image/png");
        assert_eq!(output.value["path"], "picture.png");
        for args in [
            json!({"path":"picture.png","offset":1}),
            json!({"path":"picture.png","byte_offset":0}),
        ] {
            assert!(read(&tools.cwd, &args, &CancellationToken::new()).is_error);
        }
        fs::remove_dir_all(root).unwrap();
    }
}
