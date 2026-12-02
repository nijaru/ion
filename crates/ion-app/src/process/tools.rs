//! Strict model-facing process actions over the captured live supervisor.
use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

use base64::Engine;
use ion_ai::BoxFuture;
use ion_core::{
    ToolActivityKind, ToolDefinition, ToolExecutor, ToolExposure, ToolInvocation, ToolOrigin,
    ToolOutput, ToolPresentation, ToolRegistration, ToolSource,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{
    Backend, Capture, Entry, JoinGate, MAX_INPUT_BYTES, ProcessOwner,
    driver::{self, InputRequest, ProcessState, ResizeRequest, StartReceipt, StatusView},
    screen::{Dimensions, MAX_ROWS, MAX_SCREEN_PAGE_ROWS},
    unavailable,
};

const MAX_COMMAND_BYTES: usize = 65_536;
const DEFAULT_READ_BYTES: usize = 16_384;
const MAX_READ_BYTES: usize = 65_536;
const DEFAULT_WAIT_MS: u64 = 1_000;
const MAX_WAIT_MS: u64 = 30_000;

/// Process controls bound to one canonical working directory and shared owner.
pub struct ProcessTools {
    cwd: PathBuf,
    owner: Arc<ProcessOwner>,
    environment: Arc<crate::CommandEnvironment>,
    completions: Option<Arc<crate::completion::CompletionRegistry>>,
}

impl ProcessTools {
    pub fn new(cwd: impl AsRef<Path>, owner: Arc<ProcessOwner>) -> io::Result<Self> {
        Self::with_environment(cwd, owner, Arc::new(crate::CommandEnvironment::inherited()))
    }

    pub fn with_environment(
        cwd: impl AsRef<Path>,
        owner: Arc<ProcessOwner>,
        environment: Arc<crate::CommandEnvironment>,
    ) -> io::Result<Self> {
        let cwd = cwd.as_ref().canonicalize()?;
        if !cwd.is_dir() {
            return Err(io::Error::other("working directory is not a directory"));
        }
        Ok(Self {
            cwd,
            owner,
            environment,
            completions: None,
        })
    }

    pub(crate) fn with_completions(
        mut self,
        completions: Arc<crate::completion::CompletionRegistry>,
    ) -> Self {
        self.completions = Some(completions);
        self
    }

    fn reserve_completion(
        &self,
        origin: ToolOrigin,
    ) -> anyhow::Result<Arc<ion_core::CompletionPermit>> {
        let registry = self.completions.as_ref().ok_or_else(|| {
            anyhow::anyhow!("process notification requires a receiving coding Session")
        })?;
        let target = registry.parent_target(origin)?.ok_or_else(|| {
            anyhow::anyhow!("process notification requires a receiving coding Session")
        })?;
        Ok(Arc::new(target.reserve()?))
    }
}

impl ToolSource for ProcessTools {
    fn registrations(self: Arc<Self>) -> Vec<ToolRegistration> {
        vec![ToolRegistration::new(
            ToolDefinition {
                result_schema: None,
                spec: ion_ai::ToolSpec {
                    name: "process".into(),
                    description: "Start and control a program with host permissions. start returns a Session-scoped UUID after spawn, not readiness. Programs can outlive a Turn but are not durable; child Session handles do not transfer to the parent. Set notify:true to request a completion notice under the receiving Session's policy after the program and capture join; do not poll while waiting for a wake. Pipe (default) has separate stdout/stderr and supports eof. PTY merges output into terminal, supports screen and resize, and uses terminal input such as Ctrl-D rather than eof. read pages a rolling output window: pass next_offset as offset per stream, until caught up to total_bytes. complete means EOF observed, not no gaps; check gap_bytes and capture_error. write reports actual delivery, which can be partial; a human attachment blocks writes and resize. wait observes exit without killing the program, even on timeout. close requests a process-group stop and joins; detached descendants may survive. acknowledge frees a joined slot.".into(),
                    input_schema: json!({"type":"object","oneOf":[
                        {"type":"object","additionalProperties":false,"required":["action","command"],"properties":{"action":{"const":"start"},"command":{"type":"string","minLength":1,"maxLength":65536},"backend":{"enum":["pipe","pty"]},"notify":{"type":"boolean","default":false},"rows":{"type":"integer","minimum":1,"maximum":200},"columns":{"type":"integer","minimum":1,"maximum":400}}},
                        {"type":"object","additionalProperties":false,"required":["action"],"properties":{"action":{"const":"list"}}},
                        {"type":"object","additionalProperties":false,"required":["action","id"],"properties":{"action":{"const":"inspect"},"id":{"type":"string","format":"uuid"}}},
                        {"type":"object","additionalProperties":false,"required":["action","id"],"properties":{"action":{"const":"wait"},"id":{"type":"string","format":"uuid"},"timeout_ms":{"type":"integer","minimum":1,"maximum":MAX_WAIT_MS,"default":DEFAULT_WAIT_MS}}},
                        {"type":"object","additionalProperties":false,"required":["action","id"],"properties":{"action":{"const":"read"},"id":{"type":"string","format":"uuid"},"stream":{"enum":["stdout","stderr","terminal"],"description":"Defaults to stdout for pipe or terminal for PTY."},"offset":{"type":"integer","minimum":0,"default":0,"description":"Raw byte offset, not a character count."},"limit":{"type":"integer","minimum":1,"maximum":MAX_READ_BYTES,"default":DEFAULT_READ_BYTES},"encoding":{"enum":["utf8","base64"],"default":"utf8","description":"Use base64 for exact bytes, including UTF-8 split across pages."}}},
                        {"type":"object","additionalProperties":false,"required":["action","id"],"properties":{"action":{"const":"screen"},"id":{"type":"string","format":"uuid"},"row":{"type":"integer","minimum":0,"maximum":199},"rows":{"type":"integer","minimum":1,"maximum":64}}},
                        {"type":"object","additionalProperties":false,"required":["action","id","rows","columns"],"properties":{"action":{"const":"resize"},"id":{"type":"string","format":"uuid"},"rows":{"type":"integer","minimum":1,"maximum":200},"columns":{"type":"integer","minimum":1,"maximum":400}}},
                        {"type":"object","additionalProperties":false,"required":["action","id","data"],"properties":{"action":{"const":"write"},"id":{"type":"string","format":"uuid"},"data":{"type":"string","maxLength":MAX_INPUT_BYTES}}},
                        {"type":"object","additionalProperties":false,"required":["action","id"],"properties":{"action":{"const":"eof"},"id":{"type":"string","format":"uuid"}}},
                        {"type":"object","additionalProperties":false,"required":["action","id"],"properties":{"action":{"const":"close"},"id":{"type":"string","format":"uuid"}}},
                        {"type":"object","additionalProperties":false,"required":["action","id"],"properties":{"action":{"const":"acknowledge"},"id":{"type":"string","format":"uuid"}}}
                    ]}),
                },
                presentation: ToolPresentation::argument(ToolActivityKind::Command, "command"),
                exposure: ToolExposure::Direct,
            },
            self,
        )]
    }
}

impl ToolExecutor for ProcessTools {
    fn execute<'a>(&'a self, invocation: ToolInvocation<'a>) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let Some(origin) = invocation.origin() else {
                return error("process requires an admitted Core invocation");
            };
            let action: Action = match serde_json::from_value(invocation.call().arguments.clone()) {
                Ok(action) => action,
                Err(failure) => return error(format!("invalid process arguments: {failure}")),
            };
            let stop = invocation.stop().clone();
            match action {
                Action::Start(start) => self.start(origin, start, stop).await,
                Action::List => self.list(origin).await,
                Action::Inspect { id } => match self.owner.scoped(origin, &self.cwd, id).await {
                    Ok(entry) => success(entry.state, entry.gate, json!({})),
                    Err(failure) => error(failure),
                },
                Action::Wait { id, timeout_ms } => {
                    let timeout = timeout_ms.unwrap_or(DEFAULT_WAIT_MS);
                    if timeout == 0 || timeout > MAX_WAIT_MS {
                        return error("wait timeout_ms must be 1..=30000");
                    }
                    self.wait(origin, id, timeout, stop).await
                }
                Action::Read {
                    id,
                    stream,
                    offset,
                    limit,
                    encoding,
                } => {
                    let limit = limit.unwrap_or(DEFAULT_READ_BYTES as u64);
                    if limit == 0 || limit > MAX_READ_BYTES as u64 {
                        return error("read limit must be 1..=65536");
                    }
                    self.read(
                        origin,
                        id,
                        stream,
                        offset.unwrap_or(0),
                        limit as usize,
                        encoding.unwrap_or(Encoding::Utf8),
                    )
                    .await
                }
                Action::Screen { id, row, rows } => {
                    let row = row.unwrap_or(0);
                    let rows = rows.unwrap_or(24);
                    if row >= MAX_ROWS {
                        return error(format!("screen row must be 0..{}", MAX_ROWS - 1));
                    }
                    if rows == 0 || rows > MAX_SCREEN_PAGE_ROWS {
                        return error(format!("screen rows must be 1..={MAX_SCREEN_PAGE_ROWS}"));
                    }
                    self.screen(origin, id, row, rows).await
                }
                Action::Resize { id, rows, columns } => {
                    let dimensions = match Dimensions::new(rows, columns) {
                        Ok(dimensions) => dimensions,
                        Err(failure) => return error(failure),
                    };
                    self.resize(origin, id, dimensions, stop).await
                }
                Action::Write { id, data } => {
                    if data.len() > MAX_INPUT_BYTES {
                        return error(format!("write data exceeds {MAX_INPUT_BYTES} UTF-8 bytes"));
                    }
                    self.input(origin, id, Some(data.into_bytes()), stop).await
                }
                Action::Eof { id } => self.eof(origin, id, stop).await,
                Action::Close { id } => self.close(origin, id, stop).await,
                Action::Acknowledge { id } => self.acknowledge(origin, id).await,
            }
        })
    }
}

