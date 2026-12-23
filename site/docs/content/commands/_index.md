+++
title = "Commands"
weight = 8
[extra]
group = "Reference"
+++

# Commands

Type `/` in the input box to open the command palette.

## Built-in commands

| Command | Description |
|---------|-------------|
| `/compact` | Summarize and compact conversation history (optional guidance) |
| `/new` | Start a new session (! stops background tasks) |
| `/fork` | Fork this session and switch to the copy |
| `/help` | Show keybindings |
| `/usage` | Show token usage breakdown |
| `/queue` | Remove items from queue |
| `/model` | Switch model |
| `/theme` | Switch color theme |
| `/mcp` | Configure MCP servers |
| `/login` | Authenticate with an LLM provider |
| `/cd` | Change working directory |
| `/btw` | Ask a quick question (no tools, no history pollution) |
| `/yolo` | Toggle YOLO mode (skip all permission prompts) |
| `/fast` | Toggle fast mode (Anthropic Opus or Codex subscription models) |
| `/context` | Show or cap the context window (N: this session, model N: this model, default: clear) |
| `/workflow` | Toggle workflow mode (task callable inside code_execution) |
| `/exit` | Exit the application |
| `/reload` | Reload plugins and config (! stops background tasks) |
| `/trust` | Trust this folder: load its project config and save project answers |
| `/permissions` | View and remove permission rules |
| `/packupdate` | Update packages (++lockfile, ! skips review) |
| `/packdel` | Remove undeclared packages (++all, or a name) |
| `/memory` | View, edit, and delete memory files |
| `/rename` | Rename the current session |
| `/sessions` | Browse and switch sessions |
| `/tasks` | Browse and search tasks |
| `/thinking` | Extended thinking: pick an effort level, or set one directly |

## Sessions

Sessions run concurrently. `Ctrl+N` in `/sessions` starts a fresh session while the current one keeps working in the background, and `/sessions` shows the live status of each (working, needs input, idle) so you can jump between them. When a background session finishes or needs input, Maki flashes a note in the status bar. `/rename` renames the current session; in the session picker, `Ctrl+N` / `Ctrl+R` / `Ctrl+D` create, rename, and delete. Deleting the current session starts a fresh one and keeps the picker open. `/new` replaces the current session instead, which ends its turn and background tasks.

## Modes and toggles

- **`/yolo`**: skip permission prompts for this session (deny rules still apply). The toggle survives a resume, and `--yolo` only sets the starting value. Config: `always_yolo = true`.
- **`/thinking`**: extended thinking. Bare, or `Alt+T`, it opens a picker that shows what each level costs in tokens. With an argument it sets the level directly: `off`, `adaptive`, `default`, `minimal` to `max`, or a token budget. A model whose API has no adaptive mode does not offer `adaptive`. A session set to it shows and sends the level the provider uses instead. `default` states no level of Maki's own: the request leaves the reasoning field out and the provider decides. On the APIs where leaving the field out would mean no thinking it asks for adaptive instead. New sessions start at the last level you set, in `-p`, SDK and ACP too. Config: `always_thinking` pins a level.
- **`/fast`**: faster responses on Anthropic Opus, and on eligible Codex models when you sign in with a ChatGPT subscription. OpenAI API keys and every other model ignore it. Config: `always_fast = true`.
- **`/workflow`**: let `code_execution` call the `task` tool (and other workflow-only tools) from inside the Python sandbox. Config: `always_workflow = true`.
- **Plan / build**: not a slash command. Press `Tab` in the input to toggle plan mode (plan-file writes only).
- **`/reload`**: rebuild plugins and config without leaving the app.
- **`/btw`**: one-shot side question with no tools and no history pollution.
- **`/memory`**: open the memory file picker (view / edit / delete). See the `memory` tool under [Tools](/docs/tools/).

## Custom commands

You can define your own slash commands as Markdown files. Empty files are skipped.

### Discovery and priority

Later sources override earlier ones when the command **name** matches (the stem of the file, or `name` in frontmatter):

