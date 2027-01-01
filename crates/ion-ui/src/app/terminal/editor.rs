use std::{
    env,
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    path::Path,
};

use tokio::process::Command;

use super::{
    local::{resume, suspend},
    tty::{Shutdown, Terminal},
};
use crate::{ShadowDiff, TuiApp, TuiError};

const EDITOR_DRAFT_LIMIT: usize = 8 * 1024 * 1024;

pub(super) async fn edit<W: Write>(
    app: &mut TuiApp,
    tty: &mut Terminal,
    out: &mut ShadowDiff<W>,
    signal: &mut Shutdown,
) -> Result<(), TuiError> {
    app.session.scheduler.immediate();
    let Some(editor) = ["VISUAL", "EDITOR"]
        .into_iter()
        .filter_map(|name| env::var(name).ok())
        .find(|s| !s.trim().is_empty())
    else {
        app.ui.status = Some("Set $VISUAL or $EDITOR to edit the draft".into());
        return Ok(());
    };
    let (dir, mut cmd) = match prepare(app.ui.composer.text(), &editor, tty) {
        Ok(prepared) => prepared,
        Err(err) => {
            app.ui.status = Some(format!("Could not prepare editor: {err}"));
            return Ok(());
        }
    };
    if let Some(cwd) = app.session.snapshot.settings.as_ref().map(|s| &s.cwd) {
        cmd.current_dir(cwd);
    }
    suspend(app, tty, out).await?;
    let result = match ion_agent::process::launch(|_| cmd.kill_on_drop(true).spawn()).await {
        #[cfg(unix)]
        Ok(mut child) => 'wait: {
            let mut job = super::tty::Job::new(tty, &child)?;
            let stop = match job.start() {
                Err(err) => Err(err),
                Ok(()) => tokio::select! {
                    biased;
                    res = signal.recv(true) => res,
                    err = job.hangup() => Err(err),
                    result = child.wait() => {
                        if result.as_ref().is_ok_and(|s| s.success()) {
                            job.finish();
                        }
                        break 'wait result;
                    }
                },
            };
            job.stop();
            let status = child.wait().await;
            match stop? {
                130 => status,
                code => return Err(TuiError::Signal(code)),
            }
        }
        #[cfg(windows)]
        Ok(mut child) => tokio::select! {
            biased;
            res = signal.recv(true) => {
                child.kill().await?;
                return Err(TuiError::Signal(res?));
            }
            result = child.wait() => result,
        },
        Err(err) => Err(err),
    };
    resume(app, tty, out)?;
    // The editor owns interrupts until the terminal has been reclaimed.
    signal.editor_done()?;
    finish(app, dir, result);
    Ok(())
}

fn finish(app: &mut TuiApp, dir: tempfile::TempDir, result: io::Result<std::process::ExitStatus>) {
    let path = dir.path().join("draft.md");
    let (file, text) = match open_draft(&path) {
        Ok(file) => {
            let text = read(&file);
            (Some(file), text)
        }
        Err(err) => (None, Err(err)),
    };
    let failure = match result {
        Ok(status) if status.success() => match &text {
            Ok(text) => return apply(app, text),
            Err(err) => format!("Editor failed; draft unchanged: {err}"),
        },
        Ok(status) if status.code().is_none() => "Editor cancelled; draft unchanged".into(),
        Ok(status) => format!("Editor failed; draft unchanged: {status}"),
        Err(err) => format!("Editor failed; draft unchanged: {err}"),
    };
    // Keep the private directory rather than copying an unbounded file. An
    // editor may have replaced the original inode with more permissive mode.
    let changed = text.as_deref().ok() != Some(app.ui.composer.text());
    if !changed || !path.symlink_metadata().is_ok_and(|m| m.is_file()) {
        app.ui.status = Some(failure);
        return;
    }
    let _ = dir.keep();
    let mut status = format!("Recover: {}\n{failure}", path.display());
    #[cfg(unix)]
    if let Some(file) = file {
        use std::os::unix::fs::PermissionsExt;
        if let Err(err) = file.set_permissions(std::fs::Permissions::from_mode(0o600)) {
            status.push_str(&format!(" · could not restrict permissions: {err}"));
        }
    }
    app.ui.status = Some(status);
}

