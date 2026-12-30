# Built-in model catalog

The picker initially shows saved routes and ready built-in models. Search or
select a provider to include unconfigured built-ins. Ion doesn't contact cloud
providers to list built-ins. A catalog entry doesn't prove account access.

A context window is a token limit, not an HTTP request size limit. A provider or
proxy can reject a request containing large images even when the token estimate
fits. For an HTTP 413, check the route’s payload limit before changing the
[model configuration](../README.md#models-and-configuration).

For custom Chat Completions and Responses routes, the picker also requests
`GET /models` under the configured API base (`/v1/models` at the server root).
Ion caches model IDs and runtime context limits under `$ION_HOME/model-cache/`.
The picker can show the last successful list after a restart, even if the
endpoint is offline. An empty list clears previous results; a failed refresh
doesn't. Delete this directory to clear the cache. Selecting a discovered
model saves its route separately. The last reported limit (`reported_context_window`)
is a fallback for offline use. Selecting the model again after a refresh updates
that limit. An explicit `context_window` always wins. If an older Ion version
saved a discovered limit as `context_window`, remove that field to resume updates.

If a provider has multiple connections, discovery alone may not identify the
right one for a new model. Use `ion use PROVIDER MODEL --endpoint URL` and
specify `--wire`, `--api-key-env` and `--chat-token-field` as needed.

## Updating the snapshot

Refresh the [offline catalog](../crates/ion-harness/src/config/metadata/catalog.rs)
from [models.dev v2](https://models.dev/experimental/v2.0/api.json),
[OpenAI's Codex catalog](https://github.com/openai/codex/blob/main/codex-rs/models-manager/models.json)
and [OpenRouter's model list](https://openrouter.ai/api/v1/models)
with Python 3, curl and rustfmt:

```sh
python3 scripts/catalog.py
git diff -- crates/ion-harness/src/config/metadata/catalog.rs
```

Use `--check` to detect drift without writing. For a repeatable offline refresh,
pass the same downloaded files with `--models PATH --codex PATH --openrouter PATH`.
Neither the build nor the picker runs the generator.

Edit `SELECTION` in [the generator](../scripts/catalog.py) to change which models
ship. Missing models or invalid metadata stop generation before it writes.
Codex IDs and windows come from visible Codex entries; their release dates
come from matching OpenAI models. The generator caps OpenAI and DeepSeek
windows to preserve Ion's compaction budgets. Provider defaults are explicit
in [metadata.rs](../crates/ion-harness/src/config/metadata.rs), independent of
catalog order. Review effort mappings and direct-provider prices there separately.

OpenRouter estimates use its listed token prices, converted from dollars per
token to dollars per million. Actual routing can change the price. Direct
[DeepSeek](https://api-docs.deepseek.com/quick_start/pricing) estimates use
peak rates; off-peak calls cost half as much.

Check reasoning levels and tool support against the actual wire codec before
adding a model. Don't import endpoints, credentials or authentication policy
from a catalog. Context windows are usable budgets, not necessarily the maximum
advertised limits. For example, newer OpenAI routes use a 272k short-context
budget and Codex has separate limits. Prices are estimates at standard rates;
long-context tiers, subscriptions and negotiated discounts can differ.

Run `cargo test --locked -p ion-harness --test config` and
`cargo test --locked -p ion --test cli -- terminal::model terminal::routes` after an update.
Check ambiguity across providers as well as sorting, default selection and
saved overrides. These checks use fixtures, not live accounts.
