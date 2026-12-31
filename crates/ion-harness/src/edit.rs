mod matching;

use std::{
    io::{self, Write},
    path::PathBuf,
    time::Duration,
};

use ion_ai::ToolSpec;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use similar::TextDiff;

use ion_agent::{Tool, ToolContext, ToolError, ToolFuture, ToolOutput};

use self::matching::{Edit, replace};
use super::{
    args,
    file::{self, PUBLICATION_CAP as DIFF_CAP, Target, mutate_many, preflight_error},
    paths, spec, text,
};

#[derive(Debug, Clone, Default)]
pub struct EditTool {
    root: PathBuf,
}

impl EditTool {
    pub fn new(cwd: PathBuf) -> Self {
        Self { root: cwd }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    path: String,
    edits: Vec<Edit>,
    base_digest: Option<String>,
}

impl Tool for EditTool {
    fn facts(&self, args: &Value) -> ion_session::ToolFacts {
        let extra = args.get("additional_files").and_then(Value::as_array);
        ion_session::ToolFacts::Change(crate::facts::paths(
            std::iter::once(args).chain(extra.into_iter().flatten()),
        ))
    }

    fn supports_policy(&self, _: &ion_agent::Policy) -> bool {
        true
    }

    fn execution_identity(&self) -> String {
        crate::root_identity("ion-coding:edit:v6", &self.root)
    }

    fn spec(&self) -> ToolSpec {
        let mut properties = json!({
            "path": {"type": "string"},
            "edits": {
                "type": "array", "minItems": 1, "items": {
                    "type": "object",
                    "properties": {"old_text": {"type": "string", "minLength": 1}, "new_text": {"type": "string"}},
                    "required": ["old_text", "new_text"],
                    "additionalProperties": false
                }
            },
            "base_digest": {"type": ["string", "null"], "description": "Use the hex value after sha256= from read to reject changes since that read."}
        });
        properties["additional_files"] = json!({
            "type":"array","maxItems":MAX_FILES-1,
            "description":"Other existing files in this change, one entry per distinct file.",
            "items":{"type":"object","properties":properties.clone(),"required":["path","edits"],"additionalProperties":false}
        });
        spec(
            "edit",
            "Each old_text must match once in the original file. Line endings are normalized. If no exact match exists, retries tolerate trailing whitespace, Unicode spaces, curly quotes and dash variants. Edits cannot overlap. Returns a diff. Files are validated together but replaced individually; check earlier files after a late failure. Other hard links retain the original contents.",
            properties,
            &["path", "edits"],
        )
    }

    fn prepare_args(&self, val: &mut Value) {
        normalize(val);
        if let Some(files) = val
            .get_mut("additional_files")
            .and_then(Value::as_array_mut)
        {
            files.iter_mut().for_each(normalize);
        }
    }

    fn execute(&self, val: Value, ctx: ToolContext) -> ToolFuture<'_> {
        Box::pin(async move {
            let mut val = val;
            let extra = val
                .as_object_mut()
                .and_then(|o| o.remove("additional_files"));
            let mut files = vec![args::<Args>(val)?];
            if let Some(extra) = extra {
                let Value::Array(entries) = extra else {
                    return Err(ToolError::InvalidArgs(
                        "additional_files must be an array".into(),
                    ));
                };
                if entries.len() >= MAX_FILES {
                    return Err(ToolError::InvalidArgs(format!(
                        "edit accepts at most {MAX_FILES} files"
                    )));
                }
                for item in entries {
                    files.push(args(item)?);
                }
            }
            let mut paths = Vec::with_capacity(files.len());
            for a in &files {
                if a.path.len() > ion_session::ToolEvidence::MAX_PATH {
                    return Err(ToolError::InvalidArgs("path exceeds 4096 bytes".into()));
                }
                let label = format!("{:?}", a.path);
                let failed = |err| preflight_error(err, &label, files.len() > 1);
                for edit in &a.edits {
                    file::check_text_arg(&edit.new_text).map_err(failed)?;
                }
                let path = paths::resolve(&self.root, &ctx.cwd, &a.path)
                    .map_err(|err| failed(err.into()))?;
                paths.push((path, label));
            }
            match mutate_many(paths, false, ctx, move |targets, labels, ctx| {
                edit(&targets, files, labels, ctx)
            })
            .await
            {
                // Once any rename succeeds, Diff::observed returns the
                // published prefix instead of a bare cancellation.
                Err(ToolError::Cancelled) => Ok(ToolOutput {
                    outcome: ion_agent::ToolOutcome::Interrupted,
                    ..text("Edit interrupted before publication; no files changed.".into())
                }),
                result => result,
            }
        })
    }
}