impl ProcessTools {
    async fn start(&self, origin: ToolOrigin, start: Start, stop: CancellationToken) -> ToolOutput {
        let Start {
            command,
            backend,
            rows,
            columns,
            notify,
        } = start;
        let backend = backend.unwrap_or(Backend::Pipe);
        let dimensions = match backend {
            Backend::Pipe => {
                if rows.is_some() || columns.is_some() {
                    return error("pipe backend does not accept terminal dimensions");
                }
                None
            }
            Backend::Pty => match Dimensions::new(
                rows.unwrap_or(super::screen::DEFAULT_ROWS),
                columns.unwrap_or(super::screen::DEFAULT_COLUMNS),
            ) {
                Ok(dimensions) => Some(dimensions),
                Err(failure) => return error(failure),
            },
        };
        if command.is_empty() || command.len() > MAX_COMMAND_BYTES || command.contains('\0') {
            return error("invalid process command");
        }
        if stop.is_cancelled() {
            return error("cancelled before process start");
        }
        let completion = if notify {
            match self.reserve_completion(origin) {
                Ok(permit) => Some(permit),
                Err(failure) => return error(failure.to_string()),
            }
        } else {
            None
        };
        let id = Uuid::now_v7();
        let state = Arc::new(ProcessState::new(
            id,
            self.cwd.clone(),
            command,
            backend,
            dimensions,
            self.environment.clone(),
        ));
        let (go_tx, go_rx) = oneshot::channel();
        let (receipt_tx, receipt_rx) = oneshot::channel();
        let gate = {
            let mut entries = self.owner.entries.lock().await;
            if self.owner.closed() {
                return error("process owner is closed");
            }
            if entries.len() >= self.owner.capacity {
                return error("process capacity is full; acknowledge joined results");
            }
            let handle = tokio::spawn(driver::run(
                state.clone(),
                go_rx,
                receipt_tx,
                stop.clone(),
                self.owner.stop.clone(),
            ));
            let handle = match &completion {
                Some(permit) => JoinGate::observe(
                    handle,
                    state.clone(),
                    origin.session(),
                    permit.clone(),
                    self.owner.stop.clone(),
                ),
                None => handle,
            };
            let gate = Arc::new(JoinGate::new(state.clone(), handle));
            let entry = Entry {
                session: origin.session(),
                cwd: self.cwd.clone(),
                state: state.clone(),
                gate: gate.clone(),
                completion,
            };
            entries.insert(id, entry);
            gate
        };
        // Registration and the retained task precede every spawn effect.
        let _ = go_tx.send(());
        let receipt = tokio::select! {
            biased;
            () = stop.cancelled() => {
                state.stop.cancel();
                let joined = gate.join().await;
                return cancellation_output(
                    &state,
                    &gate,
                    joined.err(),
                    "process start cancelled while waiting for spawn receipt; stop and join completed",
                );
            }
            receipt = receipt_rx => receipt,
        };
        match receipt {
            Ok(StartReceipt::Started) => success(state, gate, json!({})),
            Ok(StartReceipt::Failed(failure)) => {
                let failure = match gate.join().await {
                    Ok(()) => failure,
                    Err(error) => format!("{failure}; supervision failed: {error}"),
                };
                let mut output = snapshot(&state, &gate);
                output["error"] = json!(failure);
                ToolOutput {
                    artifacts: Vec::new(),
                    value: output,
                    images: Vec::new(),
                    is_error: true,
                }
            }
            Ok(StartReceipt::Cancelled) => {
                let joined = gate.join().await;
                cancellation_output(
                    &state,
                    &gate,
                    joined.err(),
                    "process start cancelled before spawn; no process effect was started",
                )
            }
            Err(_) => {
                let joined = gate.join().await;
                cancellation_output(
                    &state,
                    &gate,
                    joined
                        .err()
                        .or_else(|| Some("start receipt was lost".into())),
                    "process start supervision ended without a receipt",
                )
            }
        }
    }

