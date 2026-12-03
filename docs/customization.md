# Skills, prompts and commands

Ion supports Markdown skills, reusable prompt templates and explicit executable
commands. You can discover and use them from terminal chat without changing the
agent engine or writing a plugin.

In chat, `/skills`, `/prompts` and `/commands` list the current catalog. Type `/`
to browse command completions; Tab completes a choice without submitting it.
`/reload` refreshes project instructions, skills, prompts, command metadata,
keybindings, themes and footer preferences. It reports loaded counts and the
files and reasons for warnings. Reloading and listing resources do not invoke a model or run a command.

Unrecognized slash-prefixed text, including absolute file paths, is ordinary
model input. Known skills and templates expand into prompts. Built-in controls
and explicit `/command:NAME` invocations keep their command behavior; an invalid
`/command:NAME` reports an error instead of becoming a prompt.

## Custom gateways

Use a distinct provider ID for each gateway whose credentials should be kept
separate. For a gateway that requires a tenant header and the older Chat
Completions output-limit field, set `GATEWAY_KEY` and `GATEWAY_TENANT` in the
environment where Ion runs, then register the route:

```sh
ion use company-gateway team-model --wire chat-completions \
  --endpoint https://gateway.example/v1/chat/completions \
  --api-key-env GATEWAY_KEY --header-env X-Tenant=GATEWAY_TENANT \
  --chat-token-field max_tokens --max-output-tokens 2048
```

Repeat `--header-env` for additional headers. Pass variable names, not secret
values. Ion saves the names on this model's route and reads the values before
sending a request. Missing or invalid values stop the request. Ion manages
`Authorization`, `Host`, and other protocol headers itself. Extra headers require
HTTPS or direct loopback HTTP, and Ion does not follow redirects. For routes
with extra headers, Ion reports the failure type and HTTP status without
displaying the gateway's error text, which could echo those header values.

Use `--chat-token-field max_completion_tokens` for a gateway that expects the
newer field. If omitted, the wire keeps its default. Built-in catalog routes
cannot be overridden with these flags.

## Customize the system prompt

Put `SYSTEM.md` in `~/.ion` (or `$ION_HOME`) to replace the built-in coding preamble. Put `APPEND_SYSTEM.md` there to add guidance. Either file can be used independently. Replacing the preamble keeps the working directory, project instructions, and skill discovery.

Ion uses the first readable instruction file in each directory: `AGENTS.override.md`, `AGENTS.md`, `AGENTS.MD`, `CLAUDE.md`, then `CLAUDE.MD`. An empty override suppresses other candidates in that directory. User instructions from the Ion config directory come first, followed by workspace ancestors from broadest to narrowest. Native file tools report additional instructions for their targets. These files guide the model; they do not grant executable resource access.

For one invocation, pass text or an existing file path:

```sh
ion --system-prompt ./review-system.md \
    --append-system-prompt 'Focus on the behavior that changed.' \
    --append-system-prompt ./review-checklist.md
```

`--system-prompt` overrides `SYSTEM.md`. Explicit additions replace `APPEND_SYSTEM.md` and appear in flag order. Relative file paths are selected from the launch directory (or `--cwd`) and stay anchored when a saved Session is opened. The combined custom prompt is limited to 64 KiB, and selected files must be regular, nonblank UTF-8 files.

Use `/reload` in chat or `reload_resources` over RPC to read file changes. A failed reload keeps the current resource snapshot. These settings affect future requests; they do not rewrite committed history. Prompt options do not grant tools or execution authority.

## Configure the terminal footer

Set `footer` in `~/.ion/settings.json` (or `$ION_HOME/settings.json`) and run `/reload` in chat:

```json
{
  "footer": {
    "primary": ["model", "reasoning", "context"],
    "secondary": ["workspace"]
  }
}
```

Available fields: `model`, `reasoning`, `context`, `workspace`, `session`,
`help`, `input_tokens`, `output_tokens`, `cache_read`, `cache_write`, and
`provider_balance`, and `provider_key_usage`.
List each field at most once. Put the most useful fields first on each
line; later fields drop off when space runs out. The primary line stays below
the secondary line and takes priority when only one row fits. Use an empty
list to hide a line. The footer setting does not hide errors, stop controls,
or other prompts that need your attention.

