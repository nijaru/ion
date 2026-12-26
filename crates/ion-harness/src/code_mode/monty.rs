use std::{
    borrow::Cow,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    sync::atomic::Ordering,
};

use ::monty::{FunctionCall, MontyRun, RunProgress};
use ion_agent::ToolContext;
use monty_types::{
    CompileOptions, DateTimeSource, ExcType, ExtFunctionResult, LIVE_MEMORY, MontyException,
    MontyObject, NameLookupResult, OsPolicy, PrintWriter, PrintWriterCallback, RandomStart,
    ResourceLimits, ResourceTracker, SleepMode,
};
use serde_json::{Value, json};

use super::{
    CodeError, CodeLimits, CodeOutcome, CodeRuntime, CodeStep, HostRequest, check_cancel, convert,
    tool::NAME,
};

const CALL_TOOL: &str = "call_tool";
const LIST_TOOLS: &str = "list_tools";
const API: &str = "api";
const STORE: &str = "store";
const LOAD: &str = "load";
const VM_ALLOCATION_LIMIT: usize = 16 * 1024 * 1024;

#[derive(Debug, Default, Clone, Copy)]
pub struct MontyRuntime;

pub struct MontyState {
    call: FunctionCall,
    run: Run,
}

struct Run {
    limits: CodeLimits,
    stdout: String,
    host_calls: usize,
}

impl CodeRuntime for MontyRuntime {
    type State = Box<MontyState>;

    async fn start(
        &self,
        code: String,
        input: Value,
        limits: CodeLimits,
        ctx: &ToolContext,
    ) -> Result<CodeStep<Self::State>, CodeError> {
        check_cancel(ctx)?;
        let tracked = LIVE_MEMORY.load(Ordering::Relaxed) != 0;
        if limits.require_memory_tracker && !tracked {
            return Err(CodeError::MemoryTrackerUnavailable);
        }
        if code.len() > limits.max_code_bytes {
            return Err(CodeError::LimitExceeded("source bytes".into()));
        }
        slice(ctx, move |ctx| {
            let vm = MontyRun::new(
                code,
                "codemode.py",
                vec![
                    "INPUT".into(),
                    CALL_TOOL.into(),
                    LIST_TOOLS.into(),
                    API.into(),
                    STORE.into(),
                    LOAD.into(),
                ],
                CompileOptions::default(),
            )
            .map_err(|err| CodeError::Compile(err.to_string()))?
            .with_os_policy(OsPolicy {
                datetime: DateTimeSource::CallHost,
                sleep: SleepMode::CallHost,
                random_start: RandomStart::CallHost,
                ..OsPolicy::default()
            });
            let mut budget = ResourceLimits::default()
                .max_feed_duration(limits.max_duration)
                .max_recursion_depth(limits.max_recursion_depth)
                .max_suspensions(limits.max_suspensions);
            if tracked {
                budget = budget.max_memory(VM_ALLOCATION_LIMIT);
            }
            let tracker = ResourceTracker::new(budget);
            let input = vec![
                convert::from_json(input, limits)?,
                MontyObject::function(CALL_TOOL, None),
                MontyObject::function(LIST_TOOLS, None),
                MontyObject::function(API, None),
                MontyObject::function(STORE, None),
                MontyObject::function(LOAD, None),
            ];
            Run {
                limits,
                stdout: String::new(),
                host_calls: 0,
            }
            .advance(ctx, |print| vm.start(input, tracker, print))
        })
        .await
    }

    async fn resume(
        &self,
        state: Self::State,
        result: Result<Value, CodeError>,
        ctx: &ToolContext,
    ) -> Result<CodeStep<Self::State>, CodeError> {
        if let Err(err @ (CodeError::Cancelled | CodeError::Cleanup(_) | CodeError::Unknown(_))) =
            result
        {
            return Err(err);
        }
        slice(ctx, move |ctx| {
            let MontyState { call, run } = *state;
            let reply = match result {
                Ok(val) => match convert::from_json(val, run.limits) {
                    Ok(obj) => ExtFunctionResult::Return(obj),
                    Err(CodeError::LimitExceeded(msg)) => {
                        exception(CodeError::HostCall(format!("tool result limit: {msg}")))
                    }
                    Err(err) => return Err(err),
                },
                Err(err @ CodeError::HostCall(_)) => exception(err),
                Err(err) => return Err(err),
            };
            run.advance(ctx, |print| call.resume(reply, print))
        })
        .await
    }
}

