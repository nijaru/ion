# Headless JSONL and stdio RPC

Both clients use the same coding application. Generation requires a configured model and any credentials for that route; requests can incur provider charges. Follow the [setup sequence](../README.md#set-up-a-model) for a new Session.

- `ion --json run 'PROMPT'` submits a headless request and emits JSONL progress records.
- `ion rpc` accepts LF-terminated JSON commands on stdin and publishes JSONL replies and events on stdout.

For CLI grammar, use `ion run --help` and `ion rpc --help`. The current RPC command dispatcher is in [`rpc.rs`](../crates/ion-cli/src/rpc.rs), with read-only access and binding changes in [`rpc/access.rs`](../crates/ion-cli/src/rpc/access.rs) and [`rpc/bindings.rs`](../crates/ion-cli/src/rpc/bindings.rs). These unreleased interfaces may change.

Reopen an existing Session with `ion --session ID rpc` to read its saved history and model without contacting the provider. If the saved route is unavailable, `prompt` returns unaccepted input; it does not try another model. Use `list_models` and `set_model` to choose a configured route explicitly, then submit any returned input again yourself. A successful `set_model` reply includes `adjusted_reasoning` if Ion had to change the effort to suit the new route. Selecting another ChatGPT plan account in a new process still uses `--chatgpt PROFILE/MODEL`.

When idle, `switch_session` accepts a full Session UUID, a current-workspace ID prefix, or a database path in its `session` field. A successful reply adopts the saved workspace and model without starting new connections or running prior work. A refusal leaves the previous binding in place. Later relative attachment paths use the adopted workspace.

If the configured default route was removed, `new_session` can keep the current configured model. In that case the reply names the bound `model` and the removed `unavailable_default`. It does not update the default setting.

With [`--no-session`](sessions.md#work-without-saving-a-session), the JSONL
`session` record and RPC `ready` and `get_state` carry `persisted: false`
(`true` for saved Sessions). Live `get_request` still reconciles committed
acceptance and closure, but the key cannot be recovered across process exit.
`switch_session` is refused; `new_session`, `clone_session` and `fork` stay
in memory and do not carry delivery keys into the new Session.

## One-shot JSONL result

After a locally queued `ion --json run` batch joins and closes, `run_end`
reports one `inputs` item per prompt operand, in command-line order. It does
not echo the prompt or its attachments. Do not reconstruct this list from
progress events, which may be omitted under pressure.

- `{"disposition":"settled","turn":N,"status":"completed","stop_requested":false}`
  identifies a committed Turn and its joined result. Its status can also be
  `cancelled` or `failed`. This is not proof that every effect is known.
- `{"disposition":"returned","reason":"predecessor_failed"}` means the
  input was not accepted. Other reasons include `not_accepted`, `stopped`,
  and `preparation_failed`.
- `{"disposition":"unresolved","input_status":{"state":"unresolved"}}`
  means acceptance could not be reconciled. `input_status` is a receipt
  snapshot, not a reusable key. A `null` item means no disposition was
  recovered. In either case inspect the Session before deciding whether
  to submit anything again.

The batch status is `completed`, `cancelled`, `failed`, or `unresolved`.
A failed cleanup sets `cleanup_failed` without erasing prompt outcomes.
The process exits nonzero on failure; the exit code alone cannot say which
inputs committed. Startup errors before local queueing may only appear on
stderr. Broken transport or process loss can prevent `run_end` from arriving.

### Script a two-prompt batch

Run this from the Ion checkout with `jq` installed and a model configured. The two prompts read this guide without editing it.

```sh
work="$(mktemp -d)"
events="$work/events.jsonl"
if ion --read-only --json run \
    'Read docs/rpc.md and report its title.' \
    'Summarize the One-shot JSONL result section.' >"$events" 2>"$work/stderr"
then
    ion_status=0
else
    ion_status=$?
fi
printf 'Ion exit: %s; logs: %s\n' "$ion_status" "$work"

# Parse complete records even if process loss truncated the last line.
session_id="$(jq -Rr 'fromjson? | select(.type == "session") | .id' "$events")"
run_end="$(jq -Rc 'fromjson? | select(.type == "run_end")' "$events")"
if [ -n "$run_end" ]; then
    printf '%s\n' "$run_end"
else
    printf 'No run_end reached stdout; check stderr and the saved Session.\n' >&2
fi
if [ -n "$session_id" ]; then
    ion --session "$session_id" inspect
else
    printf 'No Session ID reached stdout; do not guess which Session to reopen.\n' >&2
fi
```

Use the same `ION_HOME` for inspection and return `$ion_status` from your wrapper if it should propagate Ion's exit code. A missing record does not establish that nothing committed. `--continue` selects the latest Session in the directory, which might not be the one that ran this batch. Inspect committed history before resubmitting anything with an unknown disposition.

## Drive an RPC conversation

Start `ion rpc` with stdin and stdout connected and keep reading stdout while sending commands. The `ready` event gives the Session ID in `session`. Save it if you will need to reopen this conversation.

```json
{"type":"prompt","id":"ask-1","message":"Read the test failures and explain the first one."}
```

Match the `response` to `ask-1`. On success, `data.disposition` is `started` and `data.turn` identifies the committed Turn. Wait for `turn_end` with that `turn`: `status` is `completed`, `cancelled`, or `failed`. Read `text` for a completed Turn. Streamed deltas are previews, not the result; `turn_ended` is a journal event, not the joined `turn_end`.

While a Turn is running, use `steer` to supply input at the next safe boundary or `follow_up` to queue the next Turn. Give each input its own `id`:

```json
{"type":"steer","id":"steer-1","message":"Focus on the first failing case."}
{"type":"follow_up","id":"next-1","message":"Summarize the evidence without editing files."}
```

A `queued` reply is not acceptance. `follow_up_started` identifies an accepted follow-up by `id` and `turn`; wait for that Turn's `turn_end` as well. Accepted steering is recorded in the current Turn (`steering_committed` when progress arrives, or the committed journal after a publication gap). That fact identifies the input and Turn, not the outer command ID.

To drop pending inputs without stopping the current Turn, send `{"type":"clear_queue","id":"clear-1"}`. Its reply acknowledges the request, not a list of drafts. Read `uncommitted_steering` and `uncommitted_follow_up` for the returned inputs, keyed by their original IDs. Their `input.Prompt` contains the original `text` and `attachments`. These events can interleave with other records. An input that already committed is not returned. Stop can also return unaccepted input; if an `unresolved_input` arrives instead, inspect the Session and don't retry it blindly.

To stop the active Turn, send `{"type":"abort","id":"stop-1"}`. Continue reading until the matching Turn's `turn_end`; the abort reply alone does not establish settlement. Close stdin only when you want to shut down the client, not to signal that a submitted Turn should run to completion. If you lose the connection, reopen by Session ID and inspect committed history. Use keyed requests when you need exact acceptance reconciliation across a disconnect.

## Submit and recover a keyed RPC request

For text automation that must recover across a lost connection, save the Session ID from `ready.session` and a caller-chosen request key before submitting:

```json
{"type":"submit_request","id":"submit-1","key":{"scope":"build-client","id":"review-42"},"message":"Read the test failures and explain the first one."}
```

The outer `id` matches a reply on this connection. The key identifies this input in the saved Session. A `started` reply contains a committed `receipt.turn`; keep reading stdout for `turn_end` with that Turn number. It reports `completed`, `cancelled`, or `failed`, with the final text on success. To stop active work, send `abort`, then wait for the Turn's settlement. The abort reply only acknowledges the cancellation request.

If the connection is lost, reopen with `ion --session ID rpc` after the original process has exited and ask for the same key:

```json
{"type":"get_request","id":"check-1","key":{"scope":"build-client","id":"review-42"}}
```

A receipt proves acceptance even when `end` is null. Recover the answer or inspect partial effects with [`get_entries`](#committed-inspection). Resubmitting the same key and exact text in that Session returns `existing` for an accepted request, not another Turn. Reusing the key with different text is refused. Don't turn a missing reply or an unfinished receipt into a new request with a new key.

`submit_request` takes literal text only. Use `prompt` for attachments and prompt expansion.

## RPC input and attachments

Commands are JSON objects with a `type` and optional string `id` for reply correlation. For example:

```json
{"type":"prompt","id":"review","message":"Explain this","attachments":[{"type":"file","path":"notes.md"}]}
```

`prompt`, `steer` and `follow_up` take an optional typed `attachments` array:

- `{"type":"file","path":"notes.md"}` detects a supported image or UTF-8 text file.
- `{"type":"image_file","path":"screenshot.png"}` requires an image from a local file.
- `{"type":"image","mime_type":"image/png","data":"BASE64"}` supplies image bytes. Replace `BASE64` with valid base64 for an image matching the declared MIME type.

Paths are literal and relative to the Session directory; RPC does not expand `~`. Each command frame, including JSON, base64 and its final LF, is limited to 8 MiB. A final newline is required; an incomplete frame is rejected. Malformed sources and unknown prompt/attachment fields, including the obsolete `images` field, are rejected rather than silently ignored. Attachment preparation is atomic: an invalid attachment does not submit the rest of the prompt. Accepted messages retain prepared snapshots rather than live source paths; see [saved input](sessions.md#saved-input-and-attachments).

## Streaming content

JSONL `text_delta` and `thinking_delta` events carry a zero-based `block` index. Text and thinking have independent block numbering within each response. Append deltas by channel and block, not to one shared string; updates can interleave. `assistant_committed` replaces provisional content, including text not streamed earlier. `response_restarted` discards provisional content. Block indices are not durable Session coordinates.

A `tool_output_progress` event contains bounded, lossy UTF-8 stdout and stderr previews for a direct tool call, not deltas or a settled result. Replace the previous preview for the same occurrence rather than appending it.

The event projection is defined in [`agent_events.rs`](../crates/ion-cli/src/agent_events.rs). Progress is not a durable acceptance receipt or proof that a tool effect succeeded. Read committed outcomes and reconcile interruptions before retrying work.

## Committed inspection

The `inspect` reply's `data` uses the same [committed `unfinished` value](sessions.md#find-and-reopen)
as `ion inspect`. `get_state` is a separate, cheap view of the live controller
and basic journal status; its `busy` field is not a recovery disposition.
Neither read restarts unfinished work.

Use `get_entries` to reconcile a publication gap without reading the entire
Session into one reply:

```json
{"type":"get_entries","id":"start"}
{"type":"get_entries","id":"page","cursor":"TOKEN_FROM_NEXT"}
{"type":"get_entries","id":"refresh","since":{"session":"UUID","journal":"UUID","entry":42}}
```

Every successful reply includes a fixed `position` (Session, inclusive
journal `revision`, selected `head_entry`), `unfinished` at that cut,
`entries` in physical journal order (including inactive paths and compaction
facts), a `bookmark`, and `next`. Entries have the same positioned shape and
image omissions as `inspect.entries`. With no `since`, the walk starts before
entry 1. A bookmark starts strictly after its last complete entry, including
after reopening the same saved journal. It must belong to the current journal.

When `next` is not null, pass it as `cursor` without `since`. Later writes
do not extend that cut. To see those writes, finish the walk, then start a fresh
cut with the latest applied bookmark. Only one walk may be open per connection.
A new walk or a successful Session replacement invalidates its cursor. If a
continuation is lost, restart from the last complete bookmark.

A reply fits in 256 KiB, including the JSON envelope and LF. A fact too large
to fit by itself is sent across successive replies as `fragment` with an empty
`entries` array. For one `entry`, decode and concatenate the base64 `data` at
each byte `offset` through `total`, then parse the resulting UTF-8 JSON fact.
The bookmark does not advance past that fact until its final fragment. IDs
on this command are limited to 1024 UTF-8 bytes. Like `inspect`, these reads
do not accept input, change context or authorize replay. Use `get_request`
for the acceptance and settlement of a keyed input.

## Backpressure and shutdown

Keep reading stdout while submitting commands. Publication and admission are bounded. A `publication_gap` requires reconciliation with current state and committed history; do not assume that every submitted command received custody or that missing progress means no effect occurred. See [`rpc/connection.rs`](../crates/ion-cli/src/rpc/connection.rs) for the current capacity and gap fields.

`abort` requests cancellation; it is not a promise of immediate settlement or rollback.
It also succeeds while idle if a wake is pending. `get_state.pending_wake` reports
that separately from `busy`. Revoking the wake does not stop its producer.
EOF or transport failure stops intake and joins owned work. Final output can still wait for a reader. See [CLI shutdown signals](terminal.md#cli-shutdown-signals) and [recovery limits](sessions.md#files-and-effects-stay-current).
