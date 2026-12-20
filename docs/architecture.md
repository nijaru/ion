# Ion architecture

Ion should let a developer start a task, redirect it, inspect what happened and resume later without guessing which changes took effect. The terminal, headless CLI and Rust library should give the model the same instructions, tools and feedback when configured alike.

**Design proposal.** The [workspace map](../README.md#workspace) describes what ships. The shared execution loop already runs on native and scripted WASI hosts. That does not supply a portable filesystem sandbox, shared terminal attachment or unattended recovery.

## Where execution lives

The agent drives requests and tool calls. The session decides which transitions are legal. The workspace harness supplies instructions, tools and policy. A host supplies storage, clocks, transport and an execution environment. A client supplies input and presents a view. These roles can share a process.

Portability means Ion itself makes those decisions inside the host. A sandbox might run the native binary. A constrained host might run the same orchestration with a local, single-threaded executor and dispatch commands to a separate workspace. Connecting a terminal to a remote Ion process is a different capability.

| Mode | What the caller can rely on |
|---|---|
| Ephemeral | Ordered execution while the owner lives. No restart guarantee. |
| Saved | Accepted work and evidence survive shutdown. A new owner can reconcile the session on explicit resume. |
| Unattended (proposed) | The host additionally guarantees a future activation for unfinished work and registered waits. |

Sharing a live session is independent of these modes. An embedded caller should not have to start a service, open a database or create a terminal to run a prompt.

## One place decides what happens next

Use one logical decision owner per active conversation. Keep the rules for what may happen next independent of I/O. Use ordinary asynchronous Rust for model streams, tool calls and storage. The same rules apply immediately after a successful write and after reopening at that revision. Do not serialize Rust futures or build a second agent loop for recovery.

For a request to fix a failing test:

1. Admit the input once. In saved mode, commit its identity and content before acknowledging acceptance. A retry with the same key and content returns the original receipt. Reusing a key for different content is an error.
2. Assemble a request from applicable instructions, available capabilities and relevant history. Stream provisional progress separately from the committed answer. Preserve outstanding constraints when the model context is shortened.
3. Commit the response. Validate proposed calls against current authority. Before a side effect, record the specific authorized attempt. Only a confirmed new authorization permits first dispatch. Finding an old authorization on reopen is not permission to run it again.
4. Record observed outcomes. Show completed operations promptly to people; preserve call order in the model conversation. If an edit failed, a green test of the unchanged file does not verify the proposed fix. Report skipped work separately from failure.
5. Continue from the new facts or settle the turn. A later correction targets the intended turn; a follow-up waits for a new one. Never redirect a stale stop to a different turn.

A commit can group related facts. No database transaction should span a model request or tool execution. Canceling a caller's wait must not allow a stale owner to continue after an uncertain commit. Either the owner keeps supervising that operation or the next activation reconciles storage first.

### A crash during an edit

Suppose the host dies after modifying a file and before saving the result. The next owner knows the edit **may have run**. It can inspect the file and report whether the expected text is present. That alone cannot prove authorship. Preserve intervening changes. For an arbitrary shell command, there may be no reliable check; report uncertainty and block conflicting automatic retries.

Preventing a replaced owner from committing history cannot recall a command it was already authorized to launch. Stronger revocation needs enforcement at the executor. A stop request and an observed termination are distinct facts.

An unattended host must also cover a crash between saving work and scheduling a wake. Use an atomic scheduling guarantee or a durable way to rediscover unfinished work, including expired claims. Handle duplicate wakes and signals arriving before a wait is registered. A journal alone cannot promise progress.

## What owns a decision today

The [turn machine](../crates/ion-session/src/machine.rs) decides whether a journal transition is legal. Only a new applied commit carries the effect forward; an existing receipt or a no-op does not. The [portable owner](../crates/ion-agent/src/turn/owner.rs) carries request and tool state across that acknowledgement. The [native actor](../crates/ion-agent/src/actor.rs) holds the writer lease, installs the result and supervises running work. Combining those roles in a caller-owned future would let a disconnect destroy the owner while a write or command was still running.

The [coding harness](../crates/ion-harness/src/harness.rs) binds workspace permissions, the tool catalog and its recovery source. A client can request a change, but a picker row or a stored tool name does not grant permission to run it.

Model discovery is advisory. A provider and model name can identify a saved binding, but they cannot choose between two discovered connections. The API format, credential source and Chat token field matter even at the same URL. A reported context limit belongs to that connection; an explicit user override takes precedence. The application resolves credentials again when building a client.

### Reopening a conversation versus recovering a turn

A new turn uses current implementations. An ordinary session reopen applies the launch configuration; a child with no explicit tool selection keeps the names from its last turn that are still available to the parent. This preserves a restricted child without requiring the caller to repeat its tool list. An explicit selection can change that list within the parent's current permissions.

An unfinished model turn is different. Before continuing it, Ion checks the reconstructed execution authority against the journal, including tool implementations, schemas and replay policies. Reopening the conversation does not authorize repeating an effect.

## Three views of the same work

- **Model:** Prefer familiar operations with precise inputs and compact results. Return useful diagnostics, changed lines and exit status. Make omitted evidence retrievable within current permissions. State when it expired. Direct tools, code mode and children must obey the same authority and recovery rules.
- **Developer:** Keep the draft, selection, scrolling and disclosure local to each client. Share accepted messages, tools, pending decisions and answers. On attachment, take a consistent snapshot and continue with later updates. Reconcile optimistic input by identity, not text. A slow viewer can skip transient progress and refresh; it must not lose access to a committed result.
- **Storage:** Retain history and evidence independently of model context and terminal layout. Page history and keep large output outside per-view queues. A reference to a vanished sandbox path is not a retained artifact. Bound output, queues and concurrency across children as well as individual calls.

A fresh terminal should show recent state first, with older evidence available on demand. Recovering the logical conversation cannot repair arbitrary bytes already printed into native scrollback. Rendering and historical catch-up must leave time for keyboard input.

## Trade-offs and open decisions

A resident Tokio task can outlive an individual caller, but a host may evict it. A persistent workflow scheduler can support arbitrary nested waits at the cost of task migration, retry and cleanup machinery. Start with explicit boundaries only where losing the current stack changes the next legal action.

The [portable driver](../crates/ion-agent/src/turn/driver.rs) leaves native task supervision and SQLite to the host. Exercise the same scripted operation on native and constrained hosts, including interruption. Compiling the data types for Wasm isn't sufficient.

Local host placement and last-client behavior remain open. Test two terminals joining a noisy build, one falling behind, the initiating terminal closing and a stop racing the next turn. Compare startup, input latency, evidence recovery and orphan cleanup. Neither a fixed wait nor silently forking the conversation implements attachment.
