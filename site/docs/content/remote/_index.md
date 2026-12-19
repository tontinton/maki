+++
title = "Remote Sessions"
weight = 26
[extra]
group = "Guides"
+++

# Remote Sessions

`maki serve` keeps sessions running in a background daemon, so a run goes on after the client that started it is gone. Clients reach the daemon on the same machine or over ssh: `--print` and SDK mode with `--remote`, editors with `maki acp --attach`, and `maki attach` to see what runs.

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

A worker starts with the env `maki serve` started with, never a client's. So set provider keys and other variables in the shell or service that starts the daemon, or let a client start it from such a shell.

A daemon that `ssh host maki attach --stdio` starts gets the env of a non-interactive ssh shell. The client turns off ssh agent, X11 and port forwarding, so the daemon and its workers never get your agent or a tunnel back to this machine.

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

Flags that only shape this machine's stack are refused before the run starts: `--system-prompt`, `--append-system-prompt`, `--max-turns`, `--max-budget-usd`, `--allowed-tools`, `--disallowed-tools`, `--no-commands`, `--trust` and `--no-plugins`. Put those settings in the host's config instead.

### When the link drops

The run goes on in the daemon. The client dials again over ssh, takes its stream back from the last event it read, and sends again a command the drop cut off. The host acts on it once.

The client keeps dialing for as long as the host keeps its place in the stream, 5 minutes. When the stream ends before the session does, like after 5 minutes out of reach, the client ends with an `error_during_execution` result and exit code 1. The result names the session and how to pick it up, like `-r <id> --remote devbox:/srv/app`. The run still finishes on the host and the session is saved there.

`Ctrl+C` and SIGTERM cancel the run on the host, as they stop a local run. The session stays on the host. ssh ignores `Ctrl+C`, so the link stays up to carry the cancel. If the host does not take it within 10 seconds, the client says on stderr that the run may still be going on the host, names the session, and exits.

### Prompts on the host

`-p` denies a permission prompt at once, as a local run does. In SDK mode the prompt goes to the client as a `can_use_tool` request. A prompt that no attached client can answer waits as the host's [`unattended_asks`](/docs/configuration/#top-level) says.

A folder whose shared project config the host has not trusted asks the attached client whether to trust it. An answer that changes the trust restarts the folder's worker. A `-p` run cannot answer, so it ends with an error naming the folder. Run `maki trust add <folder>` on the host first. See [Folder Trust](/docs/folder-trust/).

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
- ssh keeps the terminal, so a password or second-factor prompt reaches you. Each redial after a drop runs ssh again and may prompt again, so prefer key-based authentication, or a `ControlMaster` connection that later dials reuse.
- On a systemd host, run `loginctl enable-linger` once. Without it, logging out of the last ssh session removes `XDG_RUNTIME_DIR`, with the daemon's socket in it, and can stop the daemon.
- The daemon and its clients run on unix systems, like Linux and macOS.

ssh is the only way to reach a daemon from another machine. The daemon opens no network port. It refuses a connection from another user, and a client refuses a socket another user owns or can reach.

Credentials stay on the host. A client that signs in to a provider through the daemon gets a device code or a page to paste a code into, rather than a callback to this machine.

## Versions

Both sides must speak the same session API. When they do not, the error names the maki version of both sides and which one to upgrade. A feature the host lacks fails with `<feature> is not supported by host v<version>`.

After you upgrade maki on the host, run `maki serve restart` there, or `maki serve restart --drain` to let runs finish. Until then the daemon runs the old binary and refuses workers of the new one.
