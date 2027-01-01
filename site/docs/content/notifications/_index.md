+++
title = "Notifications"
weight = 9
[extra]
group = "Reference"
+++

# Notifications

Maki notifies you when a session finishes or needs your input, so you can work
in another window. This is on by default.

A prompt that waits on you always notifies. That covers permissions, questions,
plans, package reviews and logins. A finished turn notifies once no background
task is left running, and only if you are not watching:

- If the terminal reports focus, you are watching while it has focus.
- Otherwise, you are watching for 30 seconds after your last input. This is the
  case on Windows, in GNU screen, and in [tmux](#tmux) without `focus-events`.

A finished turn shows up to 200 characters of the response, and that text can
stay in your operating system's notification history. Set `bell` or `off` if it
should not. Prompts only say what kind of input is needed, plus the tool name
for a permission.

## Configuration

Set `ui.notifications` in `~/.config/maki/init.lua`:

```lua
maki.setup({
  ui = {
    notifications = "auto",
  },
})
```

| Value | Behavior |
| --- | --- |
| `auto` | A notification from your terminal if Maki knows it supports them, the bell otherwise. |
| `osc9` | Always a notification from your terminal, sent as OSC 9. |
| `bell` | Always the terminal bell. Your terminal decides if that is a sound or a visual alert. |
| `notify` | A desktop notification from the machine that runs the TUI. That is yours with `maki --remote`, and the other one when you type `maki` inside ssh. Linux needs a D-Bus session bus. |
| `off` | No notifications. |

What `auto` does in each terminal:

| Terminal | Local | Over SSH |
| --- | --- | --- |
| Ghostty, Kitty, Rio | Notification | Notification, if `TERM` is still `xterm-ghostty`, `xterm-kitty` or `xterm-rio` |
| iTerm2 | Notification | Notification, if SSH forwards `LC_TERMINAL`, as many setups do |
| WezTerm, Warp | Notification | Bell, unless SSH forwards `TERM_PROGRAM` |
| Others | Bell | Bell |

If you get the bell in a terminal that supports OSC 9, such as WezTerm over SSH,
set `osc9`.

## With no client attached

A session in a [host](/docs/remote/) can wait on a permission prompt or a
question while nobody is attached. Set a URL of
[`plugins.ask_notify`](/docs/configuration/#plugins-ask-notify) in the `init.lua`
of that machine, and it sends a message to ntfy or to a webhook.

## Program status

Maki also reports its state to the terminal with the
[Program Status Protocol](https://www.superlogical.com/rex/docs/build/program-status)
(OSC 7501). A supported terminal can show it next to the tab, so you can see
which tab waits on you. Other terminals ignore it.

| State | When |
| --- | --- |
| `idle` | Nothing runs or waits. |
| `working` | A turn or a background task runs. |
| `blocked` | A permission prompt, question, plan, package review, or login waits on you. |
| `done` | The last turn finished. |
| `error` | The last turn stopped with an error. |

With several sessions open, Maki reports the most urgent one. The status clears
when Maki exits. With `--exit-on-done` the final `done` or `error` stays.

Set `ui.program_status = false` to turn it off.

## tmux

Add this to `~/.tmux.conf`, then reload the file or restart tmux:

```tmux
set -g allow-passthrough all
set -g focus-events on
```

Without `allow-passthrough`, tmux drops notifications and the program status.
The value `on` is not enough, because tmux then drops them while you are in
another tmux window.

`focus-events` tells Maki whether you are watching.

## Other terminal multiplexers

**GNU screen** needs no setup.

**Zellij** needs version 0.45 or newer. Older versions drop notifications, so
set `bell` there.

## Herdr

[Herdr](https://herdr.dev) passes on the bell, so `auto` uses it there. `osc9`
shows nothing inside Herdr.

Herdr also plays its own sound when a Maki pane is blocked or done, so you can
hear two alerts. Set `off` to leave alerts to Herdr, or keep `bell` if you want
the terminal window flagged too.