    async fn list(&self, origin: ToolOrigin) -> ToolOutput {
        let entries = self.owner.entries.lock().await;
        let mut processes = entries
            .values()
            .filter(|entry| entry.session == origin.session() && entry.cwd == self.cwd)
            .map(|entry| snapshot(&entry.state, &entry.gate))
            .collect::<Vec<_>>();
        processes.sort_by_key(|process| {
            process["id"]
                .as_str()
                .and_then(|id| Uuid::parse_str(id).ok())
        });
        success_value(json!({"processes":processes}))
    }

    async fn wait(
        &self,
        origin: ToolOrigin,
        id: Uuid,
        timeout_ms: u64,
        stop: CancellationToken,
    ) -> ToolOutput {
        let entry = match self.owner.scoped(origin, &self.cwd, id).await {
            Ok(entry) => entry,
            Err(failure) => return error(failure),
        };
        let mut timed_out = false;
        let mut cancelled = false;
        let result = tokio::select! {
            biased;
            result = entry.gate.join() => Some(result),
            () = tokio::time::sleep(std::time::Duration::from_millis(timeout_ms)) => {
                timed_out = true;
                None
            }
            () = stop.cancelled() => {
                cancelled = true;
                None
            }
        };
        let supervision_error = result
            .as_ref()
            .and_then(|result| result.as_ref().err().cloned());
        let mut output = snapshot(&entry.state, &entry.gate);
        output["timed_out"] = json!(timed_out);
        output["cancelled"] = json!(cancelled);
        if let Some(error) = supervision_error {
            output["error"] = json!(error);
        }
        ToolOutput {
            artifacts: Vec::new(),
            value: output,
            images: Vec::new(),
            is_error: cancelled || result.is_some_and(|result| result.is_err()),
        }
    }

