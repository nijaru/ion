# Rust embedding

`CodingApplication` and `SessionControl` expose the engine used by the coding clients. Start with the [coding example](../crates/ion-cli/examples/embedded.rs) or the [restricted host example](../crates/ion-cli/examples/restricted.rs). The restricted example runs without credentials or a workspace, using only its one custom tool and a scripted model. It waits for an exact keyed Turn, reconciles redelivery after close, and shows passive inspection before an explicitly authorized continuation.

An external Rust crate can use `ion-ai`, `ion-core`, and `ion-app` as path dependencies pointing into a pinned Ion checkout. It does not need to build the CLI or TUI. For a lower-level host, see the [Core API example](../crates/ion-core/src/lib.rs). These are unreleased APIs with no compatibility commitment.

### Run the restricted example from another crate

Run this from the root of a pinned Ion checkout. It copies the example into a temporary Cargo project outside the Ion workspace and seeds its lockfile with the checkout's dependency versions. Cargo updates that copy for the new project and may download dependencies on the first build. The example itself uses a scripted model and needs no network, credentials, or `ion` executable.

```sh
ION_DIR="$(pwd -P)"
SCRATCH="$(mktemp -d)"
mkdir -p "$SCRATCH/src"
cp "$ION_DIR/crates/ion-cli/examples/restricted.rs" "$SCRATCH/src/main.rs"
cp "$ION_DIR/Cargo.lock" "$SCRATCH/Cargo.lock"

cat > "$SCRATCH/Cargo.toml" <<EOF
[package]
name = "restricted-demo"
version = "0.0.0"
edition = "2024"

[dependencies]
anyhow = "1.0"
ion-ai = { path = "$ION_DIR/crates/ion-ai" }
ion-core = { path = "$ION_DIR/crates/ion-core" }
ion-app = { path = "$ION_DIR/crates/ion-app" }
serde_json = "1.0.151"
tokio = { version = "1.53.3", features = ["macros", "rt-multi-thread"] }
tokio-util = { version = "0.7.19", features = ["rt"] }
EOF

(cd "$SCRATCH" && cargo run -- state)
```

The example prints that it ran one custom tool and reconciled delivery after reopen. Its Session is in `$SCRATCH/state`; use a new state directory to repeat the ordinary run.

Generate Core's reference from the Ion checkout:

```sh
cargo doc --locked -p ion-core --no-deps
```

## Crate responsibilities

- `ion-ai`: model-facing types.
- `ion-core`: Turn and Session runtime.
- `ion-app`: shared application, SDK and effect executors.
- `ion-terminal`: physical terminal.
- `crates/ion-cli`: the `ion` executable's headless, terminal and RPC clients.