const MAX_FILES: usize = ion_session::ToolEvidence::MAX_FILES;

fn normalize(val: &mut Value) {
    fn fields(edit: &mut Value) {
        crate::rename_arg(edit, "oldText", "old_text");
        crate::rename_arg(edit, "newText", "new_text");
        crate::rename_arg(edit, "old_string", "old_text");
        crate::rename_arg(edit, "new_string", "new_text");
    }
    crate::rename_arg(val, "file_path", "path");
    fields(val);
    let Some(map) = val.as_object_mut() else {
        return;
    };
    if let Some(edits) = map.get_mut("edits") {
        // Leave conflicting top-level fields for strict validation to reject.
        if let Some(s) = edits.as_str()
            && let Ok(parsed @ (Value::Array(_) | Value::Object(_))) = serde_json::from_str(s)
        {
            *edits = parsed;
        }
        if edits.is_object() {
            *edits = Value::Array(vec![edits.take()]);
        }
        if let Some(items) = edits.as_array_mut() {
            items.iter_mut().for_each(fields);
        }
    } else if map.contains_key("old_text") || map.contains_key("new_text") {
        let mut edit = serde_json::Map::new();
        for key in ["old_text", "new_text"] {
            if let Some(value) = map.remove(key) {
                edit.insert(key.to_owned(), value);
            }
        }
        map.insert("edits".into(), Value::Array(vec![Value::Object(edit)]));
    }
}

fn edit(
    targets: &[Target],
    files: Vec<Args>,
    labels: &[String],
    ctx: ToolContext,
) -> Result<ToolOutput, ToolError> {
    let n: usize = files.iter().map(|a| a.edits.len()).sum();

    let budget = ctx.byte_budget.min(PREVIEW_CAP);
    let feedback = match (n, files.len()) {
        (1, _) => "Replaced 1 block.".to_owned(),
        (_, 1) => format!("Replaced {n} blocks."),
        (_, count) => format!("Replaced {n} blocks across {count} files."),
    };
    let mut diff = Diff {
        feedback,
        ..Diff::default()
    };
    let mut staged = Vec::new();
    let mut paths = Vec::new();
    let mut cuts = Vec::new();
    for (i, (target, file)) in targets.iter().zip(files).enumerate() {
        paths.push(file.path.clone());
        let prepare = || {
            // Reserve each remaining file a share; a small edit leaves more for later files.
            let room = budget.saturating_sub(diff.feedback.len()) / (targets.len() - i);
            let (bytes, digest) = replacement(target, file, &ctx, &mut diff, room)?;
            Ok((target.stage(bytes.as_bytes(), &ctx.cancel)?, digest))
        };
        staged.push(prepare().map_err(|err| preflight_error(err, &labels[i], targets.len() > 1))?);
        cuts.push((diff.bytes.len(), diff.raw_truncated));
    }
    // A prefix can turn "Replaced 10" into "Replaced 1". Omit the
    // entire receipt and let admission disclose the omission.
    if diff.feedback.len() > budget {
        diff.feedback.clear();
        diff.preview_truncated = true;
    }
    // Recheck the entire set after staging, then again immediately before
    // each rename. External editors do not participate in our queue.
    if targets.len() > 1 {
        for (i, (stage, digest)) in staged.iter().enumerate() {
            stage
                .verify(Some(digest), &ctx.cancel)
                .map_err(|err| preflight_error(err, &labels[i], true))?;
        }
    }
    diff.observed(paths, labels, &cuts, publish(staged, &ctx.cancel))
}

