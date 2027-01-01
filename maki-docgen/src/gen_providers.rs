use maki_providers::Effort;
use maki_providers::model::{ModelEntry, ModelTier};
use maki_providers::spec::{AuthDoc, BASES, CatalogDoc, ProviderRegistry, ProviderSpec};
use std::fmt::Write;
use std::iter::repeat;

use crate::lua_util::with_bundled_providers;

const FRONT_MATTER: &str = r#"+++
title = "Providers"
weight = 5
[extra]
group = "Reference"
+++"#;

/// The provider fixture the `maki-lua` test suite loads, quoted verbatim so the
/// worked example cannot drift from an API that still passes its own tests.
const PLUGIN_PROVIDER_EXAMPLE: &str =
    include_str!("../../maki-lua/tests/fixtures/provider_plugin/init.lua");
const PLUGIN_PROVIDER_MANIFEST: &str =
    include_str!("../../maki-lua/tests/fixtures/provider_plugin/plugin.toml");

const UNKNOWN_PRICING: &str = "unknown";
const DEFAULT_LABEL: &str = "default";
const FALLBACK_LABEL: &str = "fallback";
const TIER_PICKER_NOTE: &str = r#"Open the model picker with `/model` and press `!`, `@`, `#`, or `$` on any row to assign it to strong, medium, weak, or compaction. Press the same key again to remove the assignment. Your overrides are saved to `~/.local/state/maki/model-tiers` and apply across sessions."#;

const COMPACTION_ORDER: &str = r#"Compaction uses the first model it finds:

1. Your `/model` compaction pick.
2. A `tier = "compaction"` model of the session's provider.
3. A `tier = "compaction"` model of any other provider, in slug order.
4. The session model, also used when the chosen model is unavailable."#;

const AUTH_RELOADING: &str = r#"## Auth Reloading

Maki reads your saved logins again each time an agent starts (`/new`, retry, session load). After `maki auth login` in another terminal, the next session uses the new login without a restart.

### Multiple API keys

Put several keys in one env var, separated by commas:

```sh
ANTHROPIC_API_KEY=sk-1,sk-2,sk-3 maki
```

On a rate limit or auth error, Maki switches to the next key at once, without spending a retry. A used-up plan quota does not switch keys, even when they belong to different accounts."#;

const BASE_URL_OVERRIDES: &str = r#"## Base URL Overrides

Set the `<SLUG>_BASE_URL` env var to send a provider's requests to a proxy or a compatible endpoint:

```sh
ANTHROPIC_BASE_URL=https://my-proxy.internal maki
```

Anthropic takes only the origin, as above. OpenAI-style APIs need the version path too, such as `OPENAI_BASE_URL=https://my-proxy.internal/v1`.

