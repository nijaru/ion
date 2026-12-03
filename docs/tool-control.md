# Tool selection and operator vetoes

Ion normally runs coding tools with your host permissions. It does not ask for approval before every tool call. Use tool selection to narrow what the model can call, or an optional operator-owned program to refuse individual calls. Neither mechanism is an OS sandbox.

## Select the model's tools

```sh
ion --no-tools
ion --read-only
ion --tools read,ls,find,grep,bash
ion --exclude-tools bash,process
```

By default, Ion declares `read`, `bash`, `edit` and `write` for coding. `tool_search` loads other built-ins when needed, including `grep`, `history`, `process`, and `subagent` where available. Discovery affects the next model request, not the request that issued the search. A resumed Session can retain previously loaded tools if their definitions still match. Configured MCP and embedded tools keep their own exposure settings.

Use `--tools` to declare a specific set up front, including optional built-ins. For example, `ion --tools read,bash,edit,write,process` adds managed processes to the usual coding tools. `--exclude-tools` removes matches from direct calls, discovery and Code Mode; it does not load other tools.

The built-in `bash` tool takes `command` and an optional positive `timeout` in seconds, like Pi. Replace the former `exec` name in launch flags, and check any wildcard that used to match it. Use `timeout` instead of `timeout_ms` in tool arguments. Tool names and `*` patterns can target optional tools that aren't loaded yet.

Use `--no-tools` to start with no model-visible tools, including MCP tools. Add `--tools` to select specific tools instead. For example, `ion --no-tools --tools read` exposes only `read`. Exclusions still win.

`--read-only` cannot be combined with `--tools`, `--exclude-tools` or `--no-tools`. It selects the built-in read-only model loadout, excluding mutation tools, `bash`, `process` and `subagent`. Optional Code Mode can compose only the selected tools; a veto cannot restore an excluded or undeclared tool.

When you start a new Session with one of these flags, Ion saves the restriction. Clones and forks keep it. When you reopen the Session, the current application's filter can narrow that restriction, never widen it. If you started with no tools, reopening with `--tools` does not enable any. Start a new Session to select tools. Sessions without a saved restriction use the current launch's filter. For restrictions saved before the rename, Ion offers the built-in shell only if the saved rules allow both `exec` and `bash`. A saved exclusion cannot become permission. If an old allowlist names only `exec`, start a new Session with `bash` to enable it. Inspection still shows old calls under their original name.

