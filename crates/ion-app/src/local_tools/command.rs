//! Native command process groups, shutdown and bounded/retained output capture.
use std::{
    borrow::Cow, collections::VecDeque, os::unix::process::ExitStatusExt, path::Path,
    process::Stdio, time::Duration,
};

use futures_util::FutureExt;
use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::{io::AsyncReadExt, sync::watch, time::Instant};
use tokio_util::sync::CancellationToken;

use super::{ToolOutput, error};
use crate::ShellOutputObserver;
use ion_core::OutputStream;

/// Raw bytes retained per stream in the bounded preview.
const MAX_OUTPUT_BYTES: usize = 64 * 1024;
const OUTPUT_HEAD_BYTES: usize = 8 * 1024;
const OUTPUT_GAP: &str = "\n[… middle of output omitted …]\n";
/// Quiet-pipe allowance after the direct child exits or a stop is requested.
pub(crate) const POST_EXIT_OUTPUT_IDLE: Duration = Duration::from_millis(100);
/// Stock Pi's maximum optional bash timeout, in seconds.
pub(super) const MAX_TIMEOUT_SECONDS: f64 = 2_147_483.647;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BashInput {
    command: String,
    #[serde(default, deserialize_with = "super::present_input")]
    timeout: Option<f64>,
}

/// Run a validated command in `cwd`, returning its observed streams and status.
pub(super) async fn run(
    environment: &crate::CommandEnvironment,
    cwd: &Path,
    args: &Value,
    stop: CancellationToken,
    artifacts: Option<ion_core::ArtifactSink>,
    progress: Option<ShellOutputObserver>,
) -> ToolOutput {
    let input: BashInput = match serde_json::from_value(args.clone()) {
        Ok(value) => value,
        Err(e) => return error(format!("invalid bash arguments: {e}")),
    };
    if input.command.is_empty() || input.command.contains('\0') {
        return error("invalid command");
    }
    let timeout = match input.timeout {
        None => None,
        Some(seconds) if seconds > 0.0 && seconds <= MAX_TIMEOUT_SECONDS => {
            Some(Duration::from_secs_f64(seconds))
        }
        Some(_) => {
            return error(format!(
                "timeout must be positive and at most {MAX_TIMEOUT_SECONDS} seconds"
            ));
        }
    };
    if stop.is_cancelled() {
        return error("cancelled before command start");
    }
    // Subscribe before spawning: normal exit observation must leave the root
    // unreaped while output draining can still request group termination.
    let mut exits = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child()) {
        Ok(exits) => exits,
        Err(e) => return error(format!("cannot observe command exit before start: {e}")),
    };
    let mut command = environment.command(&input.command);
    command
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => return error(format!("command did not start: {e}")),
    };
    let pid = child
        .id()
        .and_then(|id| i32::try_from(id).ok())
        .and_then(Pid::from_raw)
        .expect("spawned unreaped command has a positive Unix pid");
    let capture_window = CaptureWindow::new();
    let stdout = OutputCapture::start(
        &capture_window,
        child.stdout.take().expect("piped"),
        artifacts.clone(),
        OutputStream::Stdout,
        progress.clone(),
    );
    let stderr = OutputCapture::start(
        &capture_window,
        child.stderr.take().expect("piped"),
        artifacts,
        OutputStream::Stderr,
        progress,
    );
    let mut cancelled = false;
    let mut timed_out = false;
    let deadline = async {
        if let Some(timeout) = timeout {
            tokio::time::sleep(timeout).await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    tokio::pin!(deadline);
    let mut status = tokio::select! {
        observed = observe_exit(pid, &mut exits) => {
            match observed {
                Ok(_) => None,
                Err(error) => Some(kill_child(&mut child, Some(pid)).await.and(Err(error))),
            }
        },
        () = stop.cancelled() => {
            cancelled = true;
            Some(stop_child(&mut child, Some(pid)).await)
        },
        () = &mut deadline => {
            timed_out = true;
            Some(stop_child(&mut child, Some(pid)).await)
        },
    };
    // A descendant may hold the pipes after the direct command exits.
    // Continue reading both pipes while either is active, then release them.
    // Timeout already requested process stop too: neither stream may
    // follow an endlessly writing descendant during the final drain.
    let already_stopped = cancelled || timed_out;
    let drain_stop = CancellationToken::new();
    let captures = async {
        tokio::join!(
            stdout.finish(&drain_stop, already_stopped),
            stderr.finish(&drain_stop, already_stopped),
        )
    };
    tokio::pin!(captures);
    let (stdout, stderr) = tokio::select! {
        biased;
        () = stop.cancelled(), if !cancelled => {
            cancelled = true;
            if status.is_none() {
                status = Some(stop_child(&mut child, Some(pid)).await);
            }
            drain_stop.cancel();
            captures.await
        }
        // The deadline belongs to the entire command observation, not only
        // the direct child. Descendants can keep inherited pipes active
        // after that child exits. Stop acquisition, but join retained storage I/O.
        () = &mut deadline, if !already_stopped => {
            timed_out = true;
            if status.is_none() {
                status = Some(stop_child(&mut child, Some(pid)).await);
            }
            drain_stop.cancel();
            captures.await
        }
        result = &mut captures => result,
    };
    // Linearize observation completion before releasing the reserved root.
    // A stop/deadline becoming ready alongside EOF must still stop the group.
    cancelled |= stop.is_cancelled();
    if !timed_out {
        timed_out = deadline.as_mut().now_or_never().is_some();
    }
    if status.is_none() && (cancelled || timed_out) {
        status = Some(stop_child(&mut child, Some(pid)).await);
    }
    // No group signal follows this reap. Normal exit deliberately leaves
    // background descendants alone; cancellation/timeout stops the owned group.
    let status = match status {
        Some(status) => status,
        None => child.wait().await,
    };
    let (exit_code, signal, wait_error, succeeded) = match status {
        Ok(status) => (status.code(), status.signal(), None, status.success()),
        Err(error) => (
            None,
            None,
            Some(format!(
                "command started, but direct-child exit is unknown: {error}"
            )),
            false,
        ),
    };
    let mut artifacts = Vec::new();
    let mut result = [
        ("exit_code".into(), json!(exit_code)),
        ("signal".into(), json!(signal)),
        ("wait_error".into(), json!(wait_error)),
        ("cancelled".into(), json!(cancelled)),
        ("timed_out".into(), json!(timed_out)),
    ]
    .into_iter()
    .collect();
    stdout.record(OutputStream::Stdout, &mut result, &mut artifacts);
    stderr.record(OutputStream::Stderr, &mut result, &mut artifacts);
    ToolOutput {
        artifacts,
        value: Value::Object(result),
        images: Vec::new(),
        is_error: !succeeded || cancelled || timed_out,
    }
}

/// Derive a compact view of this module's own observed command result.
pub(super) fn model_excerpt(output: &ToolOutput, max_bytes: usize) -> Option<Value> {
    let observation = output.value.as_object()?;
    let stdout = observation.get("stdout")?.as_str()?;
    let stderr = observation.get("stderr")?.as_str()?;
    let mut value = json!({
        "exit_code": observation.get("exit_code")?,
        "signal": observation.get("signal")?,
        "wait_error": observation.get("wait_error")?,
        "cancelled": observation.get("cancelled")?,
        "timed_out": observation.get("timed_out")?,
        "stdout": "",
        "stderr": "",
    });
    let overhead = serde_json::to_vec(&value).ok()?.len();
    let mut budget = max_bytes.checked_sub(overhead)?;
    // Favor the useful stream without letting a highly escaped excerpt
    // overrun its serialized budget. The full observation stays unchanged.
    while budget >= 64 {
        let secondary = budget / 4;
        let (out, err) = if output.is_error && !stderr.is_empty() {
            let out = stdout.len().min(secondary);
            (out, budget - out)
        } else {
            let err = stderr.len().min(secondary);
            (budget - err, err)
        };
        value["stdout"] = json!(excerpt_stream(stdout, out));
        value["stderr"] = json!(excerpt_stream(stderr, err));
        if serde_json::to_vec(&value).ok()?.len() <= max_bytes {
            return Some(value);
        }
        budget /= 2;
    }
    None
}

fn excerpt_stream(text: &str, limit: usize) -> Cow<'_, str> {
    if text.len() <= limit {
        return Cow::Borrowed(text);
    }
    let Some(payload) = limit.checked_sub(OUTPUT_GAP.len()) else {
        return Cow::Borrowed("");
    };
    let head = text.floor_char_boundary(payload / 2);
    let tail = text.ceil_char_boundary(text.len() - (payload - head));
    Cow::Owned(format!("{}{OUTPUT_GAP}{}", &text[..head], &text[tail..]))
}

