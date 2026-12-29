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
        description: "Thinking level, with the same values as `always_thinking`",
    },
    ConfigField {
        name: "context_window",
        ty: "u32",
        default: ConfigValue::Str("none"),
        min: None,
        env: None,
        description: "Context window in tokens. Under a provider key it can only lower a model's window. See [window size](/docs/context/#window-size)",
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

fn write_model_filter(out: &mut String) {
    writeln!(
        out,
        "`allowed_models` and `excluded_models` apply everywhere a model can be \
         picked, subagents included. `*` also matches `/`, so `opencode/*` \
         covers nested model ids. A project list replaces the global one, and \
         `{{}}` clears it.\n"
    )
    .unwrap();
}

fn write_provider_models_section(out: &mut String) {
    writeln!(out, "### `provider.models`\n").unwrap();
    writeln!(
        out,
        "Settings for one model, or for every model of a provider. The key is \
         a `provider/model-id` or a provider slug:\n"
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
            [\"anthropic/claude-sonnet-4-6\"] = {{ thinking = \"medium\", context_window = 100000 }},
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
        "The thinking level comes from the first of these that is set:\n\n\
         1. `/thinking` in the current session\n\
         2. The entry for the model\n\
         3. The entry for its provider\n\
         4. `always_thinking`\n\
         5. The last `/thinking` level from an earlier session\n"
    )
    .unwrap();
    writeln!(
        out,
        "Global and project entries for the same key are merged field by field.\n"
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
        "A theme that leaves these `[ui]` keys out gets the default:\n\n\
         | Key | Styles | Default |\n\
         |-----|--------|---------|\n\
         | `user_text` | Body of your messages | `assistant` |\n\
         | `user_bg` | Full-width background behind your messages | none |\n\
         | `diff_old_sign`, `diff_new_sign` | Diff signs | `diff_old`, `diff_new` |\n\
         | `diff_old_line_nr`, `diff_new_line_nr` | Diff gutters | `diff_line_nr` |\n\n\
         ```toml\n\
         # themes/<name>.toml\n\
         [ui]\n\
         user = {{ fg = \"blue\" }}\n\
         user_text = {{ fg = \"foreground\" }}\n\
         user_bg = {{ bg = \"#1d2021\" }}\n\
         ```\n\n\
         `user` is the `you> ` prefix. `cursor` colors the caret in pickers, \
         while the chat input uses your terminal's own cursor.\n"
    )
    .unwrap();
    writeln!(
        out,
        "A color can be a hex value, a number from `0` to `255` for a palette \
         entry, or one of these names: `default`, `black`, `red`, `green`, \
         `yellow`, `blue`, `magenta`, `cyan`, `gray`, `light-red`, \
         `light-green`, `light-yellow`, `light-blue`, `light-magenta`, \
         `light-cyan`, `light-gray`, and `white`. `default` is the terminal \
         default. Names and numbers follow the palette your terminal defines, \
         so they stay correct where hex colors do not, such as nested tmux \
         over SSH.\n"
    )
    .unwrap();
    writeln!(
        out,
        "In a terminal without 24-bit color, Maki uses the closest of the 256 \
         classic colors. If it detects your terminal wrong, set \
         `MAKI_TRUECOLOR=1` or `MAKI_TRUECOLOR=0`.\n"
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
         whatever it resolves to. A range also lets through every name that \
         resolves into it, so keep ranges as small as the service needs. \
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
        "Where [`maki serve`](/docs/remote/) listens and when it stops by \
         itself. Read from the global `~/.config/maki/init.lua` only:\n"
    )
    .unwrap();
    writeln!(
        out,
        "```lua\nmaki.setup({{\n    serve = {{\n        socket = \"~/.local/state/maki-serve/serve.sock\",\n        idle_timeout = \"8h\",\n    }},\n}})\n```\n"
    )
    .unwrap();
    writeln!(
        out,
        "| Key | Default | Meaning |\n\
         |-----|---------|---------|\n\
         | `socket` | `$XDG_RUNTIME_DIR/maki/serve.sock` | Absolute path, `~/` allowed. Set it where `XDG_RUNTIME_DIR` is unset, as on macOS. The directory must be yours with mode `700`, and Maki creates it if it is missing |\n\
         | `idle_timeout` | none | How long the daemon stays up with no client and no session, like `\"30m\"`. Unset, it runs until `maki serve stop` |\n\n\
         The daemon and all its clients read this from the global `init.lua` \
         without loading plugins, so they agree on the socket.\n"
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
        "Which [instruction files](/docs/context/#instruction-files) Maki loads \
         from each project directory. Read from the global \
         `~/.config/maki/init.lua` only.\n"
    )
    .unwrap();
    writeln!(
        out,
        "`files` replaces the built-in list with your own, in priority order. \
         With an empty list only `AGENTS.local.md` still loads from the \
         project:\n"
    )
    .unwrap();
    writeln!(
        out,
        "```lua\nmaki.setup({{\n    instructions = {{ files = {{ \"CLAUDE.md\" }} }},\n}})\n```\n"
    )
    .unwrap();
    writeln!(
        out,
        "`overrides` sets another list for some checkouts. The first entry that \
         matches wins:\n"
    )
    .unwrap();
    writeln!(
        out,
        "```lua\nmaki.setup({{\n    instructions = {{\n        overrides = {{\n            {{ remote = \"github.com/example/*\", files = {{}} }},\n            {{ path = \"~/src/secret\", files = {{ \"CLAUDE.md\" }} }},\n        }},\n    }},\n}})\n```\n"
    )
    .unwrap();
    writeln!(
        out,
        "| Key | Matches |\n\
         |-----|---------|\n\
         | `path` | Glob against the project root, `~` included |\n\
         | `remote` | Glob against every git remote, written as `host/path`. `git@host:a/b.git` and `https://host/a/b.git` both become `host/a/b` |\n\n\
         An entry with both keys must match both, and an entry with neither \
         matches every project. A matching entry without `files` keeps the \
         global list.\n"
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
         over its variable. See [Telemetry](/docs/telemetry/).\n"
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

Settings go in `init.lua`, a Lua script that calls `maki.setup()` once. Two files are read, both optional:

- **Global**: `~/.config/maki/init.lua`
- **Project**: `.maki/init.lua` in the active Git checkout, or in the working
  directory outside Git

Project settings override global ones. A project `init.lua` runs only once you
trust that folder, see [Folder Trust](/docs/folder-trust/).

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

All fields are optional. A typo in a field name is an error at startup.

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
    write_model_filter(&mut out);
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
        "The `plugins` table passes options to bundled plugins and installed \
         [packages](/docs/packages/), and turns them on or off. All are on by \
         default. Your own plugins go in `~/.config/maki/lua/`, see \
         [Plugins](/docs/plugins/).\n"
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

    writeln!(
        out,
        "When you turn a plugin off, one of your own plugins can take its tool \
         name. Permission rules are keyed by that name, so your tool inherits \
         the built-in rules for names such as `bash` and `write`, and any \
         \"always allow\" you saved. Maki warns you at load.\n"
    )
    .unwrap();

    write_plugin_options(&mut out, &collect_plugin_options());

    writeln!(
        out,
        "\
## Directory layout

| Purpose | Linux / macOS | Windows | Holds |
|---------|---------------|---------|-------|
| Config | `~/.config/maki/` | `%APPDATA%\\maki\\` | `init.lua`, `permissions.toml`, `mcp.toml`, `providers.toml`, `AGENTS.md`, `commands/`, `skills/`, `themes/`, `lua/` |
| Data | `~/.local/share/maki/` | `%APPDATA%\\maki\\` | |
| State | `~/.local/state/maki/` | `%APPDATA%\\maki\\` | Sessions, auth tokens, memories, plans, folder trust, model tiers |
| Logs | `~/.local/logs/maki/` | `%APPDATA%\\maki\\` | |
| Cache | `~/.cache/maki/` | `%LOCALAPPDATA%\\maki\\` | |

### Moving from ~/.maki/

Older versions kept everything in `~/.maki/` (`%USERPROFILE%\\.maki\\` on Windows). Maki moves it into the locations above on the first start that finds it, and shows where the files went.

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

Related pages: [Skills](/docs/skills/), [CLI](/docs/cli/), [Providers](/docs/providers/#providers-toml)."
    )
    .unwrap();

    out
}