fn publish(
    staged: Vec<(file::Staged<'_>, String)>,
    cancel: &ion_agent::CancellationToken,
) -> Result<(), (usize, ToolError)> {
    for (i, (stage, digest)) in staged.into_iter().enumerate() {
        if let Err(err) = stage.publish(Some(&digest), cancel) {
            // Directory sync is the only failure after rename.
            return Err((i + usize::from(matches!(err, ToolError::Cleanup(_))), err));
        }
    }
    Ok(())
}

fn replacement(
    f: &Target,
    a: Args,
    ctx: &ToolContext,
    diff: &mut Diff,
    room: usize,
) -> Result<(String, String), ToolError> {
    if a.edits.is_empty() {
        return Err(ToolError::InvalidArgs(
            "edits must contain at least one replacement".into(),
        ));
    }
    let raw = f.read(&ctx.cancel)?;
    let digest = format!("{:x}", Sha256::digest(&raw));
    if a.base_digest
        .as_ref()
        .is_some_and(|base| !base.eq_ignore_ascii_case(&digest))
    {
        return Err(ToolError::Failed("base digest mismatch".into()));
    }
    let src = std::str::from_utf8(&raw)
        .ok()
        .filter(|_| !file::has_nul(&raw))
        .ok_or_else(|| file::binary(raw.len() as u64))?;
    let out = replace(src, a.edits, &ctx.cancel)?;
    if out == src {
        return Err(ToolError::Failed("edit produced no changes".into()));
    }
    let label = a.path;
    let changes = TextDiff::configure()
        .timeout(Duration::from_millis(250))
        .diff_lines(src, &out);
    // Each file has its own preview allowance even after the shared
    // history artifact fills up.
    diff.preview(&label, changes.unified_diff().context_radius(0), room);
    if diff.raw_truncated {
        return Ok((out, digest));
    }
    // Unified diff body lines always carry a prefix. A bare blank line
    // separates files without making the next pair of headers look like edits.
    if !diff.bytes.is_empty() && diff.bytes.len() < DIFF_CAP {
        diff.bytes.push(b'\n');
    }
    let rendered = changes
        .unified_diff()
        .header(&label, &label)
        .to_writer(&mut *diff);
    if !diff.raw_truncated {
        rendered?;
    }
    Ok((out, digest))
}

const PREVIEW_CAP: usize = 3072;

#[cfg(test)]
#[test]
#[allow(clippy::unwrap_used)]
fn concurrent_change_after_staging_preserves_the_external_edit_and_reports_the_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let cancel = ion_agent::CancellationToken::new();
    let paths = ["a", "b", "c"].map(|name| dir.path().join(name));
    let targets = paths.each_ref().map(|path| {
        std::fs::write(path, "old").unwrap();
        Target::new(path, false, &cancel).unwrap()
    });
    let staged = targets
        .iter()
        .map(|target| {
            (
                target.stage(b"new", &cancel).unwrap(),
                format!("{:x}", Sha256::digest(b"old")),
            )
        })
        .collect();
    std::fs::write(&paths[1], "external").unwrap();
    let names = ["a".into(), "b".into(), "c".into()];
    let result = publish(staged, &cancel);
    let diff = Diff {
        bytes: b"a\nb\nc\n".to_vec(),
        preview_truncated: true,
        ..Default::default()
    };
    let out = diff
        .observed(
            names.to_vec(),
            &names,
            &[(2, false), (4, false), (6, false)],
            result,
        )
        .unwrap();
    assert!(out.is_error());
    assert!(!out.truncated);
    assert_eq!(out.evidence.published(), ["a"]);
    assert_eq!(out.raw.as_deref(), Some(b"a\n".as_slice()));
    assert!(out.model_view.contains("Published a. Stopped before b"));
    assert_eq!(
        paths.map(|path| std::fs::read_to_string(path).unwrap()),
        ["new", "external", "old"]
    );
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 3);
}

#[cfg(test)]
#[test]
fn directory_sync_failure_keeps_the_renamed_file_and_cleanup_error() {
    let names = ["first".to_string(), "second".to_string()];
    let result = Diff::default().observed(
        names.to_vec(),
        &names,
        &[(0, false), (0, false)],
        Err((2, ToolError::Cleanup("sync failed".into()))),
    );
    let Err(ToolError::Observed { source, evidence }) = result else {
        panic!("lost directory sync failure");
    };
    assert!(matches!(*source, ToolError::Cleanup(_)));
    assert_eq!(evidence.published(), names);
}

