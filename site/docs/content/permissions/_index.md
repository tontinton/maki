+++
title = "Permissions"
weight = 6
[extra]
group = "Reference"
+++

# Permissions

Maki uses a permission system to decide what each tool is allowed to do and when to ask you first.

Whether a project's `.maki` configuration loads at all is a separate question,
answered once per folder. See [folder trust](/docs/folder-trust/).

## Rule Layers

Rules come from four layers:

1. **Session rules**, set during the current session. The TUI brings them back when you resume the session on the same machine
2. **Config rules**, loaded from the global and project `permissions.toml`
3. **Builtin rules**, the hardcoded defaults
4. **Plugin rules**, declared by plugins via [`maki.api.register_permission_rule`](/docs/lua-api/#maki-api-register_permission_rule)

A matching deny in any layer blocks the tool, so a config deny always beats a plugin allow.

If a plugin [rewrites a call](/docs/hooks/#tool-slots), the rules and the prompt see the rewritten call.

## Check Flow

For every tool call, each scope resolves like this:

```
tool call
    │
deny rule matches?  ── yes ──►  blocked. no exceptions
    │ no
allow rule matches? ── yes ──►  runs
    │ no
YOLO active?        ── yes ──►  runs
    │ no
plan file write?    ── yes ──►  runs
    │ no
    ▼
default: prompt / allow / deny
```

A plugin can answer the prompt in your place through the
[`permission.prompt` slot](/docs/hooks/#permission-prompt).

### Plan Mode

Plan mode changes the flow for two kinds of tools:

- **File-write tools** may only write the plan file. No rule and no YOLO opens another path.
- **MCP tools** ask unless an allow rule names that tool. YOLO, `default = "allow"` and rules for the whole server do not count.

`bash` follows the normal flow. The agent is told to only read with it, but a command that an allow rule or YOLO covers can still change files.

## Builtin Defaults

| Tool | Without a rule of yours |
|------|-------------------------|
| `write`, `edit`, `multiedit`, `edit_lines`, `insert_lines` | Run inside the directory Maki started in (`/cd` does not move it) and in the memory notes. Any other path prompts |
| `task` | Runs |
| `bash`, `websearch`, `webfetch`, MCP tools | Prompt, or follow your `default` |
| `read`, `list`, `glob`, `grep`, `index`, `memory`, `skill`, `todo_write` | Always run, on any path. **Rules for them have no effect** |

To block a tool from the last row, turn its plugin off in `init.lua` with `plugins.read = { enabled = false }`.

Writes to Maki's own config prompt even inside your project. That covers any `.maki` folder and the global config directory, because code there runs at startup and can allow tools. Answering "always" there allows that one file rather than its folder.

`batch` and `code_execution` run without a prompt of their own, and each tool they call is checked separately. Inside `code_execution`, `open()` counts as `read` or `write`. Creating a directory works only where `write` would run without a prompt.

## TOML Configuration

There are two permission files:

- **Global**: `~/.config/maki/permissions.toml`
- **Project**: `.maki/permissions.toml` in the active Git checkout, or in the
  working directory outside Git

Rules from both files apply together. Where both set a `default`, the project wins.
In a folder you have not [trusted](/docs/folder-trust/), only the project's `deny` lists apply.

```toml
default = "deny"

[bash]
allow = [
    "cargo *",
    "git *",
]
deny = [
    "rm *",
    "sudo *",
]

[webfetch]
allow = ["https://docs.rs/*"]

[mcp.deepwiki]
allow = ["search", "fetch"]
```

Each tool gets its own section with `allow` and `deny` lists of [scope patterns](#scope-patterns). To cover every call of a tool, write `allow = true` or `deny = true`. MCP sections take [tool names](#mcp-tool-permissions) instead.

> **Check your deny rules with `/permissions`.** When Maki starts or reloads, it names each file and key it cannot use. The UI shows a dialog, and `maki -p`, the SDK mode and ACP print to stderr. A session on another host tells it in the chat. `/permissions` shows the first mistake above the rules.
>
> - A file with a syntax error is skipped as a whole, deny rules included.
> - In a section with a wrong value, such as `deny = "rm *"` without the brackets, only the deny rules Maki can read apply. Maki does not change such a section, so correct it by hand.
> - A misspelled key, such as `denny`, is ignored. Maki does not check the names of tools, so `[Bash]` applies to no built-in tool, without a warning.

### The `default` key

Controls what happens when no allow or deny rule matches: `"prompt"` (built-in default), `"deny"`, or `"allow"`. Set it globally or per tool:

```toml
default = "deny"

[bash]
default = "prompt"
allow = ["cargo *"]
```

Here `cargo` commands run, other `bash` commands prompt, and every other tool that would prompt is denied.

`default = "allow"` works only in the global file. In a project file Maki ignores it, so a repository cannot grant itself full access.

## Scope Patterns

A pattern is compared with the command for `bash`, the path for file-write tools, the URL for `webfetch`, and the query for `websearch`.

| Pattern | Matches |
|---------|--------|
| `*` or `**` | Any value |
| `prefix*` | Values starting with prefix |
| `cmd *` | Bare `cmd` or `cmd` plus args (`pwd *` matches `pwd` and `pwd -L`, not `pwdx`) |
| `dir/**` | `dir` itself or anything under it |
| `exact` | Exact match only |

A `*` works only at the end of a pattern. `git * --force` does not match `git push --force`, because a `*` in the middle is a plain character.

## MCP Tool Permissions

The server name goes in the section title, and the lists hold tool names:

```toml
[mcp.deepwiki]
allow = ["search", "fetch"]

[mcp.github]
deny = ["admin_delete"]

[mcp.lean-lsp]
allow = ["*"]                   # every tool on this server
```

`default` works here too, for the tools no list names.

Server names may hold letters, digits and hyphens. Tool names may also hold underscores. Maki skips a rule with any other name and shows a warning, while the other rules of the section still apply. `allow = true` and `deny = true` do not work here, so write `["*"]`.

## Permission Prompts

| Key | Action |
|-----|--------|
| `y` | Allow once |
| `s` | Allow for this session |
| `a` | Always allow for this project, saved to `.maki/permissions.toml` |
| `A` | Always allow globally, saved to `~/.config/maki/permissions.toml` |
| `n` | Deny once. You can type a reason for the agent, then press `Enter` |
| `d` | Always deny for this project |
| `D` | Always deny globally |

`s`, `a`, `A`, `d` and `D` ask for a second key: `Enter` or `y` confirms, any other key cancels.

In a folder you have not [trusted](/docs/folder-trust/#in-an-untrusted-folder),
`a` and `d` last for the session.

When nobody can answer, a call that would prompt is denied. This happens with
`maki -p` and in [background subagents](/docs/lua-api/#maki-agent-session) that a
plugin starts. Add allow rules for what they need. A session in a
[host](/docs/remote/#what-goes-on-without-you) waits for a client instead.

In ACP clients, "Allow always" lasts for the session. "Reject always" is saved
for the project, or reads "Reject for this session" in an untrusted folder.

### Scope Generalization

Allowing for the session or for longer saves a wider scope than the call you saw:

| Tool | You allow | Saved rule |
|------|-----------|------------|
| `bash` | `cargo test --all` | `cargo *` |
| File-write tools | `/path/to/file.rs` | `/path/to/**` |
| MCP tools | one call | Every call of that tool |
| `webfetch`, `websearch` | a URL or query | Exactly that URL or query |

A deny is saved as it is: `d` on `rm -rf build` blocks only `rm -rf build`. To block every `rm`, write `rm *` in `permissions.toml`. MCP is the exception, where a saved deny blocks the whole tool.

## Viewing and Removing Rules

`/permissions` lists the session, project, and global rules. A [`default`](#the-default-key) shows as `default` or `bash default`, unless it is `"prompt"`. Builtin and plugin rules are not listed. Select a rule and press `Ctrl+D` twice to remove it.

- The list shows the rules that apply now. If you edit a `permissions.toml` by hand, run `/reload` to apply it.
- If a file breaks while Maki runs, the rules it loaded stay in force. After a `/reload` only its deny rules do, until Maki can read the file again.
- `/reload` applies the rules in the files even when it falls back to the previous config because of a broken `init.lua`. Then the deny rules from before stay for any mistake in a permissions file.
- To change a `default` of a tool or of all tools, edit the file. It cannot be removed in the list.
- Removing a project or global rule edits its `permissions.toml`. The rule is gone at once in every open tab, and running work goes on.
- A session stores a copy of each deny you saved from its prompts. Sessions from Maki v0.8.3 or older also store the allows. If a removed rule comes back when you resume such a session, it is listed as a session rule and you can remove it there.
- In an untrusted folder the project's deny rules are listed read-only.

## YOLO Mode

YOLO mode skips the prompts. Toggle it with `/yolo`, or start with `--yolo`. The status bar shows `[yolo]` while it is on.

Deny rules still apply. Two kinds of calls still ask: MCP tools in [plan mode](#plan-mode), and calls that a [plugin sends to you](/docs/hooks/#asking-the-user).

`/yolo` is stored with the session, so the TUI resumes it the same way. `--yolo` only sets the starting value for sessions you never toggled. In a [remote session](/docs/remote/#what-differs-from-a-local-session) and in an editor YOLO never comes back by itself.

To start in YOLO mode every time:

```lua
-- ~/.config/maki/init.lua
maki.setup({
    always_yolo = true,
})
```

## Bash Command Parsing

Maki splits a line into its commands and checks each one. `cd /tmp && cargo test` needs both `cd` and `cargo` to be allowed.

An allow rule covers the rest of the command, redirects included. `echo *` also allows `echo x > ~/.bashrc`.

A loop, an `if` or a `{ ... }` block counts as one command. With `cargo *` allowed, `for p in a b; do cargo test -p $p; done` still prompts.

### Lines That Allow Rules Cannot Cover

Maki cannot tell for sure what these lines run, so no allow rule covers them, not even `*`. They prompt, or follow your `default`, and run under YOLO:

- Command substitution: `$(...)`, backticks
- Process substitution: `<(...)`, `>(...)`
- Subshells: `(...)`
- Arithmetic expansion: `$((...))`
- A heredoc with a pipe, `&&` or `||` on its first line: `cat <<EOF | sh`
- Quotes that Maki and Bash may read differently: `"${x:-'...'}"`, `$'it\'s'`

An "always" answer does not help here. It saves a rule such as `echo *`, and the next `echo $(...)` prompts again.

### What a Deny Rule Misses

Deny rules also look inside loops, blocks and the lines above, with YOLO on too. `deny = ["rm *"]` blocks `for f in *; do rm "$f"; done` and `echo $(rm x)`.

A pattern matches from the start of a command, so **`rm *` does not stop an `rm` that another command starts**. Each form needs its own rule:

| Command | Rule that blocks it |
|---------|------|
| `sudo rm x` | `sudo *` |
| `bash -c "rm x"` | `bash -c *` |
| `find . \| xargs rm` | `xargs *` |
| `/bin/rm x` | `/bin/rm *` |
| `FOO=1 rm x` | `FOO=*`, for this variable only |

A deny list cannot name every form. To limit what the agent may run, set `default = "deny"` and list the commands you allow. A line with a syntax error is checked only for the commands Maki could find in it.

## Plugin Permissions

Lua plugins have a separate, unrelated gate. A `plugin.toml` manifest next to the Lua file controls which gated `maki.*` APIs it may call. No manifest means every gated call is denied, including for your own `init.lua`. The [Lua API reference](/docs/lua-api/#plugin-permissions) documents the manifest and lists every permission.

A `plugin.toml` you write grants everything it does not set to `false`, so an empty file grants everything.

These permissions limit which `maki.*` APIs a file reaches. They do not sandbox it, so [trust a folder](/docs/folder-trust/) only when you trust its Lua code.

Plugins that read or change the chat input need more permissions, see [chat input](/docs/lua-api/#chat-input).

### Session permissions

Three keys cover the session APIs:

| Key | Needed to | Examples |
|-----|-----------|----------|
| `session_read` | read what the conversation or the chat input says | `maki.session.export`, `maki.session.messages`, `maki.ui.input` |
| `session_write` | add, remove or create conversation content | `new`, `prompt`, `notify`, `delete`, `maki.task.remove` |
| `session_settings` | change how a session runs | `set_mode`, `set_title`, `maki.model.set` |

`maki.session.read`, `list`, `live`, `current` and `focus` need none of them. A call that also starts a turn, such as `prompt`, needs `agent` as well. For `maki.api.run_command`, the [commands page](/docs/commands/#plugin-access) lists what each command needs.

Without `session_read`, a plugin still receives [events](/docs/lua-api/#maki-api-create_autocmd), but without their conversation text. Maki warns once per plugin and event.

A layer on a tool call or on `permission.prompt` needs session permissions and the tool's own capability, see the [price table](/docs/hooks/#rules).

### Plugin egress: net_hosts

`net = true` lets a plugin reach any public host. `net_hosts` in the same
table narrows that to an allowlist:

```toml
# plugin.toml
[permissions]
net = true
net_hosts = ["api.acme.com", "*.acme.dev", "127.0.0.1:7777"]
```

| Pattern | Allows |
|---------|--------|
| `api.acme.com` | That host, on every port |
| `*.acme.dev` | `api.acme.dev`, but not `acme.dev` itself |
| `api.acme.com:443`, `*.acme.dev:8443`, `[::1]:7777` | That port only |

An empty list reaches no host at all. Maki ignores a pattern it cannot read, such as a bare `*`, and logs a warning.

The list also covers the `base_url` of any [provider the plugin registers](/docs/providers/#plugin-providers), so an auth hook cannot send credentials to a host the manifest does not name. A plugin that calls `maki.provider.register` must declare a non-empty list.

`maki.net.connect` opens raw TCP and only reaches hosts in `net_hosts`, so `net = true` alone is not enough for it. A loopback or LAN address also needs [`net.allowed_private_hosts`](#network-addresses).

## Network Addresses

`webfetch`, `websearch` and plugins that call `maki.net` cannot reach private, loopback or link-local addresses, even through a redirect. The model picks these URLs, so a page it reads could otherwise talk it into fetching `http://169.254.169.254/` or an admin panel on your LAN.

To reach a service on your own machine or network, list it in [`net.allowed_private_hosts`](/docs/configuration/#net).

A provider plugin may call its own origin without this check when the origin is a built-in default or one you set with `<SLUG>_BASE_URL` or `providers.toml`. A `base_url` that a third-party plugin declares is still checked.

### Proxies

Maki reads `HTTPS_PROXY`, `ALL_PROXY` and `NO_PROXY` in either case, and lowercase `http_proxy` for plain `http://`.

In a sandbox that blocks DNS, the proxy resolves the names. This does not work with `socks4://` and `socks5://`, so use `socks4a://` or `socks5h://` there. `maki.net.connect` skips the proxy.
