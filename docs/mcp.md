# MCP tools

Use `ion mcp add` for a local stdio server or `ion mcp add-http` for a remote
Streamable HTTP server. `ion mcp list` shows saved configuration; `/mcp` in chat
shows connection status and tool counts.

Enabled servers connect in parallel. A passive Session reopen waits until the
first accepted prompt to start them. To connect one before then, use
`/mcp reconnect SERVER`. Model requests wait for servers configured to expose
direct tools. Deferred
servers don't block ordinary requests: `tool_search` waits for their inventory
when called and loads matching schemas for the next request. Use `/mcp` to check
if a server is still connecting or why it failed. Both exposure modes respect the
[selected tool loadout](tool-control.md#select-the-models-tools).

## Connect to a stateless HTTP server

If a Streamable HTTP server requires MCP `2026-07-28`, add `protocol_version`
to its entry in `$ION_HOME/mcp.json` (default `~/.ion/mcp.json`):

```json
{
  "servers": {
    "docs": {
      "url": "https://docs.example.com/mcp",
      "protocol_version": "2026-07-28"
    }
  }
}
```

This is the only supported pin, and it applies only to HTTP. Ion sends
`server/discover` instead of `initialize`, with no fallback to older versions.
Leave the field out to keep the existing handshake. Ion does not start
stateless change subscriptions or continue calls that return `input_required`.

## Review a working tree with Git MCP

Install a current [Git MCP server](https://github.com/modelcontextprotocol/servers/tree/main/src/git),
then register its executable while in the repository you want it to inspect:

```sh
ion mcp add git "$(command -v mcp-server-git)" -- --repository "$PWD"
ion --no-tools --tools mcp__3_git__git_diff_unstaged run \
  "Review the unstaged changes for changes to retry behavior."
```

This invocation exposes only the unstaged-diff tool to the model. The
`--repository` argument scopes the server; the Ion tool selection is not an OS
sandbox. A server configured for one repository should not be reused for an
unrelated checkout.

To share the review prompt, put it in `prompts/review-config.md` in a
[resource bundle](customization.md#install-a-resource-bundle) and install the
bundle. Invoke `/review-config` in place of the literal prompt. The bundle
supplies the prompt, not the executable server configuration.

## Use Context7 for library documentation

Export `CONTEXT7_API_KEY` in the environment that will launch Ion. Then register
the [Context7 HTTP endpoint](https://context7.com/docs/resources/all-clients):

```sh
ion mcp add-http context7 https://mcp.context7.com/mcp \
  --bearer-token-env CONTEXT7_API_KEY \
  --exposure deferred \
  --description 'Context7 library documentation and code examples'
```

Ion stores the variable name, not its value, and sends the key as a bearer token
to the MCP server. Start a new Ion process after changing the configuration or
the exported key. Check `/mcp`, then try a prompt such as:

> Use Context7 to check how Cargo resolves a workspace lockfile.

Ion makes the server's `resolve-library-id` and `query-docs` tools available
through `tool_search`. If you know the Context7 library ID, include it in your
prompt to skip resolution. For automatic use, add a rule to your Ion home's
`AGENTS.md` telling the model to use `tool_search` for Context7 when checking
library or API documentation. Send focused questions, not source code,
credentials or other private data.

`ion mcp disable context7` stops new clients from connecting without deleting
the configuration. `ion mcp enable context7` restores it. To reconnect a server
already configured in the active process, use `/mcp reconnect context7`.