/// Observe without reaping so one-shot owners can terminate a reserved group.
pub(crate) async fn observe_exit(
    pid: Pid,
    exits: &mut tokio::signal::unix::Signal,
) -> std::io::Result<bool> {
    loop {
        match waitid(
            WaitId::Pid(pid),
            WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
        ) {
            Ok(Some(status)) => return Ok(status.exit_status() == Some(0)),
            Ok(None) => {
                exits
                    .recv()
                    .await
                    .ok_or_else(|| std::io::Error::other("child exit observation closed"))?;
            }
            Err(rustix::io::Errno::INTR) => tokio::task::yield_now().await,
            Err(error) => return Err(error.into()),
        }
    }
}

/// Escalate the owned group before reaping its root. This joins the direct
/// child, not arbitrary grandchildren or work in escaped process groups.
pub(crate) async fn stop_child(
    child: &mut tokio::process::Child,
    pid: Option<Pid>,
) -> std::io::Result<std::process::ExitStatus> {
    if let Some(pid) = pid {
        // Reserve the root PID through escalation. Reaping on its TERM exit
        // would both abandon TERM-resistant members and make a later group
        // signal unsafe. Preserve the root's graceful status and final output.
        if let Ok(mut exits) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child())
        {
            let _ = kill_process_group(pid, Signal::TERM);
            let _ =
                tokio::time::timeout(Duration::from_secs(1), observe_exit(pid, &mut exits)).await;
        }
    }
    kill_child(child, pid).await
}

/// Terminate the owned group before reaping its direct child. Protocol workers
/// use this without a grace period when a reply can no longer be accepted.
pub(crate) async fn kill_child(
    child: &mut tokio::process::Child,
    pid: Option<Pid>,
) -> std::io::Result<std::process::ExitStatus> {
    if let Some(pid) = pid {
        let _ = kill_process_group(pid, Signal::KILL);
    }
    child.kill().await?;
    child.wait().await
}

struct Captured {
    spill: std::io::Result<Option<String>>,
    bytes: Vec<u8>,
    has_gap: bool,
    complete: bool,
    omitted_bytes: Option<u64>,
    artifact: Option<ion_core::ArtifactRef>,
    full_error: Option<String>,
}

impl Captured {
    fn record(
        mut self,
        stream: OutputStream,
        result: &mut Map<String, Value>,
        artifacts: &mut Vec<ion_core::ArtifactRef>,
    ) {
        let stream = stream.label();
        let artifact_index = self.artifact.take().map(|artifact| {
            let index = artifacts.len();
            artifacts.push(artifact);
            index
        });
        let (text, lossy) = self.preview();
        result.insert(stream.into(), json!(text));
        for (suffix, value) in [
            ("lossy", json!(lossy)),
            ("complete", json!(self.complete)),
            (
                "truncated",
                json!(!self.complete || self.omitted_bytes != Some(0)),
            ),
            ("omitted_bytes", json!(self.omitted_bytes)),
            ("artifact", json!(artifact_index)),
            ("artifact_error", json!(self.full_error)),
        ] {
            result.insert(format!("{stream}_{suffix}"), value);
        }
        match self.spill {
            Ok(Some(path)) => result.insert(format!("{stream}_file"), json!(path)),
            Err(error) => result.insert(format!("{stream}_file_error"), json!(error.to_string())),
            Ok(None) => None,
        };
    }

    fn preview(&self) -> (Cow<'_, str>, bool) {
        if self.has_gap {
            let (head, tail) = self.bytes.split_at(OUTPUT_HEAD_BYTES);
            // Decode independently: bytes across the gap were not adjacent.
            let head = String::from_utf8_lossy(head);
            let tail = String::from_utf8_lossy(tail);
            let lossy = matches!(head, Cow::Owned(_)) || matches!(tail, Cow::Owned(_));
            (Cow::Owned(format!("{head}{OUTPUT_GAP}{tail}")), lossy)
        } else {
            let text = String::from_utf8_lossy(&self.bytes);
            let lossy = matches!(text, Cow::Owned(_));
            (text, lossy)
        }
    }
}

// A convenience copy is offered only after the durable capture is sealed.
// Remove its temporary name if writing or verifying the copy fails.
struct SpillFile(Option<String>);

impl Drop for SpillFile {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl SpillFile {
    async fn open(label: &str) -> std::io::Result<(Self, std::fs::File)> {
        let path = std::env::temp_dir().join(format!("ion-{label}-{}.log", uuid::Uuid::new_v4()));
        let path = path
            .into_os_string()
            .into_string()
            .map_err(|_| std::io::Error::other("temporary output directory is not valid UTF-8"))?;
        let file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .await?;
        Ok((Self(Some(path)), file.into_std().await))
    }
}

struct CaptureState {
    spill: std::io::Result<Option<String>>,
    head: Vec<u8>,
    bytes: VecDeque<u8>,
    total: u64,
    complete: bool,
    artifact: Option<ion_core::ArtifactRef>,
    full_error: Option<String>,
}

impl CaptureState {
    fn record_error(&mut self, message: String) {
        if let Some(previous) = &mut self.full_error {
            previous.push_str("; ");
            previous.push_str(&message);
        } else {
            self.full_error = Some(message);
        }
    }
}

fn start_artifact(
    sink: Option<&ion_core::ArtifactSink>,
    label: &str,
) -> std::io::Result<ion_core::ArtifactWriter> {
    let sink = sink.ok_or_else(|| {
        std::io::Error::other("raw capture requires an explicit Session artifact sink")
    })?;
    sink.start(label)
}

/// One idle window for the command, not a timeout for each individual stream.
/// A quiet stderr may still produce diagnostics while stdout is active (and
/// vice versa). Artifact writes apply backpressure, not evidence of idleness.
#[derive(Clone)]
struct CaptureWindow {
    state: watch::Sender<DrainState>,
}

#[derive(Clone, Copy)]
enum DrainPhase {
    Running,
    Draining(Instant),
    Closed,
}

struct DrainState {
    phase: DrainPhase,
    writes: usize,
}

impl DrainState {
    fn deadline(&self) -> Option<Instant> {
        match self.phase {
            DrainPhase::Draining(deadline) if self.writes == 0 => Some(deadline),
            _ => None,
        }
    }

