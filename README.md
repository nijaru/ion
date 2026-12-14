# Ion

Ion is an unreleased v0 Rust agent engine and coding application. One sans-I/O turn engine with single-writer journals serves standalone terminal chat, headless CLI, stdio JSONL RPC / ACP, and an in-process Rust SDK.

## Run Ion

Build with `cargo build --locked --bin ion`. Run `ion` in a terminal to
sign in and pick a model, or configure a route explicitly with `ion use`.
`ion models` lists providers, saved routes, and the built-in model catalog offline.
The TUI picker can also discover models from configured endpoints.
`ion config` shows saved configuration without credentials. Startup reports
invalid routes or missing credentials directly. The CLI runs on the host
without an OS sandbox; tool restrictions and worktrees are not sandboxes.

```sh
ion
ion "Find the tests for this module"
ion -p "Explain this module" "Suggest a focused regression test"
git diff | ion -p --read-only "Review this diff"
ion -p --tools +grep,-bash --thinking high --compaction-hints "Trace the request path"
```

With a terminal on stdout, `ion` opens the TUI and submits any initial
prompt. Use `-p` or `--print` to print and exit. Redirecting stdout also
selects print mode. Piped stdin is prepended to the first prompt, or used
as the prompt on its own. In print mode, multiple positional prompts run in order in the
same session and stop at the first unsuccessful turn. Use `--` before a
prompt that starts with a hyphen or matches a subcommand name.

CLI flags override saved route defaults, which take precedence over global
settings in `$ION_HOME/config.json`. Ion then loads workspace resources
(instructions, skills, and MCP definitions). It does not merge project-level
settings.

In the TUI, `Ctrl+L` opens the model picker. Press it again to sign in
without clearing your draft. If `--model` names a route that needs credentials,
Ion keeps your initial prompt in the editor. After signing in or switching
models, press `Enter` to send it. Print mode stops with an error instead.

`Shift+Tab` cycles thinking levels without changing the model default.
In `/thinking`, press `Enter` to apply a level or `Ctrl+S` to also save it
as the default for that model.

Ion highlights fenced Markdown code blocks as replies stream and in History.
`Ctrl+O` opens History with expanded tool output. Press `y` there to copy
the first visible item. `Ctrl+X` requests a
clipboard copy of the last assistant reply. `Ctrl+-` undoes a draft edit.
`Ctrl+Y` restores cut text; `Alt+Y` cycles through earlier cuts.

`Enter` steers during a turn; `Alt+Enter` queues a follow-up. Queued messages
appear above the draft as `Steer:` or `Follow-up:` previews. `Esc` stops
the turn from the composer. `Ctrl+C` clears the draft; press it twice
quickly to quit. In a Unix shell with job control, `Ctrl+Z` suspends Ion
and `fg` resumes it. Use `/settings` to change display options or set fullscreen
and compaction hints for future launches. `/hotkeys` (or `/help`) lists shortcuts.

Reopen by full ID or an unambiguous prefix/suffix (at least eight characters)
with `ion --session ID`; `ion inspect ID` also works. Use `id:ID` to select
an ID explicitly, or `./filename` to create a path that resembles an ID.
Duplicate IDs require a journal path. Use `/name <name>` to name a saved session (`/name --clear` removes its name);
names are searchable in `/resume`. Use `/session` to inspect session identity, state, model, and usage, and
`/copy` to request copying the latest committed assistant text through OSC 52.

Use `/fork` to branch from an earlier user message, `/tree` to navigate
branches, or `/clone` to duplicate the current session. `/compact` summarizes
older context without removing it from History.

Before moving or copying a saved session, close all readers and writers.
Keep the SQLite journal and its `-wal` file together if one exists: the WAL
can contain committed changes. If you rename `a.db` to `b.db`, also rename
`a.db-wal` to `b.db-wal`.

To switch models, type `/model provider/model` or a unique model ID from
the current catalog. Partial, ambiguous, and unavailable names open the fuzzy
picker instead. Search with terms like `astra openai`.
`Ctrl+P` cycles available routes. Switching with `/model`, `Enter` in the
picker, or `Ctrl+P` changes the session, not the default for future launches.
Press `Ctrl+S` in the picker to switch and save a new default. Ion saves
newly discovered routes so you can resume without rediscovering the endpoint.
Use `--model PROVIDER/MODEL` for a one-launch override. Unqualified model IDs (including slash-bearing IDs such as `vendor/model`)
or unique substrings also work on the CLI; an explicit known provider prefix
takes precedence. Ambiguous names require a qualified route. Both `--model` and `/model` also
accept `model:effort` shorthand (for example `provider/model:high`) when the
full literal ID does not exist; literal colon-bearing IDs win first, and
explicit `--thinking` takes precedence over the suffix.

Saved sessions
resolve their recorded route exactly, never by a fuzzy model search. If two local endpoints advertise the
same provider/model ID, configure the intended endpoint with `ion use` before
selecting it.