    async fn read(
        &self,
        origin: ToolOrigin,
        id: Uuid,
        stream: Option<Stream>,
        offset: u64,
        limit: usize,
        encoding: Encoding,
    ) -> ToolOutput {
        let entry = match self.owner.scoped(origin, &self.cwd, id).await {
            Ok(entry) => entry,
            Err(failure) => return error(failure),
        };
        let stream = stream.unwrap_or(match entry.state.backend {
            Backend::Pipe => Stream::Stdout,
            Backend::Pty => Stream::Terminal,
        });
        let (ring, stream_name) = match (&entry.state.capture, stream) {
            (Capture::Pipe { stdout, .. }, Stream::Stdout) => (stdout, "stdout"),
            (Capture::Pipe { stderr, .. }, Stream::Stderr) => (stderr, "stderr"),
            (Capture::Pty { raw, .. }, Stream::Terminal) => (raw, "terminal"),
            (Capture::Pipe { .. }, Stream::Terminal) => {
                return error("terminal stream is only available for PTY programs");
            }
            (Capture::Pty { .. }, Stream::Stdout | Stream::Stderr) => {
                return error("PTY output is a merged terminal stream; use stream 'terminal'");
            }
        };
        let window = match ring.read(offset, limit, MAX_READ_BYTES) {
            Ok(window) => window,
            Err(failure) => return error(failure),
        };
        let mut output = json!({
            "id": id,
            "stream": stream_name,
            "first_available": window.first_available,
            "offset": window.offset,
            "next_offset": window.next_offset,
            "total_bytes": window.meta.total_bytes,
            "gap_bytes": window.gap_bytes,
            "complete": window.meta.complete,
            "capture_error": window.meta.capture_error,
            "captured_bytes": window.bytes.len(),
        });
        match encoding {
            Encoding::Utf8 => {
                let lossy = std::str::from_utf8(&window.bytes).is_err();
                output["encoding"] = json!("utf8");
                output["text"] = json!(String::from_utf8_lossy(&window.bytes));
                output["lossy"] = json!(lossy);
            }
            Encoding::Base64 => {
                output["encoding"] = json!("base64");
                output["base64"] =
                    json!(base64::engine::general_purpose::STANDARD.encode(&window.bytes));
            }
        }
        success_value(output)
    }