    fn extend(&mut self) -> bool {
        if let DrainPhase::Draining(deadline) = &mut self.phase {
            *deadline = Instant::now() + POST_EXIT_OUTPUT_IDLE;
            return true;
        }
        false
    }
}

impl CaptureWindow {
    fn new() -> Self {
        Self {
            state: watch::Sender::new(DrainState {
                phase: DrainPhase::Running,
                writes: 0,
            }),
        }
    }

    fn begin_drain(&self) {
        self.state.send_if_modified(|state| {
            if matches!(state.phase, DrainPhase::Running) {
                state.phase = DrainPhase::Draining(Instant::now() + POST_EXIT_OUTPUT_IDLE);
                return true;
            }
            false
        });
    }

    fn output(&self) {
        self.state.send_if_modified(DrainState::extend);
    }

    fn begin_write(&self) -> CaptureWrite<'_> {
        self.state.send_modify(|state| state.writes += 1);
        CaptureWrite(self)
    }

    fn close_if_idle(&self) {
        self.state.send_if_modified(|state| {
            if state
                .deadline()
                .is_some_and(|deadline| deadline <= Instant::now())
            {
                state.phase = DrainPhase::Closed;
                return true;
            }
            false
        });
    }
}

struct CaptureWrite<'a>(&'a CaptureWindow);

impl Drop for CaptureWrite<'_> {
    fn drop(&mut self) {
        self.0.state.send_modify(|state| {
            state.writes -= 1;
            state.extend();
        });
    }
}

