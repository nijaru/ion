# Delegating coding work

Ask Ion to delegate a self-contained task, for example:

> Start a background subagent to review the parser's error handling without editing files. Return its task handle. Keep working on the caller tests here.

The coding `subagent` tool starts another Session using the same engine. The child inherits the parent's model route, reasoning setting and workspace unless you override them. Its tools are limited by the calling request's filter, including any restriction saved in the parent Session. Resuming a child also respects any restriction already saved in the child Session. It does not automatically get a separate worktree or sandbox. Give concurrent writers separate workspaces; a read-only request is an instruction, not filesystem isolation.

A child cannot recursively invoke the built-in subagent tool. If `subagent` is excluded from the parent's tools, the model cannot use it.

## Continue after background Code Mode work

Launch `ion --code-mode --completion-delivery wake chat`, then ask, for example:

> Start a background subagent to run the test suite using Code Mode. Return
> now and wait for its completion notice. Then read the result and summarize
> the failing tests.

The child owns the Code Mode call while the parent is idle. Ion wakes the
parent after the child and its tools have finished and joined. A Code Mode
call made directly in the parent stays in its current Turn; it does not
detach an interpreter. See also [waking on a single managed program](processes.md#continue-when-a-program-ends).

## Inspect a background task

Open `/tasks` in terminal chat. Search by the full task UUID, its shortened prefix, or displayed model/state text, then press Enter. The selected row shows the full task handle, parent Session and saved child Session path. List summaries show activity metadata, not task prompts, reasoning or provisional answers.

The action view offers:

- **Show progress and details**: current observation, cleanup state and any provisional text. Silence is not proof of a stall; provisional text is not a successful final answer.
- **Stop task**: request cancellation. Effects are not rolled back, and cleanup still has to finish.
- **Show result**: available after cleanup joins. Read the final answer, failure or unknown outcome without removing it.
- **Remove finished task from list**: explicitly release the retained result and any returned, uncommitted guidance. They are shown once more; save guidance you still need before removal. Committed Session facts remain on disk.

Esc dismisses the picker without stopping or removing work. A task marked **Stopping** has not necessarily finished cleanup. **Finished** means joined, not necessarily successful. Inspect the outcome before depending on it.

You can also use the full task UUID directly; replace `UUID` below:

```text
/tasks status UUID
/tasks result UUID
/tasks cancel UUID
/tasks acknowledge UUID
```

The task handle identifies a run. It is not the child's Session UUID or a saved Session filename. Several runs can continue the same saved child conversation while retaining separate outcomes.

Browsing tasks does not send a model message. Inspecting a report does not prove the parent model has read it. To have the model use a result, ask it to inspect that task explicitly.

## Send guidance directly

Copy the full task UUID from `/tasks`, then enter:

```text
/tasks steer UUID Check the failure path before making changes.
```

The text goes to the child as literal guidance, not a parent prompt, shell
command or skill invocation. If the child isn't ready or has already finished,
Ion leaves the command in the editor. A queued message waits for the child's
next safe model step. Use `/tasks status UUID` to check whether it committed or
was returned; a stopped child doesn't replay returned guidance.

## Model-side controls

The `subagent` tool supports `start`, `list`, `status`, `wait`, `steer`, `cancel` and `acknowledge`:

- `start` defaults to foreground mode. If its join budget expires, the **same run** transfers to the application owner and returns a handle; do not launch a replacement. Background mode transfers immediately.
- `wait` waits on selected handles without consuming results. Its wait budget is separate from execution timeout; expiry or cancelling a wait leaves transferred children running.
- `steer` queues literal guidance at the child's safe model-step boundary. Queued does not mean committed delivery. Status retains committed, returned or unknown guidance states; late guidance does not implicitly restart a child.
- `cancel` requests stop. `acknowledge` releases a joined result, not its saved conversation.

Startup and execution have separate budgets. Execution timeout requests stop and joins cleanup; it is not a hard cleanup deadline or rollback. A completed answer is still a child's claim: verify changed files and tests independently.

A fresh child starts without copied conversation history. An explicit fork copies a settled historical prefix, not the parent's unfinished Turn. An explicit `resume` uses a settled child Session file, its original workspace and a new run handle, with the current call's configuration. Saved history does not grant execution authority or replay unfinished effects. See [Sessions and alternative conversations](sessions.md).

## Lifetime and recovery

Transferred work survives parent cancellation and Session navigation within the live application. Cancelling only the foreground Turn with Ctrl-C does not stop transferred children. Application shutdown requests stop and joins owned work; see [terminal cancellation and shutdown](terminal.md#cancellation-and-local-controls). Retained handles belong to that application owner; reopening a saved conversation does not resurrect background jobs or their controls.

Saved child Sessions and committed relationship/outcome facts survive removing a finished task.

To retrieve a recorded outcome after removal or reopening, ask the model to use `history` with `{"action":"search","query":"UUID"}`, then `{"action":"read","entry":N}` for the `delegation_settled` hit. Unfiltered `list` also includes settlements; the `tool` filter selects only top-level tool results. Reads return the recorded answer, error, timeout and any provisional output, not admission policy or child internals. Joined does not necessarily mean successful; inspect the recorded Turn end and outcome. Copied settlements remain historical evidence, not live task handles.

Uncommitted guidance is not a saved Session fact. After an interruption, inspect unknown effects before requesting another mutation; a saved handle is not permission to replay them.
