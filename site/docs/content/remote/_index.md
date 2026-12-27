+++
title = "Remote Sessions"
weight = 26
[extra]
group = "Guides"
+++

# Remote Sessions

`maki serve` keeps sessions running in a background daemon, so a run goes on after the client that started it is gone. Clients reach the daemon on the same machine or over ssh: `--print`, SDK mode and a [preview of the TUI](#the-tui-on-a-host-preview) with `--remote`, editors with `maki acp --attach`, and `maki attach` to see what runs.

```
laptop                                         devbox
maki -p --remote devbox:/srv/app ── ssh ──► maki attach --stdio
                                                    │
                                                maki serve
                                                    ├── maki acp   sessions in /srv/app
                                                    └── maki acp   sessions in /srv/lib
```

The daemon runs no session itself. Each project folder gets one `maki acp` worker that runs all of the folder's sessions, with that folder's plugins, config, `.env` and [trust](/docs/folder-trust/).

## Start the daemon

Every client except `--remote unix:` starts the daemon when it is not running, so you rarely start it by hand. When you want to:

```bash
maki serve                  # start it in the background
maki serve status           # its version, clients and workers
maki serve stop             # stop now, saving every session
maki serve stop --drain     # let every run finish first
maki serve restart          # stop, then start on the current binary and config
maki serve --foreground     # run it here, for a service manager
```

The daemon listens on a socket that only your user can reach, `$XDG_RUNTIME_DIR/maki/serve.sock` by default. Where `XDG_RUNTIME_DIR` is unset, as on macOS, set `serve.socket` in the global `init.lua`. [Configuration](/docs/configuration/#serve) has the details and `serve.idle_timeout`. Two clients that start the daemon at the same moment both reach the same one: a lock beside the socket lets only one daemon serve it.

The daemon runs on your login env, the env a fresh login to the host would have. To start it, maki runs `env -0` in your login shell (`$SHELL -l -c`) and starts the daemon on that env. So a key or base URL you export in a shell profile, like `ANTHROPIC_API_KEY` in `~/.profile`, reaches every session. Anything else your profile prints is ignored. The shell has no terminal, and a background job your profile starts is killed once the env is read, unless it runs in a session of its own. Variables that only the starting shell has, like a project's direnv exports or a one-off `export`, stay out. From that shell the daemon also takes `HOME`, `USER`, `LOGNAME`, `SHELL`, `PATH`, `LANG`, `LC_*`, `TZ`, `TMPDIR`, `XDG_*`, `TERM` and `SSH_CONNECTION` when the login env lacks them. When `SHELL` is unset, or the login shell prints no env within 15 seconds, the daemon starts on that list alone and maki warns on stderr. A profile that execs another shell has this effect too, since the new shell never runs `env`. `maki serve --foreground` runs on the env it is given, by a service manager or your shell.

Workers start on the daemon's env and then load their folder's config, `.env` files included. Put a key for one project in that project's `.maki/.env`, or sign in with `maki auth login`.

A daemon that `ssh host maki attach --stdio` starts gets the same login env. The client turns off ssh agent, X11 and port forwarding, so the daemon and its workers never get your agent or a tunnel back to this machine.

The daemon checks every few seconds that its socket is still in place. When the socket is removed or replaced, no client can reach the daemon any more, so it lets its runs finish and exits. It stops waiting for a run that needs an answer once no client was connected for 5 minutes. Its sessions are saved, and the next daemon picks them up.

`maki serve stop --drain` waits for every run. It also waits, up to 5 minutes, for a client whose link dropped before it read the end of its session.

## Run headless on a host

```bash
maki -p --remote devbox:/srv/app "run the tests and fix what fails"
maki -p --remote devbox -c "and now the lints"
maki -p --input-format stream-json --remote devbox:/srv/app
```

`--remote` takes one target:

| Target | Reaches |
|--------|---------|
| `host` | The daemon on `host` over ssh. The session works in the folder of the same path as here |
| `host:/path` | The same, with the session working in `/path` on the host |
| `unix:/path/to/serve.sock` | The daemon behind that socket on this machine, which must already run |

`host` is anything `ssh` takes, like `me@devbox` or a `Host` alias from `~/.ssh/config`. The folder must be an absolute path.

Output, exit codes and SDK messages are the same as a local run. See [Headless Mode](/docs/headless/).

### What reaches the host

The host runs the session on its own config. The prompt, `--image`, `-m`, `--yolo`, `--permission-mode`, `--background-timeout` and the session flags `-c`, `-r`, `--session-id` and `--fork-session` go with the run. `-c` picks the newest session the host keeps for the folder.

A session you resume there goes on with the model, thinking level and fast mode it had, unless you pass `-m`. If the host can no longer use its model, the session goes on with the default model of the host, and stderr says so. A run on this machine is different: it [starts on your current model](/docs/headless/#sessions).

Flags that only shape this machine's stack are refused before the run starts: `--system-prompt`, `--append-system-prompt`, `--max-turns`, `--max-budget-usd`, `--allowed-tools`, `--disallowed-tools`, `--no-commands`, `--trust` and `--no-plugins`. Put those settings in the host's config instead.

### When the link drops

The run goes on in the daemon. The client dials again over ssh, takes its stream back from the last event it read, and sends again a command the drop cut off. The host acts on it once.

A link can also go silent while it stays open, like when ssh stalls. ssh keepalives only check the network, so the client also asks the host for its info every 10 seconds. If no answer comes and nothing moves on the link in either direction for 10 seconds, the client treats it as dropped and dials again. A slow link that still carries a large upload or answer is kept.

Only the first dial can ask you for something. A later one has no terminal and runs with `BatchMode=yes`, so ssh refuses a login where it would have asked for a password. An `SSH_ASKPASS` program or `sshpass` only answers the first dial too, so a script that logs in with a password ends when the link drops. Give it a key instead. When ssh refuses such a login, the client ends at once and says why. A network that is down is dialed again.

Your `StrictHostKeyChecking` setting also counts for a later dial. With `ask`, the ssh default, a host key that is new or has changed is refused. `accept-new` takes a new key and `no` takes both.

The client keeps dialing for as long as the host keeps its place in the stream, 5 minutes. Each of these dials gives up after 30 seconds. When the stream ends before the session does, like after a refused login or 5 minutes out of reach, the client ends with an `error_during_execution` result and exit code 1. The result names the session and how to pick it up, like `-r <id> --remote devbox:/srv/app`. The run still finishes on the host and the session is saved there.

`Ctrl+C` and SIGTERM cancel the run on the host, as they stop a local run. The session stays on the host. ssh ignores `Ctrl+C`, so the link stays up to carry the cancel. If the host does not take it within 10 seconds, the client says on stderr that the run may still be going on the host, names the session, and exits.

### Prompts on the host

`-p` denies a permission prompt at once, as a local run does. In SDK mode the prompt goes to the client as a `can_use_tool` request. A prompt that no attached client can answer waits as the host's [`unattended_asks`](/docs/configuration/#top-level) says.

A folder whose shared project config the host has not trusted asks the attached client whether to trust it. An answer that changes the trust restarts the folder's worker, and so does a prompt sent after `maki trust add` or `maki trust remove` changed it on the host. Queued work moves to the new worker only for a session that a client still watches. Work whose client left is dropped, so it never runs with nobody watching.

`-p` and SDK mode cannot answer, so they end at once with an error naming the folder. They take their prompt back off the host and delete the session they started, or close the one they resumed, so nothing runs there later when the folder is trusted. Run `maki trust add <folder>` on the host first. See [Folder Trust](/docs/folder-trust/).

## The TUI on a host (preview)

```bash
maki --remote devbox:/srv/app                  # a new session there
maki --remote devbox:/srv/app -c               # its newest session
maki --remote devbox -r <id>                   # one by id
maki --remote devbox:/srv/app "fix the tests"  # with a first prompt
```

`--remote` without `-p` opens the TUI on a session of the host. It takes the [targets](#run-headless-on-a-host) of a headless run, `-c`, `-r`, `-m`, `--yolo` and a prompt. Any other flag that shapes a run is refused with a message. The theme and the rest of `ui` come from this machine's global `init.lua`, and everything else comes from the host.

Quitting leaves the session as it is, and a run goes on. Maki then prints the command that opens the session again, and any prompt that never got there. The draft in the input comes back with the session.

`-c` and `-r` open a session with the model, thinking level, fast mode, mode and plan file it had. `-m` picks another model. If the host can no longer use the model, the chat says so and the session goes on with the default model of the host. `--yolo` never comes back by itself, so pass it again.

A second terminal can open the same session. A permission prompt or a question shows in both until one of them answers. A folder the host has no trust decision for asks about that first. The trust question takes no key until you have stopped typing for half a second, so the end of a sentence never answers it.

`/new` and `/fork` open another session over the same connection. A new session takes the place of the one on screen, which stays on the host. A fork opens beside it, and `Ctrl+P` goes to the next open session.

The status bar shows the host before the folder. When the link drops, it shows how long the host has been away and the last error from ssh. You can keep typing: prompts and answers wait, and go out once the host is back. A rewind, `/new` and `/fork` are refused until then, since the session may have moved on. Maki dials for as long as the TUI runs. It gives up when ssh refuses the login, or when the host takes the login and hangs up five times in a row. Then quit, and open the session again.

When `maki serve` restarts on the host, the TUI opens the session again by itself. A run that was going is cut off there. Over ssh the TUI also starts a daemon that was stopped, so quit the TUI before `maki serve stop`.

Maki says so when you try something that does not work on a remote session yet:

| Missing | Instead |
|---------|---------|
| `!` and `!!` commands | Ask the model, or use a shell on the host |
| `/login`, `/trust`, `/permissions`, `/mcp`, `/packupdate`, `/packdel` | Run Maki on the host |
| `/cd`, `/reload` | Quit and open the other folder, or run `maki serve restart` on the host |
| `/sessions`, `/rename`, `/tasks`, `/memory`, the todo panel and `@` completion | `maki attach devbox` lists the sessions. A click on a task opens its tab |
| The plan panel and the file picker | The files are on the host |
| A click that unfolds the output of a call | Ask the model for the part you need |
| A run that starts by itself when a background task ends | The model reads the result with your next prompt |
| Quotas in `/usage`, tiers in `/model`, `/context model` | `/usage` still has the tokens and the cost of the session |

Code in the output of a call has the colors of your terminal's palette, not of your theme. The calls of an earlier process show their output as plain text, without diffs or colors.

## Editors

`maki acp --attach` serves an [ACP](/docs/acp/) editor from this machine's daemon and starts the daemon if it is not running. The editor's threads keep running when the editor quits, and opening them again picks them up.

```json
"agent_servers": {
  "Maki": {
    "type": "custom",
    "command": "maki",
    "args": ["acp", "--attach"]
  }
}
```

The editor's folders are used as they are, so `--attach` only reaches the daemon of the machine it runs on. For a project on another machine, run the agent there, as Zed's remote projects do.

Each session starts from what the editor asks for, so `maki acp --attach` refuses `-m` and `--yolo`, along with the flags `--remote` refuses. Pick the model in the editor. A sign-in before any thread is open uses the plugins of the folder the editor started `maki acp` in, if a session runs there. Otherwise the daemon signs in with the one folder whose plugins offer the provider.

Several clients can share one session. When another client answers a permission prompt first, the editor gets `$/cancel_request` for the request it was sent, in v1 and v2 alike.

## List sessions

```bash
maki attach                  # this machine's daemon, started if need be
maki attach devbox           # every session on devbox
maki attach devbox:/srv/app  # the sessions of one folder on devbox
maki attach --json           # the daemon's summaries as one JSON array
```

`maki attach` lists live and stored sessions, newest first. A live one leads its title with what it does:

| Mark | Meaning |
|------|---------|
| `[needs input]` | A prompt waits and no attached client can answer it |
| `[running]` | A run is going |
| `[waiting]` | A run waits on a prompt a client can answer |
| `[unreachable]` | Its worker died. The next client to open it starts a new one |
| `[live]` | Open in a worker and idle |

`maki session list` on the host shows the same marks.

## On the host

- `maki` must be on the `PATH` of a non-interactive ssh shell. Check with `ssh devbox maki --version`.
- ssh keeps the terminal for the first dial, so a password or second-factor prompt reaches you. A redial after a drop runs ssh again and cannot prompt, so it needs a key that logs in by itself, like one in your ssh agent, or a `ControlMaster` connection that already runs.
- On a systemd host, run `loginctl enable-linger` once. Without it, logging out of the last ssh session removes `XDG_RUNTIME_DIR`, with the daemon's socket in it. The daemon then lets its runs finish and exits, and the next client starts a new one. `maki attach --stdio` warns on stderr when linger is off.
- What ssh and the host print on stderr reaches your terminal as plain text, without escape sequences or other control characters. During a redial it goes to the log.
- The daemon and its clients run on unix systems, like Linux and macOS.

ssh is the only way to reach a daemon from another machine. The daemon opens no network port. It refuses a connection from another user, and a client refuses a socket another user owns or can reach.

Credentials stay on the host. A client that signs in to a provider through the daemon gets a device code or a page to paste a code into, rather than a callback to this machine.

## Versions

Both sides must speak the same session API. When they do not, the error names the maki version of both sides and which one to upgrade. A feature the host lacks fails with `<feature> is not supported by host v<version>`.

After you upgrade maki on the host, run `maki serve restart` there, or `maki serve restart --drain` to let runs finish. Until then the daemon runs the old binary and refuses workers of the new one.
