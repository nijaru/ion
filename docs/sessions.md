# Sessions and alternative conversations

Ion saves conversations in SQLite. Reopening a Session restores history; it does not restart interrupted work or replay recorded tool calls.

## Find and reopen

When you leave a nonempty chat normally, Ion prints a short resume command. Run it with the same `ION_HOME`. A Session created with `--no-tools`, `--read-only`, `--tools`, or `--exclude-tools` remembers its effective restriction. You do not need to repeat those flags, and a reopen filter cannot widen it. Reopening does not resubmit launch prompts or attachments, or re-enable invocation-only opt-ins.

A full UUID works from any directory and reuses the saved working directory. Short IDs only match the current workspace. Sessions saved outside Ion’s catalog use their database path instead.

From a terminal:

```sh
ion --continue       # latest Session in this directory
ion -r               # browse saved Sessions
ion sessions         # list saved Sessions
ion --session UUID   # reopen a particular Session
```

In chat, `/name Fix parser tests` names the current Session. Use `/resume` to search by name, ID, directory, or words from any saved prompt or assistant reply. Quotes match a phrase, even across line breaks. Search does not include reasoning or tool payloads. The browser marks the current Session and shows the full ID and recorded model in its details. Follow the displayed controls to filter named Sessions or cancel without switching.

Press Tab in either picker to switch between the current folder and all folders. In an idle chat, select a Session from another folder to adopt its saved workspace and model without starting tools or sending a request. You can also type `/resume ID` or `/resume PATH`. If the target cannot open, your current Session stays bound. Ion does not carry project-resource approval to a different checkout.

The picker shows saved Sessions as it finishes checking them. You can already search or select a displayed result while it discovers the rest. Moving the selection keeps you on that Session as more results arrive.

The picker, `ion sessions`, and `--continue` rank Sessions by their last committed conversation or manual shell activity. Opening, renaming, or touching the database file does not move it to the top. Older journals without recorded activity still use file time until new work commits.

An unsent draft, its caret and attachments stay with the Session you leave. Ion restores them when you return in the same process. To open the picker without replacing the draft, bind `app.session.resume` in `keybindings.json`. Parked drafts are not saved on exit.

The startup picker (`ion -r`) uses the controlling terminal even if stdin is redirected; it still needs terminal output. In chat, `/session` shows details and `/new` starts a conversation in the current workspace. If the default route was removed but the current model is still configured, `/new` keeps the current model without changing the default.

After an interruption, inspect unknown effects before asking to repeat a mutation. Send a new message to continue: it starts a distinct Turn under the current runtime, not a replay of the interrupted Turn. The previous Turn is recorded as interrupted, with missing results marked unknown rather than rerun.

Saved-Session CLI commands:

```sh
ion --continue turns       # recorded Turns
ion --continue usage       # recorded tokens, not account billing
ion --continue inspect     # committed history, no model or tool execution
ion --continue export      # text transcript on stdout
ion --continue compact     # model-backed summary; provider charges may apply
```

`inspect` reports `unfinished` at the same committed cut as the history.
It is `null` when there is no unfinished foreground work, or one of:

- `{"kind":"turn","turn":N,"pending_tools":null}`: the Turn has no recorded end
  and no currently missing tool results. When results are missing, `pending_tools`
  contains a nonzero `count` and the `first` call, identified by its one-based
  `assistant_entry` and zero-based tool-call `ordinal`.
- `{"kind":"shell","admission_entry":N}`: the recorded shell admission has no
  committed observation.

This is neither a liveness check nor a guarantee about which effects ran.
A Turn with no currently missing results can still contain an earlier unknown
outcome. None of these values authorize replay.

## Work without saving a Session

Pass `--no-session` to `ion chat`, `ion run` or `ion rpc` to keep the
Session in memory. Turns, inspection and history work until the process
exits. A new Session, clone or fork stays in memory. You cannot combine
this flag with `--session`, `--resume` or `--continue`, or switch to a
saved Session from inside the invocation.

Ion does not create a Session database, automatic shell capture files or
stdio MCP stderr files in this mode. Shell previews remain available when
the in-memory raw capture budget runs out; Ion reports the capture error.
Managed delegation is unavailable because it requires a saved parent.
RPC request keys deduplicate only within the live Session. The JSONL
`session` record and RPC `ready` and `get_state` report `persisted: false`.

This is a storage option, not a sandbox or a privacy promise. Tools can
still change workspace files and perform external effects. Your model
provider still receives requests. Explicit exports still write files.

## Saved input and attachments