fn apply(app: &mut TuiApp, text: &str) {
    app.ui.status = None;
    if text != app.ui.composer.text() {
        app.ui
            .composer
            .replace(0..app.ui.composer.text().len(), text);
        app.dismiss_complete();
        // The composer budgets the displaced draft and its paste folds, not
        // the size of the file returned by the editor.
        if !app.ui.composer.can_undo() {
            app.ui.status = Some("Draft updated from editor · too large to undo".into());
        }
    }
}

#[test]
fn editor_discloses_only_a_replacement_without_an_undo_record() {
    let mut app = TuiApp::new(80, 24);
    app.ui.composer.insert("small");
    let large = "x".repeat(3 * 1024 * 1024);
    apply(&mut app, &large);
    assert!(app.ui.composer.can_undo());
    assert!(app.ui.status.is_none());
    apply(&mut app, "edited");
    assert_eq!(app.ui.composer.text(), "edited");
    assert!(!app.ui.composer.can_undo());
    assert_eq!(
        app.ui.status.as_deref(),
        Some("Draft updated from editor · too large to undo")
    );
    apply(&mut app, "edited");
    assert!(app.ui.status.is_none());
}

fn prepare(text: &str, editor: &str, tty: &Terminal) -> io::Result<(tempfile::TempDir, Command)> {
    if text.len() > EDITOR_DRAFT_LIMIT {
        return Err(io::Error::other("draft exceeded 8 MiB"));
    }
    let mut dir = tempfile::Builder::new();
    let mut file = OpenOptions::new();
    file.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        dir.permissions(std::fs::Permissions::from_mode(0o700));
        file.mode(0o600);
    }
    let dir = dir.prefix("ion-editor-").tempdir()?;
    let path = dir.path().join("draft.md");
    file.open(&path)?.write_all(text.as_bytes())?;
    let mut cmd = command(editor, &path);
    tty.editor_stdio(&mut cmd)?;
    Ok((dir, cmd))
}

#[cfg(unix)]
fn command(editor: &str, path: &Path) -> Command {
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c")
        .arg(format!("exec {editor} \"$1\""))
        .arg("ion-editor")
        .arg(path);
    cmd
}

#[cfg(windows)]
fn command(editor: &str, path: &Path) -> Command {
    let mut cmd = Command::new("cmd.exe");
    cmd.args(["/D", "/V:OFF", "/S", "/C"])
        .raw_arg(format!("\"{editor} \"%ION_EDIT_FILE%\"\""))
        .env("ION_EDIT_FILE", path);
    cmd
}

fn open_draft(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    let file = {
        use rustix::fs::{Mode, OFlags, open};
        File::from(open(
            path,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?)
    };
    #[cfg(windows)]
    let file = File::open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("edited draft is not a regular file"));
    }
    Ok(file)
}

fn read(file: &File) -> io::Result<String> {
    let mut bytes = Vec::new();
    file.take(EDITOR_DRAFT_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > EDITOR_DRAFT_LIMIT {
        return Err(io::Error::other("edited draft exceeded 8 MiB"));
    }
    String::from_utf8(bytes).map_err(io::Error::other)
}

#[cfg(unix)]
#[test]
fn failed_editor_keeps_changed_files_private_and_reports_the_path() -> io::Result<()> {
    use std::os::unix::{fs::PermissionsExt, process::ExitStatusExt};
    let mut app = TuiApp::new(80, 24);
    app.ui.composer.insert("original");
    for (code, len) in [(1, 12), (0, EDITOR_DRAFT_LIMIT + 1)] {
        let parent = tempfile::tempdir()?;
        let dir = tempfile::tempdir_in(parent.path())?;
        let path = dir.path().join("draft.md");
        let bytes = vec![b'x'; len];
        std::fs::write(&path, &bytes)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))?;
        finish(
            &mut app,
            dir,
            Ok(std::process::ExitStatus::from_raw(code << 8)),
        );
        assert_eq!(app.ui.composer.text(), "original");
        assert_eq!(std::fs::read(&path)?, bytes);
        assert_eq!(path.metadata()?.permissions().mode() & 0o777, 0o600);
        assert!(
            app.ui
                .status
                .as_deref()
                .is_some_and(|s| s.contains(&path.display().to_string()))
        );
    }
    Ok(())
}
