# Ion

Ion is a local-first coding agent written in Rust. Use it in a terminal, pipe work
through the CLI, or embed it in a Rust application. Ion is not yet released.

[Terminal controls](#interactive-tui) · [Models](#models-and-configuration) · [Sessions](#sessions-and-branching) · [Tools](#tools-skills-and-compaction) · [Automation and SDK](#automation-and-rust-sdk)

## Quick start

Build with Rust 1.99 or later, then run `ion` in a terminal to sign in and pick a model.

```sh
cargo build --locked --bin ion
export PATH="$PWD/target/debug:$PATH"
ion
```

**By default, tools run on your host without an OS sandbox.** Use
`--workspace-write` on macOS or Linux to restrict writes and sandbox shell
commands. Native reads still have host access. Tool filters and Git worktrees
alone do not provide OS isolation.

```sh
ion "Find the tests for this module"
ion --workspace-write "Fix the failing tests in this directory"
ion -p "Explain this module" "Suggest a focused regression test"
git diff | ion -p --read-only "Review these unstaged changes"
ion -p --tools +grep,-bash --thinking high --compaction-hints "Trace the request path"
```

With terminal stdout, a positional prompt starts an interactive session.
`-p` (`--print`), `--prompt TEXT` or redirected stdout selects print mode.
Pass multiple positional prompts with `-p` or repeat `--prompt` to run turns
in order in one session. Ion stops at the first unsuccessful turn. Piped stdin precedes the first prompt or serves as the whole
prompt. Use `--` before a prompt that starts with a hyphen or matches a subcommand.

## Interactive TUI

| Key or command | Action |
| --- | --- |
| `Enter` | Send the draft. During a turn, queue steering until the next model or tool-batch boundary. |
| `Alt+Enter` | Queue a follow-up for after the turn succeeds. The queue shows steering first, then follow-ups. |
| `Alt+↑` | Restore all queued steering, then follow-ups, above the current draft (`Option+↑` on macOS). Queued messages live in memory only. Once claimed, steering leaves the queue and can no longer be recalled. |
| `Esc` | Dismiss suggestions first, then stop the current turn or shell command. When idle, dismiss a warning. |
| `Esc` twice | When idle with an empty draft, choose a prompt or steering message to edit in a new branch. Prompts run oldest to newest with the latest selected. The branch starts before the selected turn and opens the prompt in the editor. File changes aren’t undone. |
| `Ctrl+C` | Stop active work without clearing the draft. When idle, clear the draft (`Ctrl+-` to undo when offered). Press again within 3 seconds to quit. Other input cancels the confirmation. |
| `Ctrl+D` | Delete ahead. On an empty recall, return to the draft. On an empty, idle prompt, exit unless another session has an unsent draft. |
| `Ctrl+-` | Undo a draft edit. |
| `Ctrl+G` | Inspect or edit the full draft in an external editor. |
| `/new`, `/resume` | Start fresh or switch to a saved conversation. |
| `Alt+R` | Answer a pending [question or approval](#questions-and-approvals) without replacing your draft. |
| `Alt+I` | Attach or remove a local image. `Alt+S` sends the reviewed image and text together. |
| `Alt+E`, `/commands` | Manage this session’s live commands or inspect earlier results without rerunning them. |
| `Alt+C` | Filter recorded edits and writes. `Enter` opens the result in History. `←` and `→` inspect nearby Bash results. `Ctrl+R` drafts a revision without sending it. |
| `Ctrl+R` | Search recent prompts and shell commands. Type to filter, press `Ctrl+R` again for an older match, then `Enter` to edit without sending. |
| `Ctrl+Y`, `Alt+Y` | Restore cut text, then cycle through earlier cuts. |
| `Ctrl+Z` | Suspend Ion in a Unix shell with job control. Run `fg` to resume. |
| `Ctrl+L`, `/model` | Open the model picker. Press `Ctrl+L` again to manage providers without losing your draft. |
| `Ctrl+P` | Cycle native models or the current ACP agent’s models. Use `/model` or `/agent` to switch agents. |
| `Shift+Tab`, `/thinking` | Open Thinking. Use `↑`/`↓` and `Enter` to choose a level, or `Esc` to cancel. Press `Shift+Tab` again to cycle, or to confirm after moving. |
| `/speed` | Choose standard or fast service on supported models. `Ctrl+S` saves the highlighted tier without changing the current session. |
| `Ctrl+O` | Expand or collapse tool output without leaving the composer. |
| `Ctrl+T` | Show or hide reasoning without changing the model’s effort. |
| `Ctrl+X`, `/copy` | Request a clipboard copy of the latest committed assistant text via OSC 52. |
| `/settings` | Change display options, tools and compaction preferences. |
| `/help` | Search commands and shortcuts. |

Stopping restores unsent steering and follow-ups above your draft immediately.
If you're typing a shell or slash command, Ion keeps the command separate
and puts the returned prompts in local input history instead. Use ↑ or
Ctrl+R to recall them. The same rule applies to `Alt+↑`.
`Accepted:` marks committed steering waiting for tool results. You can't
recall it with `Alt+↑`. While `Stopping` shows elapsed time, you can edit
but not send. `Finishing…` means the turn settled but the task hasn't
returned yet. During that interval, `Alt+Enter` still depends on success:
if the task stops or fails, Ion restores the follow-up for editing. This
includes `!` and `!!` commands that exit unsuccessfully or have an unknown
outcome. With no queued prompts, ordinary `Enter` can start a separate retry
once the task returns. Idle shortcuts stay disabled until then.

If a bracketed paste stalls, wait for `Receiving paste…` and press `Ctrl+C`
to discard it. This doesn't stop a running turn. Ion also discards pastes
over 1 MiB. A trailing Enter won't send the old draft or run a partial shell
command. Edit the draft or paste again before submitting.

Enter selects a history entry or file without sending the resulting draft.
On terminals that send identical bytes for a press and a repeat, pause for
half a second before pressing Enter again, or edit the draft first.

**Work in parallel.** Ask Ion to [delegate](#delegation) part of the work.
The main agent coordinates its workers and reports back here. For independent
conversations, run Ion in separate terminals. `/quit` stops the current session
and its workers. Saved history survives; unsent drafts do not.

**Attach an image.** With the session idle, press `Alt+I` before or after
typing your prompt. Enter a local path (relative to the session workspace or
absolute, without quotes) and press `Enter`. Ion reads one PNG, JPEG, GIF or
WebP up to 2 MiB and shows the attachment below your draft. It doesn't read
the clipboard. Edit the text and press `Alt+S` to send, or `Alt+I` to remove
the image without clearing the text.

Image sends require plain text and can't be queued. Remove the attachment
before recalling a prompt, running a command, or changing models or sessions.
Prompt recall restores text only. Accepted images stay in the session history,
even if the provider rejects them. Ion won't retry that send as text alone.

`Ctrl+T` and `Ctrl+O` change what you see without switching terminal modes.
Collapsed reasoning appears as `Thinking…`. The footer uses one row when there’s room and
at most two otherwise. The directory and branch sit on the left, with the
model and context usage on the right. The footer shows `full-access`, `workspace-write` or `read-only` (`host`, `WS` or `RO` on narrow screens), or `ACP` for an external agent. See `/session` for details. Ion shows the provider when it fits,
a token count when the context window is unknown, and `manual` when automatic
compaction is off. Use `/settings` to toggle input/output totals and the last
request’s cache hit rate (`CH`), time to first token (`TTFT`) and throughput.
Timing is off by default. For the latest completed stream, `4.29s · 18.5 tok/s`
means 4.29 seconds to the first text, reasoning or tool output, then 18.5
reported output tokens per second from that point to stream completion.
Retry waits and tool execution are excluded. Timings aren’t saved in history.

On Codex subscriptions, `5h 82% (1h20m) · wk 67% (3d4h)` shows the remaining
share of each reported window and time until reset, instead of dollar cost.
Ion reads these limits from inference responses, including HTTP 429. It makes
no background usage requests. The percentages are snapshots, not live account
totals. Missing or expired windows disappear until reported again.

In inline mode, scroll with your terminal to see earlier messages and shell
output. Ion shows recent reasoning above the composer and folds it to
`Thinking…` before publishing older replies to scrollback. For reasoning
longer than the available space, inline shows the end of the block. Press
`F10` to scroll through the entire session with your current display settings.
Ion doesn't rewrite existing scrollback or rows it can't locate after a resize.

Menus such as `/settings` and prompt history (`Ctrl+R`) use a temporary screen
so they don't push shell output out of view. In searchable menus, `Esc` clears
the filter first, then goes back or closes the menu. `Ctrl+C` goes back or
closes immediately. `Ctrl+U` clears just the filter. Draft completions stay inline.

During a sharp resize, some terminals move drafts or tool previews into
scrollback before Ion can repaint them. A stale preview doesn't mean the tool
ran twice. `ion --fullscreen` keeps these rows on the alternate screen. **Fullscreen default** in `/settings` applies when you return to the
conversation and saves the default. Use `--inline` for one launch or `F10` to
switch layouts without saving.

Pastes longer than 10 lines or 1,000 characters appear as a single label in a prompt. Move across the block with an arrow key, remove it with Backspace or Delete, or restore it with `Ctrl+-`. Ion sends the text, not the label. Arguments to an explicit shell or slash command stay visible.

By default, Ion groups tool calls and hides inline diffs. Press `Ctrl+O` to
inspect tool output or `/changes` to review a recorded edit. Turn on
**Inline diffs** in `/settings` for persistent edit and write previews.
An edit shows a diff. A write shows the text published at the time, up to
256 KiB, even if the file has changed since. Both tools replace each file
atomically. If two names are hard links to the same file, changing one
leaves the other pointing to the original contents.
Filter settings by name or type `tools`, `display`, `status`, or `context` to
see a whole section.

With **Group tool calls** on, the heading counts requests by type, such as
`1 read · 2 searches`. Rows appear as calls run. Failures and unfinished jobs
take priority over the breakdown on narrow screens. A single call gets one
heading. A new response starts a new group, even if it
contains no visible prose. Inline mode moves a completed batch into scrollback
without waiting for the final answer. `Ctrl+O` temporarily shows individual
results with a blank line between calls. Web Search and Fetch show short
summaries even when expanded. Use `Ctrl+Shift+F` to search the recorded
results in History, including page text. `F10` changes the layout, not the
level of detail. Inline mode keeps scrollback compact and shows
recent results above the composer, even after a long answer. If space is tight,
you may see only the latest result’s heading and tail. Press `F10` to scroll
through earlier results. You can keep typing or sending prompts. Press
`Ctrl+O` again to use your current grouping and diff settings.

The lines around the draft change color with reasoning effort and turn amber
for shell commands.

Use `Tab` to complete slash commands, [prompt templates](#prompt-templates), skills and arguments such as `/model` and `/thinking`.
Names accept letters in order: `/sm` suggests `/selected-models`.
Only an exact name runs on `Enter`. Use `/prompts` to search templates and `Ctrl+R` to search input history.
Type `@` and part of a path, then press `Tab` or `Enter` to enter a directory or insert a file.
While file suggestions are open, `Enter` never sends the draft, even during a search
or when nothing matches. Press `Esc` first to send a literal reference.
File completion, `find` and `grep` respect repository ignore rules. Type a
directory explicitly (for example, `@build/`) to search inside it or to narrow
a completion scan that reached the 64,000-entry limit.
If an ignore file can't be read or exceeds 1 MiB, Ion skips the affected
subtree or reports an error if the rules apply to the search root.
An **incomplete** search may have missed matches and has no reliable
continuation offset. Press `Ctrl+O` to inspect the result.
The completion trigger isn't part of the path. If the filename itself starts with
`@`, Ion inserts `./@types/index.d.ts` to distinguish it from `types/index.d.ts`.

### Workspace permissions

Run `ion access` to see the default for future launches. In the terminal,
`/session` shows the access in effect now.

```sh
ion access workspace-write    # Save a default on macOS or Linux
ion --read-only "Review this diff"  # Override it once
ion access full-access        # Restore the original default
```

The choices are `full-access`, `workspace-write` and `read-only`. Ion saves
`access` in `$ION_HOME/config.json`. Launch flags override the saved value
without changing it. Restart to apply a changed default; `/reload` keeps the
current access. Full access still respects tool selection.

In workspace-write mode, the write root is the session’s working directory,
not necessarily the Git root. Shell commands run under macOS Seatbelt or Linux Landlock (ABI 3 or newer)
and seccomp. These restrict filesystem writes and network access. If a shell
restriction cannot be applied, Ion refuses the command rather than running it
unrestricted. Code Mode calls the same tools under the same policy.

This mode does not isolate the whole application. Native file reads and searches
can access files outside the workspace. Ion still contacts model providers and
writes its own journals and logs. Use a separate environment for untrusted code.

### Review pending changes

`git diff` alone misses staged changes. To review the net changes to tracked
files, compare with `HEAD` from the repository root. Check for untracked
files separately and name the ones Ion should read:

```sh
git ls-files --others --exclude-standard
git diff HEAD -- | ion -p --read-only "Review this diff and read new.py too"
```

Replace `new.py` with the relevant paths. Use `git diff --cached` instead
for a staged-only review. `/changes` shows edits recorded in the session,
not the current Git diff.

### Shell commands

In an idle Unix TUI, enter `!git diff` to run a command without contacting a model.
The next prompt can use the result. `!!git diff` excludes both command and output
from model context. History records both forms. Neither works in read-only mode
or with `bash` disabled. Ion shows the tail of the output while the command runs.

Open `/commands` or press `Alt+E`. Select a live command to inspect output
or request a stop, even during another turn. When idle, you can also send
one line, close stdin or collect a finished result. Collection consumes the
handle. Like `!!`, these controls are local: the journal records the input
and the process can echo it. Don't send secrets. Recorded results are
read-only and never restore a handle.

A stop request doesn't prove the command exited. Collect its result to check.
If the outcome is unknown, check for surviving processes and partial changes
before retrying. Each session supports up to eight running commands. Running commands and
uncollected results together count toward a limit of sixteen. Commands use pipes, not
a terminal.

On Unix, the CLI starts a supervisor for each Bash command. If Ion dies,
the supervisor tries to kill the shell's process group. A process that leaves
the group can survive. Recovery treats a missing result as unknown and
doesn't rerun the command.

Closing a session stops its managed commands. Reopening restores recorded
results, not live processes. Run servers that must outlive the session under
a separate process supervisor.

### History, search, and copy

Use `↑` at the start of the draft or `Ctrl+R` to recall an earlier prompt. Ion keeps the draft and its cursor position while you edit the recalled prompt. Once you edit a recall, the arrow keys stay within it and another recall cannot replace it. Sending it brings the draft back. To return without sending, press `Ctrl+-` until you’ve undone the recall.

In saved terminal sessions, recall includes recent inputs from the same working
directory, even after a restart. Ion keeps up to 200 distinct entries
per directory in `$ION_HOME/input-history/history.db`. This includes submitted
prompts, skill and template invocations, shell commands (including `!!`) and ordinary slash
commands. New conversations don't send this history to the model.
If loading fails, recall stays in memory. Run `/reload` after fixing the store;
Ion won't backfill inputs from the failed interval.

History marks command-like prompts with `Literal` when Enter sends the text
instead of running the command. The editor shows `Literal text` below the draft
while that protection is active.

Use `/clear-history` to clear recall for this directory without deleting
conversations. Other open terminals keep their in-memory copies. To skip reading
and writing the recall database, use `--no-session` or set `ui.input_history`
to `false` in `$ION_HOME/config.json` and run `/reload`. Disabling persistence
keeps existing entries. Re-enabling it doesn't save inputs from the gap.
Saved session journals still record the conversation and shell commands.

Ion highlights fenced Markdown code blocks as replies stream and in History.
With tools expanded inline, `Ctrl+Up` or `Ctrl+Home` opens History at the previous message or the top. `Esc` returns to your expanded draft.
In History or fullscreen, `Ctrl+Up` and `Ctrl+Down` jump between messages without
recalling or changing your draft. `Ctrl+Home` goes to the top; `Ctrl+End` follows new output.

- **Copy:** In History, `y` copies the first visible item. Drag to copy in History, fullscreen, or the output viewer (requires OSC 52).
- **Inspect output:** Use `Alt+E` to choose a command. In the output viewer, `←` and `→` switch pages and `Esc` returns to History. Press `Esc` again to return to your draft.
- **Review a repair:** `Alt+C` lists recorded changes with the nearest shell results before and after each one. Press `←` for the result before the change or `→` for the one after it. `Esc` returns to the same selection. The order is when results were recorded, not when commands started. A later successful command may be unrelated to the edit.
- **Find:** From the composer, History or captured output, `Ctrl+Shift+F` opens Find. `Enter` or `Ctrl+G` finds the next match; `Shift+Enter` or `Ctrl+Shift+G` finds the previous one. `Esc` closes Find.
- The output viewer searches beyond the History preview, starting at the visible row. The count is local to the matching block. Enter and Shift+Enter continue across blocks and wrap at either end.

## Models and configuration

`ion models` lists providers, saved models and built-in models offline. The TUI
picker can also discover models from configured endpoints. `ion use PROVIDER MODEL`
saves and selects a route. `ion config` shows saved settings and the effective
compaction context window with its source, without credentials.

CLI flags override saved route defaults, which override global settings in
`$ION_HOME/config.json` (by default, `~/.ion/config.json`). Ion loads workspace
instructions, skills, prompt templates and MCP definitions but doesn't merge project settings.
While idle, `/reload` rereads configuration and those resources without changing
the model or working directory. If the active recipient changes, restore the
previous connection or start a new conversation.

### Antigravity and other ACP agents

Ion only uses agents you configure in `$ION_HOME/config.json`. Installing
`agy` on `PATH` doesn’t enable Antigravity. Sign in with `agy`, then select
**Antigravity (Set up)** in `/agent` to refresh its models and enable it without
changing your default model. Press `→` on a peer to refresh or disable it.
You can also add trusted agents directly:

```json
{
  "acp": [
    { "id": "antigravity", "command": ["agy", "acp"], "models_command": ["agy", "models"] },
    { "id": "lab-agent", "command": ["lab-agent", "--stdio"] }
  ]
}
```

Commands are argument arrays, not shell strings. `{"id":"antigravity"}`
is shorthand for the `agy` commands above.
A `models_command` prints one model ID and display name per line, separated
by a tab. For other peers without a listing command, refresh starts the agent
and opens an ACP session in a temporary directory to read its model select
from `configOptions`. It sends no prompt. For agents without a model selector,
use `PROVIDER/default` to keep the agent’s own model.

```sh
ion --agent antigravity --model gemini-4-neon
ion --agent ion                          # Use the built-in agent
ion models --refresh-acp                 # Refresh explicitly configured agents
ion use antigravity gemini-4-neon        # Pin a model from the listing
ion --model antigravity/gemini-4-neon --thinking high --prompt "Review this diff"
```

Plain `ion models` stays offline. `--json` lists `acp_providers` and marks
their models with `"backend":"acp"`. For ACP, `enabled_efforts: null` means
unknown and `[]` means the selected model offered no supported levels. Ion
offers and saves only levels advertised for that model. Until then, it uses
the peer default unless you request a level explicitly. Ion checks explicit
levels after selecting the model. If the peer rejects one, the terminal resets
to the peer default for the next prompt without resending the failed prompt.
`/model` (`Ctrl+L`) shows cached choices
when disconnected and live choices when connected. Opening it never starts
an agent. Refreshing models in `/agent` updates the cached listing, not the
connected session’s choices. If the agent or its listing command changes
while the menu is open, reopen `/agent` before refreshing or disabling it.
`Ctrl+P` stays within the current agent or cycles native models.

Ion groups variants such as `gemini-4-neon-high` under `antigravity/gemini-4-neon`.
If the peer has no default for that family, choose a level explicitly with `→`
in the picker, `/thinking high` or `--thinking high`.

**Only configure trusted peers.** The peer process and its own tools run with
host access, even when you restrict Ion’s tools. `--worktree` sets the peer’s
workspace. When the peer requests permission, press `Alt+R` to review and
allow once or deny. Print mode never grants permission. A peer can act without
asking.

By default Ion requires full access for ACP routes and refuses `--no-tools`,
`--review-bash`, tool allowlists and exclusions. To offer Ion’s workspace tools
to a peer that advertises HTTP MCP, set `"tool_bridge": true` on that peer:

```json
{ "id": "lab-agent", "command": ["lab-agent", "--stdio"], "tool_bridge": true }
```

Ion sends the peer a private loopback MCP server named `ion` when creating or
loading a session. Setup fails if the peer doesn’t advertise HTTP MCP. The
bridge offers only the active subset of `read`, `write`, `edit`, `bash`,
`grep`, `find` and `ls`. It honors `--read-only`, `--workspace-write`,
`--full-access`, tool selection and Bash review **for calls through Ion**.
It doesn’t force the peer to use those tools. `/changes` distinguishes files
Ion actually published from unverified changes reported by the peer.

Ion applies model and effort changes on the same peer before the next prompt.
Use `/agent ID` or `/agent ion` to switch owners. In a nonempty conversation,
choose whether to bring a bounded excerpt of recent public context (`Tab` to
preview) or start empty. Both open a new conversation in the same checkout,
without sending a prompt. `Esc` cancels. `/resume` and `--session` reuse the
saved route and try `session/load` on the next prompt. If the peer cannot
resume, Ion keeps the saved binding and offers history or a new conversation. [Execution and recovery details](docs/architecture.md#native-session-ownership).

For a one-shot invocation without configuring a provider, use
[`ion acp connect`](#automation-and-rust-sdk):

```sh
ion acp connect --prompt "Describe this project" -- agy acp
```

### Custom models and API providers

For an OpenAI-compatible server, use the API base URL
without `/chat/completions` and the exact model ID the server advertises:

```sh
ion use local my-model --endpoint http://localhost:8080/v1
ion use local vendor/another-model
ion --model local/vendor/third-model
```

The first command saves and selects the model. The second adds a model on the
same connection. Ion reuses the server, API format and key variable only when
they agree across the provider’s saved models. Context limits, pricing and
thinking defaults stay with each model. Use separate provider names for
different servers.

The third command uses a new model without changing the default or probing
the server for a model list. For a saved session, Ion records the binding in
`config.json` so resume doesn’t have to guess the connection. `--no-session`
keeps the launch binding in memory. If connections disagree, bind the model
explicitly with `ion use` and `--endpoint`.

In `config.json`, each entry in `providers` describes one connection. Put model
limits, prices and thinking defaults on the individual models. For example:

```json
{
  "default_model": "local/vendor/another-model",
  "providers": [
    {
      "id": "local",
      "endpoint": "http://localhost:8080/v1",
      "wire": "chat",
      "models": [
        { "id": "my-model", "context_window": 65536 },
        { "id": "vendor/another-model", "context_window": 131072 }
      ]
    }
  ]
}
```

`default_model` pins a saved model. Without a pin, `last_model` tracks the last selection. Both use exact IDs. Only the first slash separates
the provider from the model ID. Changing the default doesn't move the models.
Use one entry per connection, even if several connections have the same
provider ID. Each provider/model pair must be unique. To move just one model,
use `ion use` with `--endpoint`; editing the connection affects all its models.
Keep keys out of this file: `api_key_env` names an environment variable.

For a custom Chat gateway, set `chat_reasoning` on each model that needs a
different request format. For example, `{"id":"vendor/flash","chat_reasoning":"deepseek","default_effort":"High"}`
sends `thinking.type`, `reasoning_effort` and the assistant's
`reasoning_content` on tool follow-ups. Other formats are `openai` (default),
`openrouter` and `xiaomi`. Use the format your gateway accepts, not the name
of the model's original vendor. Set `chat_token_field` on the connection if
the gateway requires `max_tokens` instead of `max_completion_tokens`.

New connections default to Chat Completions. For another API, pass
`--wire responses`, `--wire anthropic` or `--wire gemini`. For a keyless
local server, omit `--api-key-env`. Otherwise pass a variable name such as
`--api-key-env LAB_API_KEY`, or run `ion login local` to enter a key privately.

**Providers.** Run `/providers` to browse models by provider, check which
credential source is in use, sign in, or remove a saved key. Choose **Add custom
provider** to save an endpoint and an initial model without changing the active
session or default. Enter an environment variable *name*, not a key. If no
model is configured, Ion opens the new provider’s actions. Select **Choose a
model** to browse or **Save API key** to enter a credential privately. A saved key applies to every
route with that provider ID. An environment variable takes precedence over it.
The list reports local configuration, not whether the service accepts a key.
Saved keys remain removable even after you delete the provider's last route.
On first sign-in with no model configured, Ion selects and saves the provider's
default model. Signing in to another provider opens its models for you to choose.

**Authentication.** `ion login PROVIDER` signs in or saves a key. Use `openai-codex`
for Codex sign-in. Anthropic requires an API key, not a Claude subscription token.
Built-in API-key providers read `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`,
`GEMINI_API_KEY`, `DEEPSEEK_API_KEY`, `OPENROUTER_API_KEY`, `XIAOMI_API_KEY`, and
`META_API_KEY`. Meta uses an API key, not a Muse subscription. OpenRouter lists a
curated subset; use `ion use openrouter vendor/model` for other chat models.
`ion logout PROVIDER` removes stored credentials, not environment variables.
`/login` and `/logout` refresh the current session. Other processes can still
hold authenticated clients. Ion reports invalid routes and missing credentials at startup.
Use the exact case of a configured ACP agent ID in `--model agent/model`.
To select a gateway model whose name starts with that agent ID, include
the gateway prefix: `--model gateway/agent/model`.

If `--model` needs credentials, print mode fails. The TUI keeps the initial prompt
in the editor. Sign in or switch models, then press `Enter` to send it.

### Select a model

- **TUI:** Use `/model provider/model` or a unique catalog ID. Partial, ambiguous, or unavailable names search across providers, including unconfigured catalog entries. Try `astra openai`.
- **Picker:** Open with `Ctrl+L`. `Enter` switches immediately if the model has a usable saved thinking default, no options, or only inferred custom controls. Otherwise, it opens Thinking and then Speed, skipping unsupported options. Press `→` to review or override options even when a default is saved. `Esc` backs out without switching.
- **Markers:** `✓` marks the active model, `★` the startup default, `•` a favorite or promoted model, and `!` an unavailable or conflicting route. `ACP` identifies an external agent.
- **Provider filter:** Press `Tab` to choose a provider or **All providers**. Changing providers replaces a known `provider/` prefix and keeps the rest of your search.
- **Startup model:** Without a pin, new sessions use your last confirmed picker choice or direct `/model` selection. `Ctrl+S` pins or unpins the highlighted model without switching the current conversation. With a pin, `Enter` switches only the current session. `Ctrl+P` cycling never changes the startup model. Resuming uses the session's own model.
- **Speed:** `/speed` changes the current session with `Enter`. `Ctrl+S` saves the per-model default instead. On supported Codex models, `standard` uses regular service and `fast` requests priority service, which may increase usage on future runs too.
- **CLI:** `--model PROVIDER/MODEL` and `--thinking LEVEL` apply at launch and again on `/new` without changing saved preferences. Unique substrings and unqualified IDs (even `vendor/model`) work. Known provider prefixes take precedence. Qualify ambiguous names.
- **Effort:** Both forms accept `model:effort` (for example, `provider/model:high`). Literal IDs containing colons win first. Qualify discovered IDs such as `local/next:high` with the provider. To request high effort on `local/next` instead, use `--model local/next --thinking high`. An explicit `--thinking` overrides the suffix.
- **Thinking level:** `Shift+Tab`, the `/thinking` picker and `/thinking LEVEL` change only this session. `/thinking default` restores the configured level. In the thinking picker, `Ctrl+S` saves the highlighted level for the model and `Backspace` removes the highlighted default. Neither changes the current effort. If a saved level is no longer supported, Ion ignores it and shows it on the default row, where `Backspace` removes it. During a turn, changes apply to the next request, not one already in progress.

`--thinking` (`--effort`) accepts `off`, `minimal`, `low`, `medium`, `high`, `xhigh`,
or `max`, subject to model support. To narrow the choices for one model, edit its
entry under `providers[].models` in `$ION_HOME/config.json`, then run `/reload`:

```json
{"id":"example","default_effort":"High","enabled_efforts":["Low","High","XHigh"]}
```

Use the config spellings `Off`, `Minimal`, `Low`, `Medium`, `High`, `XHigh`, `Max`.
The list must be nonempty, contain distinct supported levels and include any
saved default. Omit it to allow every supported level. The restriction applies
to explicit choices in the picker, commands, RPC and delegated calls. It doesn't
limit a provider's internal reasoning when you leave effort unset. If the current
level prevents a reload, switch to a permitted level first.

### Selected models

In `/model` (`Ctrl+L`), press `Ctrl+F` to favorite or unfavorite the highlighted model. Press `Alt+↑` or `Alt+↓` to swap it with the previous or next visible favorite. Each change saves immediately without switching models. Favorites appear first in cycle order, followed by the rest of the catalog. Remove the last favorite to cycle through all models again.

For bulk changes, patterns, or a `--models` or session-only override, press `Ctrl+E` in the picker or run `/selected-models`. Direct favoriting won’t overwrite patterns or overrides. `Ctrl+C` returns to the previous menu with its filter intact. The editor
shows saved and cached models immediately, then refreshes configured endpoints
without discarding your edits. Press `Enter` to toggle a model and `Alt+↑` or `Alt+↓` to reorder it.
`Space` also toggles a model when the search field is empty. Otherwise it adds a space to the query.
`Ctrl+A` enables all matches, `Ctrl+X` clears them, and `Ctrl+P` toggles the highlighted
provider. Changes apply to this session. `Ctrl+S` saves without closing the list;
`Esc` clears the filter before closing. Closing doesn’t undo changes. `/reload` discards session-only list edits and reapplies `--models` or the saved list. Clearing every row lets you start a new list;
choose at least one before saving, or press `Ctrl+A` with no filter to reset to all.
You can also use `--models 'openai-codex/*,local/test'`
or the `enabled_models` array in `$ION_HOME/config.json`. An empty array includes
all models. Individual patterns cannot be blank.

Editing another provider keeps patterns such as `local/*` live for future models.
If you deselect part of a saved group, the editor asks you to press `Ctrl+S` again
before replacing that pattern with individual models.

`Ctrl+P` follows pattern order. Each route appears under its first matching pattern,
sorted by `provider/model` within that group. `/model` and `Ctrl+L` search the
whole catalog, including offline models, as soon as you type.
Rows show the model and provider. The highlighted model’s details include the
context window and release date when known.
Search by model or provider. For a family and version, try `opus56` or `56opus`.
Both lists group ready models by provider, starting
with the active provider, then the saved default’s provider, then the rest
alphabetically. The checkmark marks the active model. Within each provider,
the newest known releases come first.
Ties and undated models use natural version order (4.10 before 4.9).
Unavailable routes come last. [Catalog sources and limits](docs/model-catalog.md).
An explicit `/model provider/model` still selects a route outside the scope.

## Sessions and branching

Ion runs one conversation per terminal. Finish the turn or stop it with
`Esc` before switching. Use `/commands` to collect outstanding commands first.
Ion saves the resolved workspace path. If that path now points elsewhere,
Ion won't reopen the conversation there automatically. To use a different
folder deliberately, run `ion --session ID --cwd PATH`.

A successful switch releases the previous journal. If the new session can't
open, buffered text stays editable instead of running in the wrong workspace.

Drafts, cut text and unsent follow-ups stay in memory with their saved
journal until you return or quit. Finish or clear the draft before switching
if the picker can’t list the journal or its saved workspace is unavailable, even if you
opened it with `--cwd`. Empty journals need a name to appear in the picker.
If you’ve cut text and can’t return via `/resume`, Ion asks before switching.
Choose **Keep this conversation** and press `Ctrl+Y` to restore the cut.
Ion also asks before discarding a memory-only conversation.

| Command | Action |
| --- | --- |
| `ion -c` | Reopen the latest saved session in this folder. |
| `ion -r`, `/resume` | Browse saved sessions. The picker pauses follow-ups. Dismiss it to resume the queue. A failed switch restores queued input for editing. |
| `/new` | Start a fresh conversation. |
| `ion --session PATH` | Open or create a journal. Use `--no-session` for memory only; it disables `/resume`. |
| `ion --session ID`, `ion inspect ID` | Reopen or inspect a saved session by ID. |
| `/session` | Show identity, recovery state, model, and usage. |
| `/name <name>`, `/name --clear` | Name a saved session or remove its name. |
| `/changes` | List published paths, including nested calls and partial batches, newest first. These are session records, not a working-tree diff. In History, press `r` to revise the top visible change. |
| `/fork`, `/tree`, `/clone` | Branch from an earlier user message, navigate branches, or duplicate the current session. |
| `/compact` | Summarize older context without removing it from History. |
| `/recover` | Recover an interrupted turn. In print mode use `ion -p --recover-turn --session PATH`. |

If Ion lost the result of a shell command you started, `--recover-turn`
records the outcome as unknown, exits nonzero and skips any supplied prompts.
Check the command's effects before sending a fresh prompt. Ion doesn't rerun
the command.

**Reopening doesn't rerun work.** Supply a full ID or an unambiguous prefix or
suffix of at least eight characters. Use `id:ID` to force ID lookup or `./filename`
to create a path that resembles an ID. If an ID is duplicated or a journal
cannot be checked for duplicates, retry or specify the journal path. The
picker can still show other sessions while one journal is locked.

A saved session has one writer. If another writer holds it, `ion -c` reports
“Session already open” instead of waiting, attaching or branching. Retry after
the writer closes. Use `ion inspect` for a read-only snapshot.

On Unix, discovery caches validated journal headers, not prompts or names.
The catalog is disposable. Ion checks changed files and nonempty WALs through
SQLite and rechecks the selected session before use. If the latest known
session is incompatible, a journal header cannot be verified, or multiple
sessions tie for latest activity, `-c` refuses to guess. Use `-r` to choose
a session or pass `--session PATH`.

The picker shows the 50 most recent sessions first. Choose **Load more sessions…** or type to search names, IDs, paths and conversation text. Ion checks user and assistant messages in the background only while filtering. All terms must match the same session. Use quotes for a phrase, as in `parser "missing comma"`.
`Tab` switches between this folder and all folders. `Ctrl+N` filters to named sessions.
`Ctrl+S` sorts by recent activity or newest creation time. `Ctrl+P` shows the selected journal path.

In `/tree`, `r` marks the revision. A branch tip shows its name when set and a prompt preview to distinguish it from siblings. Opening a tip resumes that branch. Choosing a prompt forks before it and restores the full prompt for editing.

**Model on cold resume.** A settled session uses its last explicit selection or model
turn, whichever came later. Shell commands don't change it. Ion resolves the route
exactly against current settings, never by fuzzy search. If two local endpoints
advertise the same provider/model ID, select the intended endpoint with `ion use` first.
`--agent` alone keeps a saved model owned by that agent, even if its default has changed.
`--model` overrides the choice for a settled session, not an interrupted turn's authority.
`/resume` resolves thinking effort like a fresh launch: `--thinking`, then an explicit
model suffix, then the model's saved default. It doesn't carry over a session-only
thinking level from the conversation you leave. A fork or clone on the same
model keeps the current level, including the provider default, unless a model
suffix supplies a level.

**Changing recipients.** A saved name alone doesn't authorize sending history
to a different endpoint, account identity, ACP command or separate summarizer.
If the destination changed or an older journal lacks that information, restore
the original configuration or start a new conversation. Use `ion inspect` for
offline review. To deliberately share a **settled** journal, check the current
model and compaction configuration, then specify the journal and exact model:

```sh
ion --session PATH --model provider/model --allow-destination-change
```

This permits the current model and configured summarizer to receive public
history, including tool results. It doesn't authorize resuming an interrupted
turn under different authority. The option is not inherited by later picker
actions or available to protocol clients or workers. An endpoint change omits
the previous endpoint's private reasoning and native response metadata.
Ion compares configured identities, not the executable contents, DNS results,
or individual API key values. Use a distinct connection for a different account.
History can still display records without endpoint information in a supported journal.

**Development builds.** Saved formats can change before release. This checkout
uses SQLite journal format 261 and rejects other formats without migrating them.
Keep the matching build if you need to read a session from an earlier checkout.

**Moving a journal.** Close all readers and writers before moving or copying a
session. Keep the SQLite journal and its `-wal` file together if present: the WAL
can hold committed changes. If you rename `a.db` to `b.db`, rename `a.db-wal` to `b.db-wal` too.

**Worktrees.** `ion --worktree` starts a fresh session in a separate Git checkout.
Set `worktree.enabled` in `config.json` to make that the default, or pass
`--no-worktree` to disable it for one launch (including `ion acp`). Ion starts in
the corresponding subdirectory if it exists in the checkout, or at its root otherwise.
Ion keeps the checkout and reports its path on exit. Reopen the saved session
without `--worktree` to use that checkout again.

### Terminal status and resume

In terminals such as Rex, [OSC 7501](https://www.superlogical.com/rex/docs/build/program-status.md)
reports when Ion is working, waiting for an answer or approval, done, idle
or in error. It sends no conversation text. No plugin or startup hook is required.

When a terminal provides `OSC7577_TOKEN`, Ion can also report a
[resume command](https://www.superlogical.com/rex/docs/build/program-resume.md)
for a uniquely identified saved session. It includes the executable path,
`--session id:UUID` (or `id:fork-UUID`), `--cwd` and supported launch flags.
It never includes a prompt or credentials. Ion skips memory-only sessions,
external files, ambiguous lookups and launches it can't safely reconstruct,
including explicit tool lists, `--model` and `--full-access`.

**Rex requires a matching [trust rule](https://www.superlogical.com/rex/docs/customize/resume-rules.md).**
Ion isn't in Rex's documented built-in rules. Restrict any rule to trusted
workspaces and keep access and review flags intact. A restart uses the new
process's configuration and credentials. It reopens the conversation without
replaying work. Quitting explicitly clears the record.

## Tools, skills, and compaction

### Tool selection

Full-access sessions start with `read`, `bash`, `edit`, `write`, `web_fetch` and `compact`, plus `web_search` when a configured route is available. The model can search with shell commands. Enable **File search tools** for dedicated `grep`, `find` and `ls` calls.

Independent reads and searches can run together. Shell commands, edits and
writes run separately. A multi-file edit can publish some files before
failing. Check the reported paths and reread those files before retrying.

For tool arguments, limits and examples, see the [model tool reference](docs/model-tools.md).

Web tools require full access. Turn either off in `/settings` or use
`ion --exclude-tools web_search,web_fetch` to disable both for one launch.

`web_search` uses only the ordered routes in `search.providers`. The default
is `["native"]`. Native uses only the active connection: OpenAI Codex uses the
Codex subscription; OpenAI, Anthropic, Gemini (Google), DeepSeek and OpenRouter
use metered APIs. Ion returns structured sources, not the generated answer.
Native never borrows another saved account. `/settings` and `ion config`
distinguish **Off** from **Unavailable** and show the first eligible route.

To search from a local model, select a provider explicitly. `openai-codex`,
`openai`, `anthropic`, `gemini` (Google) and `openrouter` use the matching
active connection, otherwise the first compatible saved model or the provider's
default model. Switching models changes which connection is active. Run
`/reload` to pick up edits to the saved search connections.
For example, `["openai"]` uses your OpenAI API key. `["deepseek"]`
reads its key from the environment, independently of the active model's login.

Codex and OpenAI accept allowed and blocked domains together. Anthropic
accepts one list at a time. Gemini and OpenRouter don't support domain filters.
DeepSeek uses its standalone search API with a 128-character query limit
including domain operators. Native routes don't accept date ranges or batches.

Choose routes under **Search providers** in `/settings` (`Enter` adds or removes,
`Alt+↑/↓` reorders, `Ctrl+S` saves), or edit `~/.ion/config.json` and `/reload`:

```json
{
  "search": {
    "providers": ["parallel/fast", {"provider": "exa/lite", "credential": "EXA_WORK_API_KEY"}, "firecrawl"]
  }
}
```

Each fallback may receive the query and incur charges. Ion skips missing keys,
unsupported filters and cooldowns. It tries one route at a time within 60 seconds,
advancing only on a known refusal without usage or a transient keyless outage.
Empty results, timeouts and uncertain charges stop the search.

| Direct route | Environment variable |
| --- | --- |
| `firecrawl` | None (keyless, IP limits apply) |
| `parallel/turbo`, `parallel/fast`, `parallel/basic`, `parallel/advanced` | `PARALLEL_API_KEY` |
| `exa/lite`, `exa/auto` | `EXA_API_KEY` |
| `brave` (one request per second per session, subject to quota) | `BRAVE_API_KEY` |
| `deepseek` | `DEEPSEEK_API_KEY` |

List each route at most once. Use variable names, never keys, in `credential`. Keep the provider
prefix and suffix, as in `EXA_WORK_API_KEY`. Ion excludes these variables from
child processes. Search never fetches result pages automatically.

`web_fetch` reads a public HTTP(S) URL directly on its standard port, without
cookies, credentials or proxy settings. It follows up to four redirects, reports
the final URL and prefers site-provided Markdown. For HTML it prefers main
content, omits hidden elements and navigation, and resolves relative links
against the document base or final URL. Ion extracts text locally from PDF,
DOCX, PPTX and XLSX files without OCR. Responses are limited to 5 MiB and
requests to 30 seconds. Paging and `find` can reuse a session-local extraction
for up to 15 minutes (eight snapshots, 16 MiB total). Reloading or switching
sessions clears the snapshots. Returned pages remain in conversation history.

Use only public queries and URLs. Disabling these tools does not restrict network
access through an unsandboxed shell.

Code Mode lets the model combine enabled tools in bounded Python scripts.
A failed script can still change files or start commands. Scratchpad values
are recorded in the session. Don't store secrets there.

Set `default_tools` in `config.json` or pass `--tools` with a comma-separated allowlist or
signed changes (`+ls,-bash`). An explicit launch allowlist such as `--tools read`
replaces the previous selection and disables MCP, including restored tools.
Saved `default_tools` and signed changes select built-ins without disabling MCP.
Ion applies saved settings first, then CLI options.
`--exclude-tools` removes built-ins by name.

| Option | Effect |
| --- | --- |
| `--tools +ask` | Let the main agent ask a blocking question (terminal only). |
| `--review-bash` | Review each agent Bash call, including nested calls (terminal only). |
| `--tools +subagent` | Enable delegation for this launch. |
| `--tools +subagent,+message` | Let the parent and participating children exchange messages. |
| `--tools +message --peer-group review` | Connect active runs in independent Ion processes in the same trusted local group. |
| `--full-access` | Run enabled tools with host permissions for one launch. |
| `--workspace-write` | Limit native edits and writes to the session working directory. Sandbox shell commands, including commands that yield. Disable MCP and delegation. |
| `--read-only` | Ignore saved defaults, start with `read,grep,find,ls`, omit MCP, and reject delegation and write or shell tools. `codemode` can call only the active read-only tools. |
| `--tools +codemode` | Enable bounded Python alongside direct tools. |
| `--no-tools` | Disable all model-callable tools, including code execution, delegation, MCP, and `compact`. |

When idle, use `/settings` to change file search, Code Mode, subagents or either
web tool. Changes apply now and update `default_tools`. After editing the preset
externally, use `/reload`.

- A launch allowlist, `--read-only` or `--no-tools` locks all tool controls.
- `--workspace-write` locks subagents, messaging and both web tools.
- A signed change or exclusion locks the named tool. Naming `grep`, `find` or
  `ls` locks the whole search group. Partial selections appear as **custom**.

Enabled built-ins are called directly, including `subagent`. Ion uses native
tool controls where supported. On other routes, changing the tool list can
invalidate the provider's prompt cache.

### Questions and approvals

Both options are off by default and independent.
Try `ion --tools +ask --review-bash`. A pending question or command appears
beside the draft without taking focus. Press `Alt+R` to respond. If several
calls need review, Ion presents the next one after your decision.

- A **question** waits for an answer. Type a single line and press `Enter`
  to send it. Press `Esc` to park the reply, or select **Decline** and press
  `Enter`. Replies are recorded as tool results and sent to the model.
  Don't include secrets.
- A **review** shows the workspace and Bash arguments. Use `PgDn` for a
  long command. Choose **Deny** or **Allow once** with the arrows, then
  press `Enter`. Nothing is selected by default. Approval applies to that
  call only. Your own `!` and `!!` commands and direct command controls
  don't prompt.
- Review doesn't enable Bash, relax the sandbox, or cover other tools such
  as `edit` or `write`. Use workspace permissions to limit access.

### Delegation

Enable subagents in `/settings` or launch with `ion --tools +subagent`.
Ask Ion to delegate a specific task, such as reviewing the tests while it
works on a fix. Workers can run in parallel, including in the background.
Ion waits for their reports before finishing, even in print mode.

Tell the main agent if you want to change direction, adjust a worker’s thinking
effort for future requests or stop it.
The terminal shows the number of active workers. With [messaging](#messaging),
a background worker can ask the main agent for a decision. Other workers can
report blockers in their results. Only the main agent can ask you a question.
Bash review still applies to workers.

Workers start with a separate conversation and the parent's active read-only tools.
With stock settings and `--tools +subagent`, that's just `read`. Give workers known
paths or enable **File search tools** in `/settings` for `grep`, `find` and `ls`
(`--tools +subagent,+grep,+find,+ls` for one launch).
Workers can't delegate. Ask for a fork to share conversation history through
previous turns. The current turn stays out of the copy. Workers normally
share the parent's model and workspace; a resumed worker uses its saved
model and workspace. Shell and write access require explicit selection on
every invocation, including resumes. Use separate worktrees
for concurrent edits. Stopping the parent stops its workers but won't undo
changes. If a report is incomplete, check the files before retrying.

Workers can only select configured routes. Switching models refreshes the
selected connection for workers that share it. Use `/reload` to apply edits
to independent worker connections or add new worker routes.
Resume can't transfer worker
history to another recipient; use a fresh worker for a different destination.
The main agent can list configured routes and thinking levels with
`subagent(action: "models")`. It can change a live worker’s effort with
`subagent(action: "update", run: "...", thinking: "high")`. This doesn’t restart
an in-flight request or change the saved model. For a structured report, supply an object
JSON Schema of at most 16 KiB. The worker submits its answer with `reply`,
even when it has no other tools. Repeat the schema on a follow-up.

If Ion exits before the parent receives a report, run
`ion inspect PARENT --children` with the parent's session ID or file path.
Use `ion inspect CHILD_PATH` on a listed file to see what the worker did.
A saved session doesn't prove the work finished. If Ion skipped any files
it couldn't verify, the list is incomplete.

### Messaging

`ion --tools +subagent,+message` lets the agent and participating workers
exchange notes and questions. Give collaborators distinct task labels so they
can find each other. Siblings see explicit labels, not each other's prompts.
Messages target exact run IDs, never labels. Messages and corrections from
the parent wait up to five seconds for a new worker to start. Reply to a
recovery question at its sender's temporary address, not the follow-up's
run ID. A message doesn't grant control,
start an idle session or prove it was read.

To work across terminals on macOS or Linux, launch each with
`ion --tools +message --peer-group review`. Choose a group name of 1–32
lowercase ASCII letters, digits, hyphens or underscores. Add `+subagent`
to the tool list if you also want delegation. Participating children are
visible to the group, including across worktrees.

Only join groups you trust. Members can see run and session IDs and workspace
paths, and send input that may cause a model request in an active task. A
group name is not a password. Ion checks the local OS user and sending process;
it doesn't isolate programs running as your user. Workspace filtering is for
discovery, not access control. Messaging doesn't grant steering or stop rights.
Idle sessions don't listen. Use the same group to recover interrupted work.

### MCP

With MCP servers configured, the model can search for available tools, then
call them directly or from Code Mode. Searching doesn't run a matching tool.

If recovery refuses a paused turn because the tool set changed, use the
original build and launch options. Don't repeat an operation whose outcome
is unknown.

### Instructions and skills

Ion loads instructions from `$ION_HOME` (default `~/.ion`), then from the Git
root down to the working directory. Outside Git it checks only the working
directory after the home instructions. Each directory contributes the first
readable file in this order: `AGENTS.override.md`, `AGENTS.md`, `AGENTS.MD`,
`CLAUDE.md`, `CLAUDE.MD`. Each file can be up to 64 KiB. Within the 256 KiB
total, home instructions get space first, then the nearest directories. If
Ion skips a file because of a read error or size limit, fix it and run
`/reload` to refresh the terminal warning.

`--system-prompt` replaces the built-in preamble, not project instructions.
It and `--append-system-prompt` accept literal text or a regular file path.
Ion makes that distinction at launch. `/reload` rereads prompt files but keeps
literal text unchanged. If a file is missing or unreadable, the reload fails
and the previous instructions stay active.
Use `--no-instructions` to skip instruction files. When `read` or `bash` is
active, Ion lists skill descriptions and locations without loading the bodies
into the prompt.

Ion discovers skills in workspace `.ion/skills`, ancestor `.agents/skills` directories
up to the Git root, `$ION_HOME/skills`, and `~/.agents/skills`. Changing `ION_HOME`
doesn't move the shared `~/.agents/skills` directory. Outside Git, Ion checks
only the working directory for project skills. Use `--skill PATH` to include
a parent directory's skills explicitly. Each root accepts Markdown
files at the top level and `SKILL.md` in subdirectories. Give each skill a
`description` in YAML frontmatter. Without a `name`, Ion uses the filename stem
or the directory name for `SKILL.md`. Names must be a single word of at most 128 bytes.
Set `disable-model-invocation: true` to keep the skill out of the system prompt
while allowing explicit `/skill:` commands.

Repeat `--skill PATH` to load files or directories first. Combine it with
`--no-skills` to load only those paths. Use `/reload` after adding or removing
skills or changing their metadata. Ion reads the body when you invoke the skill,
so body edits take effect immediately.

Type `/skill:` to list skills and press `Tab` to complete a name. `/skill:design review the retry logic`
sends the skill body and task. Unknown names stay in the draft. `//skill:design` sends literal text.
Use `Alt+Enter` to queue a skill behind a running turn. If that turn fails or stops,
Ion restores the queued input for review even if the skill is still loading.

### Prompt templates

Save a reusable prompt as `.ion/prompts/review.md` in the working directory
or `$ION_HOME/prompts/review.md` (default `~/.ion/prompts/review.md`):

```markdown
---
description: Review staged changes
argument-hint: "[focus] [paths…]"
---
Review staged changes for ${1:-correctness}. Pay special attention to ${@:2}.
```

In the terminal, type `/review "error handling" src tests`, or run `/prompts`
and filter by name, hint or description. `Enter` in the picker inserts `/review `
for editing. `Enter` in the composer sends the expanded text as a user message;
`Alt+Enter` queues it behind a running turn. The expansion never runs as a shell
command or another slash command. `//review` sends `/review` literally.
`Ctrl+R` recalls the invocation for editing, not the expanded body. Initial CLI
prompts and piped input stay literal.

- `$1`, `$2`, … select individual arguments. `$@` and `$ARGUMENTS` join all
  arguments with spaces. Missing positions become empty strings.
- `${1:-default}`, `${@:-default}` and `${ARGUMENTS:-default}` use the default
  for a missing or empty value. Arguments and defaults are substituted once.
- `${@:N}` starts at argument N (one-based; 0 also means the first).
  `${@:N:L}` takes at most L arguments from there.
- Whitespace separates arguments, including across lines. Single or double
  quotes group text only at the start of an argument. Empty quotes keep a
  position. Inside quotes, `\` escapes only the matching quote. Other
  backslashes, apostrophes in words and unmatched quotes stay literal.

Both YAML fields are optional. The first nonblank body line supplies a missing
description. The hint is for display only. Ion reads direct, regular UTF-8 `.md`
files, not subdirectories or symlinks. Names are case-sensitive filename stems
of up to 128 bytes, using letters, numbers, `-`, `_` and non-leading dots.
Built-ins win, then personal templates, then project templates. A personal
file reserves its name even if its contents are invalid or over budget.
If Ion can't list the personal directory, it skips project templates too.
A missing personal directory is fine. Review project
files before invoking them. Nothing is added to the system prompt. Run `/reload`
after edits; switching sessions loads the destination workspace's templates.

Ion skips directories with more than 512 entries. Each directory has a 2 MiB
read budget in filename order, with a 64 KiB limit per file. `/prompts` shows
the first discovery warning. Arguments and expanded text are each limited to
1 MiB. Empty or oversized expansions leave the invocation in the composer.

### Context and caching

Checkpoints retain recent shell, edit and write outcomes separately from the generated summary. They show results in execution order so you can tell whether a check ran before or after an edit. For calls inside `codemode`, checkpoints record file paths and outcomes, not intermediate output or shell command text. Local-only `!!` commands stay out of model context.

Automatic compaction is on by default. When the model window and token estimate are available, Ion uses the remaining token budget for both automatic compaction and tool results. Otherwise it falls back to a byte budget. If no text fits, Ion marks the result as omitted rather than presenting it as empty.

The default tool set lets the model request compaction at a task boundary before automatic compaction is needed. The model calls `compact` directly, not through `codemode`. SDK callers must add `CompactTool` to their tool catalog.

During `/compact`, `Esc` or `Ctrl+C` cancels compaction and restores queued input for review.
During automatic compaction, either key stops the turn. If Ion uses local excerpts
instead of a model summary, History marks the checkpoint as **local fallback**.
Press Ctrl+O to inspect it, even after reopening the session. If automatic
summarization fails and no fallback fits, Ion reports the error without stopping
other recovery attempts. The `compaction_failed` notification is transient.

Ion uses native compaction on these direct API routes:

- **OpenAI Responses:** `gpt-6.3-astra`, `gpt-6.2-astra`, `gpt-6.2-sol`, `gpt-5.5` and `gpt-5.4`.
  Ion keeps the full replacement window and a local text checkpoint. If you change
  routes, models, instructions or tools, Ion can resume from the text without
  sending the encrypted window to another provider.
- **Anthropic Messages:** `claude-opus-5-5`. Other routes and models receive the
  readable summary without its signature.

Custom summary instructions, a separate compaction model, unsupported routes
and pending inline configuration changes use portable compaction.

- `--compaction-hints` enables optional context usage reminders; `--no-compaction-hints` suppresses them.
- `--tools -compact` keeps automatic compaction but removes the tool.
- `--no-compaction` disables both, suppresses reminders, rejects `--tools +compact`, and skips resolving the unused `compaction.model` in `config.json`.
- `--compaction-model PROVIDER/MODEL` and `--context-window TOKENS` tune automatic compaction.
  The active route context window overrides `compaction.context_window` in `config.json`;
  `ion config` reports the saved value and the effective value with its source.
- `--cache-retention` (`cache_retention` in `config.json`) controls prompt-cache breakpoints and extended provider TTLs where supported: `none`, `short` (default), or `long`.

## Automation and Rust SDK

Ion doesn't limit the number of tool rounds in a turn. Press `Esc` in the
terminal to stop a turn. In print mode, `--timeout SECS` requests cancellation.
Ion waits for work to stop and cleanup to finish, so it may exit later.

`--max-output` sets the output token budget per request. Responses and Codex
require at least 16 tokens. For Claude models with a fixed thinking budget,
Ion raises the limit if needed to leave 1,024 tokens for the answer after
thinking.

- `ion -p --json` streams JSONL. Each turn ends with `turn_settled`: `session_id`, outcome, committed token usage, and `final_text` (the final answer, if present). For a recovered operator command, `operator_status` reports the command result. A `Completed` turn means that result was recorded, not that the command succeeded.
- `ion rpc` serves JSONL over stdio. `status` returns `session_id`, `model`, `effort`, and `name`. `follow_up` queues a prompt, `compact` summarizes older context while idle, and `set_thinking` and `set_name` update session effort and name.
- Configure an ACP editor to launch `ion acp`. Ion resolves the model on `session/new` or `session/load`, so an unavailable default does not block a saved session with a usable model. Each connection can create or load up to eight distinct sessions. Open another connection for a ninth. Ion rejects editor-provided MCP servers.
- `ion acp connect --prompt "Describe the project" -- PROGRAM [ARGS...]` prompts another ACP agent.
  Repeat `--image PATH` to attach PNG, JPEG, GIF, or WebP images to the first prompt (2 MiB total).
  `--auth METHOD_ID` authenticates and `--session-id ID` loads a session if supported.
  `--list-options` opens or loads a peer session and prints its ID and config options
  as JSON **without prompting**. Repeat `--set ID=VALUE` with advertised select
  IDs, in order. Set the model first: its reply can change the thinking options.
  Ion stops before prompting if the peer doesn't offer or confirm a choice.
  Earlier selections may already have changed the peer session.
  `--permission` defaults to `cancel`; alternatives are `reject`, `allow-once`, and `allow-always`.
  The policy answers each permission request. It cannot restrict actions the peer
  already allows. Launch only trusted agents: they inherit the process environment.
  `--json` emits `initialized`, `session`, `update`, and `done` events as JSONL.

For example, to prompt Antigravity directly, sign in with the official CLI
first. Replace the values below with
IDs returned by your peer; `thought_level` depends on the selected model.

```sh
ion acp connect --list-options -- agy acp
ion acp connect --set model=MODEL_ID --list-options -- agy acp
ion acp connect --set model=MODEL_ID --set thought_level=LEVEL_ID \
  --prompt "Review the current diff" -- agy acp
```

To trace tool calls in a saved `ion -p --json` stream, pair committed
intents and results by `occ` within the session, not by arrival order.
An intent alone doesn't prove the tool ran.

```sh
jq -c 'select(.event == "committed") | .record.entry
  | select(.kind == "tool_intent" or .kind == "tool_result")
  | {kind, occ, tool, status}' run.jsonl
```

The [Rust SDK example](crates/ion-agent/examples/embedded.rs) runs on Tokio with a
scripted provider. Its `print_answer` checks the turn outcome before printing.

```rust
let rt = ion_agent::Runtime::builder(provider, model).build()?;
let session = rt.open_memory().await?;
let result = session.prompt("Say hello.").await;
let report = session.close().await?;
for err in report.cleanup_errors {
    eprintln!("cleanup: {err}");
}
print_answer(result?)?;
```

Keep the `Session` in the host. Pass `&SessionClient` to a borrowed view or
`session.client()` (an `Arc<SessionClient>`) to each independent task.
The owner dereferences to the client, so single-caller code needs no extra
handle. All clients share one conversation, follow-up queue and interrupt
target. Dropping a client, observer, feed, run receipt or wait does not stop
accepted work. A second `open_existing` still competes for the writer lease.

Reconnect with `session.follow(last_seq)` using the last committed sequence
you processed. On attach or lag, the feed catches up in bounded pages and
refreshes provisional output. For a fixed head, use `session.replay(last_seq)`.
The feed returns only committed records and live snapshots. Don't advance the
cursor for live text. Use a raw observer for transient notices such as compaction
progress and refresh status after lag.

`run.request_stop()` targets only that run. Await `run.wait()` for settlement,
including continuations and cleanup. The host can await `session.close()` to
drain or `session.close_with(CloseMode::StopAndJoin)` to stop and join even
while clients exist. A drain rejects queued and new commands, but clients
can still interrupt active work. Dropping the owner or abandoning its close
future requests stop without waiting. Keep Tokio running until cleanup
finishes. A closed client never reconnects automatically to a reopened file.

**Restart after process loss requires a host.** The CLI doesn't automatically
rediscover or restart work. An embedding host must retain the journal locations,
arrange a new worker and rescan for unfinished turns. Treat a scan as a hint:
open the saved session with a compatible runtime, respect the writer lease and
pass the scanned session, turn and generation to `SessionClient::resume`.

Run the [offline host test](crates/ion-agent/tests/runtime/custody.rs) with
`cargo test --locked -p ion-agent --test runtime host_rediscovers_unscheduled_admission`.
A child exits after committing keyed input and steering to native SQLite, before
scheduling. The parent scans one known journal and verifies that duplicate wakes
and key retries yield one scripted request with the guidance, one outcome and
an idle rescan. This tests recovery before dispatch, not exactly-once execution
of external effects.

For custom storage below the SDK, see the [adapter test](crates/ion-session/tests/sim/host.rs).
`ion_session::journal::prepare_commit` validates batches and detects duplicate
requests. The host owns atomic writes, writer exclusion and recovery after an
uncertain commit. This is not a storage plug-in for the Tokio runtime.

## Workspace

The CLI, TUI, RPC, ACP and Rust SDK share a turn engine. Without its default
`native` feature, `ion-agent` runs the same conversation loop on Wasm. It drives
model attempts and tool groups, committing observations before continuing.
The shared owner routes committed work and tracks a run through continuations.
The host joins workers and reports cleanup before the run can settle. The WASI
tests use an in-memory workspace. The Tokio session actor, SQLite and built-in
workspace tools require a native host. See the [architecture guide](docs/architecture.md) for current guarantees and [how sessions and views interact](docs/architecture.md#session-switching).

| Crate | Responsibility |
| --- | --- |
| [ion](crates/ion/src) | CLI startup, host policy, terminal wiring and headless output. |
| [ion-ui](crates/ion-ui/src) | Embeddable terminal client, interactive workflows and transcript views. |
| [ion-proto](crates/ion-proto/src) | JSONL RPC and ACP adapters over the native SDK. No terminal or coding harness required. |
| [ion-harness](crates/ion-harness/src) | Model selection rules, saved session targets and the `CodingHarness` that binds tools, instructions, skills and MCP recovery to a runtime. |
| [ion-agent](crates/ion-agent/src) | Async execution, tool scheduling, cancellation, session ownership and the Rust SDK. |
| [ion-ai](crates/ion-ai/src) | Model providers, requests, streaming, codecs and provider-specific continuation data. Disable `http` for a transport-free build. |
| [ion-session](crates/ion-session/src) | Conversation history, sans-I/O turn transitions, context projection and replay. The `sqlite` feature adds persistent journals, artifacts and detached history reads. |
| [ion-tui](crates/ion-tui/src) | Terminal input, editor, pickers, layout, frame publication and incremental rendering. No async runtime required. |

## Checks

Run the [local checks](scripts/check.sh) with stable Rust, rustfmt, Clippy,
Node.js 22+ and Python 3:

```sh
rustup target add wasm32-unknown-unknown wasm32-wasip1
bash scripts/check.sh quick  # Linux push and pull request gate
bash scripts/check.sh        # full local qualification, including terminal PTYs
```

The quick gate runs formatting, Clippy, workspace tests without the full-process
terminal suites, Wasm build checks and CLI smoke. Full checks also exercise the
terminal suites, isolated crate features and WASI. [CI](.github/workflows/ci.yml)
runs full Linux checks, macOS workspace tests and the dependency audit weekly
and on manual dispatch. Run that workflow before a release. For a local audit,
run `cargo audit --file Cargo.lock`; it may refresh its advisory database.

For a quick offline CLI check, run `bash scripts/smoke.sh`. The
[terminal walkthrough](docs/terminal-walkthrough.md) covers live coding,
interruption and resume. Neither script submits a prompt automatically.

## License

MIT. See [LICENSE](LICENSE).
