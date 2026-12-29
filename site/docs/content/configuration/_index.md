+++
title = "Configuration"
weight = 2
[extra]
group = "Getting Started"
+++

# Configuration

Settings go in `init.lua`, a Lua script that calls `maki.setup()` once. Two files are read, both optional:

- **Global**: `~/.config/maki/init.lua`
- **Project**: `.maki/init.lua` in the active Git checkout, or in the working
  directory outside Git

Project settings override global ones. A project `init.lua` runs only once you
trust that folder, see [Folder Trust](/docs/folder-trust/).

## Example

```lua
maki.setup({
    ui = {
        splash_animation = true,
        mouse_scroll_lines = 5,
        theme = "tokyonight",
        tool_output_lines = {
            bash = 6,
            read = 2,
        },
    },
    agent = {
        max_output_lines = 3000,
    },
    provider = {
        default_model = "anthropic/claude-sonnet-4-6",
        allowed_models = { "anthropic/*", "openai/gpt-5" },
        excluded_models = { "*/*-preview" },
    },

    storage = {
        max_log_files = 5,
    },
    plugins = {
        bash = { timeout_secs = 180 },
        index = { max_file_size_mb = 4 },
    },
})
```

All fields are optional. A typo in a field name is an error at startup.

## Full Reference

### Top-level

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `always_yolo` | bool | `false` | Start every session with YOLO mode (skip permission prompts, deny rules still apply) |
| `always_fast` | bool | `false` | Start every session with fast mode (Anthropic Opus or eligible Codex subscription models, ignored elsewhere) |
| `always_workflow` | bool | `false` | Start every session with workflow mode (task callable inside code_execution) |
| `always_thinking` | bool \| string | `none` | Thinking level of every new session: true/"adaptive", false/"off", "minimal" to "max", or a token budget. Unset, new sessions start at the last `/thinking` level. [`provider.models`](#provider-models) can override it per model |
| `context_window` | u32 | `none` | Ceiling in tokens for every provider that sets no `context_window` of its own. See [window size](/docs/context/#window-size) |
| `unattended_asks` | string \| table | `wait` | What a session does with a permission prompt or question that no attached client can answer. `"wait"` keeps it open until a client that can answer attaches. `{ deny_after = "10m" }` denies it after that long, at most `168h`. `maki -p` denies at once. The bundled [`ask_notify`](/docs/configuration/#plugins-ask-notify) plugin can notify you while it waits |

### `ui`

| Field | Type | Default | Min | Description |
|-------|------|---------|-----|-------------|
| `splash_animation` | bool | `true` | - | Show splash animation on startup |
| `scrollbar` | bool | `true` | - | Show vertical scrollbar in scrollable areas |
| `inline_images` | bool | `true` | - | Render inline images in terminals with graphics support |
| `notifications` | string | `auto` | - | Notification method: auto, osc9, bell, notify, or off |
| `program_status` | bool | `true` | - | Report session state (idle, working, blocked, done, error) to the terminal with OSC 7501 |
| `flash_duration_ms` | u64 | `1500` | - | Duration of flash messages (ms) |
| `typewriter_ms_per_char` | u64 | `4` | - | Typewriter effect speed (ms/char) |
| `mouse_scroll_lines` | u32 | `1 on macOS, 3 elsewhere` | 1 | Lines per mouse wheel scroll. Use 1 when your terminal runs on a Mac and Maki runs remotely, e.g. over SSH |
| `max_input_lines` | u32 | `20` | 1 | Maximum visible input lines |
| `thinking_lines` | integer | `3` | - | Collapse model reasoning to its header and last N lines. Click to toggle. 0 shows only the header, -1 never collapses |
| `transparent_background` | bool | `false` | - | Show your terminal's background instead of the theme's |
| `clock_format` | String | `system` | - | Clock format for timestamps: "12h", "24h", or "system" (follow the OS preference, 24h when unknown) |

### `ui.theme`

Name of the color theme to load at startup, overriding the theme you last picked interactively. If unset, Maki keeps your last selection (the built-in default on first run). An unknown name is ignored with a warning.

To match a light or dark terminal, give a theme for each:

```lua
theme = { light = "catppuccin_latte", dark = "catppuccin_macchiato" }
```

Maki asks the terminal for its background color once at startup, and uses `dark` if it gets no answer. Restart Maki after your terminal switches between light and dark.

Available themes: `ayu_dark`, `ayu_light`, `ayu_mirage`, `carbonfox`, `catppuccin_frappe`, `catppuccin_latte`, `catppuccin_macchiato`, `catppuccin_mocha`, `dark_daltonized`, `dracula`, `everforest_dark`, `fleet_dark`, `github_dark`, `gruvbox`, `gruvbox_light`, `kanagawa`, `kanagawa_ink`, `kanagawa_plum`, `material_darker`, `monokai_pro`, `night_owl`, `nightfox`, `nord`, `onedark`, `rose_pine`, `rose_pine_dawn`, `rose_pine_midnight`, `rose_pine_moon`, `solarized_dark`, `solarized_light`, `system`, `tokyonight`, `vscode_dark_plus`, `zenburn`.

You can add your own themes too. Drop a `<name>.toml` file into `themes/` inside your Maki config directory, for example `~/.config/maki/themes/`. If it reuses a built-in name, yours wins.

A theme that leaves these `[ui]` keys out gets the default:

| Key | Styles | Default |
|-----|--------|---------|
| `user_text` | Body of your messages | `assistant` |
| `user_bg` | Full-width background behind your messages | none |
| `diff_old_sign`, `diff_new_sign` | Diff signs | `diff_old`, `diff_new` |
| `diff_old_line_nr`, `diff_new_line_nr` | Diff gutters | `diff_line_nr` |

```toml
# themes/<name>.toml
[ui]
user = { fg = "blue" }
user_text = { fg = "foreground" }
user_bg = { bg = "#1d2021" }
```

`user` is the `you> ` prefix. `cursor` colors the caret in pickers, while the chat input uses your terminal's own cursor.

A color can be a hex value, a number from `0` to `255` for a palette entry, or one of these names: `default`, `black`, `red`, `green`, `yellow`, `blue`, `magenta`, `cyan`, `gray`, `light-red`, `light-green`, `light-yellow`, `light-blue`, `light-magenta`, `light-cyan`, `light-gray`, and `white`. `default` is the terminal default. Names and numbers follow the palette your terminal defines, so they stay correct where hex colors do not, such as nested tmux over SSH.

In a terminal without 24-bit color, Maki uses the closest of the 256 classic colors. If it detects your terminal wrong, set `MAKI_TRUECOLOR=1` or `MAKI_TRUECOLOR=0`.

### `ui.tool_output_lines`

Lines of output a tool call shows before it collapses. Click the call to see all of it.

With 0 you see only the header. The read, index and list tools default to 0, because their header already says how many lines or entries came back. Errors and MCP tools still show their first line.

| Field | Default | Tools |
|-------|---------|-------|
| `bash` | 3 | bash |
| `code_execution` | 3 | code_execution |
| `task` | 3 | task |
| `index` | 0 | index |
| `grep` | 3 | glob, grep |
| `read` | 0 | list, read |
| `write` | 5 | edit, edit_lines, insert_lines, memory, multiedit, write |
| `web` | 3 | webfetch, websearch |
| `other` | 3 | Every other tool, MCP tools included |

### `agent`

| Field | Type | Default | Min | Description |
|-------|------|---------|-----|-------------|
| `max_output_bytes` | usize | `51200` | 1024 | Max bytes of tool output the model sees |
| `max_output_lines` | usize | `2000` | 10 | Max lines of tool output the model sees |
| `max_continuation_turns` | u32 | `3` | 1 | Times in a row Maki asks the model to continue after the output limit cuts its reply |
| `max_turn_output` | u32 | `32768` | 1024 | Output tokens requested per turn. A high thinking level can raise it, and the model's own limit caps it |
| `compaction_buffer` | u32 \| string | `20%` | - | Room kept free in the context window, in tokens or percent. Compaction starts when the conversation reaches it. Capped at half the window |
| `compaction_keep_recent` | u32 | `0` | - | Tokens of recent messages kept word for word after a compaction summary. 0 keeps none. See [the tradeoff](/docs/context/#keep-the-last-messages) |
| `compaction_instructions` | String | `none` | - | Extra instructions appended to the compaction summary prompt |
| `post_compaction_instructions` | String | `none` | - | Extra instructions the agent receives after any compaction (e.g. re-read plan.md) |
| `stale_read_check` | bool | `true` | - | Require re-reading a file that changed on disk before editing it |
| `rtk` | bool | `true` | - | Rewrite the model's bash commands with [rtk](https://github.com/rtk-ai/rtk) when it is installed |
| `shell` | string | `auto` | - | Shell for string commands on Windows (`jobstart`, UI `!`): `auto` (Git Bash if installed, else `cmd.exe`), `cmd`, or a path to an executable |
| `thinking_display` | string | `summarized` | - | `summarized` or `updates`. With `updates`, Anthropic models that write [progress updates](https://platform.claude.com/docs/en/build-with-claude/thinking#progress-updates) (Opus and Sonnet 5.5, Fable 5, Mythos 5.1 and later) send short notes between tool calls instead of reasoning summaries. Other models ignore it |

### `provider`

| Field | Type | Default | Min | Description |
|-------|------|---------|-----|-------------|
| `default_model` | String | `none` | - | Default model identifier (e.g. `anthropic/claude-sonnet-4-6`) |
| `allowed_models` | string[] | `[]` | - | Globs of the `provider/model-id` specs you can use. Empty allows all |
| `excluded_models` | string[] | `[]` | - | Globs of specs to exclude. Wins over `allowed_models` |
| `connect_timeout_secs` | u64 | `10` | 1 | HTTP connect timeout (seconds) |
| `low_speed_timeout_secs` | u64 | `120` | 1 | Give up on a connection that sends no data for this long (seconds) |
| `stream_timeout_secs` | u64 | `300` | 10 | Streaming response timeout (seconds) |
| `retry_base_ms` | u64 | `2000` | 1 | Base delay between retries (milliseconds, grows per attempt) |
| `retry_max_ms` | u64 | `60000` | 1 | Longest delay between retries, unless the server names its own (milliseconds) |
| `max_retries` | u32 | `5` | - | Max retries on a failed connection, and on a rate limit without a Retry-After header. 0 never retries either |
| `max_timeout_retries` | u32 | `10` | - | Max retries on stream timeouts |

`allowed_models` and `excluded_models` apply everywhere a model can be picked, subagents included. `*` also matches `/`, so `opencode/*` covers nested model ids. A project list replaces the global one, and `{}` clears it.

### `provider.models`

Settings for one model, or for every model of a provider. The key is a `provider/model-id` or a provider slug:

```lua
maki.setup({
    provider = {
        models = {
            anthropic = { thinking = "high" },
            ["anthropic/claude-sonnet-4-6"] = { thinking = "medium", context_window = 100000 },
        },
    },
})
```

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `thinking` | bool \| string | `none` | Thinking level, with the same values as `always_thinking` |
| `context_window` | u32 | `none` | Context window in tokens. Under a provider key it can only lower a model's window. See [window size](/docs/context/#window-size) |

The thinking level comes from the first of these that is set:

1. `/thinking` in the current session
2. The entry for the model
3. The entry for its provider
4. `always_thinking`
5. The last `/thinking` level from an earlier session

Global and project entries for the same key are merged field by field.

### `storage`

| Field | Type | Default | Min | Description |
|-------|------|---------|-----|-------------|
| `max_log_bytes_mb` | u64 | `200` | 1 | Max total log size (MB) |
| `max_log_files` | u32 | `10` | 1 | Max number of log files to keep |
| `input_history_size` | usize | `100` | 10 | Number of input history entries to retain |

### `net`

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `allowed_private_hosts` | string[] | `[]` | Hosts allowed to resolve to a private or loopback address, as `host`, `host:port`, or a CIDR range. Plain `http://` is kept for them instead of being upgraded to `https://` |

`maki.net` refuses private, loopback and metadata addresses, because the model picks the URLs. List a host here to let it through:

```lua
maki.setup({
    net = {
        allowed_private_hosts = { "localhost:8080", "nas.lan", "10.0.0.0/8" },
    },
})
```

An entry with no port covers every port. A name you list is allowed whatever it resolves to. A range also lets through every name that resolves into it, so keep ranges as small as the service needs. [Permissions](/docs/permissions/#network-addresses) covers what the guard protects.

### `trust`

Answers the folder trust question in advance. Read from the global `~/.config/maki/init.lua` only, since a project file that could set it would be trusting itself:

```lua
maki.setup({
    trust = {
        paths = { "~/src/me/*", "/workspace" },
        prompt = false,
    },
})
```

`paths` is a list of globs matched against the project root, empty by default. `prompt` is a bool, `true` by default. Setting it to `false` drops the startup card and leaves the folder restricted unless a `paths` entry matches. [Folder Trust](/docs/folder-trust/#trust-policy) covers glob syntax and which run modes apply the policy.

### `serve`

Where [`maki serve`](/docs/remote/) listens and when it stops by itself. Read from the global `~/.config/maki/init.lua` only:

```lua
maki.setup({
    serve = {
        socket = "~/.local/state/maki-serve/serve.sock",
        idle_timeout = "8h",
    },
})
```

| Key | Default | Meaning |
|-----|---------|---------|
| `socket` | `$XDG_RUNTIME_DIR/maki/serve.sock` | Absolute path, `~/` allowed. Set it where `XDG_RUNTIME_DIR` is unset, as on macOS. The directory must be yours with mode `700`, and Maki creates it if it is missing |
| `idle_timeout` | none | How long the daemon stays up with no client and no session, like `"30m"`. Unset, it runs until `maki serve stop` |

The daemon and all its clients read this from the global `init.lua` without loading plugins, so they agree on the socket.

### `instructions`

Which [instruction files](/docs/context/#instruction-files) Maki loads from each project directory. Read from the global `~/.config/maki/init.lua` only.

`files` replaces the built-in list with your own, in priority order. With an empty list only `AGENTS.local.md` still loads from the project:

```lua
maki.setup({
    instructions = { files = { "CLAUDE.md" } },
})
```

`overrides` sets another list for some checkouts. The first entry that matches wins:

```lua
maki.setup({
    instructions = {
        overrides = {
            { remote = "github.com/example/*", files = {} },
            { path = "~/src/secret", files = { "CLAUDE.md" } },
        },
    },
})
```

| Key | Matches |
|-----|---------|
| `path` | Glob against the project root, `~` included |
| `remote` | Glob against every git remote, written as `host/path`. `git@host:a/b.git` and `https://host/a/b.git` both become `host/a/b` |

An entry with both keys must match both, and an entry with neither matches every project. A matching entry without `files` keeps the global list.

### `telemetry`

| Field | Type | Default | Env | Description |
|-------|------|---------|-----|-------------|
| `enabled` | bool | `false` | `MAKI_ENABLE_TELEMETRY` | Master switch |
| `metrics_exporter` | string | `none` | `OTEL_METRICS_EXPORTER` | Where metrics go: `otlp`, `console`, `none`, or a comma-separated mix |
| `logs_exporter` | string | `none` | `OTEL_LOGS_EXPORTER` | Where events go: `otlp`, `console`, `none`, or a comma-separated mix |
| `protocol` | string | `http/json` | `OTEL_EXPORTER_OTLP_PROTOCOL` | OTLP protocol: `grpc`, `http/protobuf`, or `http/json` |
| `endpoint` | string | `http://localhost:4318` | `OTEL_EXPORTER_OTLP_ENDPOINT` | Collector endpoint. HTTP appends `/v1/metrics` and `/v1/logs`. The gRPC default is `http://localhost:4317` |
| `headers` | table | `{}` | `OTEL_EXPORTER_OTLP_HEADERS` | Headers sent with every export |
| `timeout_ms` | integer | `10000` | `OTEL_EXPORTER_OTLP_TIMEOUT` | Deadline for one export, retries included (ms) |
| `compression` | string | `none` | `OTEL_EXPORTER_OTLP_COMPRESSION` | Payload compression: `gzip` or `none` |
| `metrics_protocol` | string | `-` | `OTEL_EXPORTER_OTLP_METRICS_PROTOCOL` | Metrics-only protocol override |
| `metrics_endpoint` | string | `-` | `OTEL_EXPORTER_OTLP_METRICS_ENDPOINT` | Metrics-only endpoint, used verbatim with no path appended |
| `metrics_headers` | table | `{}` | `OTEL_EXPORTER_OTLP_METRICS_HEADERS` | Metrics-only headers, merged over `headers` |
| `metrics_timeout_ms` | integer | `-` | `OTEL_EXPORTER_OTLP_METRICS_TIMEOUT` | Metrics-only export deadline (ms) |
| `logs_protocol` | string | `-` | `OTEL_EXPORTER_OTLP_LOGS_PROTOCOL` | Logs-only protocol override |
| `logs_endpoint` | string | `-` | `OTEL_EXPORTER_OTLP_LOGS_ENDPOINT` | Logs-only endpoint, used verbatim with no path appended |
| `logs_headers` | table | `{}` | `OTEL_EXPORTER_OTLP_LOGS_HEADERS` | Logs-only headers, merged over `headers` |
| `logs_timeout_ms` | integer | `-` | `OTEL_EXPORTER_OTLP_LOGS_TIMEOUT` | Logs-only export deadline (ms) |
| `metrics_interval_ms` | integer | `60000` | `OTEL_METRIC_EXPORT_INTERVAL` | How often metrics are exported (ms) |
| `logs_interval_ms` | integer | `1000` | `OTEL_LOGS_EXPORT_INTERVAL`, `OTEL_BLRP_SCHEDULE_DELAY` | How often queued events are flushed (ms) |
| `logs_max_queue_size` | integer | `2048` | `OTEL_BLRP_MAX_QUEUE_SIZE` | Event queue capacity, at most 65536. Events are dropped when it is full |
| `logs_max_export_batch_size` | integer | `512` | `OTEL_BLRP_MAX_EXPORT_BATCH_SIZE` | Maximum events per export request |
| `metrics_temporality` | string | `delta` | `OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE` | Metric temporality: `cumulative`, `delta` or `lowmemory` |
| `service_name` | string | `maki` | `OTEL_SERVICE_NAME` | `service.name` on the exported resource |
| `resource_attributes` | table | `{}` | `OTEL_RESOURCE_ATTRIBUTES` | Extra resource attributes, your place for team or environment labels |
| `metrics_include_session_id` | bool | `true` | `OTEL_METRICS_INCLUDE_SESSION_ID` | Attach `session.id` to metrics. Turn off to keep metric cardinality low |
| `metrics_include_version` | bool | `false` | `OTEL_METRICS_INCLUDE_VERSION` | Attach `app.version` to metrics |
| `log_user_prompts` | bool | `false` | `OTEL_LOG_USER_PROMPTS` | Include prompt text in `maki.user_prompt` events. Off by default |
| `log_tool_details` | bool | `false` | `OTEL_LOG_TOOL_DETAILS` | Include tool input in `maki.tool_result` events. Off by default |
| `content_max_length` | integer | `10240` | `MAKI_OTEL_CONTENT_MAX_LENGTH` | Character cap on any logged prompt or tool input |

The Env column names the matching environment variable. For `enabled`, the exporters, `metrics_include_*`, `log_user_prompts`, `log_tool_details` and `content_max_length`, the variable wins. Every other field is passed to the OpenTelemetry SDK and wins over its variable. See [Telemetry](/docs/telemetry/).

## Plugins

The `plugins` table passes options to bundled plugins and installed [packages](/docs/packages/), and turns them on or off. All are on by default. Your own plugins go in `~/.config/maki/lua/`, see [Plugins](/docs/plugins/).

```lua
maki.setup({
    plugins = {
        bash = { timeout_secs = 180 },
        websearch = { enabled = false },
    },
})
```

When you turn a plugin off, one of your own plugins can take its tool name. Permission rules are keyed by that name, so your tool inherits the built-in rules for names such as `bash` and `write`, and any "always allow" you saved. Maki warns you at load.

### `plugins.ask_notify`

| Field | Type | Default | Min | Description |
|-------|------|---------|-----|-------------|
| `ntfy_url` | string | `""` | - | ntfy topic URL to notify when a session waits on a permission prompt or question that no attached client can answer, like `https://ntfy.sh/my-secret-topic`. Anyone who knows the topic can read it, so pick a name that is hard to guess. A server on your LAN also needs its host in `net.allowed_private_hosts`. Nothing is sent until this or `webhook_url` is set. |
| `webhook_url` | string | `""` | - | URL to POST JSON to in the same case. The body is the data of the [`AskPending`](/docs/lua-api/#maki-api-create_autocmd) event: `session_id`, `id`, `kind`, and `tool` and `title` when known. |

### `plugins.bash`

| Field | Type | Default | Min | Description |
|-------|------|---------|-----|-------------|
| `background_log_bytes` | integer | `33554432` | 1024 | Size at which the [output log](/docs/background-tasks/#bash-logs) of a command rotates to `.log.1`, at most 1 GiB. |
| `background_on_timeout` | boolean | `false` | - | Move a command that hits its timeout to the background instead of killing it. Main agent only, and only while background tasks are on. |
| `file_tool_note` | boolean | `false` | - | When the model reads or searches files with a plain `cat`, `grep`, `ls` or similar, add a note that names the file tool to use. The command still runs. |
| `max_output_bytes` | integer | - | - | Override `agent.max_output_bytes` for this tool. |
| `max_output_lines` | integer | - | - | Override `agent.max_output_lines` for this tool. |
| `timeout_secs` | integer | `120` | 5 | Kill the command after this many seconds. A call's `timeout` param overrides it. |

### `plugins.code_execution`

| Field | Type | Default | Min | Description |
|-------|------|---------|-----|-------------|
| `max_memory_mb` | integer | `50` | 10 | Memory limit for the Python sandbox (MB). |
| `max_output_bytes` | integer | - | - | Override `agent.max_output_bytes` for this tool. |
| `max_output_lines` | integer | - | - | Override `agent.max_output_lines` for this tool. |
| `timeout_secs` | integer | `30` | 5 | Time budget of a script in seconds. Waiting on tool calls does not count. A call's `timeout` param overrides it. |

### `plugins.completion`

| Field | Type | Default | Min | Description |
|-------|------|---------|-----|-------------|
| `max_items` | integer | `10` | 1 | Rows the completion popup shows at once. |

### `plugins.edit`

| Field | Type | Default | Min | Description |
|-------|------|---------|-----|-------------|
| `edit_lines` | boolean | `true` | - | Provide the `edit_lines` tool. |
| `insert_lines` | boolean | `false` | - | Provide the opt-in `insert_lines` tool. |
| `multiedit` | boolean | `true` | - | Provide the `multiedit` tool. |

### `plugins.glob`

| Field | Type | Default | Min | Description |
|-------|------|---------|-----|-------------|
| `max_output_bytes` | integer | - | - | Override `agent.max_output_bytes` for this tool. |
| `max_output_lines` | integer | - | - | Override `agent.max_output_lines` for this tool. |
| `search_result_limit` | integer | `100` | 10 | Max files the model sees per search. |

### `plugins.grep`

| Field | Type | Default | Min | Description |
|-------|------|---------|-----|-------------|
| `max_line_bytes` | integer | `500` | 80 | Truncate lines the model sees at this many bytes. |
| `max_output_bytes` | integer | - | - | Override `agent.max_output_bytes` for this tool. |
| `max_output_lines` | integer | - | - | Override `agent.max_output_lines` for this tool. |
| `search_result_limit` | integer | `100` | 10 | Max match groups per search. A call's `limit` param overrides it. |

### `plugins.index`

| Field | Type | Default | Min | Description |
|-------|------|---------|-----|-------------|
| `max_file_size_mb` | integer | `2` | 1 | Refuse to index files larger than this many MB. |

### `plugins.mistral`

| Field | Type | Default | Min | Description |
|-------|------|---------|-----|-------------|
| `responses_api` | boolean | `false` | - | Use the Responses API instead of chat completions. Still being tested. |

### `plugins.read`

| Field | Type | Default | Min | Description |
|-------|------|---------|-----|-------------|
| `max_line_bytes` | integer | `500` | 80 | Truncate lines the model sees at this many bytes. |
| `max_output_lines` | integer | - | - | Override `agent.max_output_lines` for this tool. |
| `max_single_line_bytes` | integer | `8192` | 80 | Truncate a line read alone (`limit=1`) at this many bytes, so the model can read a long line in full. |

### `plugins.skill`

| Field | Type | Default | Min | Description |
|-------|------|---------|-----|-------------|
| `plugin_dev` | boolean | `true` | - | Offer the builtin maki-plugin-dev skill for writing maki plugins. |

### `plugins.task`

| Field | Type | Default | Min | Description |
|-------|------|---------|-----|-------------|
| `allow_background` | boolean | `true` | - | Let the model run subagents in the [background](/docs/background-tasks/). |
| `allow_model` | boolean | `false` | - | Let the model name the exact model a subagent runs on. It can pick one that costs more than the session model. |
| `allow_model_tier` | boolean | `true` | - | Let the model pick the tier of a subagent. When off, `default_tier` decides. |
| `default_tier` | string | - | - | Tier of a subagent when the model picks none: `strong`, `medium` or `weak`, capped at the session model's tier. Unset, it runs on the session model. |
| `keep_days` | integer | `7` | -1 | Days to keep the saved conversation of a failed or interrupted subagent, so it can be resumed. -1 keeps it forever. |
| `live` | boolean | `true` | - | Show what the subagent is doing on the task row while it runs. |
| `live_lines` | integer | `3` | 1 | Rows of the newest steps shown while a subagent runs, at most 12. Click a row to expand it. |
| `max_concurrent` | integer | `8` | 1 | Max concurrently running subagents. |

### `plugins.webfetch`

| Field | Type | Default | Min | Description |
|-------|------|---------|-----|-------------|
| `max_inline_bytes` | integer | `32768` | 1024 | A page longer than this is saved to a file, and the model gets its outline to read from. |
| `max_output_bytes` | integer | - | - | Override `agent.max_output_bytes` for this tool. |
| `max_output_lines` | integer | - | - | Override `agent.max_output_lines` for this tool. |
| `max_response_bytes` | integer | `5242880` | 1024 | Stop reading a response after this many bytes, at most 64 MiB. |

### `plugins.websearch`

| Field | Type | Default | Min | Description |
|-------|------|---------|-----|-------------|
| `max_output_bytes` | integer | - | - | Override `agent.max_output_bytes` for this tool. |
| `max_output_lines` | integer | - | - | Override `agent.max_output_lines` for this tool. |
| `max_response_bytes` | integer | `5242880` | 1024 | Stop reading a response after this many bytes, at most 64 MiB. |
| `provider` | string | `"exa"` | - | Search backend: "exa" (default), "youcom" (You.com MCP), "kagi" (Kagi Search API, needs KAGI_API_KEY), or "searxng" (self-hosted). |
| `searxng_base_url` | string | `""` | - | SearXNG instance URL. Falls back to the `SEARXNG_BASE_URL` env var. A LAN instance also needs its host in `net.allowed_private_hosts`. |

## Directory layout

| Purpose | Linux / macOS | Windows | Holds |
|---------|---------------|---------|-------|
| Config | `~/.config/maki/` | `%APPDATA%\maki\` | `init.lua`, `permissions.toml`, `mcp.toml`, `providers.toml`, `AGENTS.md`, `commands/`, `skills/`, `themes/`, `lua/` |
| Data | `~/.local/share/maki/` | `%APPDATA%\maki\` | |
| State | `~/.local/state/maki/` | `%APPDATA%\maki\` | Sessions, auth tokens, memories, plans, folder trust, model tiers |
| Logs | `~/.local/logs/maki/` | `%APPDATA%\maki\` | |
| Cache | `~/.cache/maki/` | `%LOCALAPPDATA%\maki\` | |

### Moving from ~/.maki/

Older versions kept everything in `~/.maki/` (`%USERPROFILE%\.maki\` on Windows). Maki moves it into the locations above on the first start that finds it, and shows where the files went.

When both places hold the same file, Maki keeps the copy written last and moves the other one to `~/.maki.bak/`, with two exceptions:

- Folder trust and recent models are merged.
- The `permissions.toml` in `~/.config/maki/` always stays.

A `~/.maki/` that is a symlink is left alone, because it most likely points into a dotfiles repository. To move it, or to retry a move that failed:

```
maki migrate xdg
```

## Personal Instructions

For preferences that apply to all projects, write `~/.config/maki/AGENTS.md`. For one project, use a gitignored `AGENTS.local.md`. [Context](/docs/context/#instruction-files) covers which files load and when.

## Memory

The `memory` tool and `/memory` keep small Markdown notes per project, in `projects/<project-id>/memories/` under the state directory.

Related pages: [Skills](/docs/skills/), [CLI](/docs/cli/), [Providers](/docs/providers/#providers-toml).