#[cfg(test)]
#[test]
#[allow(clippy::unwrap_used)]
fn unpublished_overflow_preserves_the_complete_published_diff() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ToolContext::new(dir.path().into(), ion_agent::CancellationToken::new(), 4096);
    let path = dir.path().join("b");
    std::fs::write(&path, "old").unwrap();
    let target = Target::new(&path, false, &ctx.cancel).unwrap();
    let first = vec![b'a'; DIFF_CAP - 1];
    let mut diff = Diff {
        bytes: first.clone(),
        ..Default::default()
    };
    let second = Args {
        path: "b".into(),
        base_digest: None,
        edits: vec![Edit {
            old_text: "old".into(),
            new_text: "new".into(),
        }],
    };
    replacement(&target, second, &ctx, &mut diff, PREVIEW_CAP).unwrap();
    assert!(diff.raw_truncated);
    let cuts = [(first.len(), false), (diff.bytes.len(), true)];
    let out = diff
        .observed(
            vec!["a".into(), "b".into()],
            &["a".into(), "b".into()],
            &cuts,
            Err((1, ToolError::Failed("stopped before b".into()))),
        )
        .unwrap();
    assert!(!out.raw_truncated);
    assert!(out.raw.as_deref() == Some(first.as_slice()));
}

#[derive(Default)]
struct Diff {
    feedback: String,
    bytes: Vec<u8>,
    raw_truncated: bool,
    preview_truncated: bool,
}

impl Diff {
    fn observed(
        mut self,
        mut paths: Vec<String>,
        labels: &[String],
        cuts: &[(usize, bool)],
        result: Result<(), (usize, ToolError)>,
    ) -> Result<ToolOutput, ToolError> {
        let mut outcome = ion_agent::ToolOutcome::Success;
        if let Err((count, err)) = result {
            if count == 0 {
                return Err(err);
            }
            paths.truncate(count);
            let published = labels[..count].join(", ");
            if let ToolError::Cleanup(msg) = err {
                return Err(ToolError::Observed {
                    source: Box::new(ToolError::Cleanup(format!(
                        "Published {published}; directory sync failed: {msg}"
                    ))),
                    evidence: ion_session::ToolEvidence::publication(paths),
                });
            }
            // Never retain the proposed diff for files we didn't publish.
            let (end, clipped) = cuts[count - 1];
            self.bytes.truncate(end);
            self.raw_truncated = clipped;
            self.feedback = format!(
                "Published {published}. Stopped before {}: {err}. Re-read before retrying.",
                labels[count]
            );
            self.preview_truncated = false;
            outcome = if matches!(err, ToolError::Cancelled) {
                ion_agent::ToolOutcome::Interrupted
            } else {
                ion_agent::ToolOutcome::Failure
            };
        }
        // The marker can overwrite an earlier file's tail. Wait until we know
        // which prefix was published before making room for it.
        if self.raw_truncated {
            const NOTE: &[u8] = b"\n[diff truncated at 256 KiB]\n";
            let n = (DIFF_CAP - NOTE.len()).min(self.bytes.len());
            let n = std::str::from_utf8(&self.bytes[..n])
                .map_or_else(|err| err.valid_up_to(), str::len);
            self.bytes.truncate(n);
            self.bytes.extend_from_slice(NOTE);
        }
        Ok(ToolOutput {
            outcome,
            evidence: ion_session::ToolEvidence::publication(paths),
            raw: Some(self.bytes),
            raw_truncated: self.raw_truncated,
            truncated: self.preview_truncated,
            ..text(self.feedback)
        })
    }

    // The artifact keeps context for the operator. The model gets only changed
    // lines and locations, from the same comparison, never a post-write reread.
    fn preview(&mut self, path: &str, changes: &dyn std::fmt::Display, room: usize) {
        const CUT: &str = "\n[diff cut; read file]";
        if room < CUT.len() {
            self.preview_truncated = true;
            return;
        }
        let mut buf = [0; PREVIEW_CAP];
        let mut dst = &mut buf[..room];
        let complete = write!(dst, "\n{path:?}\n").is_ok() && write!(dst, "{changes}").is_ok();
        let used = room - dst.len();
        let end = if complete {
            used
        } else {
            used.min(room - CUT.len())
        };
        // Formatting emits UTF-8, but the byte limit can split the final scalar.
        if let Some(chunk) = buf[..end].utf8_chunks().next() {
            self.feedback
                .push_str(chunk.valid().trim_end_matches(['\n', '\r']));
        }
        if !complete {
            self.preview_truncated = true;
            self.feedback.push_str(CUT);
        }
    }
}

impl Write for Diff {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = buf.len().min(DIFF_CAP - self.bytes.len());
        self.bytes.extend_from_slice(&buf[..n]);
        if n < buf.len() {
            self.raw_truncated = true;
            return Err(io::Error::other("diff byte cap reached"));
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