1. User config: `~/.config/maki/commands/`
2. User third-party: `~/.claude/commands/`
3. Project dirs, walking from the current working directory up to the nearest `.git` root. At each level: `.maki/commands/`, then `.claude/commands/`

Because the walk goes cwd → … → git root, a command at the **repository root overrides** the same name found only under a nested cwd. Project commands override user commands. Palette names are `/project:<name>` or `/user:<name>` depending on which scope won.

Skip all of the above with `--no-commands` (see [CLI](/docs/cli/)).

### Metadata

You can add optional metadata at the top of the file between `---` lines to set `name`, `description`, and `argument-hint`:

```markdown
---
description: Review code for issues
argument-hint: <file>
---
Review $ARGUMENTS and suggest improvements.
```

### Arguments

Use `$ARGUMENTS` in the command body. It gets replaced with whatever you type after the command name. The command is treated as accepting args if the body contains `$ARGUMENTS` or you set `argument-hint`.

For example, `/project:review main.rs` replaces `$ARGUMENTS` with `main.rs`.

## Aliasing commands

Prefer a different name for a command? `maki.api.run_command` runs any slash command exactly as typing it would, so an alias is a one-line handler in your `init.lua` instead of a reimplementation.

```lua
-- ~/.config/maki/init.lua
local aliases = {
    { name = "/clear", target = "/new", description = "Alias for /new" },
    { name = "/resume", target = "/sessions", description = "Alias for /sessions" },
}

for _, alias in ipairs(aliases) do
    maki.api.register_command({
        name = alias.name,
        description = alias.description,
        handler = function()
            local ok, err = maki.api.run_command(alias.target)
            if not ok then
                maki.ui.flash("could not run " .. alias.target .. ": " .. err)
            end
        end,
    })
end
```

Aliasing adds a name, so both stay in the palette. Any command works as a target, including MCP prompts and other plugins' commands. See [`maki.api.run_command`](/docs/lua-api/#maki-api-run_command) for matching and error handling, or [`maki.ui.action`](/docs/lua-api/#maki-ui-action) to bind a key instead of a name.

### What a plugin may run {#plugin-access}

`run_command` only runs what the calling plugin's grants cover. Your `init.lua` counts as a plugin, and its grants come from `~/.config/maki/plugin.toml` (see [plugin permissions](/docs/lua-api/#plugin-permissions)). Commands not listed here run for any plugin. A command sent with [`maki.ui.input_submit`](/docs/lua-api/#maki-ui-input_submit) follows the same rules.

- Needs `fs_read`, `fs_write`: `/memory`.
- Needs `fs_read`, `fs_write`, `net`, `run`, `env`, `agent`, `session_read`, `session_write`, `session_settings`: `/tasks`.
- Needs `agent`: `/btw`.
- Needs `agent`, `session_write`: `/compact`, custom commands, MCP prompts.
- Needs `session_write`: `/new`, `/fork`.
- Needs `session_write`, `session_settings`: `/rename`, `/sessions`.
- Needs `session_settings`: `/model`, `/cd`, `/fast`, `/context`, `/workflow`, `/thinking`.
- Needs what its owner holds: every other plugin command, as described below.
- Only when you type it: `/yolo`, `/trust`, `/permissions`, `/packupdate`, `/packdel`. These change permissions, folder trust, or installed packages.

A plugin command's handler runs with the grants of the plugin that registered it. The caller picks the arguments, so it must hold at least the same reach:

- Every permission the owner holds.
- Host access as wide as the owner's. A caller without `net_hosts` has it. A caller with a list needs the owner to have one too, and must contain each of its entries exactly as written, so `*.example.com` does not cover `api.example.com`.
- Its own provider on the address of each provider the owner registered. That address may be on your LAN, which `net_hosts` cannot grant.

A caller granted `run` skips both address checks, since a process it starts can reach any host.

Related: [CLI](/docs/cli/) for shell flags and subcommands, [Skills](/docs/skills/) for on-demand playbooks.