    async fn screen(&self, origin: ToolOrigin, id: Uuid, row: u16, rows: u16) -> ToolOutput {
        let entry = match self.owner.scoped(origin, &self.cwd, id).await {
            Ok(entry) => entry,
            Err(failure) => return error(failure),
        };
        let Capture::Pty { screen, .. } = &entry.state.capture else {
            return error("screen projection is only available for PTY programs");
        };
        let page = match screen.page(row, rows) {
            Ok(page) => page,
            Err(failure) => return error(failure),
        };
        let meta = page.meta;
        success_value(json!({
            "id": id,
            "backend": "pty",
            "start_row": page.start_row,
            "next_row": page.next_row,
            "visible_rows": page.visible_rows,
            "text": page.text,
            "revision": meta.revision,
            "source_bytes": meta.source_bytes,
            "rows": meta.rows,
            "columns": meta.columns,
            "cursor_base": 0,
            "cursor_row": meta.cursor_row,
            "cursor_column": meta.cursor_column,
            "cursor_visible": meta.cursor_visible,
            "alternate_screen": meta.alternate_screen,
            "application_cursor": meta.application_cursor,
            "application_keypad": meta.application_keypad,
            "bracketed_paste": meta.bracketed_paste,
            "mouse_protocol_mode": meta.mouse_protocol_mode,
            "mouse_protocol_encoding": meta.mouse_protocol_encoding,
        }))
    }

