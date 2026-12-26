+++
title = "Configuration"
weight = 2
[extra]
group = "Getting Started"
+++

# Configuration

Settings go in `init.lua`, a Lua script that calls `maki.setup()`. Same language as plugins.

Two places, both optional:

- **Global**: `~/.config/maki/init.lua`
- **Project**: `.maki/init.lua` in the active Git checkout, or in the working
  directory outside Git

When both exist, project settings override global ones. Neither file is required.
A project `init.lua` runs only once you trust that folder, see
[Folder Trust](/docs/folder-trust/).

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

All fields are optional. Typos in field names cause an error right away.

`provider.allowed_models` is a list of glob patterns for qualified `provider/model-id` specs. `*` also matches `/`, so `opencode/*` includes nested model IDs. When the list is empty or omitted, every model is allowed. `provider.excluded_models` removes matching models after that, so exclusions always win. A project list replaces the matching global list; omit it to inherit or use `{}` to clear it. The policy applies to selectors, CLI and API model changes, delegation, and `maki models`.

`maki.setup()` can only be called once per init.lua.

## Full Reference

### Top-level

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `always_yolo` | bool | `false` | Start every session with YOLO mode (skip permission prompts, deny rules still apply) |
| `always_fast` | bool | `false` | Start every session with fast mode (Anthropic Opus or eligible Codex subscription models, ignored elsewhere) |
| `always_workflow` | bool | `false` | Start every session with workflow mode (task callable inside code_execution) |
| `always_thinking` | bool \| string | `none` | Pin the thinking level of every new session: true/"adaptive", false/"off", "minimal" to "max", or a token budget. Unset, new sessions start at the last `/thinking` level |
| `context_window` | u32 | `none` | Ceiling in tokens for every provider that sets no `context_window` of its own. See [window size](/docs/context/#window-size) |
| `unattended_asks` | string \| table | `wait` | What a session does with a permission prompt or question that no attached client can answer. `"wait"` keeps it open until a client that can answer attaches. `{ deny_after = "10m" }` denies it after that long, at most `168h`. `maki -p` denies at once, with or without `--remote`. The bundled [`ask_notify`](/docs/configuration/#plugins-ask-notify) plugin can notify you while it waits |

### `ui`

| Field | Type | Default | Min | Description |
|-------|------|---------|-----|-------------|
| `splash_animation` | bool | `true` | - | Show splash animation on startup |
| `scrollbar` | bool | `true` | - | Show vertical scrollbar in scrollable areas |
| `inline_images` | bool | `true` | - | Render inline images in terminals with graphics support, falling back to an [image] line where nothing else names the image |
| `notifications` | string | `auto` | - | Notification method: auto, osc9, bell, notify, or off |
| `program_status` | bool | `true` | - | Report session state (idle, working, blocked, done, error) to the terminal with OSC 7501 |
| `flash_duration_ms` | u64 | `1500` | - | Duration of flash messages (ms) |
| `typewriter_ms_per_char` | u64 | `4` | - | Typewriter effect speed (ms/char) |
| `mouse_scroll_lines` | u32 | `1 on macOS, 3 elsewhere` | 1 | Lines per mouse wheel scroll. Use 1 when your terminal runs on a Mac and Maki runs remotely, e.g. over SSH |
| `max_input_lines` | u32 | `20` | 1 | Maximum visible input lines |
| `thinking_lines` | integer | `3` | - | Collapse model reasoning to its header and last N lines. Click to toggle. 0 shows only the header, -1 never collapses |
| `transparent_background` | bool | `false` | - | When true, paint the terminal's own background instead of the theme's. Use it when your terminal theme already sets a background you want Maki to blend into |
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

User messages use `user` for the `you> ` prefix, `user_text` for the body, and `user_bg` for the full-width background behind both. `user_text` defaults to `assistant`, and `user_bg` to no background.

```toml
# themes/<name>.toml
[ui]
user = { fg = "blue" }
user_text = { fg = "foreground" }
user_bg = { bg = "#1d2021" }
```

Diff signs use `diff_old_sign` and `diff_new_sign`, which default to `diff_old` and `diff_new`. These styles are applied after `code_block`, so their properties take precedence. Diff gutters use `diff_old_line_nr` and `diff_new_line_nr`, which default to `diff_line_nr`.

The chat input uses your terminal's own cursor, in its shape and colors. The search, file, list and login pickers paint their caret with `cursor`.

Themes use 24-bit colors by default, but not every terminal can show them. Maki checks the environment, terminfo, and the terminal itself, and when truecolor is missing it quietly falls back to the closest of the 256 classic terminal colors. If detection gets it wrong, set `MAKI_TRUECOLOR=1` to force truecolor or `MAKI_TRUECOLOR=0` to force the fallback.

Theme files can also name terminal colors instead of giving hex values, using the same names as Helix: `default`, `black`, `red`, `green`, `yellow`, `blue`, `magenta`, `cyan`, `gray`, `light-red`, `light-green`, `light-yellow`, `light-blue`, `light-magenta`, `light-cyan`, `light-gray`, and `white`. Write them exactly as listed. `lightgray`, `light_gray` and `LIGHT-GRAY` are all rejected. `default` means the terminal default. Maki also takes a number from `0` to `255` to pick a palette entry by index, which Helix does not.

These work everywhere a hex value does, including syntax highlighting scopes, so a theme can be written entirely against the palette your terminal already defines. Maki passes them through as palette references rather than resolving them to RGB, so the colors stay correct in terminals that mangle truecolor, such as nested tmux over ssh.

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
| `max_continuation_turns` | u32 | `3` | 1 | Max automatic continuations in a row when the output limit cuts a turn |
| `max_turn_output` | u32 | `32768` | 1024 | Output tokens one turn asks for, raised where an effort level needs the room and capped by the model's own limit |
| `compaction_buffer` | u32 \| string | `20%` | - | Context reserved for compaction: token count or percent of the context window (e.g. "20%") |
| `compaction_keep_recent` | u32 | `0` | - | Tokens of recent conversation kept verbatim after a compaction summary, newest first, so the model keeps the last messages. 0 disables |
| `compaction_instructions` | String | `none` | - | Extra instructions appended to the compaction summary prompt |
| `post_compaction_instructions` | String | `none` | - | Extra instructions the agent receives after any compaction (e.g. re-read plan.md) |
| `stale_read_check` | bool | `true` | - | Require re-reading a file that changed on disk before editing it |
| `rtk` | bool | `true` | - | Rewrite the model's bash commands with [rtk](https://github.com/rtk-ai/rtk) when it is installed |
| `shell` | string | `auto` | - | Shell for string commands on Windows (`jobstart`, UI `!`): `auto` (Git Bash if installed, else `cmd.exe`), `cmd`, or a path to an executable |
| `thinking_display` | string | `summarized` | - | `summarized` or `updates`. With `updates`, Anthropic models that write [progress updates](https://platform.claude.com/docs/en/build-with-claude/thinking#progress-updates) (Opus and Sonnet 5.5, Fable 5, Mythos 5.1 and later) send short notes between tool calls instead of reasoning summaries. Other models stay on `summarized`, and so does a model whose API refuses `updates`, until restart |

### `provider`

| Field | Type | Default | Min | Description |
|-------|------|---------|-----|-------------|
| `default_model` | String | `none` | - | Default model identifier (e.g. `anthropic/claude-sonnet-4-6`) |
| `allowed_models` | string[] | `[]` | - | Glob patterns for permitted qualified model specs; empty permits all models |
| `excluded_models` | string[] | `[]` | - | Glob patterns for excluded qualified model specs; exclusions take precedence |
| `connect_timeout_secs` | u64 | `10` | 1 | HTTP connect timeout (seconds) |
| `low_speed_timeout_secs` | u64 | `120` | 1 | Low speed timeout (seconds with less than 1 byte received) |
| `stream_timeout_secs` | u64 | `300` | 10 | Streaming response timeout (seconds) |
| `retry_base_ms` | u64 | `2000` | 1 | Base delay between retries (milliseconds, grows per attempt) |
| `retry_max_ms` | u64 | `60000` | 1 | Cap on the guessed retry backoff (milliseconds) |
| `max_retries` | u32 | `5` | - | Max retries on a rate limit the server sent no Retry-After for, 0 to never retry them |
| `max_timeout_retries` | u32 | `10` | - | Max retries on stream timeouts |

### `provider.models`

A default for one model or for every model of one provider. A key is a provider slug or a qualified `provider/model-id` spec, and an exact spec wins over the slug for its provider:

```lua
maki.setup({
    provider = {
        models = {
            anthropic = { thinking = "high" },
            ["anthropic/claude-opus-4-5"] = { thinking = "xhigh", context_window = 400000 },
        },
    },
})
```

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `thinking` | bool \| string | `none` | Level the session opens with: true/"adaptive", false/"off", "minimal" to "max", or a token budget. Beats `always_thinking` and the level a previous `/thinking` left |
| `context_window` | u32 | `none` | Window for that model in tokens. Beats a `context_window` in `providers.toml`. Under a provider key it only ever lowers, so name the model to raise one |

`thinking` sets the level a session opens with. It beats `always_thinking` and the level a previous `/thinking` left, and a `/thinking` you run in that session beats it.

`context_window` states the window for that model. A `providers.toml` model row beats the entry for the provider, so `/context model` keeps working beside a slug entry. Under a provider key the window only ever lowers, since a number written for one large model must not hand a smaller one a limit it cannot serve. Name the model to raise one. A session cap from `/context` lowers further still. See [window size](/docs/context/#window-size).

A project `init.lua` adds its own models beside the global ones, and an entry for a key both files set fills in only the fields it names.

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

An entry with no port covers every port. A name you list is allowed whatever it resolves to. A name you did not list stays blocked when DNS lands it on a private address, unless that address falls in a range you allowed, so keep ranges as small as the service needs. Every redirect hop is checked against the same list. [Permissions](/docs/permissions/#network-addresses) covers what the guard protects.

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

Where `maki serve` listens and when it stops by itself. Read from the global `~/.config/maki/init.lua` only, since a project file that could move the socket would send clients to a daemon of its choosing:

```lua
maki.setup({
    serve = {
        socket = "~/.local/state/maki-serve/serve.sock",
        idle_timeout = "8h",
    },
})
```

`socket` is an absolute path, `~/` allowed. Unset, it is `$XDG_RUNTIME_DIR/maki/serve.sock`. Maki never falls back to a shared directory like `/tmp`, so where `XDG_RUNTIME_DIR` is unset, as on macOS, `maki serve` needs this. The directory must be yours and closed to everyone else (mode `700`), and Maki creates it that way if it is missing. `idle_timeout` is a duration like `"30m"` or `"8h"`. Once the daemon has had no client and no session for that long, it stops. Unset, it runs until `maki serve stop`. While it runs, the daemon holds a lock file beside the socket, `serve.sock.lock` for `serve.sock`. The daemon, `maki serve status|stop|restart`, `maki session list` and every client of the daemon (`maki attach`, `--remote` and `maki acp --attach`) run only the global `init.lua` to read this, with no plugins and with `--no-plugins` too, so they always agree on the socket. A client starts the daemon on this socket when none runs. See [Remote Sessions](/docs/remote/).

### `instructions`

Which instruction files Maki loads from each project directory. Read from the global `~/.config/maki/init.lua` only, since a project file that could pick its own instructions would be trusting itself.

`files` replaces the built-in list (`AGENTS.md`, `CLAUDE.md`, `.github/copilot-instructions.md`, and friends) with your own, in priority order. An empty list loads no project instruction files at all, and `AGENTS.local.md` still loads:

```lua
maki.setup({
    instructions = { files = { "CLAUDE.md" } },
})
```

`overrides` narrows it per checkout, for when one repository wants a different answer. Each entry matches a checkout by `path` (a glob against the project root, `~` included, like `trust.paths`) or by `remote` (a glob against every git remote URL of the project, normalized to `host/path`: `https://host/a/b.git` and `git@host:a/b.git` both become `host/a/b`). When both are set, both must match; an entry with neither matches every project. The first matching entry wins, and one that sets no `files` still ends the search, keeping the global `files`:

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

The Env column names the matching environment variable. For `enabled`, the exporters, `metrics_include_*`, `log_user_prompts`, `log_tool_details` and `content_max_length`, the variable wins. Every other field is passed to the OpenTelemetry SDK and wins over its variable. See [Telemetry](/docs/telemetry/) for the full picture.

## Plugins

The `plugins` table turns plugins on or off and passes options to them. All bundled plugins are on by default. Set `enabled = false` to turn one off.

A plugin that is off never loads, so its tool name is free for one of your own plugins to take. Permission rules are keyed by the tool name alone, and names such as `bash`, `write`, and `task` already have rules in maki. A plugin that takes one of them inherits those rules, together with any "always allow" you saved. Maki warns you at load when this happens.

Each plugin checks its own options at startup. A typo, a wrong type, or an unknown plugin name gives you a clear error right away.

The edit plugin's extra tools are options too: `plugins.edit = { multiedit = false, insert_lines = true }`. The old `tools` table is gone. If your config still uses it, Maki stops at startup and shows you the new form.

This table is for bundled plugins only. Your own plugins go in `~/.config/maki/lua/`, see [Plugins](/docs/plugins/).

```lua
maki.setup({
    plugins = {
        bash = { timeout_secs = 180 },
        websearch = { enabled = false },
    },
})
```

### `plugins.ask_notify`

| Field | Type | Default | Min | Description |
|-------|------|---------|-----|-------------|
| `ntfy_url` | string | `""` | - | ntfy topic URL to notify when a session waits on a permission prompt or question that no attached client can answer, like `https://ntfy.sh/my-secret-topic`. Anyone who knows the topic can read it, so pick a name that is hard to guess. A server on your LAN also needs its host in `net.allowed_private_hosts`. Nothing is sent until this or `webhook_url` is set. |
| `webhook_url` | string | `""` | - | URL to POST JSON to in the same case. The body is the data of the [`AskPending`](/docs/lua-api/#maki-api-create_autocmd) event: `session_id`, `id`, `kind`, and `tool` and `title` when known. |

### `plugins.bash`

| Field | Type | Default | Min | Description |
|-------|------|---------|-----|-------------|
| `background_log_bytes` | integer | `33554432` | 1024 | Size at which the output log of a command rotates to `.log.1`. A command gets a log once its output outgrows the reply or it moves to the background. Values above 1 GiB count as 1 GiB. |
| `background_on_timeout` | boolean | `false` | - | Move a command that hits its timeout to the background instead of killing it. Applies to the main agent while background tasks are on; elsewhere the command is killed. |
| `file_tool_note` | boolean | `false` | - | Start the reply with a note naming the file tool when a plain `cat`, `head`, `tail`, `sed -n`, `grep`, `rg`, `find` or `ls` did what that tool does, so the model stops using bash to read and search files. The command still runs. The note also shows under the command's output. |
| `max_output_bytes` | integer | - | - | Override `agent.max_output_bytes` for this tool. |
| `max_output_lines` | integer | - | - | Override `agent.max_output_lines` for this tool. |
| `timeout_secs` | integer | `120` | 5 | Kill the command after this many seconds. A call's `timeout` param overrides it. |

### `plugins.code_execution`

| Field | Type | Default | Min | Description |
|-------|------|---------|-----|-------------|
| `max_memory_mb` | integer | `50` | 10 | Memory limit for the Python sandbox (MB). |
| `max_output_bytes` | integer | - | - | Override `agent.max_output_bytes` for this tool. |
| `max_output_lines` | integer | - | - | Override `agent.max_output_lines` for this tool. |
| `timeout_secs` | integer | `30` | 5 | Script execution time budget in seconds; waiting on tool calls does not count. A call's `timeout` param overrides it. |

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
| `responses_api` | boolean | `false` | - | Use the Responses API (/v1/responses) instead of chat completions (/v1/chat/completions). Off by default while the path is still being tested. |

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
| `allow_background` | boolean | `true` | - | Expose a `background` input that pushes subagent results to the chat when they finish. |
| `allow_model` | boolean | `false` | - | Expose a `model` input that overrides the subagent model. Only enable if you trust callers to pick an exact model themselves. |
| `allow_model_tier` | boolean | `true` | - | Let the model pick the subagent's model tier. Off, the subagent runs on the session model, or the tier `default_tier` names. |
| `default_tier` | string | - | - | Model tier (`strong`, `medium` or `weak`) of a subagent whose task names none, capped at the session model's tier. Unset, it runs on the session model. |
| `keep_days` | integer | `7` | -1 | Days to keep the saved conversation of a failed or interrupted subagent, so it can be resumed. -1 keeps it forever. |
| `live` | boolean | `true` | - | Show what the subagent is doing on the task row while it runs. |
| `live_lines` | integer | `3` | 1 | Rows of the newest steps (tool calls, thoughts and the text the model wrote) the card shows while the subagent runs, in a batch too, plus a stats row once they fill it. Click a row to expand it. At most 12. |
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
| `searxng_base_url` | string | `""` | - | SearXNG instance URL; falls back to the `SEARXNG_BASE_URL` env var. A LAN instance also needs its host in `net.allowed_private_hosts`. Only this backend accepts websearch's `time_range` (day, week, month, or year); its `num_results` is capped by the instance page size. |

## Validation

If a value is below its minimum, Maki shows a `ConfigError` with the field name, value, and minimum.

## Directory layout

Maki follows platform directory conventions. On Linux and macOS that is XDG. On Windows, config, data, state, and logs all live under Roaming AppData (Windows has no separate state dir in this layout).

| Purpose | Linux / macOS | Windows |
|---------|---------------|---------|
| Config | `~/.config/maki/` | `%APPDATA%\maki\` |
| Data | `~/.local/share/maki/` | `%APPDATA%\maki\` |
| State | `~/.local/state/maki/` | `%APPDATA%\maki\` |
| Logs | `~/.local/logs/maki/` | `%APPDATA%\maki\` |
| Cache | `~/.cache/maki/` | `%LOCALAPPDATA%\maki\` |

Config holds `init.lua`, `permissions.toml`, `mcp.toml`, `providers.toml`, and `commands/`. State holds sessions, auth tokens, memories, plans, folder trust, and model-tier overrides. The install script puts the binary under `%LOCALAPPDATA%\maki` on Windows; that is separate from these runtime dirs.

`~/.maki/` (or `%USERPROFILE%\.maki\`) is the layout older versions used. Maki does not read it anymore.

### Moving from ~/.maki/

Maki moves `~/.maki/` into the locations above on the first start that finds it, before it reads or writes anything else, and shows where the files went. Files maki writes go to state. Your own files (`init.lua`, `lua/`, `permissions.toml`, `mcp.toml`, `providers.toml`, `.env`, `AGENTS.md`, `pack-lock.json`, `commands/`, `skills/`, `themes/` and `providers/`) go to config. Logs go to logs. Caches are rebuilt.

When both places hold the same file, folder trust and recent models are merged. For any other file maki keeps the copy written last and moves the other one to `~/.maki.bak/`. The exception is `permissions.toml`: older versions applied the one in `~/.config/maki/`, so that one stays.

Maki does not move a `~/.maki/` that is a symlink, because it most likely points into a dotfiles repository. Run the move yourself, or retry one that failed, with:

```
maki migrate xdg
```

## Personal Instructions

On top of the project instruction files Maki loads from the git root down to the cwd (`AGENTS.md`, `CLAUDE.md`, and friends; see [Context](/docs/context/#instruction-files)), you can add:

- `AGENTS.local.md` in any of those project directories for per-directory preferences (gitignored)
- `~/.config/maki/AGENTS.md` for preferences that apply to all projects
- `instructions.files` in the global `init.lua` to replace the project file list, scoped per checkout with `instructions.overrides` (see [`instructions`](#instructions))

All of these are added to the system prompt at the start of every session.

## Memory

The `memory` tool and `/memory` command store small Markdown notes under the state directory, scoped per project:

`…/state/maki/projects/<project-id>/memories/`

(Linux/macOS: `~/.local/state/maki/…`; Windows: `%APPDATA%\maki\…`). Use them for non-obvious gotchas and decisions that should survive across sessions. They are separate from skills and from `AGENTS.md`.

Related pages: [Skills](/docs/skills/), [CLI](/docs/cli/), [Providers](/docs/providers/#providers-toml).