These are current code owners, not promised permanent API boundaries. The [README](../README.md#develop) lists workspace verification commands.

## Host and protocol boundaries

Native and embedded clients use the same Rust engine. Ion's design separates model access, workspace and tools, storage, and wakeups from Turn decisions. Native Sessions use SQLite; shell tools use native processes. The [Workerd journal fixture](../hosts/cloudflare/README.md) exercises a different storage host but does not run the Agent or its tools.

`ion rpc` is not [ACP](https://agentclientprotocol.com/). ACP support is planned in two directions: editors could drive Ion as an ACP agent, or Ion could connect to an external ACP agent. In the latter case the external agent owns the loop, history, and authentication. An optional MCP bridge would let it call explicitly granted Ion tools through Ion's own validation and permissions. That does not put the agent's other tools or recovery under Ion's control. Neither ACP direction nor tool export is available today.

## Input and attachment authority

Application input uses `UserInput::Prompt { text, attachments }` and `ion_app::attachments::AttachmentSource`: automatic files, image-only files, owned image bytes, prepared images and literal text snapshots. `AttachmentSource::image_bytes(bytes)` avoids base64 in Rust callers.

Custom runtimes default to no filesystem attachment access. Explicitly set `ApplicationRuntime::allow_file_attachments` to permit file sources; in-memory sources need no filesystem permission. Core receives only prepared typed `Message` content, never source paths. The direct `prepare_attachments` helper requires absolute paths; `SessionControl` resolves relative sources against its Session.

`SessionControl::queued_inputs(preview_chars)` projects unaccepted steering and follow-ups from their custody owner, with bounded original-text previews and attachment counts rather than payload copies. Its `withdrawable` field samples whether custody is still available to withdraw; a concurrent Core claim can change that before `clear_queue()` runs. `clear_queue()` requests withdrawal of that whole queue, not the active root; only returned inputs establish nonacceptance. Already committed inputs are not restored or retried.

If you use `launch_request` rather than `submit_request`, pass its pending ID to `wait_request` to claim the admission decision. `None` means there is no local decision left to claim, not that the input was refused. Reconcile the original durable request key instead of submitting a fresh one.

Pending sources and prepared messages share a 32 MiB encoded custody budget. A locally queued input can still be returned if preparation exceeds that budget or the model's limits. A local input ID or pending launch is not durable acceptance. Use Core input/request receipts and reliable control updates to distinguish committed, not accepted and unresolved inputs. Never automatically retry or restore an unresolved input as a fresh request. Transferring an `UnresolvedInput` frees its admission slot, but its byte reservation remains charged while the recipient retains the wrapper; dropping it releases local custody, not proof of rollback.

`SessionView::unfinished` (also in a controller snapshot) describes committed
foreground work without an end or shell observation. A missing tool result
points to a stable `ToolOccurrence`, not the terminal's tool number. This is
a read-only fact, separate from live custody and explicit, fenced Turn recovery.

## Model access

`Host::agent` constructs a model/tool binding without requiring credentials to be present. Core calls `ModelService::validate_access` before admitting a new user Turn or explicit Turn recovery. Failure leaves a new Turn's input unaccepted; an already-committed keyed request can still be reconciled without current access. Passive context reports do not check credentials.

Anonymous and synthetic services may use the default access preflight. Forwarding services must delegate it. HTTP routes that require credentials reject a missing key both during preflight and at dispatch. Dispatch resolves credentials again: preflight is not an atomic grant, and logout or revocation can prevent a later request. Credentials are never Session facts. Constructing a `Selection` does not
authorize sending a built-in credential elsewhere: `Host::agent` verifies the
catalog endpoint, wire and credential source before binding. Use a separate
provider ID for a custom endpoint.

### Supply a custom gateway transport

Use `CodingApplication::with_gateway_transport(&cwd, &selection, transport)`
to replace HTTP dispatch for one [custom gateway](customization.md#custom-gateways).
Ion still encodes the provider request, resolves credentials, parses the stream,
and owns Turn admission and settlement. This does not replace `ModelService`
or change catalog, ChatGPT plan, or web-search traffic.

Implement `GatewayTransport::send` to execute the prepared request once and
return the streaming response. For example, an adapter backed by a
`reqwest::Client` calls `client.execute(request).await.map_err(|_| GatewaySendError)`.
Build that client with redirects and retries disabled
(`redirect::Policy::none()`, `retry::never()`). Do not log request headers or
use a proxy that would receive plaintext credentials. Your adapter is trusted:
it must not reroute the request or detach work when the future or response is
dropped. An adapter failure before response headers is an unknown dispatch;
Ion does not retry it or fall back to its native client. If the adapter returns
an HTTP response, Ion reports its failure type without publishing upstream
error text that could echo credentials.

The binding is not saved. Rebind it explicitly when opening from a new host,
when the route changes, or when using another workspace. A managed subagent
must use a different configured model; it does not inherit the adapter or
silently send the same route through native HTTP.

`ion_app::auth::chatgpt` implements [Sign in with ChatGPT](https://developers.openai.com/siwc/token-sharing-open-source) for native embedders. Open a `ProfileStore` once with a dedicated owner-only directory on a local filesystem. Call `begin_sign_in(None, …)` to register or pass `Some(&profile_id)` to sign back in to a saved account. Open the attempt's `url()` in the system browser and await `callback()`. Save the returned `profile_id()` for retry, then call `finish()` to exchange the code and store the verified grant. On failure, start a fresh attempt with that same profile ID; never retry the code.

Read `profile().status()` after sign-in. `PlanDisabled` means the identity was verified but this grant cannot authorize discovery or inference. Let the user explicitly choose to enable plan usage with `begin_plan_consent(&profile_id, …)`, or independently configure a different billing route. Complete the same browser flow and check the resulting status again. Do not log authorization URLs: the consent URL contains a signed identity hint.

Construct a `ChatGptPlan` with the selected store and profile ID. Call `models()` to fetch that account's picker entries in server order, then `bind(slug)` and `agent(tools)` to use the selected model with caller-owned local tools. For a saved Session, fetch a fresh catalog and use `bind_saved(model_ref)` to check both the profile and the slug. Passive history inspection does not require a plan binding. If a model becomes unavailable after discovery, refresh the picker; Ion does not switch accounts or billing routes.

The binding keeps the bearer inside the official OpenAI transport and resolves it again at dispatch. It streams stateless Responses and does not send a provider-side output token cap. The store serializes refresh across processes and saves the replacement before returning it to the transport. If the outcome is unknown, sign in again with the same profile. Stop in-flight requests before `disconnect()`. Signing out also invalidates pending sign-ins for that profile. If it returns `RemoteUnconfirmed`, local tokens are gone but the user may still need to disconnect the app in [ChatGPT Settings](https://chatgpt.com/settings/usage). The native store uses Unix file permissions, not encryption; don't sync or restore it, or replace the directory while a handle is open.

The SDK does not launch a browser. The CLI uses the same store and binding through `ion chatgpt` and `--chatgpt PROFILE/MODEL`, separate from the API-key route. The integration has been verified offline only.

## Cancellation and resource lifetime

Core execution APIs treat a caller's cancellation token as a parent scope. Cancelling it stops all operations beneath it. Stopping or dropping one `Operation` stops only that operation and its descendants, not the parent or sibling Sessions. Dropping an operation handle requests stop but does not join it. Retain and await the handle, or join through Session shutdown, before releasing host resources its work uses.

Async clients use `CodingApplication::open_session` or `SessionSetup::open`. The retained setup handle acquires the writer and builds the binding off the executor. `CodingApplication::open_session` resolves workspace aliases before opening the writer; a saved Session must still belong to that same directory. If you construct a scoped catalog directly with `Host::sessions`, pass the canonical path because it also selects the storage directory. The token passed to setup is its parent scope, not the token for later Turns. Setup's `request_stop()` and drop affect only that setup. Join the handle even after requesting stop.

To stop an accepted submission without closing the Session, call `control.request_stop()`, then await `control.wait_turn(id)` for the original input ID. The request alone does not mean the executor has joined. A stopped Turn can still contain an observed tool result; inspect the committed receipt and outcome before deciding what to do next.

For an explicitly admitted continuation, pass the `RecoveryAdmission` from `resume_turn` (or `WakeRecovery::Resumed`) to `control.wait_recovery(&admission)`. The wait returns that operation's joined settlement without a caller event loop or a new input. You can drop the wait and call it again with the same admission; to stop active recovery, request Stop explicitly before waiting. If you've already taken the settlement through `next` or `take_update`, the wait returns an error.

Use `setup.into_control()` when the application is shared: shutdown stops only that controller's Session. A standalone client uses `setup.into_application_control()`. Its shutdown also closes and joins application-owned subagents and processes. Both return pending control updates and cleanup errors; a cleanup failure does not replace an earlier operation failure.

Use `control.begin_close()` and join its retained handle when the client no longer needs the live binding. A standalone close returns after SQLite closes and releases the writer lease. Drop live Session, reader and I/O handles first; a passive `SessionHistory` receipt handle can stay alive. For a shared application, the outer owner still joins its retirement scope after shutting down all controls and transferred work. Clients that need final live reads can first use borrowed `shutdown()`, then close. Cancelling a borrowed wait does not abandon native work.


## In-memory Sessions

Use `SessionTarget::InMemory` for a native application binding, or
`Session::in_memory` / `Session::in_memory_bound` with a restricted Core
host. `SessionReader` reads the live journal and can reconcile request keys
until the Session closes. There is no file-backed `SessionHistory` for it.
For an in-memory coding Session with workspace MCP, prepare the workspace
with `McpDiagnostics::Memory` before opening the Session.

## Keyed wakeups

A single-Session application with a saved journal can use `SessionControl<()>::submit_with_wake` for scheduled work. Bind the Agent with `with_recovery_scope`, authorize the request key, and supply a callback that acknowledges the durable wakeup only after recording its target and scheduling it. Ion calls the callback before accepting new work. Redelivery of a committed key returns its receipt without changing the wakeup.

On a valid alarm, pass its `WakeTarget` and a rearm callback to `recover_from_wake`. Ion continues only the unfinished Turn owned by that key. It rearms before resuming or reporting that the current instance already owns the work. `Quiescent` means there is no work for that target; an alarm never creates an input. `Refused` preserves whether continuation was rejected or its commit is uncertain. Inspect uncertain outcomes before proceeding.

The application owns authentication, the durable scheduler, and serialization across delivery and alarms. Fence stale alarms and clear only the wake generation you still own. These methods do not supply a Durable Object runtime. The current test uses native process loss and a file-backed wake fixture.

## Tool schemas

Core compiles each frozen catalog entry's input schema once and shares that immutable contract when rebuilding exposure. All dispatch paths enforce it before policy or effects. See [registered input schemas](tool-control.md#registered-input-schemas) for strict, offline checks and supported bounds.

`ToolResultSchema` remains discovery metadata, not general runtime result enforcement. MCP's `outputSchema` has separate reporting: App uses the same Core compiler to annotate successful remote observations with `valid`, `invalid`, `indeterminate` or `not_checked`; remote errors use `skipped_remote_error`. Missing structured content differs from an explicit JSON null. An unsupported output schema does not disable the tool's input contract or turn its observed success into an executor failure. Invalid, inconclusive and unchecked output reports retain raw response evidence through the artifact sink, including when inline output is truncated. Reporting never rewrites the server response or replays the request.

## Tool output and retained captures

`ToolOutput` includes typed `artifacts`; observed shell outcomes retain the whole output. Low-level tool execution takes an explicit `ToolInvocation`. Outside admitted execution, callers must supply an artifact sink to retain captures. These unreleased APIs have no compatibility shim. For retention, copy and backup behavior, see [Session captures](sessions.md#retained-evidence-and-captures).

Embedded tool-veto interfaces and their authority limits are documented in [tool control](tool-control.md#embedded-hosts). Tool selection is not host isolation, and cancellation does not undo effects.