To keep the setting, use `base_url` in [`providers.toml`](#providers-toml). When several origins are set, the first one wins:

1. An origin the provider's login returns.
2. `<SLUG>_BASE_URL`.
3. `base_url` in `providers.toml`.
4. The provider's own default.

So an OAuth login is not redirected. `OPENAI_BASE_URL` leaves the ChatGPT Coding Plan alone, and `XAI_BASE_URL` leaves the Grok CLI proxy alone.

Some providers do not read this variable. Ollama, llama.cpp and Aperture use `OLLAMA_HOST`, `LLAMA_CPP_HOST` and `APERTURE_HOST`, without `/v1` at the end. Copilot and Opencode always use their own endpoints.

### Self-signed certificates

Maki checks provider certificates against the operating system's trust store, so add your self-signed certificate there. On Linux, you can instead point `SSL_CERT_FILE` at a bundle that holds it and the public CAs. The certificate must name the host in the base URL, and it must be in date.

The same check covers plugin requests, OAuth logins and MCP servers without a `ca_file`."#;

const MODEL_IDENTIFIERS: &str = r#"## Model Identifiers

Models are referenced as `provider/model_id`:

```
anthropic/claude-sonnet-4-6
openai/gpt-4.1
xai/grok-4.6
zai/glm-4.7
```

If the model name is unique across providers, the prefix can be omitted.

### Models newer than your Maki version

The tables above list the models Maki curates. Any other id a provider accepts works too: type it into `/model` or pass it to `--model`. The picker also lists what the provider's own model endpoint reports.

Maki takes the price, limits and capabilities of a model from the first source that states them:

1. The provider's own model endpoint.
2. The table row for that id. Dated snapshots count, so `claude-sonnet-4-5-20250929` uses the `claude-sonnet-4-5` row.
3. [models.dev](https://models.dev/), refreshed daily. `maki models --refresh` forces it.
4. The table row of the closest relative, such as `glm-5` for `glm-5.5`.
5. The provider's defaults, with no cost estimate.

If the context window comes out wrong, [set it yourself](/docs/context/#window-size).

A new model also takes the tier of its closest relative, or **medium** without one, until you assign a tier in the picker."#;

fn providers_toml_section() -> String {
    let efforts: Vec<String> = Effort::ALL.iter().map(|e| format!("`{e}`")).collect();
    let efforts = efforts.join(", ");
    let mut plan_rows = String::new();
    let mut plan_examples = String::new();
    let mut builtins: Vec<_> = maki_config::providers::all_builtins();
    builtins.sort_by_key(|b| b.slug);
    for b in builtins {
        let Some(plans) = b.plans.filter(|p| p.len() > 1) else {
            continue;
        };
        if plan_examples.is_empty() {
            let _ = writeln!(plan_examples, "```toml");
        } else {
            let _ = writeln!(plan_examples);
        }
        // Prefer a non-default plan key in the example when one exists.
        let example_key = plans
            .iter()
            .find(|(_, p)| p.base_url != b.default_base_url || p.default_model != b.default_model)
            .unwrap_or(&plans[0])
            .0;
        let _ = writeln!(plan_examples, "[{}]", b.slug);
        let _ = writeln!(plan_examples, "plan = \"{example_key}\"");
        for (key, plan) in plans {
            let mut detail = plan.display_name.to_string();
            if !plan.base_url.is_empty() {
                detail = format!("{detail} at `{}`", plan.base_url);
            }
            if let Some(model) = plan.default_model {
                detail = format!("{detail}, default `{model}`");
            }
            let _ = writeln!(plan_rows, "| {} | `{key}` | {detail} |", b.display_name);
        }
    }
    if !plan_examples.is_empty() {
        let _ = writeln!(plan_examples, "```");
    }

    let plans_body = if plan_rows.is_empty() {
        "No built-in currently ships more than one plan.".to_string()
    } else {
        format!(
            "Some built-ins ship multiple plans (different base URLs or default models). \
`maki auth login <provider>` asks which plan to use when more than one exists. \
You can also set it in TOML:\n\n\
{plan_examples}\n\
Current plans:\n\n\
| Provider | Plan | What it does |\n\
|----------|------|--------------|\n\
{plan_rows}\n\
Env `<SLUG>_BASE_URL` still wins over both the plan and a `base_url` in this file."
        )
    };

    format!(
        r#"## providers.toml

`providers.toml` lives in the config directory (`~/.config/maki/providers.toml` on Linux/macOS, `%APPDATA%\maki\providers.toml` on Windows). Use it to:

1. Tweak a built-in (pick a plan, change its base URL, set `enable_free_models` for Opencode).
2. Declare a custom provider that speaks OpenAI, Anthropic, or Google wire format.

```toml
# Point a built-in at a proxy. Env vars still win over this file.
[anthropic]
base_url = "https://my-proxy.internal"

# Full custom provider. Slug becomes the `provider/` prefix in model specs.
[my-proxy]
display_name = "My Proxy"
protocol = "openai"            # openai | openai-responses | anthropic | google
base_url = "https://llm.example.com/v1"
api_key_env = "MY_PROXY_API_KEY"
default_model = "my-proxy/fast-v1"
discover_models = true         # also list models via the provider's /models endpoint

[[my-proxy.models]]
id = "fast-v1"
tier = "weak"
context_window = 128000
max_output_tokens = 16384
pricing_input = 0.5
pricing_output = 1.5

[[my-proxy.models]]
id = "smart-v1"
tier = "strong"
context_window = 200000
max_output_tokens = 32000
supports_thinking = true
supports_vision = false
```

`maki auth login` can write a starter entry for you: choose the custom option.

A custom slug must not reuse the name of a built-in provider. Maki does not start when the file has an unknown key, so a typo like `api_key_evn` shows up right away.

### Built-in providers in this file

A built-in provider keeps its own protocol, key variable and models. Under its slug, Maki ignores `protocol`, `api_key_env`, `discover_models` and most model fields, and a startup warning names what it dropped. These model settings still work:

- `context_window` on a model row, except for `ollama` and `llama-cpp`, which use the window their server reports. Aperture takes it from its [overrides](#aperture-overrides).
- For `ollama` and `llama-cpp`, the [thinking fields](#thinking-on-custom-models) on a model row, and `protocol` set to `openai` or `openai-responses`.

Use a custom slug if you need the rest.

### Provider fields

| Field | Type | Notes |
|-------|------|-------|
| `display_name` | string | Shown in pickers, auth status and /usage section headings |
| `protocol` | string | `openai`, `openai-responses`, `anthropic`, or `google`. Required for custom slugs |
| `base_url` | string | API address. Include the version path, such as `/v1`, except for `anthropic`, `ollama`, `llama-cpp` and `aperture` |
| `plan` | string | Built-in plan key, see [Plans](#plans). Sets base URL and default model |
| `api_key_env` | string | Env var that holds the key. Defaults to `<SLUG>_API_KEY` |
| `api_key` | string | Inline key (prefer the env var or `maki auth login`) |
| `headers` | table | Extra HTTP headers for every request. `${{VAR}}` reads the environment, and an unset or empty variable fails the provider. A header Maki also sends is replaced, auth included. Only `anthropic-beta` values are added to the ones Maki sends |
| `default_model` | string | Used after login when no model is saved yet. A custom provider also starts on it when no built-in or plugin provider is available. Without it, startup picks a declared `strong` or `medium` model |
| `top_p` | f64 | Nucleus sampling, in `(0, 1]`. Dropped where the API rejects it: for Claude and GPT models while thinking is on, and always for Claude Opus 4.7, Claude 5 and later. Copilot and the OpenAI responses API never get it |
| `discover_models` | bool | Also list models from the provider's model endpoint (default false) |
| `enable_free_models` | bool | Opencode only. Show free catalog models (default false) |
| `subsidised_by` | string | Name of the flat subscription that prepays this provider, e.g. `"Max"`. Models bill $0 and show the list price beside it. With `protocol = "anthropic"`, Maki looks up the list price for models without one |
| `supports_deferred_tools` | bool | The endpoint can load a deferred MCP tool without a cache rebuild, see [MCP](../mcp/#loads-and-the-prompt-cache). On for Anthropic direct and Bedrock, off for custom providers and any other `base_url` |
| `context_window` | u32 | Ceiling in tokens for this provider's models without a row. Replaces the global `context_window`. See [window size](/docs/context/#window-size) |
| `models` | array | Models of a custom provider, see [Model fields](#model-fields) |
| `overrides` | table | Aperture only, see [Aperture overrides](#aperture-overrides) |

### Model fields

| Field | Type | Default | Notes |
|-------|------|---------|-------|
| `id` | string | required | Model id. Spec becomes `{{slug}}/{{id}}` |
| `tier` | string | `medium` | `weak`, `medium`, `strong`, or `compaction`. With `discover_models = true`, a declared tier counts only for models the server lists |
| `context_window` | u32 | discovered | The model's window in tokens, above or below the discovered one. Ollama and llama.cpp ignore it |
| `max_output_tokens` | u32 | discovered | Max completion tokens |
| `supports_tool_examples` | bool | protocol default | Send usage examples with the tool definitions |
| `supports_thinking` | bool | protocol default | Set to `true` to send the thinking level. See [Thinking on custom models](#thinking-on-custom-models) |
| `requires_thinking` | bool | false | For models that reject requests with [thinking off](#when-thinking-is-off) |
| `thinking_fields` | table | unset | What to send for each thinking mode, when [`reasoning_effort` does not fit](#servers-that-expect-something-else) |
| `supports_vision` | bool | discovered | When false, image input and `view_image` are off |
| `pricing_input` / `pricing_output` | f64 | discovered | USD per 1M tokens |
| `pricing_cache_write` / `pricing_cache_read` | f64 | discovered | USD per 1M tokens. Once you set any price, the ones you leave out count as 0 |
| `pricing_fast_input` / `pricing_fast_output` | f64 | unset | Fast-mode pricing when the provider supports it |
| `like` | string | unset | `<slug>/<model>` to borrow capabilities from. See [Borrowing with like](#borrowing-with-like) |

#### Thinking on custom models

For a model with `protocol = "openai"`, set `supports_thinking = true`:

```toml
[[my-proxy.models]]
id = "smart-v1"
supports_thinking = true
```

Maki then sends the thinking level as `reasoning_effort`, with the value `low`, `medium` or `high`. Other levels go out as the nearest of these. `adaptive` sends nothing, so the server uses its own default.

Without this key you can still pick a level in `/thinking`, but Maki does not send it. With `protocol = "openai-responses"`, a custom provider never sends the level.

#### Servers that expect something else

If the server uses another field or other values, write out each mode in `thinking_fields`. Maki merges the entry for the current mode into the request body:

```toml
[[my-ollama.models]]
id = "qwen3.8-coder-27b-mlx:latest"

[my-ollama.models.thinking_fields]
off = {{ reasoning_effort = "none" }}
adaptive = {{ reasoning_effort = "medium" }}
low = {{ reasoning_effort = "low" }}
medium = {{ reasoning_effort = "medium" }}
high = {{ reasoning_effort = "xhigh" }}
```

The keys are `off`, `adaptive` and the levels {efforts}. A level you leave out uses the closest one below it, or else your lowest. If you leave out `off` or `adaptive`, that mode sends nothing.

Only `protocol = "openai"` reads `thinking_fields`. The other protocols ignore it with a warning in the log.

#### When thinking is off

Maki sends `"thinking": {{"type": "disabled"}}`, because GLM and Kimi gateways keep reasoning without it. `thinking_fields` replaces this block, so add an `off` key if your server needs one.

Some models reject requests with thinking off. Set `requires_thinking = true` for those. It includes `supports_thinking`, and `off` goes out as the lowest level, also during compaction.

#### When a gateway rejects a thinking field

Some gateways, such as LiteLLM in front of Azure, reject the `disabled` block or an effort level. Maki retries without it, and if that works, leaves it out for that model until restart. What you set in `thinking_fields` is always sent as is.

### Missing keys and offline providers

`/model` marks a provider it could not list:

| Label | Meaning |
|-------|---------|
| `no key` | A custom provider has no API key |
| `offline` | The model list request failed |
| `fallback` | The request failed, but Maki still has models to list |

Press Enter on a `no key` or `offline` row to log in. For a provider in this file, login first shows its `base_url`, so you can fix a moved endpoint. Leave the key blank to keep the current one.

### Import from Codex

`/login` in the app and `maki auth login` without a provider read `~/.codex/config.toml` (or `$CODEX_HOME/config.toml`). When it has `[model_providers.<id>]` entries under slugs that Maki does not use yet, the picker ends with an import row. Picking it turns each entry into an entry in this file:

| Codex | `providers.toml` |
|-------|------------------|
| `<id>` | slug, so `team_proxy` becomes `team-proxy` |
| `name` | `display_name` |
| `base_url` | `base_url` |
| `env_key` | `api_key_env` |
| no `env_key` | `api_key = ""`, since Codex sends no credentials then |
| `wire_api` | `protocol`: `openai-responses`, or `openai` for the retired `chat` |

Only an entry made of these keys is imported. One with any other key, such as `http_headers`, `query_params`, `auth` or `requires_openai_auth`, is skipped and the key is named, because Maki has no setting that carries it. Every imported entry sets `discover_models = true`. When Codex's `model_provider` names an imported entry, that entry gets Codex's `model` as its `default_model`, and Maki starts with it if no model is saved yet.

A slug that a built-in provider, a plugin, a models.dev provider or an existing entry uses is not offered. For a provider Maki ships, such as `ollama`, `mistral` or `openrouter`, use the built-in one and run `maki auth login <slug>`. Codex's `openai_base_url` becomes `base_url` under `[openai]`, see [Base URL Overrides](#base-url-overrides).

### Borrowing with like

Use `like` when a model is a known one under another name. It takes family, vision and tool example support from that model:

```toml
[[my-proxy.models]]
id = "local-deepseek-flash"
like = "deepseek/deepseek-flash"
supports_vision = false
```

What you set on the model, or what its server reports, still wins. Limits, pricing and thinking are not borrowed, so set those yourself. Maki ignores a `like` that names no model it knows.

It works the same on an [Aperture override](#aperture-overrides) and a plugin's [model row](#model-rows).

### Aperture overrides

Aperture lists each model as `aperture/<upstream>/<model>`. To correct what Maki assumes about one, add an override under the upstream's id:

```toml
[aperture.overrides.llmserver]
base = "llama-cpp"
context_window = 131072
max_output_tokens = 16384

[aperture.overrides.llmserver.models."qwen-3.6"]
context_window = 262144
supports_vision = true
```

The first table applies to every model from that upstream. An entry under `models` wins over it, field by field. Quote model ids that contain a dot, because TOML reads a bare dot as a nested table.

| Field | Effect |
|-------|--------|
| `context_window`, `max_output_tokens` | Replace the limits the gateway reports |
| `supports_thinking`, `supports_vision` | Turn the capability on or off |
| `base` | Send requests in the format of this provider, such as `anthropic`, `google` or `llama-cpp` |
| `like` | Take capabilities from a known model, see [Borrowing with like](#borrowing-with-like) |
| `path_prefix` | Path Maki puts before the API path, see [below](#doubled-paths) |

Prices come only from the gateway.

#### base or like

An upstream that Maki knows by name needs neither, so `aperture/openai/gpt-5.4` already reads like `openai/gpt-5.4`. For other names, use `base` when the upstream speaks that provider's own API, such as `/v1/messages` for Anthropic. This keeps native thinking. Use `like` when it only speaks chat completions:

```toml
[aperture.overrides.bedrock-mantle.models."anthropic.claude-opus-5-5"]
base = "anthropic"

[aperture.overrides.baseten.models."deepseek-ai/DeepSeek-V4.1-Flash"]
like = "deepseek/deepseek-flash"
```

#### Thinking over chat completions

A model without a native route does not think until you set `supports_thinking = true`. Maki then sends the level as `reasoning_effort`, and `adaptive` as `medium`:

```toml
[aperture.overrides.azureai.models."gpt-6.1-sol"]
supports_thinking = true
```

If the gateway refuses the field, Maki [retries without it](#when-a-gateway-rejects-a-thinking-field).

#### Doubled paths

Aperture appends the path Maki sends to the upstream's base url. That path starts with `/v1`, or `/v1beta` for Gemini. If the upstream base url already ends in such a path, set `path_prefix = ""`.

Z.AI has no `/v1` in its paths, so Maki sends no prefix. Point the upstream base url at the full API root, e.g. `https://api.z.ai/api/paas/v4`.

### Plans

{plans_body}"#
    )
}

fn plugin_providers_section() -> String {
    let bases: Vec<String> = BASES.iter().map(|slug| format!("`{slug}`")).collect();

    format!(
        r#"## Plugin Providers

A [Lua plugin](/docs/plugins/) can add a provider. Call `maki.provider.register` at the top level of the plugin file, and its models become `{{slug}}/{{model_id}}` (e.g. `acme/acme-large`) in `/model` and the picker. They get the same retries, pricing and usage accounting as a built-in provider.

```lua
maki.provider.register({{
  slug = "acme",
  display_name = "Acme",
  codec = "openai",
  base_url = "https://api.acme.com/v1",
  api_key_env = "ACME_API_KEY",
  models = {{
    {{ prefixes = {{ "acme-large" }}, tier = "strong", context_window = 200000 }},
  }},
}})
```

The plugin's `plugin.toml` must grant `net`, list the provider's hosts in `net_hosts`, and list the slug under `providers` when models.dev serves that name. `api_key_env` also needs `env`:

```toml
providers = ["acme"]

[permissions]
net = true
env = true
net_hosts = ["api.acme.com"]
```

Maki sends the provider's credentials only to those hosts, plus any origin you set yourself with `<SLUG>_BASE_URL` or `providers.toml`. The `base_url` must be `https`, or `http` on loopback. See [plugin egress](/docs/permissions/#plugin-egress-net-hosts) for the pattern syntax.

The [Lua API](/docs/lua-api/#maki-provider-register) lists every field.

### Granted slugs

models.dev lists many provider names, and you may have saved an API key for one of them. A plugin that registers such a name receives that key, so a third-party package has to list the slug under `providers` at the top level of its `plugin.toml`, and you approve it at install. Otherwise the plugin fails to load.

List every slug the package registers, even one models.dev does not serve today. When models.dev adds the name later, an unlisted slug stops loading.

### codec or base

Set exactly one of the two. `codec` picks the wire format the API speaks:

| `codec` | Wire format |
|---------|-------------|
| `openai` | OpenAI chat completions |
| `openai-responses` | OpenAI responses API |
| `anthropic` | Anthropic messages |
| `google` | Gemini `generateContent` |

`base` borrows a built-in provider's whole adapter, quirks included, such as Ollama's thinking field or Copilot's endpoint routing. A base changes whenever that provider does, so prefer a codec when one fits. Valid values: {}.

Without a `list_models` hook, the provider lists what its codec or base lists, such as `GET /models` for `codec = "openai"`. A `base` also lends its model rows, so a model your `models` table leaves out keeps the base's price, limits and tier.

`family`, `accepts_arbitrary_models`, `max_output_tokens` and `context_window` apply to models without a row, and default to the provider behind the codec or base. `codec = "openai"` defaults to the `gpt` family, so set `family = "generic"` unless the API serves GPT models. Rows that leave out a limit take the provider's.

### Model rows

Rows describe models, and the picker lists them next to what the API reports. To change how that list is fetched, use the `list_models` hook.

A row matches every model id that starts with one of its `prefixes`, and the longest match wins: `acme-large-2504` uses an `acme-large` row over an `acme` row. `prefixes[1]` is the canonical id, shown in the picker and used in `{{slug}}/{{model_id}}`.

| Field | Type | Default | Notes |
|-------|------|---------|-------|
| `prefixes` | list of strings | required | The first is the canonical id |
| `tier` | string | `medium` | `weak`, `medium`, `strong`, or `compaction` |
| `context_window` | number | provider's | Tokens of context |
| `max_output_tokens` | number | provider's | Max completion tokens |
| `supports_thinking` | bool | unset | |
| `requires_thinking` | bool | `false` | For APIs that reject a request with thinking off. Thinking `off` goes out as minimal effort |
| `supports_vision` | bool | unset | When false, image input and `view_image` are off for this model |
| `supports_tool_examples` | bool | unset | |
| `pricing` | table | unset | `input`, `output`, `cache_write`, `cache_read`, in dollars per 1M tokens. Unset reads the rates models.dev lists for this model under the provider's slug, or its `base`. Without them the price is unknown |
| `thinking_fields` | table | unset | What to send for each thinking mode, see below |
| `family` | string | provider's | `generic`, `claude`, `gpt`, `gemini`, `glm` or `synthetic` |
| `like` | string | unset | `<slug>/<model>` to borrow capabilities from. See [Borrowing with like](#borrowing-with-like) |
| `default` | bool | first row of its tier | The tier's default model. At most one per tier |

An unset `supports_*` flag uses the codec or base provider's answer, and `false` turns the feature off for that model.

`thinking_fields` takes the same keys as in [`providers.toml`](#servers-that-expect-something-else), and works with `codec = "openai"`, `base = "llama-cpp"` and `base = "ollama"`. With that codec, `supports_thinking = true` alone does not send the level. Set `thinking_fields`, or `openai.thinking` for the whole provider.

### Hooks

Every hook is optional. Without any, the provider reads its key from `api_key_env`.

| Hook | Runs |
|------|------|
| `auth(ctx, purpose)` | `"resolve"` before the first request, `"refresh"` after a 401 on the newest credentials (then retries), `"reload"` to re-read stored credentials after a login or another maki process changed them |
| `list_models(ctx)` | When the picker or `maki models` lists models |
| `build_body(ctx, body, model, opts)` | On every request, with the final body. Needs the `openai` or `openai-responses` codec |
| `map_error(ctx, status, message)` | On an API error, before it reaches the UI |
| `fetch_usage(ctx)` | When the usage display asks for quota |
| `login(ctx)` | `maki auth login <slug>` |
| `logout(ctx)` | `maki auth logout <slug>` |

Each hook gets a [`ctx`](/docs/lua-api/#maki-provider-register) table first, with the slug, the current origin and headers, and a `ctx.get_json` helper. Build URLs from `ctx.base_url`, so they follow a user who points the slug at a gateway.

To fail, return `nil, err` with an error from `ctx.get_json` or `maki.provider.http_error`. Maki retries as it would for a built-in provider. If an `auth` hook fails with a 400 or 401, Maki asks the user to log in again.

Credentials resolve on the first request, so a provider without them stays in the picker and fails when you send a message.

`maki auth login` lists a provider that defines `login` or `api_key_env`. With `login`, it runs the hook. Otherwise it asks for one of the `plans` if there are any, opens `login_url`, and saves the key you paste.

`map_error` can change the status and message of an API error, for example to turn an opaque vendor error into advice. Retries follow the new status.

### Credentials

`maki.provider.auth` stores credentials for the plugin's own slugs:

```lua
maki.provider.auth.set("acme", {{ access_token = token, expires_at = when }})
local creds = maki.provider.auth.get("acme")
maki.provider.auth.clear("acme")
```

The value is any JSON object, stored in `~/.local/state/maki/auth/plugins/<slug>.json` with mode 0600. An `auth` hook can call `set` to save a refreshed token.

### Slug rules

- Starts with a letter or digit, then only letters, digits, `_` and `-`
- Not a slug Maki ships, built in or as a bundled plugin, even one you turned off. Your plugin would otherwise get the API key saved for that provider
- Listed under `providers` in `plugin.toml` when models.dev serves it, see [Granted slugs](#granted-slugs)
- Not a custom provider from `providers.toml` or a slug another plugin registered

### Migrating from provider scripts

Maki no longer runs executable scripts from the config `providers/` directory. At startup it names every script that no plugin has replaced yet.

`maki migrate providers` prints a prompt that asks a coding agent to port them to Lua plugins. Start Maki on it, or copy it into another agent:

```bash
maki "$(maki migrate providers)"
maki migrate providers | pbcopy
```

Each plugin keeps its script's file name as the slug, so saved models and `maki auth login <slug>` keep working. The agent leaves the scripts and their credential files in place, and tells you which ones you can delete.

If a script was your only way to reach a model, run the prompt with the old binary that `maki update` kept. This needs a backup from before 0.5.8:

```bash
~/.local/state/maki/maki_backup "$(maki migrate providers)"
```

The next `maki update` overwrites the backup, so port your scripts first. Without a backup, paste the prompt into another agent.

#### Porting by hand

Map each subcommand to part of the registration:

| Script subcommand | Lua |
|-------------------|-----|
| `info` | The same fields on the registration table, minus `has_auth`. Defining `login` replaces it |
| `models` | The `models` table. `id = "acme"` becomes `prefixes = {{ "acme" }}` and matches the same ids. Rows no longer bound the list, so if the API has no model list, add `list_models = function() return {{}} end` to list only the rows |
| `resolve`, `refresh`, `reload` | `auth = function(ctx, purpose)`, with `purpose` naming the subcommand |
| `login` | `login = function(ctx)`, using `ctx.print`, `ctx.prompt` and `ctx.open_url` |
| `logout` | `logout = function(ctx)` |

A script whose `base` was `mistral`, `deepseek`, `openrouter`, `requesty`, `synthetic`, `regolo` or `tensorx` uses `codec = "openai"` now, with that provider's origin as `base_url`.

A static `base_url` only works with `codec`. A script that kept its `base` and returned a `base_url` from `resolve` returns it from the `auth` hook now.

A script that kept credentials in its own file can import them on first use, so nobody has to log in again. Call this from a hook, such as `auth`:

```lua
local function credentials()
  local stored = maki.provider.auth.get("acme")
  if stored then
    return stored
  end
  local text = maki.fs.read(maki.fs.normalize("~/.local/state/maki/auth/acme.json"))
  if not text then
    return nil
  end
  local imported = maki.json.decode(text)
  maki.provider.auth.set("acme", imported)
  return imported
end
```

### Worked example

This plugin uses `codec = "openai"` and every hook.

`plugin.toml`:

```toml
{}```

`init.lua`:

```lua
{}```
"#,
        bases.join(", "),
        PLUGIN_PROVIDER_MANIFEST,
        PLUGIN_PROVIDER_EXAMPLE,
    )
}

fn tier_label(tier: ModelTier) -> &'static str {
    match tier {
        ModelTier::Weak => "Weak",
        ModelTier::Medium => "Medium",
        ModelTier::Strong => "Strong",
        ModelTier::Compaction => "Compaction",
    }
}

fn format_pricing(entry: &ModelEntry) -> String {
    entry.pricing.as_ref().map_or_else(
        || UNKNOWN_PRICING.into(),
        |pricing| format!("${:.2} / ${:.2}", pricing.input, pricing.output),
    )
}

fn format_context(entry: &ModelEntry) -> String {
    let Some(context_window) = entry.context_window else {
        return String::new();
    };
    let ctx_k = context_window / 1_000;
    match entry.max_output_tokens {
        Some(out) => format!("{ctx_k}K ctx / {}K out", out / 1_000),
        None => format!("{ctx_k}K ctx"),
    }
}

fn write_model_table(out: &mut String, entries: &[ModelEntry]) {
    let _ = writeln!(
        out,
        "| Tier | Models | Pricing (in/out per 1M tokens) | Context |"
    );
    let _ = writeln!(
        out,
        "|------|--------|-------------------------------|---------|"
    );

    // A row per model, not per tier: prices and context sizes differ inside a
    // tier, so one merged row would quote a single model's numbers for all.
    for tier in [ModelTier::Weak, ModelTier::Medium, ModelTier::Strong] {
        let mut default_labels = [DEFAULT_LABEL].into_iter().chain(repeat(FALLBACK_LABEL));
        for entry in entries.iter().filter(|e| e.tier == tier) {
            let names = entry.prefixes.join(", ");
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} |",
                tier_label(tier),
                match entry.default.then(|| default_labels.next()).flatten() {
                    Some(label) => format!("**{names}** ({label})"),
                    None => names,
                },
                format_pricing(entry),
                format_context(entry),
            );
        }
    }

    let defaults: Vec<String> = entries
        .iter()
        .enumerate()
        .filter(|(index, e)| {
            e.default
                && !entries[..*index]
                    .iter()
                    .any(|earlier| earlier.default && earlier.tier == e.tier)
        })
        .map(|(_, e)| {
            format!(
                "{} ({})",
                e.prefixes.first().map_or("?", String::as_str),
                tier_label(e.tier).to_lowercase(),
            )
        })
        .collect();

    if !defaults.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "Defaults: {}", defaults.join(", "));
    }
}

fn write_section(out: &mut String, spec: &ProviderSpec) {
    let docs = &spec.docs;
    let _ = writeln!(out, "### {}\n", spec.display_name);
    let auth_line = match docs.auth {
        AuthDoc::EnvVar => format!("`{}`", spec.api_key_env),
        AuthDoc::EnvVarWith(note) => format!("`{}` {note}", spec.api_key_env),
        AuthDoc::Custom(line) => line.to_string(),
    };
    let _ = writeln!(out, "- **Env var**: {auth_line}");

    if let [url] = docs.api_urls {
        let _ = writeln!(out, "- **API**: `{url}`");
    } else {
        let _ = writeln!(out, "- **API endpoints**:");
        for url in docs.api_urls {
            let _ = writeln!(out, "  - `{url}`");
        }
    }

    if let Some(features) = docs.features {
        let _ = writeln!(out, "- **Features**: {features}");
    }

    // Rendered from the schedule, so the docs cannot drift from what we bill.
    if let Some(schedule) = spec.pricing_schedule {
        let _ = writeln!(
            out,
            "- **Peak pricing**: {schedule}. The prices below are off-peak, and each turn pays the rate in effect when it runs"
        );
    }

    let _ = writeln!(out);

    match docs.catalog {
        CatalogDoc::Table => write_model_table(out, spec.models()),
        CatalogDoc::Discovered(note) => {
            let _ = writeln!(out, "{note}");
        }
    }

    for note in docs.trailing_notes {
        let _ = writeln!(out, "\n{note}");
    }
}

/// Bundled provider plugins only exist once Lua has loaded them, so the page
/// is rendered while they are loaded.
pub fn generate() -> String {
    with_bundled_providers(render)
}

fn render() -> String {
    let mut out = String::with_capacity(4096);

    let _ = writeln!(out, "{FRONT_MATTER}\n");
    let _ = writeln!(out, "# Providers\n");
    let _ = writeln!(
        out,
        "Maki talks to LLM providers over their HTTP APIs. \
         Models are split into three tiers: **weak** (cheap and fast), \
         **medium** (balanced), and **strong** (highest capability, highest cost). \
         A fourth tier, **compaction**, picks the model that summarizes the conversation when it grows long.\n"
    );
    let _ = writeln!(out, "{TIER_PICKER_NOTE}\n");
    let _ = writeln!(out, "{COMPACTION_ORDER}\n");
    let _ = writeln!(out, "{AUTH_RELOADING}\n");
    let _ = writeln!(out, "{BASE_URL_OVERRIDES}\n");
    let _ = writeln!(out, "## Built-in Providers\n");

    // `all()` puts the compiled providers first, so the bundled ones really are last.
    let specs = ProviderRegistry::all();
    let bundled: Vec<&str> = specs
        .iter()
        .map(|spec| spec.slug)
        .filter(|slug| ProviderRegistry::compiled(slug).is_none())
        .collect();
    if let Some((last, rest)) = bundled.split_last() {
        let rest: Vec<String> = rest.iter().map(|slug| format!("`{slug}`")).collect();
        let names = if rest.is_empty() {
            format!("`{last}`")
        } else {
            format!("{} and `{last}`", rest.join(", "))
        };
        let _ = writeln!(
            out,
            "{names} ship as bundled [plugins](/docs/plugins/) and are listed last. Turn one off with `plugins = {{ {last} = {{ enabled = false }} }}` in [`maki.setup`](/docs/configuration/#plugins).\n"
        );
    }
    for spec in specs {
        write_section(&mut out, spec);
        let _ = writeln!(out);
    }

    let _ = writeln!(out, "{MODEL_IDENTIFIERS}\n");
    let _ = writeln!(out, "{}\n", providers_toml_section());
    let _ = writeln!(out, "{}", plugin_providers_section());

    out
}