Use `/scoped-models` to choose and order routes for `Ctrl+P`. Press `Space`
to toggle a route, `[` or `]` to move it, `Enter` to apply, or `Ctrl+S` to save.
You can also limit cycling with `--models 'openai-codex/*,local/test'` or
the `enabled_models` array in `$ION_HOME/config.json`. An empty array means
all models; individual patterns cannot be blank.
`Ctrl+P` follows pattern order. Each route appears under its first matching
pattern, sorted by `provider/model` within that group. Cycling limits never
restrict `/model` or the `Ctrl+L` picker.

Reopening a settled session uses its last explicit model selection or model
turn, whichever came later, resolved against today’s route configuration. `--model` overrides
that choice, not the authority of an interrupted turn. A shell command
doesn’t change the session’s recorded model. If a route points to a new
endpoint, Ion keeps the public conversation and tool results but leaves
out the previous endpoint’s private reasoning and native response metadata.
Older records without endpoint information remain readable in History.

In an idle Unix TUI, type `!git diff` and press `Enter` to run the command
without contacting a model. The result is available to the next prompt.
Use `!!git diff` to keep both the command and its output out of model
context. Both forms are saved in History. `Esc` stops a running command.
Shell commands are unavailable when `bash` is disabled or in read-only mode.

`ion -c` reopens the latest session in the current folder, and `ion -r`
opens the same picker as `/resume`. It shows the 50 most recent sessions first.
Select **Load more sessions…** to browse older ones, or type to search by first
prompt preview, session ID, or journal path. Searches include older sessions
without having to load them manually. `Tab` switches between this folder and
all folders; `Ctrl+N` filters to named sessions, `Ctrl+S` toggles recent
activity vs. newest created order, and `Ctrl+P` shows the selected journal path. Reopening does not
rerun any work.

While a shell command runs, the TUI shows a short output tail. Once it settles, open
History (`Ctrl+O`) and press `o` to page the captured output. This opens
the tool at the top of the History view, or the latest captured output if
no tool is there. In History, Fullscreen, or the output viewer,
`Ctrl+Shift+F` opens Find. `Enter`/`Ctrl+G` moves to the next match;
`Shift+Enter`/`Ctrl+Shift+G` moves to the previous one. `Esc` closes Find.
In the output viewer, Find searches beyond the History preview and ignores
ASCII case. If the count shows `4096+`, narrow the query. Drag over text in
History, Fullscreen, or the output viewer to copy that selection (requires
terminal OSC 52 support). Use `←`/`→` to
change output pages and `Esc` to return to History. In History or Fullscreen,
`Ctrl+Up` / `Ctrl+Down` jumps between conversation messages without recalling
or changing your draft. `Ctrl+Home` goes to the top; `Ctrl+End` follows new output.

Inline is the default and preserves the shell’s native scrollback. Some
terminals can move the visible draft into scrollback during a sharp resize,
before Ion can repaint it. Start with `ion --fullscreen` to keep drafts on
the alternate screen instead. Set `ui.fullscreen` in `config.json` to
make fullscreen the startup preference; `--inline` overrides it for one
invocation. F10 changes only the running terminal layout.

Ion builds a coding-agent system prompt with the active tools, workspace
and agent-home instructions, and discovered skill descriptions. Skills
come from workspace `.ion/skills` and ancestor `.agents/skills` directories
(up to the Git root), `$ION_HOME/skills`, and the shared `~/.agents/skills`
directory. Changing `ION_HOME` does not move the shared directory.
Add paths with repeatable `--skill` or skip discovery with `--no-skills`.
In the interactive composer, type `/skill:` to list skills. Tab completes a name;
`/skill:design review the retry logic` sends the selected skill body and your task.
An unknown name stays in the draft. Use `//skill:design` to send the literal text.
Use `--no-instructions` to skip instruction files. `--system-prompt` and
`--append-system-prompt` accept literal text or a regular file path.

- `--tools` selects built-ins with a comma-separated allowlist or signed
  deltas. The default is `read,write,edit,bash,compact`; opt into delegation with
  `--tools +subagent` or toggle **Subagents** in `/settings` while idle.
  Launch flags set the initial selection. The interactive toggle saves the
  preference and overrides subagent selection for the rest of this process,
  including after `/reload` or a session switch. Read-only and no-tools
  sessions cannot enable delegation. With the default loadout, Ion uses
  native tool controls where supported. The model can list, inspect, and
  run other enabled tools through `toolbox`. On OpenAI Responses and Gemini,
  activated MCP tools use `toolbox` even when subagents use native controls.
  File and shell tools stay direct. Explicit
  `--tools` and `--exclude-tools` selections keep built-ins direct.
  `ion config` shows the saved state. The setting is stored in
  `default_tools`, so it works with existing allowlists and deltas. Use `/reload` while idle to reload saved
  configuration, instructions, skills, and MCP definitions without changing
  the session's model or working directory. Saved allowlists replace the stock tools; signed
  deltas modify them. CLI allowlists replace saved defaults and CLI deltas
  modify them. `--exclude-tools` removes built-ins by name.
  `--read-only` starts with `read,grep,find,ls,compact` and rejects subagents and
  write/shell tools; it ignores saved defaults and omits MCP. Explicit
  `--code-mode` can call only the tools available in that session.
  `--no-tools` disables all model-callable tools, including Code Mode,
  subagents, MCP, and the compact tool. A paused turn from an older build
  may require `--tools -compact` or `--tools +subagent,-compact` to restore
  its original tool authority.
