# Ion

Ion is an experimental Rust agent engine and coding application. One agent/Session engine serves headless CLI, terminal chat, stdio RPC and Rust hosts, including non-coding applications. The coding application provides filesystem, search, guarded editing, shell and web tools, with optional MCP and Code Mode. Conversations are saved in SQLite.

**Status:** unreleased v0, installed from source on macOS or Linux. Offline tests exercise terminal chat, the CLI and stdio RPC, and Rust embedding. Native chat on macOS has also passed edit, test, Stop, compaction, and resume checks in disposable workspaces with a local Inkling 2 Mini endpoint. That is not sustained daily-use or live-provider qualification. Ion follows Pi’s interactions where they fit, with compact terminal styling inspired by fx.

## Build or install

Use the toolchain in `rust-toolchain.toml`:

```sh
cargo build --locked -p ion
target/debug/ion --help
```

To install `ion` on your Cargo binary path:

```sh
cargo install --locked --path crates/ion-cli
ion --version
```

The examples below use the installed `ion`. For a build-only checkout, replace it with `target/debug/ion` when running from the repository root. Local macOS builds are not notarized. Keep the checkout revision and [back up your Sessions](docs/sessions.md#copy-backup-and-storage-limits) before upgrading.

## Set up a model

First inspect the local model catalog and credential sources:

```sh
ion models
ion auth
```

Choose a provider ID and model ID from the catalog. `ion models` shows the local key source for each route, including the environment variable name if it takes precedence over a saved key. `custom` marks user-configured endpoints. The list describes local configuration only.

```sh
ion use PROVIDER MODEL
ion login PROVIDER
ion doctor
```

`login` takes an API key at a masked terminal prompt. Skip it if the route already has credentials through its supported environment variable or needs no key. `auth` shows sources without displaying secrets; `doctor` checks configuration offline. These setup commands do not send model requests. For a custom compatible endpoint, see `ion use --help`. Choose a distinct provider ID (such as `local`), then supply your endpoint and wire format. Built-in provider IDs are reserved for catalog routes and their credentials.

For example, `ion use openai gpt-6.2-sol` selects the OpenAI Responses API with `OPENAI_API_KEY` or an API key saved with `ion login openai`. It does not use your ChatGPT plan.

If you already serve Inkling 2 Mini with a local Chat Completions endpoint, register it without a login:

```sh
ion use local inkling-2-mini --wire chat-completions \
  --endpoint http://127.0.0.1:8080/v1/chat/completions \
  --chat-token-field max_tokens --context-window 16384 --max-output-tokens 2048
```

Use the model ID, URL, and token limits of your running server. `ion use` saves the route; it does not start the server. For a gateway that requires extra headers or a different output-limit field, see [custom gateways](docs/customization.md#custom-gateways).

To start with a ChatGPT plan, choose **ChatGPT plan** in the first-run model picker and sign in through the system browser. The account is saved; the selected plan model applies to that Session. In chat, use `/login` → **ChatGPT plan** to sign in and `/model` → **ChatGPT plan** to change models. Signing in does not change your current model. You can also set up an account and start a Session from the command line:

```sh
ion chatgpt login
ion chatgpt accounts
ion chatgpt models PROFILE
ion chat --chatgpt PROFILE/MODEL
```

Copy `PROFILE/MODEL` from the model list. If the account says `plan disabled`, choose **Enable plan** in chat’s `/login` picker or run `ion chatgpt enable-plan PROFILE`. Reopen the Session without a prompt, or use `/resume` in chat, to read it offline. Sending a prompt checks the exact saved account and model. `ion inspect --session ID` also reads history without opening chat. Stop other clients using the account before signing it out via `/logout` or `ion chatgpt logout PROFILE`.

ChatGPT plan access is an OpenAI preview. Ion's integration has been tested with offline fixtures, not a live account.

Set `GEMINI_API_KEY` or run `ion login google` to use Gemini's GenerateContent API. Neon is the default Google model. Run `ion models google` to list the available models or `ion use google gemini-4-neon` to select Neon explicitly. Ion keeps the conversation in its Session and sends the history with each request. Long decode is not supported. For a custom route, `--wire gemini-generate-content` takes an API base URL (such as `https://generativelanguage.googleapis.com/v1beta`), not a model method URL. Custom routes must follow the same signed tool-call contract.

Configuration, saved credentials, resources and Sessions use `~/.ion` by default, or `ION_HOME` when set. Workspace `.ion` files are separate. Ion does not automatically migrate old XDG storage.

## Use

After configuration, submit a request or open terminal chat. Model requests can incur provider charges:

```sh
ion --read-only run 'Summarize this project'
ion                                  # experimental terminal chat
ion --continue                       # reopen latest Session in this directory
ion -r                               # choose a saved Session
```

`ion run 'PROMPT'` runs headlessly; `ion -p 'PROMPT'` is shorthand. Use `ion --json run 'PROMPT'` for JSONL events or `ion rpc` for stdio JSONL control. Headless and RPC clients require a configured model and credentials. CLI options can precede a command but must apply to it; use `ion --help` and `ion COMMAND --help` for exact options. In chat, `/help` lists controls and `/help keys` shows effective bindings.

**Permissions and recovery:**

- Coding commands run with your host permissions. Tool filters and `--read-only` restrict the model's loadout, not the host: explicit user shell and trusted executable commands remain available. They are not a sandbox or a per-call approval system.
- Ctrl-C immediately **requests** cancellation of foreground work, including unanswered questions; it may wait for cleanup to join. While attached to a program, Ctrl-C goes to that program instead. See [terminal controls](docs/terminal.md).
- Cancellation does not undo effects. Reopening does not restart interrupted work, and navigating, cloning or forking a conversation does not roll back files. Inspect unknown outcomes before asking to repeat a mutation.

## Documentation

- [Sessions and alternative conversations](docs/sessions.md): reopen, navigate, clone/fork, attach input, estimate context, compact and retrieve retained evidence.
- [Terminal chat](docs/terminal.md): composer controls, tool-output inspection, external editors and shutdown.
- [Tool selection and operator vetoes](docs/tool-control.md): model loadouts, native path rules, Code Mode recovery and optional refusal programs.
- [MCP tools](docs/mcp.md): connect local or HTTP servers, defer tool declarations and set up Context7.
- [Long-running programs](docs/processes.md): supervised programs, PTY attachment and stop/join controls.
- [Skills, prompts and commands](docs/customization.md): resource discovery, `/reload` and trusted executable commands.
- [Delegating coding work](docs/delegation.md): subagents, task controls and recorded results.
- [Headless JSONL and stdio RPC](docs/rpc.md): typed attachments and provisional streaming contracts.
- [Rust embedding](docs/embedding.md): entry points, input custody, cancellation and Session retirement.

## Develop

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo test --locked --workspace
cargo build --locked -p ion
scripts/smoke.sh
```

The smoke script exercises an offline built headless/reopen path. See `AGENTS.md` for project-specific development guidance and [Rust embedding](docs/embedding.md) for library examples and API documentation.

## Limitations

Durable storage and conservative effect recovery are implemented, but fully automatic service restart/wake, arbitrary dynamic extensions, and broader provider coverage are incomplete. [ACP interoperability](docs/embedding.md#host-and-protocol-boundaries) is planned, not implemented. Code Mode is optional; restart-safe guest reconstruction and full Pi Durable-level nested-call semantics are not yet established. Incompatible Session databases are rejected rather than migrated during unstable development. Rust APIs may change before release.

## License

MIT. See [LICENSE](LICENSE).