    async fn resize(
        &self,
        origin: ToolOrigin,
        id: Uuid,
        dimensions: Dimensions,
        stop: CancellationToken,
    ) -> ToolOutput {
        let entry = match self.owner.scoped(origin, &self.cwd, id).await {
            Ok(entry) => entry,
            Err(failure) => return error(failure),
        };
        if entry.state.backend != Backend::Pty {
            return error("terminal resize is only available for PTY programs");
        }
        if entry.state.lease_owner().is_some() {
            return error(
                "terminal resize is owned by an attached human; detach the view before model resize",
            );
        }
        let Some(sender) = entry.state.resize() else {
            return error("process terminal is not live");
        };
        let (reply, reply_rx) = oneshot::channel();
        let request = ResizeRequest { dimensions, reply };
        tokio::select! {
            biased;
            () = stop.cancelled() => {
                return error_value(json!({
                    "id": id, "cancelled": true, "enqueued": false,
                    "error": "resize request cancelled before enqueue",
                }));
            }
            result = sender.send(request) => {
                if result.is_err() {
                    return error("process terminal is not live");
                }
            }
        }
        let result = tokio::select! {
            biased;
            result = reply_rx => result,
            () = stop.cancelled() => {
                return error_value(json!({
                    "id": id, "cancelled": true, "enqueued": true,
                    "delivery_unknown": true,
                    "error": "resize request cancelled after enqueue; result is unknown",
                }));
            }
        };
        match result {
            Ok(Ok(())) => success(
                entry.state,
                entry.gate,
                json!({
                    "resized": true,
                    "rows": dimensions.rows,
                    "columns": dimensions.columns,
                }),
            ),
            Ok(Err(failure)) => error_value(json!({
                "id": id, "resized": false, "error": failure,
            })),
            Err(_) => error_value(json!({
                "id": id, "resized": Value::Null, "delivery_unknown": true,
                "error": "terminal driver ended without acknowledging resize",
            })),
        }
    }

    async fn eof(&self, origin: ToolOrigin, id: Uuid, stop: CancellationToken) -> ToolOutput {
        let entry = match self.owner.scoped(origin, &self.cwd, id).await {
            Ok(entry) => entry,
            Err(failure) => return error(failure),
        };
        match entry.state.backend {
            Backend::Pipe => self.input(origin, id, None, stop).await,
            Backend::Pty => error(
                "PTY EOF is terminal input interpreted by the line discipline, not a half-close; \
                 write byte 0x04 (Ctrl-D) instead",
            ),
        }
    }

    async fn input(
        &self,
        origin: ToolOrigin,
        id: Uuid,
        data: Option<Vec<u8>>,
        stop: CancellationToken,
    ) -> ToolOutput {
        let entry = match self.owner.scoped(origin, &self.cwd, id).await {
            Ok(entry) => entry,
            Err(failure) => return error(failure),
        };
        if entry.state.lease_owner().is_some() {
            return error(
                "terminal input is owned by an attached human; detach the view before model writes",
            );
        }
        let Some(sender) = entry.state.input() else {
            return error("process input is not available (not started or already joined)");
        };
        let (reply, reply_rx) = oneshot::channel();
        let is_eof = data.is_none();
        let request = InputRequest {
            data,
            stop: stop.clone(),
            reply,
        };
        tokio::select! {
            biased;
            () = stop.cancelled() => {
                return error_value(json!({
                    "id": id, "bytes_written": 0, "cancelled": true,
                    "enqueued": false, "error": "input request cancelled before enqueue",
                }));
            }
            result = sender.send(request) => {
                if result.is_err() {
                    return error("process input is not available (writer already joined)");
                }
            }
        }
        match reply_rx.await {
            Ok(ack) => {
                let mut output = json!({
                    "id": id,
                    "bytes_written": ack.bytes_written,
                    "cancelled": ack.cancelled,
                    "enqueued": true,
                });
                if let Some(failure) = &ack.error {
                    output["error"] = json!(failure);
                }
                ToolOutput {
                    artifacts: Vec::new(),
                    value: output,
                    images: Vec::new(),
                    is_error: ack.cancelled || ack.error.is_some(),
                }
            }
            Err(_) => {
                let input_error = if !is_eof {
                    "process input writer ended without acknowledgement; delivery is unknown"
                } else {
                    "process input writer ended without acknowledging EOF"
                };
                error_value(json!({
                    "id": id, "bytes_written": Value::Null, "enqueued": true,
                    "delivery_unknown": true, "error": input_error,
                }))
            }
        }
    }