struct OutputCapture {
    task: tokio::task::JoinHandle<CaptureState>,
    window: CaptureWindow,
    stop_acquisition: CancellationToken,
}
impl Drop for OutputCapture {
    fn drop(&mut self) {
        // Stop acquisition without aborting filesystem work in flight.
        self.stop_acquisition.cancel();
    }
}
impl OutputCapture {
    fn start(
        window: &CaptureWindow,
        mut pipe: impl tokio::io::AsyncRead + Unpin + Send + 'static,
        sink: Option<ion_core::ArtifactSink>,
        stream: OutputStream,
        progress: Option<ShellOutputObserver>,
    ) -> Self {
        let label = stream.label();
        let capture_window = window.clone();
        let mut changes = window.state.subscribe();
        let stop_acquisition = CancellationToken::new();
        let capture_stop = stop_acquisition.clone();
        let task = tokio::spawn(async move {
            let mut state = CaptureState {
                spill: Ok(None),
                head: Vec::new(),
                bytes: VecDeque::with_capacity(MAX_OUTPUT_BYTES),
                total: 0,
                complete: false,
                artifact: None,
                full_error: None,
            };
            let mut chunk = [0u8; 8192];
            let mut writer: Option<ion_core::ArtifactWriter> = None;
            loop {
                let deadline = {
                    let state = changes.borrow_and_update();
                    if matches!(state.phase, DrainPhase::Closed) {
                        break;
                    }
                    state.deadline()
                };
                // Stop takes priority even for endless ready output. Otherwise
                // accept ready bytes or EOF before checking the shared idle window.
                let read = tokio::select! {
                    biased;
                    () = capture_stop.cancelled() => break,
                    result = pipe.read(&mut chunk) => result,
                    changed = changes.changed() => {
                        // Every reader also retains the shared sender.
                        debug_assert!(changed.is_ok());
                        continue;
                    }
                    () = async {
                        match deadline {
                            Some(deadline) => tokio::time::sleep_until(deadline).await,
                            None => std::future::pending().await,
                        }
                    } => {
                        capture_window.close_if_idle();
                        continue;
                    }
                };
                match read {
                    Ok(0) => {
                        state.complete = true;
                        break;
                    }
                    Ok(n) => {
                        capture_window.output();
                        if let Some(observe) = &progress {
                            observe(stream, &chunk[..n]);
                        }
                        let prefix = (state.head.is_empty()
                            && state.total.saturating_add(n as u64) > MAX_OUTPUT_BYTES as u64)
                            .then(|| state.bytes.iter().copied().collect::<Vec<_>>());
                        state.total = state.total.saturating_add(n as u64);
                        if state.head.is_empty() && state.total > MAX_OUTPUT_BYTES as u64 {
                            // The first overflow still has a contiguous prefix above.
                            state.head = state.bytes.drain(..OUTPUT_HEAD_BYTES).collect();
                        }
                        let tail_limit = MAX_OUTPUT_BYTES - state.head.len();
                        let overflow = state
                            .bytes
                            .len()
                            .saturating_add(n)
                            .saturating_sub(tail_limit);
                        let remove_existing = overflow.min(state.bytes.len());
                        state.bytes.drain(..remove_existing);
                        state.bytes.extend(&chunk[overflow - remove_existing..n]);
                        if let Some(prefix) = prefix {
                            let _writing = capture_window.begin_write();
                            match async {
                                let mut writer = start_artifact(sink.as_ref(), label)?;
                                writer.write_bytes(&prefix).await?;
                                writer.write_bytes(&chunk[..n]).await?;
                                Ok::<_, std::io::Error>(writer)
                            }
                            .await
                            {
                                Ok(capture) => writer = Some(capture),
                                Err(error) => state.record_error(error.to_string()),
                            }
                        } else if let Some(capture) = &mut writer {
                            let _writing = capture_window.begin_write();
                            if let Err(error) = capture.write_bytes(&chunk[..n]).await {
                                writer = None;
                                state.record_error(error.to_string());
                            }
                        }
                        tokio::task::consume_budget().await;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {
                        // A signal is not EOF or a permanent capture fault.
                        // Yield so repeated interruptions cannot starve stop.
                        tokio::task::yield_now().await;
                    }
                    Err(error) => {
                        state.record_error(format!("output pipe read failed: {error}"));
                        break;
                    }
                }
            }
            // Small streams normally need no artifact. Preserve the bytes
            // acquired if a UTF-8 preview would be lossy, even without EOF.
            // Decide after acquisition so a sequence split across reads does
            // not trigger capture if it is complete in the final buffer.
            if state.head.is_empty() && std::str::from_utf8(state.bytes.make_contiguous()).is_err()
            {
                match async {
                    let mut writer = start_artifact(sink.as_ref(), label)?;
                    writer.write_bytes(state.bytes.make_contiguous()).await?;
                    Ok::<_, std::io::Error>(writer)
                }
                .await
                {
                    Ok(capture) => writer = Some(capture),
                    Err(error) => state.record_error(error.to_string()),
                }
            }
            // Acquisition has stopped, but every started storage operation
            // must settle. EOF remains true even if the artifact cannot finish.
            if let Some(writer) = writer {
                let result = if sink
                    .as_ref()
                    .is_some_and(ion_core::ArtifactSink::supports_disk_copy)
                {
                    match SpillFile::open(label).await {
                        Ok((mut path, file)) => writer
                            .finish_with_copy_async(state.complete, file)
                            .await
                            .map(|(receipt, copy)| {
                                state.spill = copy.map(|()| path.0.take());
                                receipt
                            }),
                        Err(error) => {
                            state.spill = Err(error);
                            writer.finish_async(state.complete).await
                        }
                    }
                } else {
                    writer.finish_async(state.complete).await
                };
                match result {
                    Ok(artifact) => state.artifact = Some(artifact),
                    Err(error) => state.record_error(error.to_string()),
                }
            }
            state
        });
        Self {
            task,
            window: window.clone(),
            stop_acquisition,
        }
    }

    async fn finish(mut self, stop: &CancellationToken, already_stopped: bool) -> Captured {
        self.window.begin_drain();
        // Only cancellation/timeout imposes a bounded drain regardless of
        // activity. Normal direct exit has no total post-exit cutoff.
        let stop_reading = async {
            if already_stopped {
                tokio::time::sleep(POST_EXIT_OUTPUT_IDLE).await;
            } else {
                stop.cancelled().await;
            }
        };
        let result = tokio::select! {
            biased;
            result = &mut self.task => result,
            () = stop_reading => {
                self.stop_acquisition.cancel();
                // Do not abort: this task may be writing or flushing, even
                // after EOF. It will stop at its next acquisition boundary.
                (&mut self.task).await
            }
        };
        let state = result.unwrap_or_else(|error| CaptureState {
            spill: Ok(None),
            head: Vec::new(),
            bytes: VecDeque::new(),
            total: 0,
            complete: false,
            artifact: None,
            full_error: Some(format!("output capture task failed: {error}")),
        });
        let has_gap = !state.head.is_empty();
        let bytes = if has_gap {
            let mut bytes = state.head;
            bytes.extend(state.bytes);
            bytes
        } else {
            Vec::from(state.bytes)
        };
        let complete = state.complete;
        let omitted_bytes = complete.then(|| state.total.saturating_sub(bytes.len() as u64));
        Captured {
            spill: state.spill,
            bytes,
            has_gap,
            complete,
            omitted_bytes,
            artifact: state.artifact,
            full_error: state.full_error,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::ArtifactFixture;
    use ion_ai::ToolCall;
    use ion_core::{ToolCatalog, ToolSet, ToolSource};
    use std::{fs, os::unix::fs::PermissionsExt, sync::Arc};

    #[test]
    fn model_excerpt_favors_failure_diagnostics_within_the_encoded_bound() {
        let stdout = format!("head 🦀{}🦀 tail", "\u{0007}".repeat(2000));
        let stderr = "parser.rs:17: wrong offset 🦀";
        let observation = json!({
            "stdout":stdout,"stderr":stderr,"cancelled":false,"timed_out":false,
            "signal":null,"wait_error":null,"exit_code":3
        });
        let output = ToolOutput {
            is_error: true,
            ..ToolOutput::success(observation.clone())
        };
        let excerpt = model_excerpt(&output, 1024).unwrap();
        assert_eq!(excerpt["stderr"], stderr);
        assert_eq!(excerpt["exit_code"], 3);
        let text = excerpt["stdout"].as_str().unwrap();
        assert!(text.starts_with("head 🦀") && text.ends_with("🦀 tail"));
        assert!(text.contains(OUTPUT_GAP));
        assert!(serde_json::to_vec(&excerpt).unwrap().len() <= 1024);
        assert_eq!(output.value, observation);
        assert_eq!(model_excerpt(&output, 80), None);
    }

    fn tools(cwd: &Path) -> ToolCatalog {
        ToolSet::new([Arc::new(crate::LocalTools::new(cwd).unwrap()) as Arc<dyn ToolSource>])
            .snapshot()
    }

    async fn run_exec(
        cwd: &Path,
        args: Value,
        stop: CancellationToken,
    ) -> (ToolOutput, ArtifactFixture) {
        let owner = ArtifactFixture::new();
        let output = tools(cwd)
            .execute(
                ion_core::ToolInvocation::untracked(
                    &ToolCall {
                        id: "bash".into(),
                        name: "bash".into(),
                        arguments: args,
                        raw_arguments: None,
                    },
                    stop,
                )
                .with_artifact_sink(owner.sink()),
            )
            .await;
        (output, owner)
    }

    fn preview_bytes(stream: &[u8]) -> Vec<u8> {
        let tail_start = stream.len() - (MAX_OUTPUT_BYTES - OUTPUT_HEAD_BYTES);
        [&stream[..OUTPUT_HEAD_BYTES], &stream[tail_start..]].concat()
    }

    #[tokio::test]
    async fn untracked_overflow_reports_missing_custody_without_changing_exit_status() {
        let output = tools(&std::env::temp_dir())
            .execute(ion_core::ToolInvocation::untracked(
                &ToolCall {
                    id: "bash".into(),
                    name: "bash".into(),
                    arguments: json!({"command":"head -c 70000 /dev/zero | tr '\\000' x"}),
                    raw_arguments: None,
                },
                CancellationToken::new(),
            ))
            .await;
        assert!(!output.is_error, "{}", output.value);
        assert_eq!(output.value["exit_code"], 0);
        assert_eq!(
            output.value["stdout"],
            format!(
                "{}{OUTPUT_GAP}{}",
                "x".repeat(OUTPUT_HEAD_BYTES),
                "x".repeat(MAX_OUTPUT_BYTES - OUTPUT_HEAD_BYTES)
            )
        );
        assert_eq!(output.value["stdout_complete"], true);
        assert_eq!(
            output.value["stdout_omitted_bytes"],
            70000 - MAX_OUTPUT_BYTES
        );
        assert_eq!(output.value["stdout_artifact"], Value::Null);
        assert!(output.artifacts.is_empty());
        assert!(
            output.value["stdout_artifact_error"]
                .as_str()
                .unwrap()
                .contains("explicit Session artifact sink")
        );
    }
    #[test]
    fn capture_joins_storage_before_and_after_eof_even_when_stopped() {
        use std::{
            pin::Pin,
            sync::{
                atomic::{AtomicUsize, Ordering},
                mpsc,
            },
            task::{Context, Poll},
        };
        use tokio::io::{AsyncRead, ReadBuf};
        struct ObservedRead {
            cursor: std::io::Cursor<Vec<u8>>,
            delivered: Arc<AtomicUsize>,
            eof: Option<tokio::sync::oneshot::Sender<()>>,
        }
        impl AsyncRead for ObservedRead {
            fn poll_read(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &mut ReadBuf<'_>,
            ) -> Poll<std::io::Result<()>> {
                let before = buf.filled().len();
                let result = Pin::new(&mut self.cursor).poll_read(cx, buf);
                if matches!(result, Poll::Ready(Ok(()))) {
                    let n = buf.filled().len() - before;
                    self.delivered.fetch_add(n, Ordering::SeqCst);
                    if n == 0
                        && let Some(eof) = self.eof.take()
                    {
                        let _ = eof.send(());
                    }
                }
                result
            }
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            for (at_eof, cancel) in [(false, false), (true, false), (false, true), (true, true)] {
                let owner = ArtifactFixture::new();
                let payload = [
                    b"x\n".repeat(if at_eof { 36864 } else { 524288 }),
                    b"END_MARKER\n".to_vec(),
                ]
                .concat();
                let delivered = Arc::new(AtomicUsize::new(0));
                // Sender Drop also releases the blocking thread during panic.
                let (release, gate) = mpsc::channel::<()>();
                let (entered_tx, entered) = tokio::sync::oneshot::channel();
                let blocker = tokio::task::spawn_blocking(move || {
                    let _ = entered_tx.send(());
                    let _ = gate.recv();
                });
                entered.await.unwrap();
                let (eof_tx, eof) = tokio::sync::oneshot::channel();
                let capture = OutputCapture::start(
                    &CaptureWindow::new(),
                    ObservedRead {
                        cursor: std::io::Cursor::new(payload.clone()),
                        delivered: delivered.clone(),
                        eof: Some(eof_tx),
                    },
                    Some(owner.sink()),
                    OutputStream::Stdout,
                    None,
                );
                let stop = CancellationToken::new();
                let trigger = stop.clone();
                let finishing = tokio::spawn(async move { capture.finish(&stop, false).await });
                if at_eof {
                    tokio::time::timeout(Duration::from_secs(2), eof)
                        .await
                        .unwrap()
                        .unwrap();
                } else {
                    tokio::time::timeout(Duration::from_secs(2), async {
                        while delivered.load(Ordering::SeqCst) < 262144 {
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .unwrap();
                }
                if cancel {
                    trigger.cancel();
                }
                tokio::time::sleep(POST_EXIT_OUTPUT_IDLE * 3).await;
                let before_release = delivered.load(Ordering::SeqCst);
                let premature = finishing.is_finished();
                drop(release);
                blocker.await.unwrap();
                let captured = tokio::time::timeout(Duration::from_secs(3), finishing)
                    .await
                    .unwrap()
                    .unwrap();
                assert!(
                    !premature,
                    "capture released queued storage: eof={at_eof}, cancel={cancel}"
                );
                let complete = !cancel || at_eof;
                assert_eq!(captured.complete, complete);
                assert_eq!(captured.full_error, None);
                let observed = if complete {
                    payload.as_slice()
                } else {
                    &payload[..before_release]
                };
                assert_eq!(captured.bytes, preview_bytes(observed));
                assert_eq!(
                    captured.omitted_bytes,
                    complete.then_some((observed.len() - MAX_OUTPUT_BYTES) as u64)
                );
                let reference = captured.artifact.unwrap();
                assert_eq!(reference.complete, complete);
                assert_eq!(reference.bytes, observed.len() as u64);
                assert_eq!(owner.bytes(&reference), observed);
            }
        });
    }
    #[tokio::test]
    async fn interrupted_capture_retries_and_fatal_pipe_errors_remain_visible() {
        use std::{
            io::ErrorKind,
            pin::Pin,
            task::{Context, Poll},
        };
        use tokio::io::{AsyncRead, ReadBuf};
        struct FaultThenTail {
            prefix: std::io::Cursor<Vec<u8>>,
            fault: Option<ErrorKind>,
            tail: std::io::Cursor<Vec<u8>>,
        }
        impl AsyncRead for FaultThenTail {
            fn poll_read(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &mut ReadBuf<'_>,
            ) -> Poll<std::io::Result<()>> {
                if self.prefix.position() < self.prefix.get_ref().len() as u64 {
                    return Pin::new(&mut self.prefix).poll_read(cx, buf);
                }
                if let Some(kind) = self.fault.take() {
                    return Poll::Ready(Err(std::io::Error::new(kind, "injected pipe fault")));
                }
                Pin::new(&mut self.tail).poll_read(cx, buf)
            }
        }
        let prefix = b"x\n".repeat(35000);
        let tail = b"END_MARKER\n";
        for kind in [ErrorKind::Interrupted, ErrorKind::Other] {
            let owner = ArtifactFixture::new();
            let captured = OutputCapture::start(
                &CaptureWindow::new(),
                FaultThenTail {
                    prefix: std::io::Cursor::new(prefix.clone()),
                    fault: Some(kind),
                    tail: std::io::Cursor::new(tail.to_vec()),
                },
                Some(owner.sink()),
                OutputStream::Stdout,
                None,
            )
            .finish(&CancellationToken::new(), false)
            .await;
            if kind == ErrorKind::Interrupted {
                let reference = captured.artifact.as_ref().unwrap();
                let saved = owner.bytes(reference);
                assert!(reference.complete);
                assert!(captured.complete, "an interrupted read is retryable");
                let payload = [prefix.as_slice(), tail].concat();
                assert_eq!(captured.bytes, preview_bytes(&payload));
                assert_eq!(
                    captured.omitted_bytes,
                    Some((payload.len() - MAX_OUTPUT_BYTES) as u64)
                );
                assert_eq!(saved, payload);
                assert_eq!(captured.full_error, None);
            } else {
                assert!(!captured.complete);
                assert_eq!(captured.omitted_bytes, None);
                let reference = captured.artifact.as_ref().unwrap();
                assert!(!reference.complete);
                assert_eq!(owner.bytes(reference), prefix);
                assert_eq!(captured.bytes, preview_bytes(&prefix));
                assert!(
                    captured
                        .full_error
                        .as_deref()
                        .is_some_and(|message| message.contains("injected pipe fault")),
                    "missing read failure: {:?}",
                    captured.full_error
                );
            }
        }
    }
    #[tokio::test]
    async fn partial_non_utf8_output_retains_the_observed_bytes() {
        use tokio::io::AsyncWriteExt;

        let owner = ArtifactFixture::new();
        let (reader, mut open_pipe) = tokio::io::duplex(32);
        let bytes = b"\xff\0\xc3";
        open_pipe.write_all(bytes).await.unwrap();
        // Simulate an exited command whose descendant still holds the pipe.
        let captured = OutputCapture::start(
            &CaptureWindow::new(),
            reader,
            Some(owner.sink()),
            OutputStream::Stdout,
            None,
        )
        .finish(&CancellationToken::new(), false)
        .await;
        drop(open_pipe);
        assert!(!captured.complete);
        assert_eq!(captured.omitted_bytes, None);
        assert!(captured.preview().1);
        let reference = captured.artifact.unwrap();
        assert!(!reference.complete);
        assert_eq!(owner.bytes(&reference), bytes);
    }

    #[tokio::test]
    async fn small_invalid_output_is_marked_and_preserved_without_failing_the_command() {
        for (command, expected, lossy) in [
            (
                "printf '\\377'; printf '\\376' >&2",
                vec![vec![0xff], vec![0xfe]],
                true,
            ),
            (
                "printf '\\357\\277\\275'; printf '\\357\\277\\275' >&2",
                vec!["\u{fffd}".as_bytes().to_vec(); 2],
                false,
            ),
        ] {
            let (output, owner) = run_exec(
                &std::env::temp_dir(),
                json!({"command": command}),
                CancellationToken::new(),
            )
            .await;
            let captures = ["stdout", "stderr"].map(|stream| {
                output.value[format!("{stream}_artifact")]
                    .as_u64()
                    .map(|index| {
                        let reference = &output.artifacts[index as usize];
                        assert!(reference.complete);
                        owner.bytes(reference)
                    })
            });
            assert!(!output.is_error, "{}", output.value);
            assert_eq!(output.value["exit_code"], 0);
            assert_eq!(
                fs::metadata(owner.session.file_path().unwrap())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
            for ((stream, expected), capture) in
                ["stdout", "stderr"].into_iter().zip(expected).zip(captures)
            {
                assert_eq!(output.value[format!("{stream}_lossy")], lossy);
                assert_eq!(output.value[format!("{stream}_complete")], true);
                assert_eq!(output.value[format!("{stream}_truncated")], false);
                assert_eq!(output.value[format!("{stream}_omitted_bytes")], 0);
                assert_eq!(
                    output.value[format!("{stream}_artifact_error")],
                    Value::Null
                );
                assert_eq!(output.value[stream], "\u{fffd}");
                assert_eq!(capture, lossy.then_some(expected));
            }
        }
    }

    #[tokio::test]
    async fn utf8_preview_cut_reports_decoding_loss_separately_from_omitted_bytes() {
        let (output, owner) = run_exec(
            &std::env::temp_dir(),
            json!({"command": "head -c 8191 /dev/zero | tr '\\000' x; printf '\\303\\251'; head -c 57344 /dev/zero | tr '\\000' x"}),
            CancellationToken::new(),
        )
        .await;
        let reference =
            &output.artifacts[output.value["stdout_artifact"].as_u64().unwrap() as usize];
        let capture = owner.bytes(reference);
        assert!(reference.complete);
        assert!(!output.is_error, "{}", output.value);
        assert!(
            std::str::from_utf8(&capture).is_ok(),
            "the full stream is valid UTF-8"
        );
        assert_eq!(output.value["stdout_lossy"], true);
        assert_eq!(output.value["stdout_complete"], true);
        assert_eq!(output.value["stdout_truncated"], true);
        assert_eq!(output.value["stdout_omitted_bytes"], 1);
        assert_eq!(
            output.value["stdout"],
            format!(
                "{}\u{fffd}{OUTPUT_GAP}{}",
                "x".repeat(OUTPUT_HEAD_BYTES - 1),
                "x".repeat(MAX_OUTPUT_BYTES - OUTPUT_HEAD_BYTES)
            )
        );
        assert_eq!(
            capture,
            [
                &vec![b'x'; OUTPUT_HEAD_BYTES - 1],
                b"\xc3\xa9".as_slice(),
                &vec![b'x'; MAX_OUTPUT_BYTES - OUTPUT_HEAD_BYTES]
            ]
            .concat()
        );
    }

    #[tokio::test]
    async fn long_command_output_keeps_raw_captures_and_lossy_previews() {
        let (output, owner) = run_exec(
            &std::env::temp_dir(),
            json!({"command":"yes x | head -c 70000; printf '\\377\\377\\000END_MARKER\\n'; yes e | head -c 70000 >&2; printf '\\377\\377\\000ERROR_MARKER\\n' >&2"}),
            CancellationToken::new(),
        )
        .await;
        let captures = [("stdout", 0), ("stderr", 1)].map(|(stream, index)| {
            assert_eq!(output.value[format!("{stream}_artifact")], index);
            let reference = &output.artifacts[index];
            assert_eq!(reference.label, stream);
            assert!(reference.complete);
            owner.bytes(reference)
        });
        assert!(!output.is_error, "{}", output.value);
        assert_eq!(output.value["exit_code"], 0);
        assert_eq!(output.value["cancelled"], false);
        assert_eq!(output.value["timed_out"], false);
        let expected_stdout = [b"x\n".repeat(35_000), b"\xff\xff\0END_MARKER\n".to_vec()].concat();
        let expected_stderr =
            [b"e\n".repeat(35_000), b"\xff\xff\0ERROR_MARKER\n".to_vec()].concat();
        for ((stream, expected), capture) in
            [("stdout", expected_stdout), ("stderr", expected_stderr)]
                .into_iter()
                .zip(captures)
        {
            assert_eq!(capture, expected);
            let path = output.value[format!("{stream}_file")].as_str().unwrap();
            let spilled = std::fs::read(path).unwrap();
            std::fs::remove_file(path).unwrap();
            assert_eq!(spilled, expected);
            assert_eq!(output.value[format!("{stream}_truncated")], true);
            assert_eq!(output.value[format!("{stream}_lossy")], true);
            assert_eq!(output.value[format!("{stream}_complete")], true);
            assert_eq!(
                output.value[format!("{stream}_artifact_error")],
                Value::Null
            );
            assert_eq!(
                output.value[format!("{stream}_omitted_bytes")],
                expected.len() - MAX_OUTPUT_BYTES
            );
            let head = &expected[..OUTPUT_HEAD_BYTES];
            let tail = &expected[expected.len() - (MAX_OUTPUT_BYTES - OUTPUT_HEAD_BYTES)..];
            let rendered = output.value[stream].as_str().unwrap();
            assert_eq!(
                rendered,
                format!(
                    "{}{OUTPUT_GAP}{}",
                    String::from_utf8_lossy(head),
                    String::from_utf8_lossy(tail)
                )
            );
            // Two invalid bytes expand to replacements; omission is measured
            // in raw bytes, never in this longer text representation.
            assert_eq!(rendered.len(), MAX_OUTPUT_BYTES + OUTPUT_GAP.len() + 4);
            assert!(rendered.contains('\0'));
            assert!(rendered.ends_with(if stream == "stdout" {
                "END_MARKER\n"
            } else {
                "ERROR_MARKER\n"
            }));
        }
    }
    #[tokio::test]
    async fn direct_exit_keeps_output_when_descendant_holds_pipe_open() {
        let (output, _owner) = run_exec(
            &std::env::temp_dir(),
            json!({"command":"sleep 3 & printf 'DIRECT_EXIT_MARKER\\n'"}),
            CancellationToken::new(),
        )
        .await;
        assert!(!output.is_error, "{}", output.value);
        assert_eq!(output.value["exit_code"], 0);
        assert_eq!(output.value["stdout"], "DIRECT_EXIT_MARKER\n");
        assert_eq!(output.value["stdout_complete"], false);
        assert_eq!(output.value["stdout_lossy"], false);
        assert_eq!(output.value["stdout_truncated"], true);
        assert_eq!(output.value["stdout_omitted_bytes"], Value::Null);
    }
    #[tokio::test]
    async fn incomplete_long_capture_retains_a_truthful_observed_prefix() {
        let (output, owner) = run_exec(
            &std::env::temp_dir(),
            json!({"command":"sleep 2 & yes x | head -c 70000"}),
            CancellationToken::new(),
        )
        .await;
        assert!(!output.is_error, "{}", output.value);
        assert_eq!(output.value["stdout_truncated"], true);
        assert_eq!(output.value["stdout_omitted_bytes"], Value::Null);
        let reference =
            &output.artifacts[output.value["stdout_artifact"].as_u64().unwrap() as usize];
        assert!(!reference.complete);
        assert_eq!(owner.bytes(reference), b"x\n".repeat(35000));
    }
    #[tokio::test(start_paused = true)]
    async fn post_exit_output_activity_keeps_both_pipes_open_until_idle() {
        use tokio::io::AsyncWriteExt;

        // Readable arrivals are deterministic on a paused clock. One pipe
        // produces regular chunks, while the other speaks well after its own
        // idle window. The quiet pipe must remain open in both directions.
        struct Pulse {
            next: std::pin::Pin<Box<tokio::time::Sleep>>,
            count: u8,
        }
        impl tokio::io::AsyncRead for Pulse {
            fn poll_read(
                mut self: std::pin::Pin<&mut Self>,
                cx: &mut std::task::Context<'_>,
                buf: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                use std::future::Future;
                if self.count == 24 {
                    return std::task::Poll::Ready(Ok(()));
                }
                if self.next.as_mut().poll(cx).is_pending() {
                    return std::task::Poll::Pending;
                }
                buf.put_slice(&[b'a' + self.count]);
                self.count += 1;
                self.next
                    .as_mut()
                    .reset(tokio::time::Instant::now() + POST_EXIT_OUTPUT_IDLE / 4);
                std::task::Poll::Ready(Ok(()))
            }
        }
        for (active, quiet) in [
            (OutputStream::Stdout, OutputStream::Stderr),
            (OutputStream::Stderr, OutputStream::Stdout),
        ] {
            let window = CaptureWindow::new();
            let pulse = Pulse {
                next: Box::pin(tokio::time::sleep(POST_EXIT_OUTPUT_IDLE / 4)),
                count: 0,
            };
            let (reader, mut writer) = tokio::io::duplex(64);
            let active = OutputCapture::start(&window, pulse, None, active, None);
            let quiet = OutputCapture::start(&window, reader, None, quiet, None);
            let stop = CancellationToken::new();
            let delayed = async move {
                writer.write_all(b"early\n").await.unwrap();
                tokio::time::sleep(POST_EXIT_OUTPUT_IDLE * 3).await;
                writer.write_all(b"late\n").await.unwrap();
            };
            let (active, quiet, ()) = tokio::time::timeout(Duration::from_secs(3), async {
                tokio::join!(
                    active.finish(&stop, false),
                    quiet.finish(&stop, false),
                    delayed
                )
            })
            .await
            .expect("active capture failed to settle");
            assert_eq!(active.bytes, (b'a'..=b'x').collect::<Vec<_>>());
            assert_eq!(quiet.bytes, b"early\nlate\n");
            assert!(active.complete && quiet.complete);
            assert_eq!(active.omitted_bytes, Some(0));
            assert_eq!(quiet.omitted_bytes, Some(0));
        }
    }
    #[tokio::test]
    async fn cancellation_stops_post_exit_capture() {
        // A periodic native writer can exceed the idle deadline before a timer
        // cancels it. Trigger cancellation from an actual read instead, while
        // acquisition is provably active and normal direct-exit drain has begun.
        struct CancelAfterRead {
            stop: CancellationToken,
            read: bool,
        }
        impl tokio::io::AsyncRead for CancelAfterRead {
            fn poll_read(
                mut self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
                buf: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                if self.read {
                    return std::task::Poll::Pending;
                }
                buf.put_slice(b"x");
                self.read = true;
                self.stop.cancel();
                std::task::Poll::Ready(Ok(()))
            }
        }
        let stop = CancellationToken::new();
        let reader = CancelAfterRead {
            stop: stop.clone(),
            read: false,
        };
        let output = tokio::time::timeout(
            Duration::from_secs(2),
            OutputCapture::start(
                &CaptureWindow::new(),
                reader,
                None,
                OutputStream::Stdout,
                None,
            )
            .finish(&stop, false),
        )
        .await
        .expect("post-exit capture ignored cancellation");
        assert!(!output.complete);
        assert_eq!(output.omitted_bytes, None);
        assert_eq!(output.bytes, b"x");
    }
    #[tokio::test]
    async fn cancelled_capture_does_not_follow_endless_output() {
        use tokio::io::AsyncWriteExt;

        let (reader, mut writer) = tokio::io::duplex(64);
        let writer_task = tokio::spawn(async move {
            loop {
                if writer.write_all(b"x").await.is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        let stop = CancellationToken::new();
        stop.cancel();
        let output = tokio::time::timeout(
            Duration::from_millis(500),
            OutputCapture::start(
                &CaptureWindow::new(),
                reader,
                None,
                OutputStream::Stdout,
                None,
            )
            .finish(&stop, true),
        )
        .await;
        writer_task.abort();
        let _ = writer_task.await;
        let captured = output.expect("cancelled capture followed endless output");
        assert!(!captured.complete);
        assert!(!captured.bytes.is_empty());
    }
    #[tokio::test]
    async fn stopped_capture_bounds_continuously_ready_output() {
        let captured = tokio::time::timeout(
            Duration::from_secs(2),
            OutputCapture::start(
                &CaptureWindow::new(),
                tokio::io::repeat(b'x'),
                None,
                OutputStream::Stdout,
                None,
            )
            .finish(&CancellationToken::new(), true),
        )
        .await
        .expect("stopped capture followed continuously ready output");
        assert!(!captured.complete);
        assert_eq!(captured.bytes, vec![b'x'; MAX_OUTPUT_BYTES]);
        assert_eq!(captured.omitted_bytes, None);
        assert_eq!(captured.artifact, None);
        assert!(
            captured
                .full_error
                .unwrap()
                .contains("explicit Session artifact sink")
        );
    }
    async fn native_state(pid: &str) -> String {
        let output = tokio::process::Command::new("ps")
            .args(["-o", "stat=", "-p", pid.trim()])
            .output()
            .await
            .unwrap();
        assert!(matches!(output.status.code(), Some(0 | 1)), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        String::from_utf8(output.stdout).unwrap().trim().into()
    }

    async fn survivor_state(pid: &str) -> Option<String> {
        // SIGKILL requests exit; it does not join arbitrary grandchildren.
        // Allow signal delivery, and exclude Linux orphan zombies, which are
        // still visible to kill(pid, 0) but cannot execute further work.
        let until = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let state = native_state(pid).await;
            if state.is_empty() || state.starts_with('Z') {
                return None;
            }
            if tokio::time::Instant::now() >= until {
                return Some(state);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn cancellation_ready_with_output_completion_still_stops_the_reserved_group() {
        let root = std::env::temp_dir().join(format!("ion-stop-eof-{}", uuid::Uuid::now_v7()));
        fs::create_dir(&root).unwrap();
        let stop = CancellationToken::new();
        let command = "printf %s $$ > root.pid; sh -c 'trap \"\" TERM; printf %s $$ > descendant.pid; touch ready; while [ ! -e close ]; do sleep 0.01; done; exec >/dev/null 2>&1; touch closed; exec sleep 30' & while [ ! -e ready ]; do sleep 0.01; done; exit 0";
        let run = run_exec(&root, json!({"command": command}), stop.clone());
        tokio::pin!(run);
        assert!(run.as_mut().now_or_never().is_none());
        tokio::time::timeout(Duration::from_secs(3), async {
            while !root.join("ready").exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let pid = fs::read_to_string(root.join("root.pid")).unwrap();
            loop {
                if native_state(&pid).await.starts_with('Z') {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        // Advance the actual driver from exit observation into capture waits,
        // then withhold its polling while its independently spawned readers
        // see EOF. Cancellation is ready when that same select is polled again.
        assert!(run.as_mut().now_or_never().is_none());
        fs::write(root.join("close"), b"").unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while !root.join("closed").exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            tokio::task::yield_now().await;
        })
        .await
        .unwrap();
        stop.cancel();
        let result = tokio::time::timeout(Duration::from_secs(3), run).await;
        let descendant = fs::read_to_string(root.join("descendant.pid")).unwrap();
        let pid = Pid::from_raw(descendant.parse().unwrap()).unwrap();
        let survivor = survivor_state(&descendant).await;
        if survivor.is_some() {
            let _ = rustix::process::kill_process(pid, Signal::KILL);
        }
        fs::remove_dir_all(&root).unwrap();
        let (output, _owner) = result.unwrap();
        assert!(output.is_error);
        assert_eq!(output.value["cancelled"], true);
        assert_eq!(output.value["exit_code"], 0);
        assert_eq!(output.value["wait_error"], Value::Null);
        assert!(
            survivor.is_none(),
            "cancellation lost to completed output: {survivor:?}"
        );
    }

    #[tokio::test]
    async fn shell_stop_terminates_term_resistant_group_members_before_and_after_direct_exit() {
        for (direct_exits, graceful_root) in [(false, false), (true, false), (false, true)] {
            for cancel in [false, true] {
                let root =
                    std::env::temp_dir().join(format!("ion-stop-group-{}", uuid::Uuid::now_v7()));
                fs::create_dir(&root).unwrap();
                let command = format!(
                    "printf %s $$ > root.pid; {} sh -c 'trap \"\" TERM PIPE; printf %s $$ > descendant.pid; printf x >&2; touch ready; while :; do printf x >&2; done' & while [ ! -e ready ]; do sleep 0.01; done; {}",
                    if graceful_root {
                        "trap 'printf ROOT_CLEANUP; exit 0' TERM;"
                    } else {
                        ""
                    },
                    if direct_exits {
                        "exit 0"
                    } else if graceful_root {
                        "wait"
                    } else {
                        "exec sleep 30"
                    }
                );
                let stop = CancellationToken::new();
                let trigger = stop.clone();
                let work = async {
                    let catalog = tools(&root);
                    let call = ToolCall {
                        id: "stop-group".into(),
                        name: "bash".into(),
                        arguments: json!({"command": command, "timeout": if cancel { 30 } else { 1 }}),
                        raw_arguments: None,
                    };
                    // Continuous ready output cannot accidentally hit the idle
                    // cutoff. No artifact sink: this lifecycle fixture retains
                    // only the bounded preview, not an unbounded test database.
                    let run = catalog.execute(ion_core::ToolInvocation::untracked(&call, stop));
                    let cancel_when_ready = async {
                        if cancel {
                            while !root.join("ready").exists() {
                                tokio::time::sleep(Duration::from_millis(5)).await;
                            }
                            if direct_exits {
                                let root_pid = fs::read_to_string(root.join("root.pid")).unwrap();
                                loop {
                                    if native_state(&root_pid).await.starts_with('Z') {
                                        break;
                                    }
                                    tokio::time::sleep(Duration::from_millis(5)).await;
                                }
                            }
                            trigger.cancel();
                        }
                    };
                    tokio::join!(run, cancel_when_ready).0
                };
                let result = tokio::time::timeout(Duration::from_secs(5), work).await;
                let descendant = fs::read_to_string(root.join("descendant.pid"))
                    .unwrap()
                    .parse::<i32>()
                    .unwrap();
                let pid = Pid::from_raw(descendant).unwrap();
                let survivor = survivor_state(&descendant.to_string()).await;
                // Always clean the original-red survivor before asserting.
                if survivor.is_some() {
                    let _ = rustix::process::kill_process(pid, Signal::KILL);
                }
                fs::remove_dir_all(&root).unwrap();
                let output = result.expect("command stop did not settle");
                assert!(output.is_error, "{}", output.value);
                assert_eq!(output.value["cancelled"], cancel);
                assert_eq!(output.value["timed_out"], !cancel);
                assert_eq!(output.value["wait_error"], Value::Null);
                assert_eq!(
                    output.value["exit_code"],
                    if direct_exits || graceful_root {
                        json!(0)
                    } else {
                        Value::Null
                    }
                );
                assert_eq!(
                    output.value["signal"],
                    if direct_exits || graceful_root {
                        Value::Null
                    } else {
                        json!(15)
                    }
                );
                if graceful_root {
                    assert_eq!(output.value["stdout"], "ROOT_CLEANUP");
                }
                assert!(!output.value["stderr"].as_str().unwrap().is_empty());
                let complete = output.value["stderr_complete"].as_bool().unwrap();
                // Killing every pipe holder can now expose EOF. A cancelled
                // acquisition may instead stop first; neither may invent EOF.
                let omitted = output.value["stderr_omitted_bytes"].as_u64();
                assert_eq!(omitted.is_some(), complete);
                assert_eq!(
                    output.value["stderr_truncated"],
                    !complete || omitted != Some(0)
                );
                assert!(
                    survivor.is_none(),
                    "same-group descendant survived: direct_exits={direct_exits}, graceful_root={graceful_root}, cancel={cancel}, state={survivor:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn shell_timeout_is_opt_in_and_accepts_long_explicit_limits() {
        for args in [
            json!({"command":"printf ok"}),
            json!({"command":"printf ok","timeout":600}),
        ] {
            let (output, _owner) =
                run_exec(&std::env::temp_dir(), args, CancellationToken::new()).await;
            assert!(!output.is_error, "{}", output.value);
            assert_eq!(output.value["stdout"], "ok");
        }
    }

    #[tokio::test]
    async fn shell_uses_bash_when_available() {
        if !Path::new("/bin/bash").is_file() {
            return;
        }
        let (output, _owner) = run_exec(
            &std::env::temp_dir(),
            json!({"command":"set -o pipefail; false | true"}),
            CancellationToken::new(),
        )
        .await;
        assert_eq!(output.value["exit_code"], 1);
        assert!(output.is_error);
    }
}
