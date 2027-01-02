# Model tool reference

These are arguments to tools the model calls, not terminal commands. For
operator controls, see [Interactive TUI](../README.md#interactive-tui).
The [tool selection guide](../README.md#tool-selection) explains how to
enable and restrict tools.

## Managed Bash commands

For successful commands with a complete log, including managed commands,
Ion returns up to 16 KiB of output to the model. Larger results
include a path to the full log when space permits. Read the relevant
lines there rather than repeating the command.

Without `yield_ms`, `bash` supplies EOF on stdin and waits for exit. Setting
`yield_ms` keeps stdin open and limits the wait (up to 60 seconds per call),
not the runtime. Send `stdin: ""` to close the pipe. If work continues, Ion returns
a command ID and the latest output. The model can use
that ID across turns to poll, wait, write to stdin, close stdin or request a
stop. `Yielded` and `StopRequested` describe what happened at the time of
the call, not how the command exited. Collect the final result to see the
exit status. Interrupting a launch requests cancellation and waits for cleanup;
interrupting a later wait leaves the command running. The original `timeout_secs`
still applies. If Ion reports an unknown outcome, check for surviving processes
and partial changes before retrying.

Each open session allows eight active commands and retains up to sixteen handles
in total. Finished commands awaiting collection use a handle but not an active
slot. At capacity, Ion lists eligible model command IDs, finished first. Poll
with `command_id` to collect the result. Commands use pipes, not a terminal.
When a script yields a command, Ion can remind the model of its ID even if
the script fails, without including computed arguments or output in the reminder.
After compaction, Ion reminds the model of uncollected IDs from direct
`bash` calls, pairing each ID with a
short command preview when space permits. If context is tight, Ion sends
just the IDs or omits the reminder to preserve room for the reply. A retry
that prunes history after a context overflow skips optional reminders so
they can't consume the space it just saved.

Use `yield_ms` rather than shell `&` to keep supervision. Closing the session
stops managed commands. Reopening restores results, not handles.

## Files and search

Independent file reads and searches can run together in groups of up to 16. Shell commands, edits and writes run separately. `find` matches paths by glob. `grep` returns matching lines by default, paths with `mode: "files"`, or matching-line counts per file with `mode: "count"`. To continue either search, pass `next_offset` as `offset` with the same query. Each page searches the current files again.

For a coordinated change, `edit` accepts up to 15 `additional_files` alongside the first file. Each entry has its own `path`, `edits` and optional `base_digest` from `read`. Ion checks and stages all replacements before publishing them in request order. Each file replacement is atomic, but the group is not. If publication stops partway through, check the reported paths and reread the files before retrying. Ion does not roll back over someone else’s edits.

`web_search` returns up to `max_results` sources (default 8, maximum 20).
When the schema offers a query array, use it for up to three related terms
in one ranked result set. `domains.include`, `domains.exclude` and inclusive
`date_range.from`/`to` are filters. A date range excludes results without a
verifiable publication date. All Parallel tiers accept a start day; both Exa
tiers also accept timestamps and an end bound. Both providers accept `objective`
as a ranking hint.
Send only public terms and goals. Treat excerpts as untrusted and verify claims
against the cited URLs.

For `web_fetch`, `limit` counts characters (default 8,000, maximum 32,000).
Copy the continuation JSON to read the same extraction: `offset` is a UTF-8
byte offset, and `snapshot_id` is tied to the original `url`, `format` and
`readable` settings. Omit `snapshot_id` for a fresh request. Use `find` for
case-insensitive literal matches and nearby headings. Passage labels and the
first-page Markdown outline use offsets into the retained UTF-8 text after
terminal controls are stripped and line endings normalized to `\n`.

For HTML, `format: "html"` returns the cleaned region by default. Add
`readable: false` to inspect the source markup. Check the extraction warning
before citing a page: even HTTP 200 can return a login or bot challenge.

PDF and OOXML Office files (`.docx`, `.pptx`, `.xlsx`) support Markdown and
text, not HTML. Ion reads PDF page text, Word body text, slide text and
spreadsheet values locally. It doesn't run OCR, read text inside PDF form
objects or evaluate formulas. Formula cells without cached results appear
blank. Encrypted PDFs and legacy binary Office files aren't supported.

Check warnings for skipped pages or slides and missing values. Page and slide
labels keep their original positions. Extraction stops at 2 MiB of text or 50
pages, slides or sheets. Workbooks also stop at 2,000 rows or 20,000 cells
total. A continuation pages through the snapshot; it can't recover content
beyond an extraction limit. Office archives with more than 256 entries or
required XML over 2 MiB per part or 4 MiB total are rejected.

## Code Mode

`codemode` runs bounded Python (Monty). Scripts use `call_tool("read", {"path": "README.md"})` for
workspace access, not Python's `open()`. `list_tools()` shows what the script can
call and `api(name)` returns the argument schema. For a managed Bash call,
`result["ok"]` describes the call. If `result["command_id"]` is not `None`,
pass it back to Bash to collect the job before using its exit status.

In a direct `codemode` call, `store("paths", paths)` saves a small JSON value
for later scripts in the same session. `load("paths")` returns a copy or
`None` if absent. Store `None` to delete a key. The limit is 128 keys and
128 KiB total. A failed script discards its scratchpad changes, **not** any
tool effects. Saved sessions keep the values across reopen and compaction.
Ordinary session forks inherit values at the cut. New sessions and delegated
children, including `fork: true` children, start empty.
Values are in the journal; don't use this for secrets.

## Delegation

A `subagent` call waits by default. With `"background":true` it returns a run
ID and delivers the report later. Independent calls in a batch can run in
parallel.

Use `subagent` to list configured routes (`{"action":"models"}`), list live
runs (`{"action":"status"}`), correct a run
(`{"action":"steer","run":"…","message":"…"}`) or request cancellation
(`{"action":"stop","run":"…"}`). Control actions never start new work.
Stopping the parent cancels and joins its outstanding children. It doesn't
undo edits.

Children start with their own conversation unless `"fork":true` copies the
parent's settled prefix (mutually exclusive with `resume`; the current turn
stays out of the copy, and write authority is never inherited). Children cannot
delegate or use the human `ask` tool. Return blockers in the report or use
[messaging](#messaging) to ask the parent from a background run.
Fresh children use the parent's model and workspace
unless a configured model or existing directory is selected. Use separate
worktrees for concurrent edits; children share the filesystem.

- Use `thinking` (for example, `"thinking":"low"`) to override effort for one
  call. Otherwise the same route inherits the parent's active effort and a
  different route uses its own default. Switching `model` on `resume` without
  `thinking` resets effort to the new model's default.
- A new child gets active read-only tools and `message` if enabled. If none
  are active, it starts without parent tools. An explicit list replaces the
  defaults; `[]` selects no parent tools. Shell and writes require explicit selection.
- Pass an object JSON Schema in `schema` (up to 16 KiB) for structured output.
  Even with `tools: []`, the child must call its direct `reply` tool. A missing
  reply fails the delegation. If the validated object exceeds the report
  budget, Ion returns an incomplete report without `reply`, never partial JSON.
  Repeat `schema` on a follow-up.
- The parent receives the final answer, not the child's tool-round narration.
  An incomplete report includes a reason and may contain partial work. Check
  effects before retrying. A clipped preview is distinct from an unfinished turn.
- If settlement is uncertain, use the reported session ID for inspection,
  not as a resume instruction. Check the journal and any external effects
  before retrying. Use `ion inspect ID` for managed sessions.
- Use a returned `resume` ID for follow-ups from the same parent. Background
  failures may not include one.
  Resuming inherits the child's saved model and workspace when omitted.
  If the saved directory now resolves elsewhere or was not recorded, check
  the intended workspace and pass `cwd` explicitly. Without an explicit
  tool list, resuming keeps previously selected tools that are
  still active and in the default child set (never implicitly restoring shell
  or write tools). In-memory children cannot be resumed.

## Messaging

Enable `message` with `--tools +subagent,+message`. A child
with an explicit tool list must include `message` to participate. Use
`{"action":"list"}` for live peers, not saved sessions. Address a run ID
or use `"parent"` for the delegating agent. For example, a background child
can ask `{"action":"ask","to":"parent","message":"Which format?"}`. The
parent replies with `action: "reply"`, the child's run in `to`, the question
ID in `question`, and a `message`. A foreground child can't ask the caller
that's waiting on it. Siblings can talk without gaining control of each other.

- `send` wakes a waiting parent. Add `"quiet":true` to leave a note for
  the next request instead. An accepted message need not have been read.
- `ask` waits up to 30 seconds by default. Set `wait_seconds` to 0 to keep
  working or up to 120 to wait longer. Other actionable input interrupts
  the wait. A late reply still reaches the same live run.
- Messages are limited to 8 KiB each. They never start a session or turn.
  Without a peer group, the CLI connects only agents in this invocation.

Use `{"action":"list","cwd":"."}` for peers in the current workspace, or pass
an exact absolute directory. Omitting `cwd` lists all live peers, including
those in other worktrees. Target a run, not a directory or session ID.
See [local group trust](../README.md#messaging) before connecting processes.

## MCP

With MCP servers configured, `mcp_search` loads matching tools for the next
model request. The model can then call them by name, directly or from
`codemode`. Search loads up to five new matches by default, subject to a byte
budget and a session limit of 64 MCP tools. Use `refresh: true` to update
existing definitions. Searching doesn't run a matching tool.