Explicit human shell execution (`!` / `!!`) and [trusted executable commands](customization.md#add-an-executable-command) remain available in a main coding Session, including with `--read-only` or `--no-tools`. These are separate application actions, not model tool calls. Tool selection does not isolate the filesystem, credentials or arbitrary trusted host code.

## Registered input schemas

Every frozen tool route checks its registered input JSON Schema before invoking a veto, executor, Code Mode runtime or history reader. Direct calls, Code Mode children and low-level `ToolCatalog::execute` share this gate. Invalid arguments and unavailable or inconclusive schema checks refuse dispatch; admitted calls retain their original intent and a `not_dispatched` settlement, not an observed executor error. A corrected new call can execute; reopening does not replay refused calls.

Checks are strict: Ion does not coerce types, insert defaults, remove extra fields or rewrite arguments. This deliberately differs from Pi's argument coercion. Schema validity does not replace executor-specific domain, preimage or authority checks, and is not an execution grant.

The shared [Core compiler](../crates/ion-core/src/json_schema.rs) performs no HTTP or file retrieval, including for `$schema`. It bounds schema text, JSON size/depth and reference-expanded work. It supports document-local JSON-pointer references, but not recursive references, resource/anchor scopes or unevaluated annotation checks. Patterns are limited to a checked ASCII subset using a linear regex engine. Malformed or unsupported input schemas are excluded from provider loadouts, tool search and the Code Mode namespace. Use `/tools` in chat or `ToolCatalog::unavailable()` in an embedding to see the local reason. An unsupported schema does not remove unrelated valid registrations. These same compiler constraints apply to MCP output reporting, but output annotations do not become a general result-enforcement gate.

## Native filesystem paths

Native filesystem tools (`read`, `ls`, `find`, `grep`, `edit`, `write`) accept `~` and `~/…` using the bound Host's captured `HOME`, independently of `ION_HOME`. A missing or non-absolute `HOME` is an error for these paths. Use `./~/…` for a literal tilde directory; other shell expansion is not performed.

## Native edits and writes

A `write` that creates a file will not overwrite a target that appears while
Ion is preparing it. If the target appears, Ion reports the collision; read
that file before deciding whether to replace it. For an existing file, use
`base_digest` from `read`, or request an intentional `unconditional` write.
If a parent directory is moved during an edit or write, Ion never redirects
prepared content to the directory that replaced it. If Ion reports that it
published the file but could not confirm its path, inspect before retrying.

The `edit` tool uses Pi's `edits: [{ oldText, newText }]` shape. Replace the previous `old_text` and `new_text` keys in prompts or Code Mode scripts; those keys are not accepted for new calls. Saved calls keep their original arguments. Each entry matches the original file, not the result of an earlier replacement in the batch. Pass the optional `base_digest` from `read` if the edit depends on that exact snapshot.

## Native grep context

Pass `context` to include neighboring lines from the same file:

```json
{"path": "crates", "glob": "ion-app/**/*.rs", "pattern": "MAX_GREP_CONTEXT", "context": 2}
```

`context` accepts 0–10 lines on each side and defaults to 0. With a nonzero
value, each match includes a `context` array of neighboring line numbers and
text, in file order. Neighbors don't count toward the match limit. The matching
line keeps its own line number and byte offset. Context counts toward the
output byte budget; check `omissions` if the search is incomplete.

Globs containing `/` are relative to the search root (`crates` in this example).
If `searched_files` is 0, no text files were searched. Check the root and glob
before treating an empty result as evidence that the pattern is absent.

## Code Mode recovery

`--code-mode` enables bounded JavaScript composition alongside direct tools. Images returned to a script count against its bridge budget even if the script never passes them to the model. If delivery exceeds that budget, Ion stops the script without discarding the saved child result.

When a script fails after admitting child calls, its error result includes `recovery.query`. Inside a later Code Mode call, pass that query to `inspectSaved` to check saved child outcomes before retrying. A script failure does not undo earlier effects. See [Session captures](sessions.md#retained-evidence-and-captures) for artifact paging and access limits.

## Configure a veto program

Add `tool_veto` to your operator settings file, `~/.ion/settings.json` or `$ION_HOME/settings.json`:

```json
{
  "tool_veto": {
    "program": "/absolute/path/to/python3",
    "args": ["/absolute/path/to/ion-policy.py"],
    "timeout_ms": 30000,
    "tool_api": 3
  }
}
```

Use your own absolute paths. This is operator configuration, not a workspace `.ion` policy file. Keep the program and settings under your control. `args` defaults to `[]`; the default timeout is 30 seconds. Review existing veto programs for the `bash` name and seconds-based `timeout`, and for the `edit` argument keys `oldText` and `newText`, before setting `tool_api` to `3`. Version `2` still enables a program to decide `bash` calls, but Ion refuses `edit` unless the program opts into version `3`. With no version, Ion refuses both calls before launching the program. The veto program's own `timeout_ms` setting is unchanged. Omit `tool_veto` or set it to `null` to disable it for a new runtime.

`ion doctor` validates settings without executing the program. It does not prove that the program can start or return a valid decision; those failures refuse the attempted tool call.

### Request and reply

Before dispatching a selected model tool, Ion starts a one-shot program in the captured working directory, using the runtime's captured command environment. It sends one UTF-8 JSON object followed by a newline and closes stdin. The object contains:

- `tool_name` and the original `arguments` object;
- `call_id`, the provider's call identifier;
- `origin`, with Session UUID, Turn, tool occurrence and optional composed-child index;
- `cwd`, the captured canonical working directory.

Core checks the call envelope, frozen tool catalog and registered input schema before invoking the policy. Invalid or uncheckable calls never start the veto program. This strengthens the earlier envelope-only boundary; executors still own domain and authority validation. Origin is provenance, not a credential, execution lease or permission to replay an effect. Do not interpolate model arguments into a shell command.

Exit zero and write exactly one JSON decision to stdout:

```json
{"decision":"allow"}
```

or:

```json
{"decision":"deny","reason":"This operation is disabled by the operator."}
```

Denial reasons must be nonblank and at most 4,096 UTF-8 bytes. They are shown to the user and model and retained in the Session; do not put secrets or private diagnostics in them. Extra fields, malformed JSON, replies over 65,536 bytes, nonzero exit, timeout and cancellation refuse dispatch. Stderr is drained but not exposed to the model or retained as a Session artifact. This is a non-interactive stdin/stdout protocol, not a terminal approval prompt.

For example, this diagnostic policy refuses the `write` tool and allows other calls:

```python
import json
import sys

request = json.load(sys.stdin)
if request["tool_name"] == "write":
    reply = {"decision": "deny", "reason": "The operator disabled write."}
else:
    reply = {"decision": "allow"}
print(json.dumps(reply))
```

This example is **not a read-only or filesystem security policy**: other tools, shell commands, MCP servers or trusted host code may mutate files. It demonstrates the protocol, not a complete protection strategy.

## Scope, changes and failures

The same policy gates model-issued direct calls, Code Mode itself and its nested calls, and tools in managed coding children. It can also refuse intrinsic routes such as tool discovery or history. A denial records `not_dispatched` for that call; native chat shows **Skipped** with the reason. Compact previews may shorten long reasons; use the displayed details shortcut to inspect the full recorded message. A denial does not claim that earlier calls had no effects or undo anything already performed.

Where enabled, explicit user shell execution, user commands and human input to an attached PTY are separate application actions, not model tool calls governed by this hook. The veto program itself runs with host permissions. Its timeout covers exchange and exit, not a hard cleanup deadline; Ion requests termination and joins the one-shot program scope before returning. Daemonized descendants are not contained.

Program/argv settings are captured when the coding runtime is created. Editing settings or running resource-only `/reload` does not replace the active policy. Restart Ion to apply changed settings; explicit runtime replacements, including model selection, also capture current operator settings. Managed children inherit the parent's captured configuration rather than rereading ambient settings. The program's executable and script contents are not pinned: editing those files can change what the next invocation does.

After a refusal, inspect the reason and repair operator configuration if needed. A new user message uses the active runtime; it does not automatically replay the refused call. A broken policy fails closed rather than silently granting access.

## Embedded hosts

`ion_core::ToolPolicy` and `ToolSet::with_policy` provide the in-process veto boundary. A policy receives immutable call/catalog facts and cancellation; it returns `Allow` or a denial reason, not replacement arguments, results or later execution authority.

The coding recipe exposes `CodingApplication::with_tool_veto` for the program adapter. Supplying `with_command_environment` skips ambient user settings, including veto settings; such a host must install any desired veto explicitly. Keep started policy work owned and joined through cancellation. These interfaces are application controls, not isolation from malicious trusted host code.
