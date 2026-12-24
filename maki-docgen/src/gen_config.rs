use std::fmt::Write;

use maki_config::{
    AgentConfig, ConfigField, ConfigValue, DEFAULT_MAX_LOG_FILES, DEFAULT_MAX_OUTPUT_LINES,
    NetConfig, ProviderConfig, StorageConfig, TOP_LEVEL_FIELDS, TelemetryConfig, ToolOutputLines,
    UiConfig,
};
use maki_lua::PluginOptionSpecs;

use crate::gen_folder_trust::POLICY_EXAMPLE;
use crate::gen_tools::SECTIONS as TOOL_SECTIONS;
use crate::lua_util::{builtin_host, in_registration_window};

const OTHER_FIELD: &str = "other";
const OTHER_TOOLS: &str = "Every other tool, MCP tools included";
/// Fixed so the generated docs don't depend on the build machine's OS.
const EXAMPLE_MOUSE_SCROLL_LINES: u32 = 5;

/// The two keys a `provider.models` entry takes. The table itself is a map,
/// which `write_table` cannot describe, so the section is prose around it.
const PROVIDER_MODEL_FIELDS: &[ConfigField] = &[
    ConfigField {
        name: "thinking",
        ty: "bool | string",
        default: ConfigValue::Str("none"),
        min: None,
        env: None,
        description: "Level the session opens with: true/\"adaptive\", false/\"off\", \"minimal\" to \"max\", or a token budget. Beats `always_thinking` and the level a previous `/thinking` left",
    },
    ConfigField {
        name: "context_window",
        ty: "u32",
        default: ConfigValue::Str("none"),
        min: None,
        env: None,
        description: "Window for that model in tokens. Beats a `context_window` in `providers.toml`. Under a provider key it only ever lowers, so name the model to raise one",
    },
];

