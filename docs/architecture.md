# Ion architecture

Ion runs a coding conversation through the same execution core whether the caller is the terminal, headless CLI or Rust SDK. The central constraint is that a model response, a request to run a tool and evidence that the tool ran are three different facts.

## Where execution lives

The [workspace map](../README.md#workspace) lists the crates. These boundaries explain why they are separate:

- The [turn machine](../crates/ion-session/src/machine.rs) decides which transitions are legal without doing I/O. The journal records those transitions in memory or in SQLite.
- The [portable driver](../crates/ion-agent/src/turn/driver.rs) coordinates model attempts and tool calls. The [owner](../crates/ion-agent/src/turn/owner.rs) carries prepared work across a commit acknowledgement. The [native actor](../crates/ion-agent/src/actor.rs) holds the writer lease and supervises work independently of a caller waiting for a reply.
- The [coding harness](../crates/ion-harness/src/harness.rs) binds workspace instructions, permissions, tools and their recovery source. Provider codecs translate requests and streaming responses; they do not decide whether to run tools.
- The [CLI](../crates/ion/src) selects a workspace, model and session. It shares [model matching and provider bindings](../crates/ion-harness/src/routes.rs) and [saved session targets](../crates/ion-harness/src/session_target.rs) with the interactive client. The [interactive client](../crates/ion-ui/src) owns views, local editing and attachment-scoped reads. The [protocol adapters](../crates/ion-proto/src) can serve SDK sessions without linking the terminal or the coding harness. An embedded caller needs neither a terminal nor a database to run an in-memory session.

The shared driver runs in native and scripted WASI tests. A constrained host supplies its own execution environment. This does not make the native filesystem tools, process supervision or SQLite portable to Wasm.

## Native session ownership

Each [Session](../crates/ion-agent/src/session.rs) opened by a host owns its
actor task, runtime configuration and shutdown decision. The actor alone
holds the journal writer lease. The host gives [clients](../crates/ion-agent/src/session/client.rs)
access to the same command queue, interrupt settlement and revision history.
These are trusted in-process handles, not remote authorization or sandbox
boundaries. Providers, tool installation and approval callbacks stay with the host.

ACP freezes launch policy before accepting requests. Each new or loaded
session resolves its own model, effort, summarizer and tool environment.
A load checks the selected journal revision and binding again under the
writer lease. A failed selection leaves other sessions on the connection intact.

For outbound execution, a native host selects an [execution backend](../crates/ion-agent/src/backend.rs)
with `RuntimeBuilder::new` or `Session::set_backend`. `Runtime::builder` and
`Session::set_model` select stateless models. An agent backend is a factory:
each actor owns its own conversation, not a shared model stream. A peer runs
its own tools and manages its own context. Ion does not sandbox the peer or
apply local tool policy to its actions. Only use trusted programs. The
[ACP adapter](../crates/ion-proto/src/acp/backend.rs) sends permission requests
to the host's approval callback and never grants persistent permission.

The actor opens and configures the peer before the next prompt. A matching
provider, peer ID, workspace and journal owner require `session/load` when
reconnecting. Operator turns preserve that binding. Forks and owner changes
cannot take over the old conversation. A setup failure commits `AgentSetupFailed`
without dispatching a prompt or discarding the saved binding. `TurnSummary.agent_error`
distinguishes authentication, missing sessions, unsupported resume and rejected
thinking levels from other setup failures. A rejection preserves the peer’s
corrected choices through teardown. After the turn joins, the terminal resets
the rejected level unless the user already changed it. Only a new binding can
start a fresh peer session. A fresh peer gets
bounded, labeled excerpts and the current input, not a replay of prior
requests. Model and effort changes on a live peer reuse its session. The
actor commits `AgentPrompt` with the private session binding before dispatch.
Ion commits `AgentProgress` before publishing text, reasoning or peer-reported
tool outcomes. These observations cannot dispatch local tools.

An opt-in [HTTP MCP bridge](../crates/ion-proto/src/acp/bridge.rs) belongs to
one peer connection. Discovery reads the actor’s published catalog. A prompt
leases call admission only after `AgentPrompt` commits; cancellation, wire
settlement or dropping the prompt revokes it. The server submits proposals to
the actor, not to a second tool runtime. The prompt worker serializes calls,
checks the frozen profile and hooks, commits a running `AgentProgress` before
dispatch and commits the result before replying. The enclosing prompt is the
recovery boundary: a local intent without a committed result settles as
`Unknown` with its original occurrence and facts, never by replaying the call.
Only executor evidence can establish published paths, including the published
prefix of a failed edit. Local results retain image attachments.

ACP and MCP don’t share call IDs. The adapter holds bounded peer tool reports
until settlement. Each local result can suppress at most one compatible echo;
matching is best-effort when a peer omits the tool name or arguments. Exceeding
the report limit fails the prompt even if the peer later reports completion.
A closed HTTP socket doesn’t settle a tool or release writer custody.

A settled answer uses `AssistantCommitted`.
Stop waits for the prompt reply. A disconnect or recovery with an outstanding
intent records `AgentInterrupted` and fails the turn with unknown effects,
even if stop was requested. No model retry policy applies.

The CLI checks recipient fingerprints before opening saved context, including
RPC, ACP load and fork cuts. A model turn's authority and an idle model selection
record the primary destination and any separate native summarizer. A fork
inherits those fingerprints but not the parent's remote session. Missing
fingerprints do not grant access. Recipient checks are distinct from the
stronger interrupted-turn authority check. SDK hosts binding their own runtime
must check the saved destinations before sharing history; a matching journal
revision alone doesn't establish recipient identity.

The terminal compares execution identities, not model labels. When changing
owners with public history, `Session::handoff_excerpt` reads the settled
context index (never private operator turns). After confirmation, a fresh
actor in the same workspace commits the approved `Handoff`, if any, and
`ModelSelected` together. The excerpt is history, not a submitted turn. The
old writer stays attached until the destination opens successfully.

Only the session owner can request a [runtime reconfiguration](../crates/ion-agent/src/actor/reconfigure.rs).
The actor publishes active tools from the installed profile. The settings menu reads one `CatalogHandle::active()` snapshot per frame; tool availability is not a display preference. Tool calls see their own frozen catalog. A model switch
prepares the catalog, commits the selection, then installs the provider and
tools. A later stage made during the commit survives for the next request.
Credential refresh can repair a paused session without changing its model.
The harness resolves `web_search` from launch policy, saved preference and
eligible routes. A catalog patch can add or remove it without replacing other
registrations. Its execution identity includes ordered eligible bindings, not
secret values or transient cooldowns. Children on a different model connection
inherit only explicitly selected routes, never the parent's `native` grant.
Recovery checks the resulting authority against the journal before allowing
further work.

A client leaving drops its own waits. On quit the CLI requests stop before
the final redraw and joins after terminal restoration. An embedding host
can keep the same session running. Headless and
protocol hosts choose whether to drain or stop on disconnect. The actor
checks for shutdown before dispatching each ordinary command. Work past
that cutoff keeps its admission and settlement semantics. Drain still accepts
interrupts. Owner loss escalates a drain to stop, even with clients attached.
Only an awaited close reports cleanup and release of writer custody.

The [store worker](../crates/ion-agent/src/actor/store/worker.rs) separates
admission from custody. An effect can retain the lease until cleanup ends
without keeping admission open. Reads borrow the store immutably. Every
commit path, including nested calls and compaction, shares a writer fence.
After an uncertain commit the worker rejects queued reads and writes and
discards live updates. The journal may have advanced beyond its in-memory
projection; reopen before relying on either.
[Publication](../crates/ion-agent/src/actor/store/publication.rs) runs on that
same serial queue: a catch-up page, its live tail and the subscription that
follows it must agree even when progress changes without a new revision.

This lifecycle is native. The portable driver still takes a host that supplies
execution, storage and control servicing; it needs no native session handle.

## One place decides what happens next

A request to fix a failing test follows the same decision path during normal execution and after reopening at a committed revision:

1. **Accept the input.** Commit it before acknowledging acceptance. An explicit image submission records that the image is required, so recovery cannot retry it as text alone. For keyed submissions, the same key and content return the original receipt; conflicting reuse fails. Cancelling a queued follow-up rechecks its key because another caller may have committed it while it waited.
2. **Request a response.** Assemble instructions, available tools and relevant history. Review, transport retries and tool authorization share one immutable request. Steering can replace it before dispatch only after a fresh review. Streaming progress is provisional until the response commits. During backoff, clients get the retry number, delay and a reason category, not the provider's error text.
3. **Authorize each call.** Validate the proposed call against current authority and record the authorized attempt before dispatch. Only a newly applied commit releases work. An existing receipt or a no-op cannot do so.
4. **Record the outcome.** Publish observed results after commit. Independent operations can finish out of order; the model receives results in call order. A passing check before an edit says nothing about the edited file.
5. **Continue or settle.** Steering addresses a particular turn. A follow-up starts separately after success. For operator commands, `Completed` means the result was recorded. `TurnSummary::succeeded()` also requires a confirmed `Ok` result before releasing follow-ups. A stale stop cannot target a later execution. A stop request is not proof that a process exited or cleanup finished.

The terminal offers steering as [retractable drafts](../crates/ion-agent/src/session/steering.rs) for one physical turn. Recall and actor claim remove the same entry. Only a claim can start admission, and only a committed `SteerAdmitted` acknowledges it. The driver checks before first delivery and before the response or final tool observation can settle the turn. Transport retries keep their frozen input. Drafts still unclaimed at settlement precede follow-ups, which wait for a successful join. SDK `steer` still requests immediate admission. The transcript can defer displaying a committed correction until after a response or tool batch; that delay never makes it editable.

No database transaction spans inference or tool execution. If a commit acknowledgement is lost, the writer cannot assume the commit failed. The next owner must reconcile storage before proceeding.

### Concurrent subprocess launch

On Apple targets, Rust creates pipes and socket pairs before separately
setting close-on-exec. A concurrent fork can keep an unrelated pipe open.
Ion serializes descriptor setup through spawn, not readiness, output or
process lifetime. Embedders launching other commands concurrently must
use the same `ion_agent::process::launch` scope (or `launch_blocking` on a
blocking worker). Ion cannot coordinate unrelated libraries' forks.

### A crash during Bash

The Unix CLI re-executes itself once per Bash command, outside the shell's
detached session. This supervisor owns the shell through the same `Process`
used for ordinary cancellation. It signals the group before reaping the
leader, then checks for surviving members. It never opens a journal. The
command gets the selected sandbox and standard streams, not the supervisor's
control socket. A managed command becomes ready only after shell launch.

Loss of the CLI and explicit stop both close the write side of that socket.
Only a confirmed settlement returns a shell exit status. Killing both owners,
denied signals or descendants leaving the group can defeat cleanup. A missing
result remains unknown even if the group disappeared. Recovery never signals
a saved PID or repeats the command. Embedders that don't call
`ion_harness::init_shell_supervisor` at startup supervise Bash in-process
and cannot provide this crash cleanup.

### A crash during an edit

Ion serializes each file publication across cooperating processes, from the final digest check through atomic replacement. On Unix the lock covers the open parent directory, so replacing a file cannot replace its lock. Multi-file edits still publish one file at a time. Ion rechecks the staged destinations before publishing the group and again under each publication lock. Changes to permissions can invalidate a replacement even when the digest still matches. These checks are optimistic against writers that ignore the lock.

If a stop interrupts a coordinated edit and the worker returns, Ion records which files it replaced. The saved diff covers only those files. Compaction preserves an interruption warning even if the summary omits the stop.

Suppose Ion records an edit attempt, modifies a file and dies before recording the result. On recovery the outcome is **unknown**. Ion does not repeat the unsafe edit. Inspecting the file can show whether the expected text is present, but cannot establish who wrote it. A command that was already launched can also outlive its owner; preventing another journal write cannot recall that command.

## Reopen, reload and recovery

| Operation | What changes | What stays fixed |
|---|---|---|
| Reopen a settled session | Current launch settings, credentials and tool implementations apply to new work. | Committed history remains intact. The previous model is preferred unless explicitly overridden. |
| `/reload` while idle | Reread configuration, instructions, skills and MCP definitions. | The active model, working directory and launch access boundary stay in place. |
| Delegate with the built-in subagent | Start a fresh conversation or fork the settled parent prefix. Select active read-only tools and optional messaging by default, or an explicit subset. | Children cannot delegate. A saved child can continue under the same parent. A report is not proof that effects succeeded. |
| Resume a settled child | Resolve previous names against current tools under the caller's ceiling (read-only tools and optional messaging by default). An explicit selection can change that subset. | The parent remains the permission ceiling. Verify the child and parent under the lease before rebinding the saved model and workspace. Changing models resets effort to the configured default unless overridden. |
| Recover an interrupted model turn | Reconstruct the execution environment and compare it with the journal before continuing. | The recorded execution authority must match, including declared tool identities, schemas and replay policies. Old intent never grants a second dispatch. |

The [session actor](../crates/ion-agent/src/actor/delegation.rs) supervises
both foreground and background runs. A foreground call retains its effect
guard through cleanup. A background launch transfers that obligation to the
parent turn: commit `Delegated` against the originating tool before opening
the child. A successful launch receipt means accepted, not started. A live
`Delegation` targets one run and supports observation, steering, a stop
request and repeatable waits. It grants no authority over a later resume.
The parent agent uses these handles to supervise its workers. The terminal
shows activity without granting control of another session. Workers can
raise blockers through a report or a message to the parent, not a human
question. Policy approval is independent of delegation.

The driver can continue the parent's work during a delegation. A report is
a separate journal observation, not a second result for the launching tool.
It joins model context at the same safe boundaries as steering, with the
sender and outcome identified. A parent that finishes first stays active
without calling the model until input or a report arrives. A failed or
stopped parent cancels its workers, preserves the original outcome and
settles only after they join. Recovery retains committed reports and marks
unresolved launches unknown even if the child's final answer is visible:
that answer cannot prove shutdown. Recovery does not start another child.

A structured delegation adds a direct, idempotent `reply` tool after filtering
parent tools. Its schema is part of the child's execution authority. The first
successful reply in a batch records the validated object as evidence, not as
a possibly clipped preview. Live execution and recovery settle the batch
before returning it. Unknown sibling effects make the report incomplete and
identify the affected occurrences alongside the reply. Pending steering
requires another model step and supersedes the earlier answer. A missing
reply is a failed delegation, not a prose fallback. Resuming a child submits
the follow-up only after the previous turn recovers cleanly. Under the same
writer lease, the supervisor binds the interrupted turn to its saved model
and the follow-up to its requested model. Recovery still requires the old
workspace, matching reply schema if any, and every previously admitted tool
within the current grant. New tools, a new reply requirement and explicit
effort overrides apply only to the follow-up. The actor installs its new
restricted catalog after recovery joins; the next input commits its authority.

The actor owns effective settings. A supervisor can update effort for a live
run after fresh admission. The actor checks the run when handling the request,
just as for steering. Success changes future request preparation, not an
already prepared request, and does not guarantee another inference.

[Messaging](../crates/ion-agent/src/actor/mail.rs) is independent of
supervision. Each root gets a private `AgentGroup` unless the host explicitly
shares one. Active tools opt into discovery with `Tool::receives_messages`.
Routes grant only delivery to a live run. Revoking the listening tool or
settling the run closes that route, including queued deliveries. A new run
doesn't inherit the previous address. Siblings can discover explicit task
labels. Labels don't travel over Unix sockets or identify a delivery target.

The parent can receive a launch receipt before the child opens its journal.
Parent messages and steering wait up to five seconds for fresh admission.
Only the caller waits. The actor stays available to service child startup.
Recovery gets its own temporary address, without the follow-up's label:
a question from recovery can be answered before the new work starts, but
its address expires before that work can receive input. A correction targets
the delegated run even without messaging. The actor resolves its current
turn at admission so a correction can follow an automatic continuation
but cannot start new work.

For an in-process peer, the sender tries to reserve a command slot
without waiting. A full queue leaves the question open for a later reply.
Before delivery, the sender commits `MessageIntent` against its tool. Even
an idempotent wrapper cannot replay it. The recipient commits `AgentMessage`
before acknowledging acceptance. The next assistant's `input_rev` shows
which inputs were included. A reply is a separate input matched to one open
question and the two runs. A checkpoint carries open IDs across the physical
turn boundary without duplicating bodies. Each turn allows 128 messages,
reserving space for replies. A tool may wait for an answer; neither actor
waits on the other. A quiet note doesn't schedule inference, and a message
never creates work for an idle or passive session.

An explicit `AgentGroup::local(name)` also publishes one Unix socket per
listening run in a private per-user group directory. The group is part of
execution authority. [Local delivery](../crates/ion-agent/src/actor/mail/local.rs)
checks OS ownership, calls back the sender's live endpoint and compares the
kernel-reported process IDs. This assumes trusted processes under one OS
account. An endpoint exposes discovery and message admission only. Paths are
not proof of liveness: discovery asks the run directly. Only the publisher
removes its socket. A stale path left by a crash can't answer.

A sender probes the run before journaling intent, then reconnects to the same
listener activation. Time spent committing doesn't consume the delivery
deadline. After dispatch, a disconnect, timeout or lost acknowledgement
leaves acceptance unknown. Cancellation closes the connection and can
withdraw queued work but can't recall a committed input. A question keeps
the socket open only for liveness; the reply is a new, independently
journaled delivery in the opposite direction.

A fork cuts immediately before admission of the delegating turn. The child
store verifies and copies the settled prefix, publishing fork and delegation
origins atomically under one writer lease. Both origins must identify the
same parent, and the delegation occurrence must follow the prefix. Prior
calls remain history, not live receipts, scratch state or tool grants.
Without host defaults or an explicit selection, SDK children receive no
parent tools. Parent-only tools cannot be selected.

Saved children share a `.ion-children/` directory beside the root journal. Inspection can read them, but root resume cannot take over a delegated journal. Child creation records the parent session and originating tool occurrence in the child journal. `ion inspect PARENT --children` reads those origins on demand. Even if the process dies before the parent records a result, the link survives without a second write or index. The listing is not a snapshot across journals or a record of subsequent resumes.

A persisted child cancelled by its parent retains its journal identity in the tool result. After a verified open, runtime failures carry the child ID, journal path, typed cause and any available close report. A lost commit acknowledgement or failed cleanup produces an unknown tool result with an inspection ID, not a resume suggestion. The worker records settlement failures even if the parent drops its wait. Command dispositions in `CloseReport` describe joined outcomes, not just whether someone requested a stop.

A saved model binding identifies a connection. Two discoveries with the same provider and model name cannot disambiguate different endpoints, API formats, credential sources or Chat token fields. A reported context limit belongs to the connection; a user override takes precedence. Picker availability is advisory. The application resolves credentials again when building a client.

Code Mode stages a bounded scratchpad during a direct script call. Only a
successful tool result can replace the snapshot. The journal head folds that
result like any other committed observation, so reopening and forking need
neither a second write nor script replay. The context index and public record
streams omit the snapshot. The script and its ordinary tool output remain
visible. Deleting a key does not erase older journal records.

## Three views of the same work

- **Model:** Compaction shortens working context. Tool results can be clipped; retrieving more evidence still requires current permissions.
- **Developer:** Drafts, selection, scrolling and disclosure belong to the client. A slow observer can miss transient progress and resynchronize from committed history. Dropping the observer does not stop the run.
- **Storage:** In-memory history lasts only as long as its owner. Saved sessions use SQLite WAL. Detached readers can page a snapshot without taking the writer lease. Compaction does not delete the original conversation.

Compaction selects a settled prefix before asking the provider for a summary.
[CompactionPlan::finish](../crates/ion-session/src/context/compact.rs) keeps
that boundary even if the provider fails or the reply is too large. It checks
the replacement against the current request budget. The actor commits the
checkpoint and any required active-turn split together, or neither.
A portable summary must end normally with nonblank text and no tool calls.
Local excerpts retain a bounded set of original inputs separately so a later
summary can quote them without interpreting prior prose as user instructions.

A completed text answer stands even when reported usage exceeds the configured
window. Ion uses that measurement to budget the next request. An explicit
overflow can still trigger recovery before the current attempt settles.

Pruning invalidates the provider's usage report, not the model window.
Ion estimates the replacement from its serialized size. The same policy
derives the input threshold for projection, recovery and checkpoint sizing.
A checkpoint must also fit the portable byte ceiling. Without a model window,
both the threshold and usage reminders use projected bytes rather than
provider usage for a partial prefix. Near the compaction
threshold a tool batch can still use up to 512 bytes of the reply reserve
for a short observation, bounded by the estimated space left in the window.
The next request still uses the original compaction threshold.

A journal revision can produce more than one displayed item. For example, a queued correction appears after the last tool result in a batch. The two share a revision, but only the result owns the file paths or command evidence. History actions use the full item identity.

## Execution evidence and interactive cost

Tools describe requested work with `Tool::facts`. The journal stores these
`ToolFacts` alongside the assistant's calls in occurrence order, or on the
operator or nested call itself. They describe targets and scope, not authority
or success. Replay uses the recorded descriptions, not the current catalog.
Only [records without facts](../crates/ion-session/src/facts/legacy.rs) use
historical name and argument conventions.

An artifact ID identifies stored bytes, not a tool call. In a saved session,
identical tool captures of at least 64 KiB with the same completeness flag
share one verified payload. Earlier records keep their original IDs. Each
observation still owns its status, model preview, command receipt and log
path. Terminal previews belong to the transcript item because different tools
can show different portions of the same bytes.

An observation carries model text, optional captured output and bounded
`ToolEvidence`. A display summary never replaces the model text. Only a
publication receipt adds paths to the changes list. When a read-only tool
matches a different spelling, the checkpoint records the matched path from
the observation rather than the spelling requested by the model.
A failed batch can publish a prefix, and a script can fail after its child
published an edit. The child's result owns its diff. Only the published prefix
counts toward the retained diff and its truncation marker. A process receipt can
carry a command ID, exit code and diagnostic independently of the model's
output budget. Only the open session's command table accepts controls.
A terminal stop request leaves the result available for collection. A model’s
`bash` stop call can collect and consume the final result if the command
settles during the wait. `StopRequested` alone does not prove exit.

On Unix, discovery reconciles directory entries with a disposable header
catalog. Nonempty WALs bypass it. The picker checks the journal ID, revision
and cumulative entry digest when reading previews, searching and reopening.
The writer checks the selected history again under its lease. Copies can share
an ID and revision but contain different conversations. Each append updates
one digest in the same transaction; replay verifies it against the entries.
Without a matching cached tip, readers compute it from the journal.

The terminal indexes committed prompts
by source offset and stages inline rows individually. A new width still
requires a scan. Transport attempts share the same frozen request, so late
steering waits for the next model step.

## Session switching

The [terminal host](../crates/ion-ui/src/app/host/task.rs) owns one active
session, its resources and completion receipts. A switch requires joined
work and no outstanding managed commands. Ion opens the destination first,
then closes the old actor and retires its resources before accepting more
input. If opening fails, buffered confirmations cannot dispatch work in the
old session.

Ion parks [editor state](../crates/ion-ui/src/app/terminal/switch.rs), not a
running session. Drafts, undo, cut text and unsaved recall stay in memory,
keyed by the journal binding and the committed history at departure.
Appending turns preserves the editor. Restoring a divergent backup in place
leaves the editor parked until its original history returns. If the source
cannot be reopened through the picker, unsent input blocks the switch. Cut
text alone requires confirmation and is discarded only after the destination
opens. A memory-only conversation has no binding and requires explicit
confirmation to discard.

Child process credential exclusions only grow across the host, including
when a proposed configuration fails validation after loading. Already running
processes can't be scrubbed retroactively.

Use the [session feed](../crates/ion-agent/src/actor/feed.rs) to follow
committed work and recover after lag. The CLI exposes no separate viewer
socket. A messaging group grants neither session access nor supervision.

## Terminal reports

The terminal sends [status](../crates/ion-ui/src/app/terminal/local/status.rs)
between frames. A live human request takes precedence over running work.
Finishing one model step or requesting stop doesn't signal completion.
The run receipt determines the outcome.

Before starting the runtime the CLI removes `OSC7577_TOKEN` from the
environment, including in noninteractive modes. Only the terminal gets the
[reporter](../crates/ion-tui/src/screen/output/resume.rs). The host
[builds an argument list](../crates/ion/src/setup/terminal/resume.rs) from
a verified journal and a small set of switches, never from raw launch arguments.
Switching withdraws the old report before handling buffered input, including
an editor shortcut. Verification runs alongside input and rendering. Only
a complete, unique lookup can publish a new command. Losing the terminal
doesn't clear it. Restarting Ion grants no authority to recover a turn or
repeat a tool call.

## Human decisions

The trusted host [answers requests](../crates/ion-agent/src/actor/human.rs).
Tools have a weak sender, not the authority to answer. The terminal shows
one request at a time without moving focus away from the draft. A question
belongs to an executing tool occurrence. Its answer is ordinary tool output
and follows the same commit and recovery rules.
Delivery to a waiter does not prove that a result committed.

An approval instead reviews a single normalized call before execution.
The host identifies new calls, recorded actions and direct operator input
before hooks run. The terminal’s Bash reviewer checks agent calls, including
nested calls; explicit operator actions still pass through workspace policy.
The callback receives the session, workspace, turn, call and any parent
occurrence. The waiting future owns the registration. Answering consumes
its ID once; cancellation removes it. A reply, old grant or peer message
cannot release a different call. After approval, hooks recheck the frozen
action before admission. Actual dispatch still requires the active policy,
the corresponding committed intent and a cancellation check. Reopening a
journal restores no live request or approval.

## Not implemented

**Unattended restart.** A saved journal lets a host reopen known work. It does not schedule a wake after a crash. A host promising automatic progress would need to rediscover unfinished work even if it died between admission and scheduling, and handle duplicate wakes safely.

**Remote control.** The CLI does not run a detached execution service or transfer writer custody between terminals.
