# Terminal chat

Run `ion` in a terminal, or explicitly use `ion chat`, after [configuring a model](../README.md#set-up-a-model). The default surface is inline native scrollback; `ion --tui-mode fullscreen` selects fullscreen conversation view. For the tested host and model combination, see the [project status](../README.md). Explicit `ion chat` uses the controlling terminal for input even if stdin is redirected. Use `ion run` to submit piped input.

For a pane dedicated to Ion, use `ion chat --dedicated-pane`. Ion clears the pane and rebuilds its inline transcript after a resize instead of trying to locate the old composer. This keeps the draft in place logically and lets the terminal handle scrolling and selection. Use it only in a fresh pane: Ion can clear existing terminal scrollback, including shell output. In Rex, for example, run `rex run -- ion chat --dedicated-pane`.

`/help` lists commands, `/help COMMAND` shows usage and `/help keys` shows effective keybindings. The keys below are defaults.

A new Session remembers its model and reasoning even if you close it before sending a prompt. Reopening a Session on its saved model without a launch prompt shows history without checking provider access or starting [MCP connections](mcp.md). Ion keeps the saved model selected even if its credential is missing or its route was removed. Sending a prompt checks access before starting a Turn and returns the draft and attachments on refusal. If the route was removed, restore it and reselect it with `/model`, or explicitly choose another. First-run setup, launch inputs, and explicit model changes still check access before use.

Normal chat shows the selected branch from the beginning. Alt-T browses the transcript without moving the composer. On passive reopen, the first accepted prompt starts configured MCP connections; `/mcp` can inspect them without connecting, and `/mcp reconnect SERVER` starts one explicitly. `ion --session ID inspect` reads history without opening chat.

## Input and orientation

Use `/file PATH` to attach a UTF-8 text file or image to the next input. An unquoted path can include spaces; a JSON-quoted path is also accepted, matching completion. Ion does not evaluate shell expressions or attach files merely mentioned in prose. See [saved input and attachments](sessions.md#saved-input-and-attachments) for path expansion and CLI input syntax.

Press Ctrl-V to paste from the system clipboard. If you copied files in Finder, Ion inserts their paths without reading or attaching the files. In `!` and `!!` shell drafts, it quotes each path for the shell. If the clipboard contains an image rather than a file list, Ctrl-V attaches it when the selected model accepts images. Plain text is inserted at the caret.

Press Alt-I to inspect the current draft's attachments without replacing the text. Select the attachment to remove and press Enter, or press Esc to leave the list unchanged. You can also open the picker with `/attachments`. If a file disappears before Send, Ion returns the draft without calling the model; remove the missing attachment and submit again when ready.

Chat shows the bound model, billing route, and selected reasoning preference. The model line identifies API-key routes, custom endpoints, and ChatGPT plan profiles. This is not the effort of an already-running request; `default` leaves the choice to the provider. Use Shift-Tab to cycle the current route's supported levels, or `/thinking` to choose one directly. Enter in the picker changes only this Session; Ctrl-S also saves the default for new Sessions and model switches. Reopening keeps the saved Session's effort, and an explicit `--thinking` overrides the default. OpenAI Responses and Anthropic Messages offer `xhigh` and `max` only on verified model IDs. GPT-6.2 Astra and Sol, Claude Fable 5.2, and Claude Opus and Sonnet 5.5 cannot use `off`; Claude Haiku 5.5 can. The cataloged Gemini routes offer `low`, `medium` and `high`. Gemini 4 Neon and Hydrogen also offer `xhigh`. Switching models uses the saved default effort if set, otherwise the current effort. If that level is unavailable, Ion tries the next higher supported named level, then the next lower, then `default`. Chat reports any change to the Session's effort. An unsupported token budget switches to `default` rather than guessing an equivalent level. If a configuration change makes a saved effort incompatible, history still opens, but Send returns the draft until you choose a supported effort with `/thinking`. The cached `context ~input/window` display is a planning estimate, not recorded token usage or an exact tokenizer count; see [context and compaction](sessions.md#context-and-compaction).

Up and Down at the edges of the composer recall recent submitted prompts from the current Session, including prompts on other branches. Recall keeps up to 96 recent editable prompts within a 256 KiB text budget. It recalls the prompt text, not its attachments. Alt-T can still show the older transcript.

`/copy` copies the latest assistant text saved on the current branch, even if
the Turn stopped or failed after that message. It leaves out thinking and
provisional text.

In fullscreen chat, drag over the conversation to copy the selected text.
Ctrl-X copies the selection again while it is visible, or the latest saved
assistant text otherwise. Selection follows painted rows, including their line
breaks, and keeps whole graphemes. Scrolling or resizing clears the selection.
Inline chat leaves selection to the terminal emulator.

## Sign in and switch models

On first launch, choose a model with credentials already available, or connect a provider. To set up an API route, choose its provider and model, then enter the API key at the masked prompt. Choose **ChatGPT plan** to sign in through your browser instead. The plan model applies to that Session without changing your configured default. If the default route was removed, Ion asks you to choose a replacement. Headless commands still refuse to switch routes automatically.

Use `/login` to save a provider API key or sign in with a ChatGPT account. For ChatGPT, choose **ChatGPT plan** and continue in your system browser. Esc or Ctrl-C cancels the wait in Ion. If sign-in expires, close the old browser tab and start again from the account picker. If an account is signed in but plan usage is disabled, choose **Enable plan** for that account in `/login` and confirm in the browser. Signing in does not switch the current model. Use `/model` to select a route explicitly. Use `/logout` to remove a saved API key or sign out of a ChatGPT account. Removing a saved key does not unset environment keys. Stop any other clients using a ChatGPT account before signing it out.

Use `/model` or Ctrl-L to change models. Enter switches only this Session. Ctrl-S also saves the selected route as the default for future launches. ChatGPT defaults name the exact account and model; Ion does not switch to a different account or API billing if the default is unavailable. The picker shows the local key source beside each route or above the selected row on narrow screens. After adding a saved key to an anonymous custom endpoint, select that model again to bind it with the key. Choose **ChatGPT plan**, then an account, to see the models billed through that plan. The **ChatGPT plan** entry is available even when the configured-model list is scoped. `/resume` restores the saved route without checking the account or sending a request. Ctrl-P and Ctrl-Shift-P cycle through locally ready configured routes. To choose what they cycle through, open `/scoped-models`. Checked models appear first, in cycle order. Missing routes stay in the list but cycling skips them, as it does routes that need an API key.

- Type to search. Enter toggles the selected row; Space does the same when search is empty. Alt-Up and Alt-Down move checked rows in the full rotation, even when search hides other rows.
- Ctrl-P toggles the selected provider's known models inside this picker. To use Ctrl-P for picker navigation instead, unbind or remap `app.models.toggleProvider`. Ctrl-A enables matching known models and Ctrl-X clears matching rows; with no search, those two keys act on the whole list.
- Ctrl-S saves the rotation to `models.json` without switching the current model or changing the saved default. Esc discards edits made since the last save. An empty rotation disables configured-model cycling and automatic configured-model selection. A saved ChatGPT default is separate from that rotation. Ctrl-R resets the rotation to include all current and future models.

`--models` overrides saved preferences for the invocation (`--models=` bypasses the saved rotation). The checklist always edits the saved preferences, so saving there does not replace an active override. Saving a changed checklist pins matched patterns to exact model identities; unmatched patterns stay visible so you can remove them.

## Steering and queued input

Enter submits normally while idle and steers the current model Turn while it is running. During a shell command or compaction it queues a follow-up instead. Alt-Enter queues a follow-up while work is pending, but behaves like Enter while idle, including after a stopped or failed Turn and for local commands. If a file suggestion is highlighted, either key completes the path without sending or queuing the draft. While busy, Alt-Enter keeps `!` and `!!` shell drafts in the composer instead of sending them as follow-ups.

Like Pi’s default, Ion takes queued steering one message at a time, in order. The next queued message waits for the assistant’s response, even if the current request needs to retry or compact first.

Pending steering and follow-ups appear above the composer. This is a view of the Host's input custody, not proof of model delivery. Alt-Up requests withdrawal of **all** queued steering and follow-ups without stopping the current operation. Steering claimed by Core is shown as resolving acceptance rather than withdrawable. Input already atomically committed cannot be withdrawn. Preparing input returns only after its worker has joined.

Each confirmed withdrawal returns its original draft, caret and attachments separately. Unlike Pi's text-only concatenation, Ion does not merge attachment associations: one returned draft opens in the composer and the others, including any displaced composer draft, remain available through Alt-Up. With no queued input, Alt-Up cycles these drafts without submitting them.

## Cancellation and local controls

Press Esc once to stop foreground work from the composer. If a picker or completion menu is open, Esc dismisses it first. Ctrl-C also requests a stop, including when a question is unanswered. A stop request does not promise immediate termination: Ion still joins started work and cleanup, and effects are not undone. Transferred background work has a [separate lifetime](delegation.md#lifetime-and-recovery). While [attached to a program](processes.md#attach-and-detach), Ctrl-C is forwarded to that program instead. External editors handle their own Ctrl-C.

A pending clipboard read in the composer is cancelled first. At idle with a
[pending wake](processes.md#continue-when-a-program-ends), Ctrl-C withdraws
the wake without stopping its producer or clearing the draft. Otherwise,
idle Ctrl-C clears the draft; Ctrl-_ restores its text and attachments.
Esc clears an unsent shell command, not an ordinary draft. Cancelling a question with Esc still takes two presses.

To leave chat, enter `/quit` or press Ctrl-D once with an empty composer and no attachments. Two quick Ctrl-C presses also exit if the composer was already empty; clearing a draft cannot turn into an exit.

Reported key repeats cannot submit input, accept completions or choices, open or close output inspection, toggle question/picker controls, open an external editor, or start another cancellation. Ordinary held-key editing and navigation still repeat. Legacy terminals cannot distinguish auto-repeat from another press.

## Reopen after an interruption

Reopening a Session does not rerun a command, call a model, or complete an
unfinished turn. The status distinguishes an unfinished model turn from an
interrupted shell command. If tool results are missing, it points to the first
missing result in `/tool N`; for a shell command, press Alt-O to inspect its
record. A missing result does not tell you whether an effect happened. Check
the workspace or other affected state before retrying. Send a new message to
continue with the current route; this starts a fresh turn, not a replay.

## Local recovery

When input acceptance or a Session/file command outcome is unknown, Ion keeps the original source separately rather than restoring it for retry. `/recovery` lists these process-local records; `/recovery ID` shows the original Session UUID/path, cause, current receipt status, literal editor text, caret byte offset and attachment metadata. Inspection does not dump image base64.

Use `/recovery save ID PATH` to save a JSON inspection backup of the original sources and metadata. Owned `ImageBytes`, prepared `Image` and `Text` snapshots are included. `File` and `ImageFile` sources are literal path references only: saving does not read or preserve their file contents. A changed or deleted file cannot be reproduced from its path reference. The backup is private (mode 0600), must not already exist, and may contain sensitive input. Saving runs as owned I/O; failure leaves the original intact. A refusal before the backup file is opened returns the command text without claiming uncertain file effects; a post-open write/sync failure still requires inspection before retrying. The backup is not executable input, an import format or permission to replay. Paths in `/recovery save`, `/file` and `/export` are whole literal tails or JSON-quoted strings, resolved against the captured working directory with `~`/`~/` home expansion; they are not shell expressions. Tab completion replaces only the path tail.

`/recovery discard ID` irreversibly releases the local source, not its effects. For unresolved input, a small receipt/Session record remains and blocks new input in that Session until the receipt positively resolves. Unknown command sources can be removed, but that does not establish rollback or make retry safe. Other Sessions are not frozen.

Only the original input receipt can resolve quarantined input: a matching committed acknowledgement releases the source without replay and refreshes canonical history; confirmed nonacceptance returns the exact draft and attachments without submitting. If another Session is current, the nonaccepted source waits until its original Session is selected. If a picker, transcript, details view, question or pending clipboard read owns input, the returned draft waits in the recovered-draft queue instead of replacing the composer. Discarded sources are never resurrected. Pending, committing and unresolved receipts remain fenced; refreshed history, missing journal entries, saved backups and discard are not acceptance evidence.

Unsaved recovery sources and receipt fences are lost when the process exits. Save anything needed before quitting; Ion does not persist or automatically retry this quarantine. Shutdown still joins owned work, including a started recovery save.

## Save your terminal view

`/tui inline` and `/tui fullscreen` change the current layout and save it for future launches. `--tui-mode` takes precedence for that launch only. Ctrl-T and `/settings thinking show|hide` save whether thinking text is visible; they do not change how much reasoning the model uses. These are operator preferences, not Session settings. In shared inline chat, existing native scrollback stays as it was.

## Browse the transcript

Press Alt-T in the composer to browse committed transcript pages. Use Up and Down, Page Up and Page Down, or the mouse wheel; keep scrolling at a page edge to load more. End returns to the latest committed page. Streaming output stays in the chat. In fullscreen chat or in the transcript browser, Ctrl-Up and Ctrl-Down jump between messages. Ctrl-Shift-Up and Ctrl-Shift-Down do the same. Ctrl-End returns to the tail in fullscreen chat or to the latest committed page in the browser.

Press Ctrl-Shift-F or run `/find` to search a committed page. Type a phrase and press Enter; Enter and Shift-Enter then move through that page's matches. Page Up and Page Down load an adjacent page and repeat the submitted search there. Find ignores case and matches displayed text across ordinary line wraps. It does not search other branches, streaming output, hidden content, or text omitted from the page. Use `/tools` to look up recorded operations independently of transcript display settings.

Alt-O opens details at the selected match or the top of the transcript viewport. To expand a record that exceeds the page limit, scroll its notice to the top and press Alt-O. If the record also exceeds the inspection limit, use `/export`. Esc returns to the same page and reading position. Escape closes find, then closes the transcript browser; Alt-T returns straight from browsing or finding to the draft. Neither operation changes terminal mode or rewrites scrollback.

## Inspect tool output

Manual `!` and `!!` commands and direct agent-run commands show recent output while they run. When the command finishes, the saved result replaces the live preview.

Press Ctrl-O to expand tool output. In shared inline chat it opens a scrollable transcript with expanded recorded output; press Ctrl-O or Esc to return to the same draft without rewriting native scrollback. Fullscreen and dedicated panes expand or collapse output in place. Use `/settings expanded` to expand future inline output. Ctrl-T shows or hides thinking without changing generation effort; in shared inline chat this applies to live and future rows.

Press Alt-O from the live composer to inspect the latest tool or finished manual shell run. When reading back in fullscreen chat, Alt-O inspects the visible position instead. A running manual shell’s live preview stays in chat. Press Esc or Alt-O to return to your draft and caret. Configure the shortcuts as `app.tools.expand`, `app.thinking.toggle`, and `app.tools.inspect`. If a custom key already uses one of these chords, rebind the conflicting action or disable it with `[]` in `keybindings.json`.

In compact mode, a completed successful tool command folds stdout and stderr into its command row. Failed commands still show a diagnostic preview; manual `!` and `!!` commands keep their output previews. Compact mode also hides successful file contents, directory listings, and search matches while keeping result counts, partial ranges, and capture warnings visible. Use Ctrl-O to expand or `/tool N` to inspect a specific result.

Subagent rows show the child’s live phase and elapsed time when available. The **Provisional** preview disappears when the tool result commits. Settled rows show the recorded outcome and a report or error preview. Compact output shows up to one preview row and expanded output up to three. For a background transfer, use `/tasks` to see current progress or the retained result.

In `/tool N`, press `t` to open `/tasks` for the exact child run and Session when the application still retains it. For historical or unavailable runs, Ion explains why there is no matching selection and lets you browse any retained tasks. Esc returns to the same tool detail, then Esc again returns to your draft and caret. Configure the jump key with `app.details.childTasks`.

Mutation rows show recorded line additions/removals for that operation, not repository totals. Counts cover the snapshot diff even when patch capture is truncated; an uncaptured comparison is reported separately from write success. Expansion shows recorded directory entries, file-search results and remote-tool text or structured values. It cannot recover data omitted during capture.

In tool detail or conversation inspection, press `[` for the previous recorded diff hunk and `]` for the next on the current page. Jumps stop at page boundaries and keep the hunk at the top when the terminal is resized. Mutation detail shows the retained patch in full regardless of the chat's tool output setting. The keys are configurable as `app.details.previousHunk` and `app.details.nextHunk`.

Command rows distinguish nonzero exits from signal termination. Recorded wait failures show the unavailable status and retained cause. Use `/tools` to search recorded operations by tool name, subject, or number. Enter opens the selected result at its heading. Closing it returns to the same search and selection. Command results show spill paths, capture warnings, and retained artifact summaries before the output. Left and Right move to neighboring results. Page Up and Page Down scroll by the visible page with a small overlap; Home and End jump to the start and end of the current detail page. Use `/tool` for the latest operation, `/tool N` for a specific result, or `/tool all` to open the raw conversation inspector at the latest entries. `/tools unavailable` lists tools that could not be registered. For captures beyond the displayed result, see [retained evidence](sessions.md#retained-evidence-and-captures).

Use `/tools output TEXT` to find a top-level operation by a case-sensitive snippet from its recorded result, such as a test diagnostic. It searches text in the saved result, not the contents of raw captures. Open a match to inspect it without rerunning the command. While work is running, `/tool` uses the live transcript so an open result can update. When idle, `/tool` opens one committed result, and `/tool all` opens paged committed history. Left and Right browse that same snapshot. In `/tool all`, scroll an oversized-entry notice to the top and press Enter to expand it; Esc returns to the page. If the evidence exceeds the inspection limit, use `/export`.

Once an agent command result is committed, press `o` to browse its retained output, even if you opened the inspector while it was running or the temporary spill file is gone. If there are multiple captures, select a stream with Up or Down and press Enter. Press `o` again to switch streams. Left and Right turn byte pages. Up, Down, Page Up, and Page Down scroll within the current page. The header shows the stream, byte range (end exclusive), total bytes, and whether capture reached EOF. Press `s` to [save the selected stream's exact bytes](sessions.md#read-an-artifact), including binary or non-UTF-8 data. You can also press `s` directly on a visible capture summary in tool or manual shell detail.

Esc returns to the same tool detail. Press Esc again to return to the composer.

## External editors and terminal state

`/editor` opens the draft in an external editor. Draft and question editors start in the active Session's working directory and share Ion's controlling-terminal input, handle their own Ctrl-C and return the original draft when cancelled. Ion preserves the caller's terminal input settings across editor failures and leaves an editor's unclosed alternate screen when the terminal reports it. On terminals without screen-state reporting (DECRQM 1049), editors must restore their own screen.

Chat temporarily enables grapheme clustering (mode 2027) when the terminal reports it as supported and currently off, then restores the prior setting when yielding the terminal. Without reported support, rendering stays best-effort; complex emoji alignment depends on the terminal and its Unicode width tables.

## CLI shutdown signals

In the coding clients, SIGTERM and SIGHUP request application-wide shutdown and join owned work before exiting with status 1. This also covers startup model/Session pickers, masked key entry and `ion login`. An external editor receives SIGTERM on its own PID; Ion waits for it before restoring the terminal, so an editor that ignores the request can delay exit. An admitted key/default save is finished, not undone.

Graceful exit can also wait for an unread final output pipe, including passive commands launched through `--resume`. Passive commands without the startup browser retain default OS signal handling. Stopping work is not rollback; see [Sessions and effects](sessions.md#files-and-effects-stay-current).
