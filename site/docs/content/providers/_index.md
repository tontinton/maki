+++
title = "Providers"
weight = 5
[extra]
group = "Reference"
+++

# Providers

Maki talks to LLM providers over their HTTP APIs. Models are split into three tiers: **weak** (cheap and fast), **medium** (balanced), and **strong** (highest capability, highest cost). A fourth tier, **compaction**, picks the model that summarizes the conversation when it grows long.

Open the model picker with `/model` and press `!`, `@`, `#`, or `$` on any row to assign it to strong, medium, weak, or compaction. Press the same key again to remove the assignment. Your overrides are saved to `~/.local/state/maki/model-tiers` and apply across sessions.

Compaction uses the first model it finds:

1. Your `/model` compaction pick.
2. A `tier = "compaction"` model of the session's provider.
3. A `tier = "compaction"` model of any other provider, in slug order.
4. The session model, also used when the chosen model is unavailable.

## Auth Reloading

Maki reads your saved logins again each time an agent starts (`/new`, retry, session load). After `maki auth login` in another terminal, the next session uses the new login without a restart.

### Multiple API keys

Put several keys in one env var, separated by commas:

```sh
ANTHROPIC_API_KEY=sk-1,sk-2,sk-3 maki
```

On a rate limit or auth error, Maki switches to the next key at once, without spending a retry. A used-up plan quota does not switch keys, even when they belong to different accounts.

## Base URL Overrides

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

The same check covers plugin requests, OAuth logins and MCP servers without a `ca_file`.

## Built-in Providers