    async fn close(&self, origin: ToolOrigin, id: Uuid, stop: CancellationToken) -> ToolOutput {
        let entry = match self.owner.scoped(origin, &self.cwd, id).await {
            Ok(entry) => entry,
            Err(failure) => return error(failure),
        };
        if let Some(completion) = &entry.completion {
            completion.withdraw();
        }
        entry.state.stop.cancel();
        let cancelled = tokio::select! {
            biased;
            result = entry.gate.join() => {
                if let Err(error) = result {
                    let mut output = snapshot(&entry.state, &entry.gate);
                    output["cancelled"] = json!(false);
                    output["error"] = json!(error);
                    return ToolOutput {
                        artifacts: Vec::new(), value: output, images: Vec::new(), is_error: true };
                }
                false
            }
            () = stop.cancelled() => true,
        };
        let mut output = snapshot(&entry.state, &entry.gate);
        output["cancelled"] = json!(cancelled);
        ToolOutput {
            artifacts: Vec::new(),
            value: output,
            images: Vec::new(),
            is_error: cancelled,
        }
    }

    async fn acknowledge(&self, origin: ToolOrigin, id: Uuid) -> ToolOutput {
        let entry = match self.owner.scoped(origin, &self.cwd, id).await {
            Ok(entry) => entry,
            Err(failure) => return error(failure),
        };
        if !entry.state.status().joined {
            return error("process is not joined; wait or close before acknowledging");
        }
        if let Some(completion) = &entry.completion {
            completion.acknowledge();
        }
        // Automatic observation may still be returning from its one offer.
        // Join the retained wrapper before removing its registry entry.
        let _ = entry.gate.join().await;
        if self.owner.entries.lock().await.remove(&id).is_none() {
            return error(unavailable());
        }
        success_value(json!({"id": id, "acknowledged": true}))
    }
}

fn snapshot(state: &ProcessState, gate: &JoinGate) -> Value {
    let status = state.status();
    let joined = status.joined || gate.is_joined();
    let mut snapshot = json!({
        "id": state.id,
        "backend": match state.backend { Backend::Pipe => "pipe", Backend::Pty => "pty" },
        "joined": joined,
        "human_attached": state.lease_owner().is_some(),
        "started": status.started,
        "running": status.started && status.exit.is_none() && !joined,
        "start_error": status.start_error,
        "exit": exit_json(&status),
        "supervision_error": status.supervision_error,
    });
    match &state.capture {
        Capture::Pipe { stdout, stderr } => {
            snapshot["stdout"] = stream_meta(stdout);
            snapshot["stderr"] = stream_meta(stderr);
        }
        Capture::Pty { raw, screen } => {
            snapshot["terminal"] = stream_meta(raw);
            snapshot["screen"] = match screen.meta() {
                Ok(meta) => json!({
                    "available": true,
                    "revision": meta.revision,
                    "source_bytes": meta.source_bytes,
                    "rows": meta.rows,
                    "columns": meta.columns,
                    "cursor_base": 0,
                    "cursor_row": meta.cursor_row,
                    "cursor_column": meta.cursor_column,
                    "cursor_visible": meta.cursor_visible,
                    "alternate_screen": meta.alternate_screen,
                    "application_cursor": meta.application_cursor,
                    "application_keypad": meta.application_keypad,
                    "bracketed_paste": meta.bracketed_paste,
                    "mouse_protocol_mode": meta.mouse_protocol_mode,
                    "mouse_protocol_encoding": meta.mouse_protocol_encoding,
                }),
                Err(reason) => json!({"available": false, "reason": reason}),
            };
        }
    }
    snapshot
}