`↑` and `↓` show recorded Session input and output tokens. `R` and `W` are
cache reads and writes, already included in input. A count followed by `+?`
is a subtotal with some measurements missing; an entirely unreported count
is hidden. These are not billing totals. See `/session` for the breakdown.

Provider usage is separate from Session token counts. On official routes,
`provider_balance` shows the DeepSeek account balance, and `provider_key_usage`
shows how much remains under an OpenRouter key's own cap, or the key's reported
spend if cap information is unavailable. It does not show OpenRouter account
credit or other budget limits.

These fields are off by default. If enabled, Ion reads them with the selected
inference credential about once a minute. On passive reopen, reads wait until
your first prompt is accepted. Unsupported providers, proxy routes, and
unavailable readings omit the field.

## Keep extra skill and prompt paths

Set `skills` and `prompts` in `~/.ion/settings.json` (or `$ION_HOME/settings.json`):

```json
{
  "skills": ["~/team/skills", "personal-review.md"],
  "prompts": ["~/team/prompts"]
}
```

Each list accepts Markdown files and directories. Relative paths start at the
directory containing `settings.json`, not the workspace. Ion expands a leading
`~/`, but not globs or environment variables. If names collide, the first source
wins: CLI paths, default directories, then configured paths in list order.

Run `/reload` to pick up path additions and removals without restarting. The
`--no-skills` and `--no-prompt-templates` flags skip the respective default and
configured sources. Explicit `--skill` and `--prompt-template` paths still work.

## Install a resource bundle

Install a local directory containing Markdown skills (`skills/NAME/SKILL.md`
or `skills/NAME.md`) or prompt templates (`prompts/NAME.md`). For example, after cloning a team's bundle:

```sh
ion install ./review-bundle
ion list
ion resources
ion update ./review-bundle
ion remove ./review-bundle
```

For a public Git repository with the same layout, use an explicit `git:`
source:

```sh
ion install git:https://example.org/team/review-bundle.git
ion update git:https://example.org/team/review-bundle.git
ion remove git:https://example.org/team/review-bundle.git
```

Ion records the initial default branch and exact commit. Updates follow that
branch, even if the server changes its default. If a fetch or validation
fails, the previous snapshot remains selected. Git sources require `git`;
Ion does not use Git credentials or run hooks. For a local Git repository,
`git:/absolute/path/to/repo` imports committed files rather than the working
tree. For private or very large repositories, clone separately and install
the local directory.

`ion list` shows the reusable source key, selected digest, and commit for a
Git source. Use the key to update from another working directory or to remove
an installed bundle without contacting its source.

Ion copies those Markdown files into your Ion home. It does not load package
scripts, MCP or command manifests, auxiliary files, or system prompts. Editing
or pulling changes in the source does not affect Ion until `ion update`
validates and selects a new snapshot. Start a new client or use `/reload` to pick up changes;
already bound clients retain their selected version until reload or close.
If a snapshot is still in use when removed, the next package change after
those clients close can clean it up.
Installed bundles are searched after loose resources and respect
`--no-skills` and `--no-prompt-templates`.

## Use shared project resources

After reviewing a checkout's prompt resources, run `ion --approve-project-resources`
from that checkout (or set `--cwd`). To see what would load without starting a
conversation, run `ion --approve-project-resources resources`. Approval lasts for
this invocation and only applies to the launch checkout. It does not trust MCP
servers or executable commands. `AGENTS.md`, operator resources, and explicit
`--skill`, `--prompt-template` and system-prompt flags do not need this approval.

An approved checkout can set `.ion/SYSTEM.md` and `.ion/APPEND_SYSTEM.md` at its
root. They take precedence over the corresponding Ion home files; explicit flags
still take precedence over both. It can also share skill and prompt paths in its
root `.ion/settings.json`:

```json
{
  "skills": ["../team/skills"],
  "prompts": ["../team/review.md"]
}
```