- `--thinking` (alias `--effort`) accepts `off`, `minimal`, `low`, `medium`,
  `high`, or `xhigh`, subject to the model capabilities. `off` explicitly
  disables reasoning where the provider wire format supports it (for example
  Gemini thinking budget `0`) and omits reasoning effort elsewhere. `--max-steps` limits model steps per turn, `--max-output` limits
  output tokens per request, and `--timeout SECS` requests cancellation in print mode.
  Ion waits for work to stop and cleanup to finish, so it may exit later.
- Automatic compaction and the agent-directed compact tool are enabled by
  default. Context usage reminders are independently opt-in with
  `--compaction-hints`; suppress them with `--no-compaction-hints`.
  Use `--tools -compact` to keep automatic compaction without the tool, or
  `--no-compaction` to disable both and suppress reminders. The latter rejects
  `--tools +compact` and skips resolving the unused `compaction.model` in
  `config.json`. Tune automatic compaction with `--compaction-model PROVIDER/MODEL`
  or `--context-window TOKENS`.
  The compact tool is called directly, not through Code Mode. SDK callers
  explicitly include `CompactTool` in their tool catalog.
- `--cache-retention` (or `cache_retention` in `config.json`) accepts `none`,
  `short` (default), or `long` to control prompt-cache breakpoints and extended
  provider TTLs where supported.
- Use `--session PATH` to choose a journal, `--no-session` for memory
  only, and `ion -p --recover-turn --session PATH` to recover an interrupted
  turn.

## Authentication, worktrees and automation

Use `ion login PROVIDER` to sign in or save a key. `ion logout PROVIDER`
removes stored credentials, not environment variables. In the TUI use
`/login` and `/logout` to refresh the running session as well.

Start a fresh session with `ion --worktree` for a separate Git checkout.
Ion keeps the worktree and reports its path on exit. Reopen its saved
session without `--worktree` to use that checkout again.

- `ion -p --json` streams JSONL. Each turn ends with a `turn_settled` event
  containing `session_id`, the outcome, committed token usage, and `final_text`
  (the final assistant answer, when present).
- `ion rpc` serves JSONL over stdio. `status` returns `session_id`, `model`,
  `effort`, and `name`; `follow_up` queues another prompt, `compact` summarizes
  older context while idle, `set_thinking` updates session effort, and
  `set_name` updates the session name.
- Configure an ACP editor to launch `ion acp`. Each connection can create or
  load up to eight distinct sessions. Open another connection for a ninth.
  Ion rejects editor-provided MCP servers.
- To prompt another ACP agent, run
  `ion acp connect --prompt "Describe the project" -- PROGRAM [ARGS...]`.
  Use repeatable `--image PATH` to attach PNG, JPEG, GIF, or WebP images to the
  first prompt, `--auth METHOD_ID` to authenticate, and `--session-id ID` to
  load a session if the peer supports it. `--permission` defaults to `cancel`;
  alternatives are `reject`, `allow-once`, and `allow-always`. `--json` emits
  `initialized`, `session`, `update`, and `done` events as JSONL.

To embed Ion in Rust, see the [SDK example](crates/ion-runtime/examples/embedded.rs).
It runs with a scripted provider.

## Workspace

`ion-wire` → `ion-core` → `ion-runtime` → `ion-coding` / `ion-proto` / `ion-tui` → `ion-cli`

- `crates/ion-wire` — provider-neutral messages, tool schemas, usage, and streaming wire adapters.
- `crates/ion-core` — sans-I/O `TurnMachine`, SQLite WAL `Journal` + `ArtifactStore`, detached `History`, context projection via `ContextConfig`, and semantic `Transcript`. Compiles natively and to `wasm32-unknown-unknown` (`--no-default-features`).
- `crates/ion-runtime` — Tokio driver, sole-writer `SessionActor`, disposable `Observer`, composable `RuntimeProfile` (tools, hooks, supervisor), and Tier-1/Tier-2 Rust SDK.
- `crates/ion-coding` — `read`, `write`, `edit`, `bash`, MCP discovery and activation, subagents, and opt-in Monty Code Mode (`--code-mode` in the CLI).
- `crates/ion-proto` — stdio JSONL RPC and ACP adapters over `Session` + `History` + `Observer`.
- `crates/ion-tui` — input-first terminal renderer with append-only inline scrollback and alternate-screen full history/fullscreen.
- `crates/ion-cli` — `ion` binary.

## Checks

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo test --locked --workspace
cargo check --locked -p ion-core --no-default-features --target wasm32-unknown-unknown
```

## License

MIT. See [LICENSE](LICENSE).