type ExtraColumn = (&'static str, fn(&ConfigField) -> String);

fn write_table(out: &mut String, fields: &[ConfigField]) {
    let extra: Option<ExtraColumn> = if fields.iter().any(|f| f.env.is_some()) {
        Some(("Env", |f| {
            f.env.map_or("-".to_string(), |e| {
                e.split(", ")
                    .map(|v| format!("`{v}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            })
        }))
    } else if fields.iter().any(|f| f.min.is_some()) {
        Some(("Min", |f| f.min.map_or("-".to_string(), |v| v.to_string())))
    } else {
        None
    };

    let (header, rule) = extra.map_or((String::new(), ""), |(name, _)| {
        (format!(" {name} |"), "-----|")
    });
    writeln!(out, "| Field | Type | Default |{header} Description |").unwrap();
    writeln!(out, "|-------|------|---------|{rule}-------------|").unwrap();
    for f in fields {
        let cell = extra.map_or(String::new(), |(_, cell)| format!(" {} |", cell(f)));
        writeln!(
            out,
            "| `{name}` | {ty} | `{default}` |{cell} {desc} |",
            name = f.name,
            ty = escape_pipes(f.ty),
            default = f.default.format_default(),
            desc = f.description,
        )
        .unwrap();
    }
}

fn escape_pipes(ty: &str) -> String {
    ty.replace('|', "\\|")
}

fn write_section(out: &mut String, section: &str, fields: &[ConfigField]) {
    writeln!(out, "### `{section}`\n").unwrap();
    write_table(out, fields);
    writeln!(out).unwrap();
}

fn write_provider_models_section(out: &mut String) {
    writeln!(out, "### `provider.models`\n").unwrap();
    writeln!(
        out,
        "A default for one model or for every model of one provider. A key is \
         a provider slug or a qualified `provider/model-id` spec, and an exact \
         spec wins over the slug for its provider:\n"
    )
    .unwrap();
    writeln!(
        out,
        "\
```lua
maki.setup({{
    provider = {{
        models = {{
            anthropic = {{ thinking = \"high\" }},
            [\"anthropic/claude-opus-4-5\"] = {{ thinking = \"xhigh\", context_window = 400000 }},
        }},
    }},
}})
```
"
    )
    .unwrap();
    write_table(out, PROVIDER_MODEL_FIELDS);
    writeln!(out).unwrap();
    writeln!(
        out,
        "`thinking` sets the level a session opens with. It beats \
         `always_thinking` and the level a previous `/thinking` left, and a \
         `/thinking` you run in that session beats it.\n"
    )
    .unwrap();
    writeln!(
        out,
        "`context_window` states the window for that model. A `providers.toml` \
         model row beats the entry for the provider, so `/context model` keeps \
         working beside a slug entry. Under a provider key the window only ever \
         lowers, since a number written for one large model must not hand a \
         smaller one a limit it cannot serve. Name the model to raise one. A \
         session cap from `/context` lowers further still. See [window \
         size](/docs/context/#window-size).\n"
    )
    .unwrap();
    writeln!(
        out,
        "A project `init.lua` adds its own models beside the global ones, and \
         an entry for a key both files set fills in only the fields it names.\n"
    )
    .unwrap();
}

fn write_plugin_options(out: &mut String, specs: &PluginOptionSpecs) {
    for (plugin, options) in specs {
        writeln!(out, "### `plugins.{plugin}`\n").unwrap();
        writeln!(out, "| Field | Type | Default | Min | Description |").unwrap();
        writeln!(out, "|-------|------|---------|-----|-------------|").unwrap();
        for o in options {
            let default = o
                .default
                .as_ref()
                .map_or("-".to_string(), |d| format!("`{d}`"));
            let min = o.min.map_or("-".to_string(), |m| m.to_string());
            writeln!(
                out,
                "| `{name}` | {ty} | {default} | {min} | {desc} |",
                name = o.name,
                ty = o.ty,
                desc = o.desc,
            )
            .unwrap();
        }
        writeln!(out).unwrap();
    }
}

fn collect_plugin_options() -> PluginOptionSpecs {
    let host = in_registration_window(builtin_host);
    let specs = host.plugin_options().expect("collecting plugin options");
    assert!(
        !specs.is_empty(),
        "no plugin declared options; the plugins reference would be empty"
    );
    specs
}

fn write_theme_section(out: &mut String) {
    writeln!(out, "### `ui.theme`\n").unwrap();
    writeln!(
        out,
        "Name of the color theme to load at startup, overriding the theme you \
         last picked interactively. If unset, Maki keeps your last selection \
         (the built-in default on first run). An unknown name is ignored with \
         a warning.\n"
    )
    .unwrap();
    writeln!(
        out,
        "To match a light or dark terminal, give a theme for each:\n\n\
         ```lua\n\
         theme = {{ light = \"catppuccin_latte\", dark = \"catppuccin_macchiato\" }}\n\
         ```\n\n\
         Maki asks the terminal for its background color once at startup, and \
         uses `dark` if it gets no answer. Restart Maki after your terminal \
         switches between light and dark.\n"
    )
    .unwrap();
    let names = maki_ui::BUNDLED_THEMES
        .iter()
        .map(|t| format!("`{}`", t.name))
        .collect::<Vec<_>>()
        .join(", ");
    writeln!(out, "Available themes: {names}.\n").unwrap();
    writeln!(
        out,
        "You can add your own themes too. Drop a `<name>.toml` file into \
         `themes/` inside your Maki config directory, for example \
         `~/.config/maki/themes/`. If it reuses a built-in name, yours wins.\n"
    )
    .unwrap();
    writeln!(
        out,
        "User messages use `user` for the `you> ` prefix, `user_text` for the \
         body, and `user_bg` for the full-width background behind both. \
         `user_text` defaults to `assistant`, and `user_bg` to no background.\n\n\
         ```toml\n\
         # themes/<name>.toml\n\
         [ui]\n\
         user = {{ fg = \"blue\" }}\n\
         user_text = {{ fg = \"foreground\" }}\n\
         user_bg = {{ bg = \"#1d2021\" }}\n\
         ```\n"
    )
    .unwrap();
    writeln!(
        out,
        "Diff signs use `diff_old_sign` and `diff_new_sign`, which default to \
         `diff_old` and `diff_new`. These styles are applied after `code_block`, \
         so their properties take precedence. Diff gutters use \
         `diff_old_line_nr` and `diff_new_line_nr`, which default to \
         `diff_line_nr`.\n"
    )
    .unwrap();
    writeln!(
        out,
        "The chat input uses your terminal's own cursor, in its shape and \
         colors. The search, file, list and login pickers paint their caret \
         with `cursor`.\n"
    )
    .unwrap();
    writeln!(
        out,
        "Themes use 24-bit colors by default, but not every terminal can show \
         them. Maki checks the environment, terminfo, and the terminal itself, \
         and when truecolor is missing it quietly falls back to the closest of \
         the 256 classic terminal colors. If detection gets it wrong, set \
         `MAKI_TRUECOLOR=1` to force truecolor or `MAKI_TRUECOLOR=0` to force \
         the fallback.\n"
    )
    .unwrap();
    writeln!(
        out,
        "Theme files can also name terminal colors instead of giving hex \
         values, using the same names as Helix: `default`, `black`, `red`, \
         `green`, `yellow`, `blue`, `magenta`, `cyan`, `gray`, `light-red`, \
         `light-green`, `light-yellow`, `light-blue`, `light-magenta`, \
         `light-cyan`, `light-gray`, and `white`. Write them exactly as \
         listed. `lightgray`, `light_gray` and `LIGHT-GRAY` are all rejected. \
         `default` means the terminal default. Maki also takes a number from \
         `0` to `255` to pick a palette entry by index, which Helix does \
         not.\n"
    )
    .unwrap();
    writeln!(
        out,
        "These work everywhere a hex value does, including syntax \
         highlighting scopes, so a theme can be written entirely against the \
         palette your terminal already defines. Maki passes them through as \
         palette references rather than resolving them to RGB, so the colors \
         stay correct in terminals that mangle truecolor, such as nested tmux \
         over ssh.\n"
    )
    .unwrap();
}

fn write_net_section(out: &mut String) {
    write_section(out, "net", NetConfig::FIELDS);
    writeln!(
        out,
        "`maki.net` refuses private, loopback and metadata addresses, because \
         the model picks the URLs. List a host here to let it through:\n"
    )
    .unwrap();
    writeln!(
        out,
        "\
```lua
maki.setup({{
    net = {{
        allowed_private_hosts = {{ \"localhost:8080\", \"nas.lan\", \"10.0.0.0/8\" }},
    }},
}})
```\n"
    )
    .unwrap();
    writeln!(
        out,
        "An entry with no port covers every port. A name you list is allowed \
         whatever it resolves to. A name you did not list stays blocked when \
         DNS lands it on a private address, unless that address falls in a \
         range you allowed, so keep ranges as small as the service needs. \
         Every redirect hop is checked against the same list. \
         [Permissions](/docs/permissions/#network-addresses) covers what the \
         guard protects.\n"
    )
    .unwrap();
}

/// `paths` is a `Vec<String>`, which the `ConfigValue` table cannot describe,
/// so this section is prose like `net.allowed_private_hosts`.
fn write_trust_section(out: &mut String) {
    writeln!(out, "### `trust`\n").unwrap();
    writeln!(
        out,
        "Answers the folder trust question in advance. Read from the global \
         `~/.config/maki/init.lua` only, since a project file that could set \
         it would be trusting itself:\n"
    )
    .unwrap();
    writeln!(out, "{POLICY_EXAMPLE}\n").unwrap();
    writeln!(
        out,
        "`paths` is a list of globs matched against the project root, empty by \
         default. `prompt` is a bool, `true` by default. Setting it to `false` \
         drops the startup card and leaves the folder restricted unless a \
         `paths` entry matches. \
         [Folder Trust](/docs/folder-trust/#trust-policy) covers glob syntax \
         and which run modes apply the policy.\n"
    )
    .unwrap();
}

/// Both values are strings the `ConfigValue` table cannot describe, so this
/// section is prose like `trust`.
fn write_serve_section(out: &mut String) {
    writeln!(out, "### `serve`\n").unwrap();
    writeln!(
        out,
        "Where `maki serve` listens and when it stops by itself. Read from \
         the global `~/.config/maki/init.lua` only, since a project file that \
         could move the socket would send clients to a daemon of its choosing:\n"
    )
    .unwrap();
    writeln!(
        out,
        "```lua\nmaki.setup({{\n    serve = {{\n        socket = \"~/.local/state/maki-serve/serve.sock\",\n        idle_timeout = \"8h\",\n    }},\n}})\n```\n"
    )
    .unwrap();
    writeln!(
        out,
        "`socket` is an absolute path, `~/` allowed. Unset, it is \
         `$XDG_RUNTIME_DIR/maki/serve.sock`. Maki never falls back to a shared \
         directory like `/tmp`, so where `XDG_RUNTIME_DIR` is unset, as on \
         macOS, `maki serve` needs this. The directory must be yours and closed \
         to everyone else (mode `700`), and Maki creates it that way if it is \
         missing. `idle_timeout` is a duration like `\"30m\"` or `\"8h\"`. Once \
         the daemon has had no client and no session for that long, it stops. \
         Unset, it runs until `maki serve stop`. While it runs, the daemon \
         holds a lock file beside the socket, `serve.sock.lock` for `serve.sock`. \
         The daemon, `maki serve status|stop|restart`, `maki session list` and \
         every client of the daemon (`maki attach`, `--remote` and `maki acp \
         --attach`) run only the global `init.lua` to read this, with no \
         plugins and with `--no-plugins` too, so they always agree on the \
         socket. A client starts the daemon on this socket when none runs. \
         See [Remote Sessions](/docs/remote/).\n"
    )
    .unwrap();
}

/// `files` is a list of file names and `overrides` a list of tables, which
/// the `ConfigValue` table cannot describe, so these sections are prose like
/// `trust`.
fn write_instructions_section(out: &mut String) {
    writeln!(out, "### `instructions`\n").unwrap();
    writeln!(
        out,
        "Which instruction files Maki loads from each project directory. Read \
         from the global `~/.config/maki/init.lua` only, since a project file \
         that could pick its own instructions would be trusting itself.\n"
    )
    .unwrap();
    writeln!(
        out,
        "`files` replaces the built-in list (`AGENTS.md`, `CLAUDE.md`, \
         `.github/copilot-instructions.md`, and friends) with your own, in \
         priority order. An empty list loads no project instruction files at \
         all, and `AGENTS.local.md` still loads:\n"
    )
    .unwrap();
    writeln!(
        out,
        "```lua\nmaki.setup({{\n    instructions = {{ files = {{ \"CLAUDE.md\" }} }},\n}})\n```\n"
    )
    .unwrap();
    writeln!(
        out,
        "`overrides` narrows it per checkout, for when one repository wants a \
         different answer. Each entry matches a checkout by `path` (a glob \
          against the project root, `~` included, like `trust.paths`) or by \
          `remote` (a glob against every git remote URL of the project, \
          normalized to `host/path`: `https://host/a/b.git` and \
          `git@host:a/b.git` both become `host/a/b`). When both are set, both \
          must match; an entry with neither matches every project. The first \
          matching entry wins, and one that sets no `files` still ends the \
          search, keeping the global `files`:\n"
    )
    .unwrap();
    writeln!(
        out,
        "```lua\nmaki.setup({{\n    instructions = {{\n        overrides = {{\n            {{ remote = \"github.com/example/*\", files = {{}} }},\n            {{ path = \"~/src/secret\", files = {{ \"CLAUDE.md\" }} }},\n        }},\n    }},\n}})\n```\n"
    )
    .unwrap();
}

fn write_telemetry_section(out: &mut String) {
    write_section(out, "telemetry", TelemetryConfig::FIELDS);
    writeln!(
        out,
        "The Env column names the matching environment variable. For \
         `enabled`, the exporters, `metrics_include_*`, \
         `log_user_prompts`, `log_tool_details` and `content_max_length`, \
         the variable wins. Every other field is passed to the OpenTelemetry SDK and wins \
         over its variable. See [Telemetry](/docs/telemetry/) for the full \
         picture.\n"
    )
    .unwrap();
}

fn write_tool_output_section(out: &mut String) {
    writeln!(out, "### `ui.tool_output_lines`\n").unwrap();
    writeln!(
        out,
        "Lines of output a tool call shows before it collapses. Click the call \
         to see all of it.\n\n\
         With 0 you see only the header. The read, index and list tools default \
         to 0, because their header already says how many lines or entries came \
         back. Errors and MCP tools still show their first line.\n"
    )
    .unwrap();
    let mut tools: Vec<&str> = TOOL_SECTIONS
        .iter()
        .flat_map(|(_, names)| *names)
        .copied()
        .collect();
    tools.sort_unstable();
    writeln!(out, "| Field | Default | Tools |").unwrap();
    writeln!(out, "|-------|---------|-------|").unwrap();
    for (field, default) in ToolOutputLines::FIELD_DEFAULTS {
        let covered = if *field == OTHER_FIELD {
            OTHER_TOOLS.to_owned()
        } else {
            tools
                .iter()
                .filter(|t| ToolOutputLines::field_for(t) == *field)
                .copied()
                .collect::<Vec<_>>()
                .join(", ")
        };
        writeln!(out, "| `{field}` | {default} | {covered} |").unwrap();
    }
    writeln!(out).unwrap();
}

pub fn generate() -> String {
    let mut out = String::with_capacity(4096);

    writeln!(
        out,
        "\
+++
title = \"Configuration\"
weight = 2
[extra]
group = \"Getting Started\"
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
maki.setup({{
    ui = {{
        splash_animation = true,
        mouse_scroll_lines = {mouse_scroll},
        theme = \"tokyonight\",
        tool_output_lines = {{
            bash = {tol_bash},
            read = {tol_read},
        }},
    }},
    agent = {{
        max_output_lines = {max_output_lines},
    }},
    provider = {{
        default_model = \"anthropic/claude-sonnet-4-6\",
        allowed_models = {{ \"anthropic/*\", \"openai/gpt-5\" }},
        excluded_models = {{ \"*/*-preview\" }},
    }},

    storage = {{
        max_log_files = {max_log_files},
    }},
    plugins = {{
        bash = {{ timeout_secs = 180 }},
        index = {{ max_file_size_mb = 4 }},
    }},
}})
```

All fields are optional. Typos in field names cause an error right away.

`provider.allowed_models` is a list of glob patterns for qualified `provider/model-id` specs. `*` also matches `/`, so `opencode/*` includes nested model IDs. When the list is empty or omitted, every model is allowed. `provider.excluded_models` removes matching models after that, so exclusions always win. A project list replaces the matching global list; omit it to inherit or use `{{}}` to clear it. The policy applies to selectors, CLI and API model changes, delegation, and `maki models`.

`maki.setup()` can only be called once per init.lua.

## Full Reference
",
        mouse_scroll = EXAMPLE_MOUSE_SCROLL_LINES,
        tol_bash = ToolOutputLines::DEFAULT.bash + 3,
        tol_read = ToolOutputLines::DEFAULT.read + 2,
        max_output_lines = DEFAULT_MAX_OUTPUT_LINES + 1000,
        max_log_files = DEFAULT_MAX_LOG_FILES / 2,
    )
    .unwrap();

    writeln!(out, "### Top-level\n").unwrap();
    write_table(&mut out, TOP_LEVEL_FIELDS);
    writeln!(out).unwrap();

    write_section(&mut out, "ui", UiConfig::FIELDS);
    write_theme_section(&mut out);
    write_tool_output_section(&mut out);
    write_section(&mut out, "agent", AgentConfig::FIELDS);
    write_section(&mut out, "provider", ProviderConfig::FIELDS);
    write_provider_models_section(&mut out);
    write_section(&mut out, "storage", StorageConfig::FIELDS);
    write_net_section(&mut out);
    write_trust_section(&mut out);
    write_serve_section(&mut out);
    write_instructions_section(&mut out);
    write_telemetry_section(&mut out);

    writeln!(out, "## Plugins\n").unwrap();
    writeln!(
        out,
        "The `plugins` table turns plugins on or off and passes options to \
         them. All bundled plugins are on by default. Set \
         `enabled = false` to turn one off.\n\n\
         A plugin that is off never loads, so its tool name is free for one \
         of your own plugins to take. Permission rules are keyed by the tool \
         name alone, and names such as `bash`, `write`, and `task` already \
         have rules in maki. A plugin that takes one of them inherits those \
         rules, together with any \"always allow\" you saved. Maki warns you \
         at load when this happens.\n\n\
         Each plugin checks its own options at startup. A typo, a wrong \
         type, or an unknown plugin name gives you a clear error right \
         away.\n\n\
         The edit plugin's extra tools are options too: \
         `plugins.edit = {{ multiedit = false, insert_lines = true }}`. \
         The old `tools` table is gone. If your config still uses it, \
         Maki stops at startup and shows you the new form.\n\n\
         This table is for bundled plugins only. Your own plugins go in \
         `~/.config/maki/lua/`, see [Plugins](/docs/plugins/).\n"
    )
    .unwrap();
    writeln!(
        out,
        "\
```lua
maki.setup({{
    plugins = {{
        bash = {{ timeout_secs = 180 }},
        websearch = {{ enabled = false }},
    }},
}})
```\n"
    )
    .unwrap();

    write_plugin_options(&mut out, &collect_plugin_options());

    writeln!(out, "## Validation\n").unwrap();
    writeln!(
        out,
        "If a value is below its minimum, Maki shows a `ConfigError` with the field name, \
         value, and minimum."
    )
    .unwrap();

    writeln!(
        out,
        "
## Directory layout

Maki follows platform directory conventions. On Linux and macOS that is XDG. On Windows, config, data, state, and logs all live under Roaming AppData (Windows has no separate state dir in this layout).

| Purpose | Linux / macOS | Windows |
|---------|---------------|---------|
| Config | `~/.config/maki/` | `%APPDATA%\\maki\\` |
| Data | `~/.local/share/maki/` | `%APPDATA%\\maki\\` |
| State | `~/.local/state/maki/` | `%APPDATA%\\maki\\` |
| Logs | `~/.local/logs/maki/` | `%APPDATA%\\maki\\` |
| Cache | `~/.cache/maki/` | `%LOCALAPPDATA%\\maki\\` |

Config holds `init.lua`, `permissions.toml`, `mcp.toml`, `providers.toml`, and `commands/`. State holds sessions, auth tokens, memories, plans, folder trust, and model-tier overrides. The install script puts the binary under `%LOCALAPPDATA%\\maki` on Windows; that is separate from these runtime dirs.

`~/.maki/` (or `%USERPROFILE%\\.maki\\`) is the layout older versions used. Maki does not read it anymore.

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

(Linux/macOS: `~/.local/state/maki/…`; Windows: `%APPDATA%\\maki\\…`). Use them for non-obvious gotchas and decisions that should survive across sessions. They are separate from skills and from `AGENTS.md`.

Related pages: [Skills](/docs/skills/), [CLI](/docs/cli/), [Providers](/docs/providers/#providers-toml)."
    )
    .unwrap();

    out
}