`deepseek`, `mistral`, `openrouter`, `regolo`, `requesty`, `synthetic` and `tensorx` ship as bundled [plugins](/docs/plugins/) and are listed last. Turn one off with `plugins = { tensorx = { enabled = false } }` in [`maki.setup`](/docs/configuration/#plugins).

### Anthropic

- **Env var**: `ANTHROPIC_API_KEY`
- **API**: `https://api.anthropic.com/v1/messages`
- **Features**: Prompt caching, thinking mode (adaptive/budgeted), advanced tool use

| Tier | Models | Pricing (in/out per 1M tokens) | Context |
|------|--------|-------------------------------|---------|
| Weak | **claude-haiku-4-5** (default) | $1.00 / $5.00 | 200K ctx / 64K out |
| Medium | claude-sonnet-4-5 | $3.00 / $15.00 | 200K ctx / 64K out |
| Medium | claude-sonnet-4-6 | $3.00 / $15.00 | 200K ctx / 64K out |
| Medium | **claude-sonnet-5** (default) | $2.00 / $10.00 | 200K ctx / 128K out |
| Medium | claude-sonnet-4 | $3.00 / $15.00 | 200K ctx / 64K out |
| Strong | claude-opus-4-5 | $5.00 / $25.00 | 200K ctx / 64K out |
| Strong | claude-opus-4-6 | $5.00 / $25.00 | 200K ctx / 128K out |
| Strong | claude-opus-4-7 | $5.00 / $25.00 | 200K ctx / 128K out |
| Strong | claude-opus-4-8 | $5.00 / $25.00 | 200K ctx / 128K out |
| Strong | **claude-opus-5** (default) | $5.00 / $25.00 | 200K ctx / 128K out |
| Strong | claude-fable-5 | $10.00 / $50.00 | 200K ctx / 128K out |
| Strong | claude-opus-4-0, claude-opus-4-1, claude-opus-4-20250514 | $15.00 / $75.00 | 200K ctx / 32K out |

Defaults: claude-haiku-4-5 (weak), claude-sonnet-5 (medium), claude-opus-5 (strong)

Add `-1m` to any Claude model, like `claude-sonnet-4-6-1m`, to use the 1M token context window.

#### Amazon Bedrock

Set `CLAUDE_CODE_USE_BEDROCK=1` to send all Anthropic requests through AWS Bedrock. The env vars match Claude Code, so an existing Bedrock setup works as is.

The region comes from `AWS_REGION`, then `AWS_DEFAULT_REGION`, then your AWS profile, and falls back to `us-east-1`. Auth uses the first of these that is set:

| Method | Env vars |
|--------|----------|
| Bearer token | `AWS_BEARER_TOKEN_BEDROCK` |
| Gateway proxy | `CLAUDE_CODE_SKIP_BEDROCK_AUTH=1` + `ANTHROPIC_BEDROCK_BASE_URL` (skips signing, useful behind a proxy that handles auth) |
| AWS credentials | The AWS SDK's default chain: `AWS_ACCESS_KEY_ID` + `AWS_SECRET_ACCESS_KEY`, `AWS_PROFILE` (static keys, SSO, `credential_process`, assumed roles, `aws login`), web identity, container and instance credentials |

Temporary AWS credentials refresh on their own. After `aws sso login`, the next request picks up the new session.

You can override the model with `ANTHROPIC_MODEL` and the endpoint with `ANTHROPIC_BEDROCK_BASE_URL`.

### OpenAI

- **Env var**: `OPENAI_API_KEY` (also supports OAuth via `maki auth login openai`)
- **API**: `https://api.openai.com/v1`

| Tier | Models | Pricing (in/out per 1M tokens) | Context |
|------|--------|-------------------------------|---------|
| Weak | **gpt-5.6-luna** (default) | $1.00 / $6.00 | 372K ctx / 128K out |
| Weak | gpt-6-luna | $0.10 / $0.50 | 1050K ctx / 128K out |
| Weak | gpt-5.4-nano | $0.20 / $1.25 | 400K ctx / 128K out |
| Weak | gpt-5.4-mini | $0.75 / $4.50 | 400K ctx / 128K out |
| Weak | gpt-4.1-nano | $0.10 / $0.40 | 1047K ctx / 32K out |
| Medium | **gpt-5.6-terra** (default) | $2.50 / $15.00 | 372K ctx / 128K out |
| Medium | gpt-6-sol | $2.00 / $10.00 | 1050K ctx / 128K out |
| Medium | gpt-6.1-sol | $2.00 / $10.00 | 1050K ctx / 128K out |
| Medium | gpt-6.1-terra | $1.00 / $5.00 | 1050K ctx / 128K out |
| Medium | gpt-6.2-sol | $2.00 / $10.00 | 1050K ctx / 128K out |
| Medium | gpt-4.1-mini | $0.40 / $1.60 | 1047K ctx / 32K out |
| Medium | gpt-4.1 | $2.00 / $8.00 | 1047K ctx / 32K out |
| Medium | o4-mini | $1.10 / $4.40 | 200K ctx / 100K out |
| Medium | gpt-5.1-codex-mini | $0.25 / $2.00 | 400K ctx / 128K out |
| Strong | **gpt-5.6-sol** (default) | $5.00 / $30.00 | 372K ctx / 128K out |
| Strong | gpt-6-astra | $10.00 / $50.00 | 1050K ctx / 128K out |
| Strong | gpt-6.2-astra | $8.00 / $40.00 | 1050K ctx / 128K out |
| Strong | gpt-5.5 | $5.00 / $30.00 | 1050K ctx / 128K out |
| Strong | gpt-5.4 | $2.50 / $15.00 | 1050K ctx / 128K out |
| Strong | o3 | $2.00 / $8.00 | 200K ctx / 100K out |
| Strong | gpt-5.3-codex | $1.75 / $14.00 | 400K ctx / 128K out |
| Strong | gpt-5.2-codex | $1.75 / $14.00 | 400K ctx / 128K out |
| Strong | gpt-5.1-codex-max | $1.25 / $10.00 | 400K ctx / 128K out |
| Strong | gpt-5.1-codex | $1.25 / $10.00 | 400K ctx / 128K out |

Defaults: gpt-5.6-luna (weak), gpt-5.6-terra (medium), gpt-5.6-sol (strong)

`maki auth login openai` offers browser login (PKCE, callback on `localhost:1455`) and device code login. Use device code over SSH or in a container. Tokens refresh automatically.

With a ChatGPT login, the model list, context windows and reasoning levels come from your plan. If that request fails, the picker shows the table above.

### Google

- **Env var**: `GEMINI_API_KEY`
- **API**: `https://generativelanguage.googleapis.com/v1beta`
- **Features**: Native Gemini API with thinking support

| Tier | Models | Pricing (in/out per 1M tokens) | Context |
|------|--------|-------------------------------|---------|
| Weak | **gemini-2.0-flash-lite** (default) | $0.07 / $0.30 | 1048K ctx / 65K out |
| Medium | **gemini-2.5-flash** (default) | $0.15 / $0.60 | 1048K ctx / 65K out |
| Strong | **gemini-2.5-pro** (default) | $1.25 / $5.00 | 1048K ctx / 65K out |

Defaults: gemini-2.5-pro (strong), gemini-2.5-flash (medium), gemini-2.0-flash-lite (weak)

### Copilot

- **Env var**: `GH_COPILOT_TOKEN` (or run `maki auth login copilot` to import a token from gh CLI, the Copilot client, or the system keyring)
- **API**: `https://api.githubcopilot.com (or GraphQL-discovered Copilot API endpoint)`
- **Features**: Native Copilot Chat HTTP API with model endpoint discovery

| Tier | Models | Pricing (in/out per 1M tokens) | Context |
|------|--------|-------------------------------|---------|
| Weak | gpt-5.4-nano | $0.20 / $1.25 | 400K ctx / 128K out |
| Weak | **gpt-5.6-luna** (default) | $0.20 / $1.20 | 328K ctx / 128K out |
| Weak | gpt-6-luna | $0.10 / $0.50 | 400K ctx / 128K out |
| Weak | claude-haiku-4.5 | $1.00 / $5.00 | 200K ctx / 64K out |
| Weak | claude-haiku-5.5 | $0.10 / $0.50 | 228K ctx / 128K out |
| Weak | mai-code-1.1-flash | $0.20 / $1.20 | 256K ctx / 128K out |
| Weak | mai-code-2-flash | $0.10 / $0.50 | 1050K ctx / 128K out |
| Medium | **gpt-6.1-terra** (default) | $1.00 / $5.00 | 400K ctx / 128K out |
| Medium | gemini-3.8-flash | $0.75 / $3.75 | 265K ctx / 65K out |
| Medium | gemini-4-neon | $3.00 / $15.00 | 265K ctx / 65K out |
| Medium | claude-sonnet-4.6 | $3.00 / $15.00 | 200K ctx / 64K out |
| Medium | claude-sonnet-5 | $2.00 / $10.00 | 264K ctx / 64K out |
| Medium | **claude-sonnet-5.5** (fallback) | $2.00 / $10.00 | 328K ctx / 128K out |
| Medium | grok-4.5 | $2.00 / $6.00 | 200K ctx / 100K out |
| Medium | grok-4.6 | $2.00 / $6.00 | 200K ctx / 100K out |
| Strong | gpt-5.3-codex | $1.75 / $14.00 | 400K ctx / 128K out |
| Strong | gpt-5.6-sol | $4.00 / $20.00 | 400K ctx / 128K out |
| Strong | gpt-6-sol | $2.00 / $10.00 | 400K ctx / 128K out |
| Strong | gpt-6.2-sol, gpt-6.1-sol | $2.00 / $10.00 | 400K ctx / 128K out |
| Strong | gpt-6.3-astra, gpt-6.2-astra | $8.00 / $40.00 | 400K ctx / 128K out |
| Strong | gpt-6-astra | $10.00 / $50.00 | 400K ctx / 128K out |
| Strong | kimi-k3 | $3.00 / $15.00 | 1048K ctx / 131K out |
| Strong | mai-code-2 | $1.00 / $5.00 | 1050K ctx / 128K out |
| Strong | **claude-opus-5.6, claude-opus-5.5** (default) | $4.00 / $20.00 | 328K ctx / 128K out |
| Strong | **claude-opus-5, claude-opus-4.8** (fallback) | $5.00 / $25.00 | 264K ctx / 64K out |
| Strong | claude-opus-4.8-fast, claude-fable-5 | $10.00 / $50.00 | 264K ctx / 64K out |

Defaults: gpt-5.6-luna (weak), gpt-6.1-terra (medium), claude-opus-5.6 (strong)

### Ollama

- **Env var**: `OLLAMA_HOST` for local/remote (e.g. `http://localhost:11434`), `OLLAMA_API_KEY` for auth
- **API**: `http://localhost:11434/v1`
- **Features**: Local or remote inference via OLLAMA_HOST, cloud fallback via OLLAMA_API_KEY

This provider talks the OpenAI-compatible `/v1` API, so it also works with llama.cpp's server, LocalAI, or anything else that speaks the same protocol. Just point `OLLAMA_HOST` to the right address (e.g. `http://localhost:8080` for llama.cpp).

#### Context window

Ollama picks the context window when it loads a model, and it is often smaller than the model supports. Maki reads it before every request and compacts to fit.

For more room, set `OLLAMA_CONTEXT_LENGTH` or a Modelfile `num_ctx` on the server. Maki does not change the window itself, because a larger one reloads the model and can run out of VRAM.

#### Thinking

Maki asks Ollama whether a model thinks and which levels it takes. In `/thinking`, a level the model does not take is dimmed and names the one it sends instead. A model that can only turn thinking on or off shows `medium`. `adaptive` also sends `medium`, or the closest level the model takes.

To send something else, add `[[ollama.models]]` rows with [`thinking_fields`](#servers-that-expect-something-else). An `off` or `adaptive` you leave out keeps the default.

### LlamaCpp

- **Env var**: `LLAMA_CPP_API_KEY`
- **API**: `http://localhost:8080/v1`
- **Features**: Local or remote inference via LLAMA_CPP_HOST, set optional key via LLAMA_CPP_API_KEY

Connects to any OpenAI-compatible `/v1` endpoint. Set `LLAMA_CPP_HOST` to your server address (e.g. `http://localhost:8080`). There is no default.

### Z.AI

- **Env var**: `ZHIPU_API_KEY` (shared across both endpoints)
- **API endpoints**:
  - `https://api.z.ai/api/paas/v4`
  - `https://api.z.ai/api/coding/paas/v4`

| Tier | Models | Pricing (in/out per 1M tokens) | Context |
|------|--------|-------------------------------|---------|
| Weak | **glm-4.7-flash** (default) | $0.00 / $0.00 | 200K ctx / 131K out |
| Weak | glm-4.5-flash | $0.00 / $0.00 | 131K ctx / 98K out |
| Weak | glm-4.5-air | $0.20 / $1.10 | 131K ctx / 98K out |
| Medium | **glm-5.3-flash** (default) | $0.15 / $0.50 | 1000K ctx / 131K out |
| Medium | glm-4.7, glm-4.6 | $0.60 / $2.20 | 200K ctx / 131K out |
| Medium | glm-4.5 | $0.60 / $2.20 | 131K ctx / 98K out |
| Strong | glm-5-code | $1.20 / $5.00 | 200K ctx / 131K out |
| Strong | glm-5.4 | unknown | 1000K ctx / 131K out |
| Strong | **glm-5.3** (default) | $1.40 / $4.40 | 1000K ctx / 131K out |
| Strong | glm-5.2 | $1.40 / $4.40 | 1000K ctx / 131K out |
| Strong | glm-5.1 | $1.40 / $4.40 | 200K ctx / 131K out |
| Strong | glm-5 | $1.00 / $3.20 | 200K ctx / 131K out |

Defaults: glm-5.3 (strong), glm-5.3-flash (medium), glm-4.7-flash (weak)

The model list comes from the plan you log in with, so new models show up without a Maki update. See [Models newer than your Maki version](#models-newer-than-your-maki-version) for where their limits and prices come from.

### Opencode Zen

- **Env var**: `OPENCODE_API_KEY`
- **API**: `https://opencode.ai/zen/v1`
- **Features**: Dynamically discovered models via [models.dev](https://models.dev/) + all the models provided by Opencode Zen API

No hardcoded model catalog. Use any model ID supported by this provider.

With an API key, models you connected in the OpenCode Console show up as `opencode/console-<connection>/<model>`.

Free models are hidden by default. They need no API key. To list them, add this to [`providers.toml`](#providers-toml):

```toml
[opencode]
enable_free_models = true
```

### xAI

- **Env var**: `XAI_API_KEY` (also supports OAuth via `maki auth login xai`)
- **API endpoints**:
  - `https://api.x.ai/v1`
  - `https://cli-chat-proxy.grok.com/v1`
- **Features**: OAuth login, account-specific model catalog, Grok reasoning (low/medium/high/xhigh)

| Tier | Models | Pricing (in/out per 1M tokens) | Context |
|------|--------|-------------------------------|---------|
| Medium | **grok-4.3** (default) | $1.25 / $2.50 | 1000K ctx / 131K out |
| Strong | **grok-4.6** (default) | $2.00 / $6.00 | 500K ctx / 131K out |
| Strong | grok-4.5 | $2.00 / $6.00 | 500K ctx / 131K out |

Defaults: grok-4.6 (strong), grok-4.3 (medium)

`maki auth login xai` offers browser login (PKCE) and device code login. Use device code over SSH or in a container. Tokens refresh automatically. After login, the model list comes from your account.

If `~/.grok/auth.json` already exists, login offers to reuse it.

### Aperture

- **Env var**: `APERTURE_HOST` (e.g. `https://your-host.tailnet.ts.net`)
- **API**: `Aperture gateway (set APERTURE_HOST)`
- **Features**: Tailscale Aperture LLM gateway, no API key needed

The model list comes from your gateway, and Tailscale handles auth. To correct the limits or the protocol of a model, see [Aperture overrides](#aperture-overrides).

### Opencode Go

- **Env var**: `OPENCODE_API_KEY`
- **API**: `https://opencode.ai/zen/go/v1`
- **Features**: Models discovered from the Opencode Go API, with metadata from [models.dev](https://models.dev/)

No hardcoded model catalog. Use any model ID supported by this provider. An API key is required.

Free models are hidden by default. To list them, set `enable_free_models = true` under `[opencode]`, the same key as for [Opencode Zen](#opencode-zen). It has no effect under `[opencode-go]`.

### DeepSeek

- **Env var**: `DEEPSEEK_API_KEY`
- **API**: `https://api.deepseek.com`
- **Features**: Thinking on or off, open-weight models
- **Peak pricing**: 2x during 01:00-04:00, 06:00-10:00 UTC, Mon-Fri. The prices below are off-peak, and each turn pays the rate in effect when it runs

| Tier | Models | Pricing (in/out per 1M tokens) | Context |
|------|--------|-------------------------------|---------|
| Medium | **deepseek-flash, deepseek-v4-flash** (default) | $0.15 / $0.60 | 1000K ctx / 384K out |
| Strong | **deepseek-v4-pro** (default) | $0.66 / $1.98 | 1000K ctx / 384K out |

Defaults: deepseek-flash (medium), deepseek-v4-pro (strong)

### Mistral

- **Env var**: `MISTRAL_API_KEY`
- **API**: `https://api.mistral.ai/v1`
- **Features**: `/usage` shows the plan, the monthly API allowance, and per-key spending limits. Budget and limits show only when the key has the `see_org_inference_usage` permission

| Tier | Models | Pricing (in/out per 1M tokens) | Context |
|------|--------|-------------------------------|---------|
| Weak | **zai-glm-5-3-flash** (default) | $0.15 / $0.50 | 1000K ctx / 131K out |
| Weak | ministral-14b-latest, ministral-14b-2512 | $0.20 / $0.20 | 262K ctx |
| Medium | **mistral-5-nano, mistral-5-0-nano** (default) | $0.10 / $0.30 | 1000K ctx / 262K out |
| Medium | mistral-small-latest, mistral-small-2603 | $0.15 / $0.60 | 262K ctx |
| Medium | deepseek-v4-1-flash-1017 | $0.30 / $1.20 | 1000K ctx / 131K out |
| Strong | **mistral-5-flash, mistral-5-0-flash** (default) | $0.21 / $0.60 | 1000K ctx / 262K out |
| Strong | mistral-large-4, mistral-large-4-0, mistral-large-latest | $0.70 / $2.10 | 1000K ctx |
| Strong | mistral-medium-latest, mistral-medium-3.5, mistral-medium-3-5, mistral-medium-2604, mistral-medium, mistral-medium-3, magistral-medium-latest | $1.50 / $7.50 | 262K ctx |
| Strong | zai-glm-5-4 | unknown | 1000K ctx / 131K out |
| Strong | zai-glm-latest, zai-glm-5-3, zai-glm-5, glm-5-latest, glm-5-latest-short | $1.40 / $4.40 | 1000K ctx / 131K out |

Defaults: mistral-5-flash (strong), mistral-5-nano (medium), zai-glm-5-3-flash (weak)

### OpenRouter

- **Env var**: `OPENROUTER_API_KEY`
- **API**: `https://openrouter.ai/api/v1`
- **Features**: 300+ models behind one key, prompt caching, provider routing. `/usage` shows your balance, spend and limits

Use any model id from [openrouter.ai/models](https://openrouter.ai/models), e.g. `openrouter/anthropic/claude-sonnet-4`.

### Regolo

- **Env var**: `REGOLO_API_KEY`
- **API**: `https://api.regolo.ai/v1`
- **Features**: EU-hosted open-weight models, live catalog and prices

| Tier | Models | Pricing (in/out per 1M tokens) | Context |
|------|--------|-------------------------------|---------|
| Weak | **qwen3.5-9b** (default) | $0.07 / $0.35 | 80K ctx / 80K out |
| Medium | **qwen3-coder-next** (default) | $0.50 / $2.00 | 120K ctx / 120K out |
| Strong | **qwen3.5-122b** (default) | $1.00 / $4.20 | 120K ctx / 120K out |

Defaults: qwen3.5-122b (strong), qwen3-coder-next (medium), qwen3.5-9b (weak)

### Requesty

- **Env var**: `REQUESTY_API_KEY`
- **API**: `https://router.requesty.ai/v1`
- **Features**: 700+ models behind one key, managed routing policies, EU region

Models are listed live from the API. Managed policies come first, with short ids such as `requesty/claude-sonnet-4-5`, and their `@eu` variants use only EU providers. The full `<vendor>/<model>` catalog follows, e.g. `requesty/openai/gpt-4o-mini`. Get a key at [app.requesty.ai/api-keys](https://app.requesty.ai/api-keys). Set `REQUESTY_BASE_URL=https://router.eu.requesty.ai/v1` to keep all traffic in the EU.

### Synthetic

- **Env var**: `SYNTHETIC_API_KEY`
- **API**: `https://api.synthetic.new/openai/v1`
- **Features**: Reasoning effort (minimal, low, medium, high, xhigh, max), open-weight models, live prices and limits

| Tier | Models | Pricing (in/out per 1M tokens) | Context |
|------|--------|-------------------------------|---------|
| Weak | **syn:small:text** (default) | unknown | 128K ctx / 32K out |
| Medium | **syn:large:text** (default) | unknown | 128K ctx / 32K out |
| Strong | **syn:large:vision** (default) | unknown | 128K ctx / 32K out |

Defaults: syn:large:vision (strong), syn:large:text (medium), syn:small:text (weak)

### TensorX

- **Env var**: `TENSORX_API_KEY`
- **API**: `https://api.tensorx.ai/v1`
- **Features**: Open-weight models, zero data retention, prompt caching

No hardcoded model catalog. Use any model ID supported by this provider.

## Model Identifiers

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

A new model also takes the tier of its closest relative, or **medium** without one, until you assign a tier in the picker.

## providers.toml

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
| `headers` | table | Extra HTTP headers for every request. `${VAR}` reads the environment, and an unset or empty variable fails the provider. A header Maki also sends is replaced, auth included. Only `anthropic-beta` values are added to the ones Maki sends |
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
| `id` | string | required | Model id. Spec becomes `{slug}/{id}` |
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
off = { reasoning_effort = "none" }
adaptive = { reasoning_effort = "medium" }
low = { reasoning_effort = "low" }
medium = { reasoning_effort = "medium" }
high = { reasoning_effort = "xhigh" }
```

The keys are `off`, `adaptive` and the levels `minimal`, `low`, `medium`, `high`, `xhigh`, `max`. A level you leave out uses the closest one below it, or else your lowest. If you leave out `off` or `adaptive`, that mode sends nothing.

Only `protocol = "openai"` reads `thinking_fields`. The other protocols ignore it with a warning in the log.

#### When thinking is off

Maki sends `"thinking": {"type": "disabled"}`, because GLM and Kimi gateways keep reasoning without it. `thinking_fields` replaces this block, so add an `off` key if your server needs one.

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

Some built-ins ship multiple plans (different base URLs or default models). `maki auth login <provider>` asks which plan to use when more than one exists. You can also set it in TOML:

```toml
[zai]
plan = "coding"
```

Current plans:

| Provider | Plan | What it does |
|----------|------|--------------|
| Z.AI | `standard` | Pay-as-you-go at `https://api.z.ai/api/paas/v4`, default `zai/glm-5.3` |
| Z.AI | `coding` | Coding plan at `https://api.z.ai/api/coding/paas/v4`, default `zai/glm-5.4` |

Env `<SLUG>_BASE_URL` still wins over both the plan and a `base_url` in this file.

## Plugin Providers

A [Lua plugin](/docs/plugins/) can add a provider. Call `maki.provider.register` at the top level of the plugin file, and its models become `{slug}/{model_id}` (e.g. `acme/acme-large`) in `/model` and the picker. They get the same retries, pricing and usage accounting as a built-in provider.

```lua
maki.provider.register({
  slug = "acme",
  display_name = "Acme",
  codec = "openai",
  base_url = "https://api.acme.com/v1",
  api_key_env = "ACME_API_KEY",
  models = {
    { prefixes = { "acme-large" }, tier = "strong", context_window = 200000 },
  },
})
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

`base` borrows a built-in provider's whole adapter, quirks included, such as Ollama's thinking field or Copilot's endpoint routing. A base changes whenever that provider does, so prefer a codec when one fits. Valid values: `anthropic`, `openai`, `google`, `copilot`, `ollama`, `llama-cpp`, `zai`, `opencode`, `xai`, `aperture`.

Without a `list_models` hook, the provider lists what its codec or base lists, such as `GET /models` for `codec = "openai"`. A `base` also lends its model rows, so a model your `models` table leaves out keeps the base's price, limits and tier.

`family`, `accepts_arbitrary_models`, `max_output_tokens` and `context_window` apply to models without a row, and default to the provider behind the codec or base. `codec = "openai"` defaults to the `gpt` family, so set `family = "generic"` unless the API serves GPT models. Rows that leave out a limit take the provider's.

### Model rows

Rows describe models, and the picker lists them next to what the API reports. To change how that list is fetched, use the `list_models` hook.

A row matches every model id that starts with one of its `prefixes`, and the longest match wins: `acme-large-2504` uses an `acme-large` row over an `acme` row. `prefixes[1]` is the canonical id, shown in the picker and used in `{slug}/{model_id}`.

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
maki.provider.auth.set("acme", { access_token = token, expires_at = when })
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
| `models` | The `models` table. `id = "acme"` becomes `prefixes = { "acme" }` and matches the same ids. Rows no longer bound the list, so if the API has no model list, add `list_models = function() return {} end` to list only the rows |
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
providers = ["acmelua"]

[permissions]
net = true
net_hosts = ["api.acme.example"]
```

`init.lua`:

```lua
-- An OpenAI-compatible provider that uses every `maki.provider.register` hook
-- once. The provider docs quote this file as their worked example.

local ANONYMOUS = "anonymous"
local REFRESH = "refresh"
local MODELS_PATH = "/models"

local function stored_token(slug)
  local stored = maki.provider.auth.get(slug)
  return (stored and stored.token) or ANONYMOUS
end

local function bearer(token)
  return { headers = { authorization = "Bearer " .. token } }
end

maki.provider.register({
  slug = "acmelua",
  display_name = "Acme (Lua)",
  codec = "openai",
  base_url = "https://api.acme.example/v1",
  -- Prepended to maki's system prompt.
  system_prefix = "Acme house rules: answer in full sentences.",
  models = {
    {
      prefixes = { "acme-1", "acme" },
      tier = "strong",
      context_window = 200000,
      max_output_tokens = 8192,
      supports_thinking = true,
      -- The only levels Acme accepts. Maki snaps any other level onto them.
      thinking_fields = {
        low = { reasoning_effort = "low" },
        high = { reasoning_effort = "high" },
      },
    },
  },

  -- `purpose` is "resolve" before the first request, "reload" after a login
  -- in another process changed the store, and "refresh" after a 401. An Acme
  -- token is single use, so a refresh mints and stores the next one here.
  auth = function(ctx, purpose)
    if purpose ~= REFRESH then
      return bearer(stored_token(ctx.slug))
    end
    local renewed = stored_token(ctx.slug) .. "-renewed"
    maki.provider.auth.set(ctx.slug, { token = renewed })
    return bearer(renewed)
  end,

  -- The catalogue changes faster than this file, so the picker asks the API.
  -- `ctx.get_json` uses the chat requests' origin and headers.
  list_models = function(ctx)
    local body, err = ctx.get_json(MODELS_PATH)
    if err then
      return nil, err
    end
    local models = {}
    for _, m in ipairs(body.data or {}) do
      table.insert(models, { id = m.id, context_window = m.context_length, tier = "strong" })
    end
    return models
  end,

  -- Gets the final body, thinking level included. Acme wants the effort under
  -- its own key. `opts.thinking` is nil when thinking is off.
  build_body = function(_, body, model, opts)
    body.acme_reasoning = { model = model, effort = body.reasoning_effort, asked_for = opts.thinking }
    body.reasoning_effort = nil
    return body
  end,

  -- Acme answers 429 for a spent monthly allowance, which no retry can fix,
  -- so a 400 stops the retries.
  map_error = function(_, status, message)
    if status == 429 and message:find("allowance") then
      return { status = 400, message = "Acme allowance is spent until the next cycle" }
    end
  end,

  fetch_usage = function()
    return { plan = "team", limits = { { label = "Monthly allowance", percentage = 42 } } }
  end,

  -- Defining `login` lists the provider in `maki auth login`.
  login = function(ctx)
    local key = ctx.prompt({ label = "Acme API key: ", secret = true })
    if not key or key == "" then
      ctx.print("No key entered, nothing was stored.")
      return
    end
    maki.provider.auth.set(ctx.slug, { token = key })
    ctx.print("Stored your Acme key.")
  end,

  logout = function(ctx)
    maki.provider.auth.clear(ctx.slug)
    ctx.print("Forgot your Acme key.")
  end,
})
```