async fn slice(
    ctx: &ToolContext,
    step: impl FnOnce(&ToolContext) -> Result<CodeStep<Box<MontyState>>, CodeError> + Send + 'static,
) -> Result<CodeStep<Box<MontyState>>, CodeError> {
    check_cancel(ctx)?;
    let cx = ctx.clone();
    let result = ctx
        .spawn_blocking(move || Ok(check_cancel(&cx).and_then(|()| step(&cx))))
        .await?;
    check_cancel(ctx)?;
    result
}

impl Run {
    fn advance(
        mut self,
        ctx: &ToolContext,
        step: impl FnOnce(PrintWriter<'_>) -> Result<RunProgress, MontyException>,
    ) -> Result<CodeStep<Box<MontyState>>, CodeError> {
        let mut next = self.run(ctx, step)?;
        loop {
            check_cancel(ctx)?;
            next = match next {
                RunProgress::Complete(value) => {
                    return Ok(CodeStep::Complete(CodeOutcome {
                        value: convert::to_json(value.as_ref(), self.limits)?,
                        stdout: self.stdout,
                        host_calls: self.host_calls,
                    }));
                }
                RunProgress::FunctionCall(call) if call.object_id.is_none() => {
                    if self.host_calls >= self.limits.max_suspensions {
                        return Err(CodeError::LimitExceeded("host suspensions".into()));
                    }
                    self.host_calls += 1;
                    match request(&call, self.limits) {
                        Ok(request) => {
                            return Ok(CodeStep::Yield {
                                request,
                                state: Box::new(MontyState { call, run: self }),
                            });
                        }
                        Err(err) => self.run(ctx, |print| call.resume(exception(err), print))?,
                    }
                }
                RunProgress::NameLookup(lookup) if lookup.object_id().is_none() => self
                    .run(ctx, |print| {
                        lookup.resume(NameLookupResult::Undefined, print)
                    })?,
                RunProgress::OsCall(_) => {
                    return Err(CodeError::Runtime(
                        "PermissionError: Direct OS access is disabled. Run print(list_tools()) in Python, without imports. Use api(name) and call_tool(name, args) for listed tools.".into(),
                    ));
                }
                _ => return Err(CodeError::Runtime("unsupported sandbox suspension".into())),
            };
        }
    }

    fn run(
        &mut self,
        ctx: &ToolContext,
        step: impl FnOnce(PrintWriter<'_>) -> Result<RunProgress, MontyException>,
    ) -> Result<RunProgress, CodeError> {
        check_cancel(ctx)?;
        let mut print = Capture {
            ctx,
            stdout: &mut self.stdout,
            cap: self.limits.max_print_bytes,
            overflow: false,
        };
        let result =
            match catch_unwind(AssertUnwindSafe(|| step(PrintWriter::Callback(&mut print)))) {
                Ok(result) => result,
                Err(payload) if payload.is::<Cancelled>() => return Err(CodeError::Cancelled),
                Err(payload) => resume_unwind(payload),
            };
        check_cancel(ctx)?;
        if print.overflow {
            return Err(CodeError::LimitExceeded("printed bytes".into()));
        }
        result.map_err(|err| match err.exc_type() {
            ExcType::MemoryError | ExcType::TimeoutError | ExcType::RecursionError => {
                CodeError::LimitExceeded(err.to_string())
            }
            _ => CodeError::Runtime(err.to_string()),
        })
    }
}

fn request(call: &FunctionCall, limits: CodeLimits) -> Result<HostRequest, CodeError> {
    let args = &call.args;
    match call.function_name.as_str() {
        STORE | LOAD => {
            let store = call.function_name == STORE;
            if args.kwargs().next().is_some() || args.args().len() != if store { 2 } else { 1 } {
                return Err(CodeError::HostCall(
                    "expected store(key, value) or load(key)".into(),
                ));
            }
            let key = args
                .arg(0)
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty() && s.len() <= 256)
                .ok_or_else(|| {
                    CodeError::HostCall("expected a nonempty key of up to 256 bytes".into())
                })?
                .to_owned();
            if let Some(value) = args.arg(1) {
                let value = convert::to_json(
                    value,
                    CodeLimits {
                        max_recursion_depth: limits.max_recursion_depth.min(64),
                        max_result_bytes: limits.max_result_bytes.min(128 * 1024),
                        ..limits
                    },
                )?;
                Ok(HostRequest::Store { key, value })
            } else {
                Ok(HostRequest::Load { key })
            }
        }
        LIST_TOOLS | API => {
            let listing = call.function_name == LIST_TOOLS;
            let param = if listing { "query" } else { "name" };
            let n = args.args().len();
            if n > 1
                || args
                    .kwargs()
                    .any(|(key, _)| n > 0 || key.as_str() != Some(param))
            {
                return Err(CodeError::HostCall(if listing {
                    "expected list_tools(query=None)".into()
                } else {
                    "expected api(name)".into()
                }));
            }
            let value = args.arg(0).or_else(|| args.kwarg(param));
            let selector = match value {
                None if listing => None,
                Some(v) if listing && v.type_name() == "NoneType" => None,
                Some(v) => Some(
                    v.as_str()
                        .filter(|s| {
                            s.len() <= limits.max_result_bytes.min(256)
                                && (listing || !s.is_empty())
                        })
                        .ok_or_else(|| CodeError::HostCall("expected a bounded string".into()))?
                        .to_owned(),
                ),
                None => return Err(CodeError::HostCall("api requires a tool name".into())),
            };
            if listing {
                Ok(HostRequest::ListTools { query: selector })
            } else {
                Ok(HostRequest::DescribeTool {
                    name: selector
                        .ok_or_else(|| CodeError::HostCall("api requires a tool name".into()))?,
                })
            }
        }
        CALL_TOOL => {
            let n = args.args().len();
            if n > 2
                || args.kwargs().any(|(key, _)| match key.as_str() {
                    Some("name") => n > 0,
                    Some("args") => n > 1,
                    _ => true,
                })
            {
                return Err(CodeError::HostCall(
                    "expected call_tool(name, args=None)".into(),
                ));
            }
            let name = args
                .arg(0)
                .or_else(|| args.kwarg("name"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    CodeError::HostCall("tool name must be a non-empty string".into())
                })?;
            if name == NAME {
                return Err(CodeError::HostCall("codemode cannot call itself".into()));
            }
            if name.len() > limits.max_result_bytes {
                return Err(CodeError::HostCall(
                    "tool name exceeds the byte limit".into(),
                ));
            }
            let args = match args.arg(1).or_else(|| args.kwarg("args")) {
                None => json!({}),
                Some(v) if v.type_name() == "NoneType" => json!({}),
                Some(v) if v.type_name() == "dict" => convert::to_json(v, limits)
                    .map_err(|err| CodeError::HostCall(err.to_string()))?,
                Some(_) => {
                    return Err(CodeError::HostCall(
                        "tool args must be a dict or None".into(),
                    ));
                }
            };
            Ok(HostRequest::CallTool {
                name: name.into(),
                args,
            })
        }
        _ => Err(CodeError::HostCall("unknown sandbox host function".into())),
    }
}

fn exception(err: CodeError) -> ExtFunctionResult {
    ExtFunctionResult::Error(MontyException::runtime_error(err))
}

struct Cancelled;

struct Capture<'a> {
    ctx: &'a ToolContext,
    stdout: &'a mut String,
    cap: usize,
    overflow: bool,
}

impl PrintWriterCallback for Capture<'_> {
    fn stdout_write(&mut self, output: Cow<'_, str>) -> Result<(), MontyException> {
        self.overflow |= output.len() > self.cap.saturating_sub(self.stdout.len());
        self.poll_flush()?;
        self.stdout.push_str(&output);
        Ok(())
    }

    fn stdout_push(&mut self, end: char) -> Result<(), MontyException> {
        self.stdout_write(Cow::Borrowed(end.encode_utf8(&mut [0; 4])))
    }

    fn poll_flush(&mut self) -> Result<(), MontyException> {
        if self.ctx.cancel.is_cancelled() {
            // Monty 1.7's flush callback can only return guest-catchable exceptions.
            if cfg!(panic = "unwind") {
                resume_unwind(Box::new(Cancelled));
            }
            return Err(MontyException::new(ExcType::KeyboardInterrupt, None));
        }
        if self.overflow {
            return Err(MontyException::new(
                ExcType::MemoryError,
                Some("printed bytes limit exceeded".into()),
            ));
        }
        Ok(())
    }
}
