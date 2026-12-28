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
    let result = match cmd.kill_on_drop(true).spawn() {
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
    #[cfg(unix)]
    if result
        .as_ref()
        .is_ok_and(|s| std::os::unix::process::ExitStatusExt::signal(s).is_some())
    {
        app.ui.status = Some("Editor cancelled; draft unchanged".into());
        return Ok(());
    }
    let text = result.and_then(|status| {
        if !status.success() {
            return Err(io::Error::other(format!("editor exited with {status}")));
        }
        read(&dir.path().join("draft.md"))
    });
    match text {
        Ok(text) => apply(app, &text),
        Err(err) => app.ui.status = Some(format!("Editor failed; draft unchanged: {err}")),
    }
    Ok(())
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

fn read(path: &Path) -> io::Result<String> {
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
    let mut text = String::new();
    file.take(EDITOR_DRAFT_LIMIT as u64 + 1)
        .read_to_string(&mut text)?;
    if text.len() > EDITOR_DRAFT_LIMIT {
        return Err(io::Error::other("edited draft exceeded 8 MiB"));
    }
    Ok(text)
}