Attach UTF-8 text files or pictures with `ion run @notes.md @screenshot.png 'Explain this'`, or `/file PATH` in chat. Use `--image PATH` when the operand must be an image. These requests need a [configured model](../README.md#set-up-a-model) with image support when applicable.

CLI `@file` operands and `--image` attachments accompany the first prompt. Each quoted prompt operand is a separate Turn, not another word in one prompt. Use `--` before literal prompts that start with `@` or would be parsed as options or command names, for example `ion run -- '@literal text'`. Piped UTF-8 stdin is prepended to the first prompt; it is limited to 8 MiB.

CLI and chat attachment inputs resolve `~/…` from `HOME`. Use `./~/…` for a literal tilde directory. Chat accepts an unquoted path including spaces, or a JSON-quoted path; it does not evaluate shell expressions or read paths merely mentioned in prose. [RPC attachment paths](rpc.md#rpc-input-and-attachments) are literal and do not expand `~`.

Accepted messages save prepared text/image snapshots, so reopening does not reread source files. Invalid attachment preparation rejects the whole batch rather than submitting a partial prompt.

## Explore context without copying

Press Esc twice on an empty, idle composer or enter `/tree` to see recorded message boundaries, including alternative paths. Its initial **Current context · keep selection** choice closes the browser without changing context, rebinding the runtime or writing a navigation fact.

Search readable message text or metadata such as `entry 17`. `[path]` marks messages on the selected ancestry; `[alternative]` marks messages outside it. Selecting a message changes model context in the **same Session**:

- **edit before** selects the context before that input and restores the original input for editing. It is not submitted automatically.
- **continue after** selects the context through an assistant message.
- **after tool group** selects a completed call/result group, not a point in the middle of dispatch.

`/tree ENTRY` selects the indicated message boundary directly. Message boundaries need not equal the current journal head: later entries may record model choices, compaction or other metadata. Use the initial keep-selection choice when you want to leave the current context exactly as it is.

Navigation appends a selection; it does not delete the other paths. A stale selection is refused rather than silently discarding work recorded since the browser opened.

## Copy or fork

| Command | Result |
| --- | --- |
| `/clone` | Copy the current conversation into a new Session. |
| `/fork` | Choose a Turn, fork **before** it, and restore its input for editing. |
| `/fork-after` | Choose a recorded ended Turn and fork **after** it. |
| `/fork TURN` / `/fork-after TURN` | Select the boundary directly by Turn number. |

Fork choosers list recorded Turns oldest first and initially select the newest eligible Turn. `/fork-after` requires a recorded end, which may be completed, cancelled or failed; it does not imply success. Candidates include Turns on alternative paths, not just the currently displayed ancestry.

A fork or clone has a new Session ID. Copying and restoring input do not submit it to the model. Saved history and referenced observed captures are copied; these are not filesystem snapshots or running-program copies.

If you moved the checkout, copy the saved conversation into its new location:

```sh
ion --session OLD_UUID --cwd /path/to/moved/checkout clone
ion --session NEW_UUID   # use the ID printed by clone
```

You can give the source database path instead of its full UUID. Without
`--cwd`, `clone` keeps the source workspace. The copy keeps saved tool
restrictions but does not carry project approvals. Reopening the original
Session still uses its original directory.

## Files and effects stay current

**Reopening, navigating, cloning and forking do not roll back workspace files or external effects.** A conversation can describe an older file state while the files on disk remain newer. Inspect the workspace before continuing from an earlier point.

Recorded outcomes are evidence, not permission to replay effects. Missing outcomes can remain unknown. Live programs belong to the application owner and their original Session scope; see [Long-running programs](processes.md). New messages use the active runtime's credentials and tool configuration, not historical credentials or executors.

## Context and compaction

Terminal chat shows a cached `context ~input/window` estimate when space allows; `?` means the model's window is unknown. It is hidden during active Turns and unsettled Session changes. `/session` shows the full estimate from Core's request planner, separately from recorded token usage.

The estimate uses the current model, instructions and loaded tools, excluding drafts and queued input. Compatible process-local provider observations calibrate it; compaction, reopening or a changed binding can require a cold byte-based estimate. Neither estimate is an exact tokenizer count or the budget of an in-flight request. Active Turns may retain earlier instructions and a frozen loadout; refresh or compaction can change the next request. Retained request bytes are a planning bound, not HTTP wire size.

Use `/compact [instructions]` in chat or `ion --continue compact 'summary focus'` from the CLI to request a model-backed summary. Compaction summarizes bounded excerpts and retains the raw log; it does not roll back effects or delete retained captures.

Automatic compaction for extra reply room can summarize older context, but
it won't replace the latest active tool results with a summary while they
still fit. The model can continue with a smaller reply budget. A provider
failure or unusable optional summary produces a warning and leaves context
intact. Manual compaction and compaction required to fit a request remain
strict. Cancellation and storage/accounting failures still stop work.

If the provider rejects the compacted request as too long before producing output, Ion can make one further recovery pass. It summarizes more settled history without folding the latest active tool call and results. If there is no earlier cut to make, or the provider still rejects the request, the Turn fails without rerunning tools.

If the answer hits the model's output token limit, Ion saves the public text
that made it through, provided that response had no tool calls. The Turn still
fails, and headless runs exit nonzero. If an attempted recovery summary fails
to generate a usable result, the original text is still available. Ask to
continue from it in the same Session, even after reopening. This does not
save provisional text from a cancelled or disconnected stream.

## Retained evidence and captures

Original result envelopes and retained captures remain in the Session's SQLite database after compaction. Native command overflow/raw bytes, omitted web snapshots (converted text, not raw HTML), and retained MCP responses/resources use typed artifact receipts. Capture completeness is separate from command or server success. Partial, unfinished and unclaimed captures are retained conservatively, not automatically deleted or replayed.

For native `bash`, the model sees combined output in pipe-read order, capped
at the last 2,000 lines or 50 KiB, with a smaller byte budget for small model
windows. Failure status accompanies the output. A truncated reply points to
the Session entry, where the original observation and available captures are
kept. Native reads page file text at 50 KiB, or less on small model windows.
If `has_more` is true, continue using `next_line` as `offset` or
`next_byte` as `byte_offset`. The Session keeps the original read result.
Successful native edits and writes send a short receipt to the model; the
recorded diff stays in the Session and tool inspector. A result still too
large for the context window gets a notice pointing to the entry.
Reopening doesn't change what the model saw. When allowed, use `history` with
`{"action":"read","entry":N,"limit":1024}` and follow `next_offset`. Omitting
output does not undo the effect or authorize repeating it.

The coding `history` tool searches recorded evidence without rerunning effects. It can retrieve committed child outcomes after task removal or reopening; see [delegation recovery](delegation.md#lifetime-and-recovery). Search/read JSON omits thinking, provider replay, configuration, private `!!` shell records and typed image bytes.

### Read an artifact

An artifact next to a command means its bytes were captured in the Session. An expanded command can also show a **Temporary copy** path; that file may be gone after reopening. To recover the Session bytes, open the latest output with Alt-O (or use `/tool N` for a specific tool), scroll to the capture summary, and press `s` (**save output**). In `/tool all`, `s` saves the streams from the first visible capture summary. The raw files go in a new private `ion-output-…` directory in the workspace. Saving does not rerun the command. If the capture is incomplete, only the retained bytes are saved.

The model can call `history` with `{"action":"artifact","entry":N,"artifact":0}` to read a referenced capture by one-based source entry and zero-based artifact index. For composed child calls, Code Mode uses `inspectSaved({kind:'artifact',parent,child,artifact:0})`, including committed children of the current invocation.

Pages return readable UTF-8 text where possible, otherwise exact base64 bytes. Check `encoding`: `data_bytes` counts the page's raw bytes, while `total_bytes` is the full capture size. Consume the page's data even when `next_offset` is null (EOF); otherwise follow `next_offset`. Offsets and the maximum 16 KiB page limit count raw bytes. Text pages preserve character boundaries without replacing malformed bytes.

`history` reads enforce the issuing request's frozen prefix and exclude private `!!` shell results. Code Mode inspection is limited to settled parents from the issuing prefix or committed children of its current invocation. An ID, hash or look-alike JSON reference grants no access. Code Mode has its own [saved-child recovery query](tool-control.md#code-mode-recovery).

### Revisit an image

To revisit an image after compaction, call `history` directly with `{"action":"image","entry":N,"image":0}`. The source entry is one-based; the image index is zero-based among its typed images, not text parts. This returns one retained image from a user input, steering message or observed top-level tool result, without reopening a file or rerunning the original tool. Normal image and request limits apply. Code Mode receives only metadata, so viewing the image requires a direct call.

### Copy, backup and storage limits

Conversation clones, forks and delegated forks copy their referenced observed captures before publishing new history; they do not copy unclaimed forensic data. A consistent whole-database backup can retain that data as well. Chunk commits add SQLite/WAL work and disk retention; there is no automatic artifact eviction.

Before upgrading, close clients that can write to the Session and make a consistent SQLite backup (for example, with the SQLite shell’s `.backup` command). Copying only the main database file can miss commits still in its WAL. Record the Ion revision that last wrote the backup so you can reopen it with a compatible build if needed.

Ion checks the Session format before interpreting its records. While Ion is unreleased, builds reject an unsupported format rather than migrating it. Do not change the version marker to force a journal open. A Session backup preserves recorded history and evidence; it does not restore workspace files or undo external effects.
