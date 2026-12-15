# Built-in model catalog

Ion ships a reviewed subset of chat models. Opening the picker doesn't download a
catalog. A saved route can override model settings. A custom Chat Completions
endpoint can also report additional models and runtime context limits. A catalog
entry doesn't establish that an account has access to the model.

## Updating the snapshot

The [catalog](../crates/ion-coding/src/config/metadata.rs) was checked against
[models.dev v2](https://github.com/anomalyco/models.dev/tree/dev) on 2026-12-15.
The schema is experimental. To review one provider, for example:

```sh
curl -fsSL https://models.dev/experimental/v2.0/providers/anthropic.json |
  jq '.models[] | select(.type == "chat" and .capabilities.tools.supported) |
      [.id, .release_date, .limit.context, .capabilities.reasoning, .cost]'
```

Use the provider's exact ID, including `openai-codex` for the subscription
backend. That provider is opt-in in the [index](https://models.dev/experimental/v2.0/index.json?include=openai-codex).
The older Codex Sol and Terra 5.6 dates come from the matching OpenAI releases.
Leave dates unknown when there's no reliable match. The first entry defines the
provider default, not its position in the picker.

Check reasoning levels and tool support against the actual wire codec before
adding a model. Don't import endpoints, credentials or authentication policy
from a catalog. Context windows are usable budgets, not necessarily the maximum
advertised limits. For example, newer OpenAI routes use a 272k short-context
budget and Codex has separate limits. Prices are estimates at standard rates;
long-context tiers, subscriptions and negotiated discounts can differ.

Run `cargo test --locked -p ion-coding --test config` and
`cargo test --locked -p ion --test cli terminal::model` after an update.
Check ambiguity across providers as well as sorting, default selection and
saved overrides. These checks use fixtures, not live accounts.