fn stream_meta(ring: &super::ring::Ring) -> Value {
    let meta = ring.meta();
    json!({
        "total_bytes": meta.total_bytes,
        "complete": meta.complete,
        "capture_error": meta.capture_error,
    })
}

fn exit_json(status: &StatusView) -> Value {
    match &status.exit {
        Some(exit) => json!({
            "exit_code": exit.exit_code,
            "signal": exit.signal,
            "wait_error": exit.wait_error,
        }),
        None => Value::Null,
    }
}

fn success(state: Arc<ProcessState>, gate: Arc<JoinGate>, extra: Value) -> ToolOutput {
    let mut value = snapshot(&state, &gate);
    if let (Some(value), Some(extra)) = (value.as_object_mut(), extra.as_object()) {
        value.extend(extra.clone());
    }
    ToolOutput {
        artifacts: Vec::new(),
        value,
        images: Vec::new(),
        is_error: false,
    }
}
fn success_value(value: Value) -> ToolOutput {
    ToolOutput {
        artifacts: Vec::new(),
        value,
        images: Vec::new(),
        is_error: false,
    }
}
fn error_value(value: Value) -> ToolOutput {
    ToolOutput {
        artifacts: Vec::new(),
        value,
        images: Vec::new(),
        is_error: true,
    }
}
fn error(message: impl Into<String>) -> ToolOutput {
    error_value(json!({"error": message.into()}))
}
fn cancellation_output(
    state: &ProcessState,
    gate: &JoinGate,
    supervision_error: Option<String>,
    message: &str,
) -> ToolOutput {
    let mut value = snapshot(state, gate);
    value["cancelled"] = json!(true);
    value["error"] = json!(message);
    if let Some(error) = supervision_error {
        value["supervision_error"] = json!(error);
    }
    error_value(value)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Start {
    command: String,
    #[serde(default, deserialize_with = "present_input")]
    backend: Option<Backend>,
    #[serde(default, deserialize_with = "present_input")]
    rows: Option<u16>,
    #[serde(default, deserialize_with = "present_input")]
    columns: Option<u16>,
    #[serde(default)]
    notify: bool,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    Start(Start),
    List,
    Inspect {
        id: Uuid,
    },
    Wait {
        id: Uuid,
        #[serde(default, deserialize_with = "present_input")]
        timeout_ms: Option<u64>,
    },
    Read {
        id: Uuid,
        #[serde(default, deserialize_with = "present_input")]
        stream: Option<Stream>,
        #[serde(default, deserialize_with = "present_input")]
        offset: Option<u64>,
        #[serde(default, deserialize_with = "present_input")]
        limit: Option<u64>,
        #[serde(default, deserialize_with = "present_input")]
        encoding: Option<Encoding>,
    },
    Write {
        id: Uuid,
        data: String,
    },
    Screen {
        id: Uuid,
        #[serde(default, deserialize_with = "present_input")]
        row: Option<u16>,
        #[serde(default, deserialize_with = "present_input")]
        rows: Option<u16>,
    },
    Resize {
        id: Uuid,
        rows: u16,
        columns: u16,
    },
    Eof {
        id: Uuid,
    },
    Close {
        id: Uuid,
    },
    Acknowledge {
        id: Uuid,
    },
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Stream {
    Stdout,
    Stderr,
    Terminal,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Encoding {
    Utf8,
    Base64,
}

// Omission selects defaults; a present field must have its declared type.
fn present_input<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}