These paths are relative to `.ion` and must resolve inside the approved checkout.
Only `skills` and `prompts` are read from project settings. Explicit CLI paths
win, then default directories, then project and operator settings paths.
`/reload` refreshes approved resources without granting approval to a different
checkout. The checkout restriction applies to Ion's resource loader and slash
expansion, not to ordinary file or shell tools.

## Add a skill

Create `.agents/skills/review/SKILL.md` in your project:

```markdown
---
name: review
description: Review a change for correctness and missing regression protection.
---
Read the relevant source and tests. Report concrete defects with file locations.
Do not edit files unless asked.
```

In an approved checkout, run `/reload`, then `/skills`. Invoke the skill explicitly with:

```text
/skill:review Check the current diff
```

Descriptions of model-invocable skills are included in the model's instructions;
the model can read a skill when its description applies. An explicit
`/skill:review` invocation includes the skill body and your request in a new
prompt. Set `disable-model-invocation: true` in the frontmatter to omit a skill
from model discovery while keeping explicit invocation available. This does not
restrict the model's filesystem permissions.

Default skill locations are:

- The active Ion home's `skills/` directory (`~/.ion/skills/` by default).
- `~/.agents/skills/`.
- In approved checkouts: project `.agents/skills/` and `.ion/skills/` directories, bounded by the nearest Git root.

To select other files or directories at startup:

```sh
ion --skill ./my-review.md --skill ./team-skills
ion --no-skills --skill ./team-skills
```

`/reload` keeps your startup flags. `/skills` shows the selected files.

## Add a prompt template

Create `.ion/prompts/review-change.md` in your project:

```markdown
---
description: Review a named target
argument-hint: TARGET
---
Review $1 for correctness. Limit the review to ${2:-the current diff}.
```

In an approved checkout, use `/prompts` or type `/review-change` to discover it after `/reload`:

```text
/review-change src/parser.rs "error handling"
```

Templates support positional arguments such as `$1`, all arguments with `$@`,
and defaults such as `${2:-the current diff}`. These are text substitutions, not
shell execution or environment expansion. Quotes at the start of an argument
keep spaces together; apostrophes within words stay literal. Expanded arguments
are not recursively interpreted as another resource command.
Choose a name that does not conflict with a built-in slash command; terminal
chat reports conflicts rather than advertising the template as usable.

Default templates come from the active Ion home's `prompts/` directory and
approved project `.ion/prompts/` directories. Each template filename supplies its command
name. Template directories are shallow: put templates directly in the directory.
Explicit startup selection works independently of skill selection:

```sh
ion --prompt-template ./review-change.md --prompt-template ./team-prompts
ion --no-prompt-templates --prompt-template ./team-prompts
```

## Add an executable command

For a personal command, put this in the active Ion home's `commands.json`
(`~/.ion/commands.json` by default):

```json
{
  "commands": {
    "test": {
      "description": "Run the Rust test suite",
      "program": "cargo",
      "args": ["test"],
      "share_with_model": false
    }
  }
}
```

After `/reload`, list it with `/commands` and run it with:

```text
/command:test --locked
```

Typed arguments are appended as literal arguments. Discovery and reload never
launch the configured program; invocation uses Ion's existing direct-shell path.
With `share_with_model: false`, the command and result stay outside model context.
Set it to `true` only when you want subsequent model requests to see them.

A project can supply `.ion/commands.json`, but it is inactive until you review
and explicitly trust its exact contents from that project directory:

```sh
ion commands list
ion commands trust
```

Then `/reload` in chat. Changing the project manifest invalidates its grant;
review and trust the new contents before reloading. `ion commands untrust`
revokes the grant. Ion revalidates the loaded manifest and project trust before
dispatch, so changed or revoked sources cannot use a stale loaded grant.

Executable commands run with your host permissions, including with a read-only
model loadout. Like explicit human shell input, they are separate from model
tools and operator tool-veto hooks; they are not sandboxed plugins. See
[tool control](tool-control.md#select-the-models-tools) for the authority boundary.

`ION_HOME` changes the active Ion home. See `ion resources --help`,
`ion commands --help` and `ion --help` for the complete CLI options.
