+++
title = "Remote Sessions"
weight = 26
[extra]
group = "Guides"
+++

# Remote Sessions

`maki --remote` opens the TUI on a session that runs on another machine, in a container or in the background on this one. The session stays there when you quit or the connection drops. This is a preview.

```bash
maki --remote devbox                           # a new session there, in the same folder as here
maki --remote devbox:src/app                   # in ~/src/app there
maki --remote devbox:/srv/app -c               # go on with the last session of /srv/app
maki --remote devbox -r                        # pick one from the list of that folder
maki --remote devbox:/srv/app "fix the tests"  # with a first prompt
maki --remote -c                               # the last session where you were last
```

Maki has to be installed on both sides, and there is nothing else to set up. The first client starts a **host** for the folder, a background process that runs all sessions of that folder with its plugins, config, `.env` and [trust](/docs/folder-trust/).

```
laptop                                         devbox
maki --remote devbox:/srv/app ──── ssh ───► maki attach --stdio
                                                    │
                                                    ├── host of /srv/app
                                                    └── host of /srv/lib
```

Beside the target, the TUI takes `-c`, `-r`, `--fork-session`, `--session-id`, `-m`, `--yolo` and a prompt. Any other flag that shapes a run is refused with a message. A script needs no host. It [runs `maki -p` over ssh](/docs/headless/#on-another-machine).

Hosts run on unix systems, like Linux and macOS.

## Ways In

| Target | Reaches |
|--------|---------|
| none | The machine and folder where `--remote` last opened a session. Maki prints which one it is |
| `host` | `host` over ssh, in the same folder as here. From `~/src/app` that is `~/src/app` there, and outside of your home it is the same absolute path |
| `host:src/app`, `host:~/src/app` | `src/app` in your home there |
| `host:/srv/app` | `/srv/app` there |
| `docker://box`, `podman://box` | The [container](#containers) `box`, in its `WORKDIR` |
| `docker://box/srv/app` | `/srv/app` in that container |
| `maki://box`, `maki://box:80`, `maki://[::1]` | The machine `box` by a [port](#a-port-preview), 7777 if you name none, in the same folder as here |
| `maki://box/srv/app` | `/srv/app` there |
| `maki://box/~/src/app` | `src/app` in your home there |
| `local` | This machine, in this folder |
| `local:../lib`, `local:/srv/lib` | This machine, in another folder. A relative one starts from here |

Maki reads the word behind `--remote` as the target. To send a prompt to the last one, put it ahead of the flag: `maki "fix the tests" --remote`.

### ssh

`host` is anything `ssh` takes, like `me@devbox` or a `Host` alias from `~/.ssh/config`. An ssh host that is named `local` is `me@local` here.

The start, `/cd` and a reconnect with `Enter` can ask you for a password, a second factor or a new host key. When Maki dials again by itself, it needs a key that logs in without you, like one in your ssh agent, or a `ControlMaster` connection that already runs.

`git push` in a session can log in with your ssh agent, if ssh forwards it:

```
Host devbox
    ForwardAgent yes
```

The host asks the agent of the client that connected last. When that client quits, one that is still connected takes over within 5 seconds. With no client left, a run has only the keys that lie on the host. An agent that your profile there sets is used instead. On `local` it is the agent of your desktop.

While you are connected, every command, plugin and session in that folder can log in with the keys of your agent, and so can root on that machine. The keys themselves never leave the agent. Forward it only to machines you trust, as with plain `ssh`.

### Containers

`docker://` and `podman://` run Maki in a container that is up, by `docker exec` or `podman exec`. The container needs no port and no sshd.

```bash
docker run -d --init --name box -e ANTHROPIC_API_KEY -v "$PWD:/srv/app" -w /srv/app IMAGE sleep infinity
maki --remote docker://box
```

- **Maki** has to be on the `PATH` of the container. If it is missing or too old, Maki prints the one command that puts it there. To keep it when the container is made anew, install it in the image.
- **Keys and tools** come from `docker run -e` and the image. No login shell runs, so `.bashrc` and `.profile` are not read, and nothing of your env here goes in. You can also sign in with `/login`.
- **The user** is the one the container runs as, which is often root. Its home has the sessions, logins and trust decisions. Put `~/.local/state/maki` on a volume to keep them.
- **The folder** is an absolute path in the container.

`docker stop` kills the host, which can lose the last second of a session. `docker exec box maki serve stop` ends it in order. `--init` clears away hosts that ended, which else stay in the process list.

For a script, run `docker exec -i -w /srv/app box maki -p`.

### A port (preview)

For a machine without ssh, `maki serve --listen` lets other machines reach its hosts on a port. Prefer ssh where you have it: sshd checks a login in a process without rights and knows a key per person. The port has one secret, and its TLS code runs as you.

```bash
maki serve --listen 100.64.0.5              # on the machine with the project
maki --remote maki://100.64.0.5/srv/app     # on yours
```

The listener prints the second command and the secret. Maki asks for the secret once, without showing it, and keeps it in `~/.local/state/maki/auth/`. In a folder name write `%23` for `#` and `%40` for `@`.

`--listen` takes one IP address of the machine, or `0.0.0.0` for every network, and maybe a port, as in `100.64.0.5:80`. It has no default, because who can knock is your choice.

**Whoever has the secret can run commands as you.** Permission prompts and folder trust guard against the model and the files of a project, and they do not limit a client. All connections use TLS 1.3, and the secret names the key of the listener, so Maki sends nothing to a machine that only poses as it. For a team, give each person an account or a container.

```bash
maki serve secret         # show the secret again
maki serve secret --new   # make a new one, which revokes the old one
```

After `--new` everybody who is connected is out within 2 seconds. An open TUI asks for the new secret once you press `Enter` to connect again. Replace the secret on every client at once, because somebody who copied the old key can still pose as this machine to a client that keeps the old secret.

`--new` prints the file it wrote, and the listener prints the file it uses. If the two differ, the old secret stays valid. This happens under `sudo`, or when your shell sets `XDG_STATE_HOME` and the systemd unit of the listener does not.

If the secret got into the wrong hands, that person had a shell as you, and a new secret alone does not keep them out. Do this in order:

1. End the listener.
2. Run `maki serve stop`, which ends the hosts and what runs in them.
3. Look for what was left behind, like processes, cron jobs, systemd units, lines in your shell profile and keys in `~/.ssh/authorized_keys`.
4. Run `maki serve secret --new`, then start the listener again.
5. Replace the logins and keys that your user can read on that machine.

The listener stays in the foreground, and `Ctrl+C` ends it and its connections. Hosts and their runs go on. An update of Maki needs no restart of the listener.

**In a container:**

```bash
docker run -d --init --name box -p 127.0.0.1:7777:7777 -e ANTHROPIC_API_KEY \
  -v "$PWD:/srv/app" -v maki-state:/root/.local/state/maki \
  IMAGE maki serve --listen 0.0.0.0
docker exec box maki serve secret
maki --remote maki://127.0.0.1/srv/app
```

The volume keeps the secret and the sessions. `-p 7777:7777` without an address opens the port to every network, and docker does that past `ufw`. Without a terminal the listener does not print the secret. `docker run -t` gives it one, and then the secret stays in `docker logs`.

**With systemd**, as `~/.config/systemd/user/maki.service`:

```ini
[Unit]
Description=Maki on a port

[Service]
ExecStart=%h/.local/bin/maki serve --listen 100.64.0.5
KillMode=process
Restart=on-failure
RestartSec=5

[Install]
WantedBy=default.target
```

```bash
systemctl --user enable --now maki
loginctl enable-linger      # keep it up after you log out
```

Without `KillMode=process` a restart of the listener kills every host it started, with its runs.

### Editors

`maki acp --attach` serves an [ACP](/docs/acp/) editor from the hosts of this machine, so a thread keeps running when the editor quits. Opening it again picks it up.

```json
"agent_servers": {
  "Maki": {
    "type": "custom",
    "command": "maki",
    "args": ["acp", "--attach"]
  }
}
```

Pick the model in the editor, since `--attach` [refuses `-m`](/docs/acp/#flags). For a project on another machine, run the agent there, as Zed's remote projects do.

After `maki serve stop` or a crash the editor says that the thread is lost. Open the thread again to go on.

## What Goes On Without You

Quitting leaves the session as it is, and a run goes on. Maki then prints the command that opens the session again, and any prompt that never got there.

- **Background tasks.** When a [background task](/docs/background-tasks/) ends, its result starts a run by itself, also with nobody attached. Each such run costs money and can start tasks whose results start more runs, without a limit. Stop a task with `Ctrl+S` in `/tasks`, or all of it with `maki serve stop`. In a thread of an editor a result waits for your next prompt instead.
- **Permission prompts and questions** wait until a client that can answer is there, and results of background tasks wait with them. [`unattended_asks`](/docs/configuration/#top-level) can deny them after a time, and the [`ask_notify`](/docs/configuration/#plugins-ask-notify) plugin can notify you.
- **The draft and the prompts that wait** are saved. If the host ends, they are in the input when you open the session again, and none of them runs until you press `Enter`. They come back as text, so attach their images again.
- **An expired login** fails the run if no TUI is attached.

Several clients can share one session. A prompt or question shows in all of them, and the first answer counts. The queue panel marks what another client sent, for example with `sent on Zed`, and `Ctrl+Q` removes it like your own.

A session runs in one place at a time. If another host has the one you name with `-r`, Maki prints the command that opens it there.

### Hosts

```bash
maki serve status        # one line per host: folder, pid, version, sessions, working or idle
maki serve stop          # stop all hosts, saving every session
maki serve stop /srv/app # stop the host of one folder
```

`stop` cuts off runs. A client that is still open starts a new host right away.

A host ends by itself after 30 minutes without a client and without work. Work is a run, a queued prompt, an open question, a `!` command, a background task or a result that is about to start a run. So a dev server that the model started keeps its host up. So does a session that a full disk refuses. `status` names it, and `stop` can lose it.

Some systems end all processes of a user at logout (`KillUserProcesses=yes` of systemd). Run `loginctl enable-linger` there once.

### The keys and tools of a host

Your shell starts the host as an interactive login shell (`$SHELL -l -i -c`), so it has the env you get after `ssh`: a key that `~/.profile` exports, and tools that `.bashrc` or `.zshrc` sets up, like those of nvm. bash reads `.bashrc` only if your profile sources it. A one-off `export` or direnv of the shell you type in does not reach the host.

Put a key for one project in its `.maki/.env`, or sign in with `/login`.

That shell has no terminal. An rc file that starts tmux or another shell never gets to Maki, so after 10 seconds Maki tries a plain login shell (`$SHELL -l -c`), and 5 seconds later it starts the host without any profile. It warns about what is missing then. To keep such a line, run it only on a terminal: `[ -t 0 ] && exec fish`.

Where `SHELL` is unset or empty, as in most containers, the host gets every variable of the client that starts it there.

### List sessions

`maki session list` shows the sessions of this folder, `-g` those of all folders. For another machine, run it there: `ssh devbox maki session list -g`. One that runs in a host leads its title with what it does:

| Mark | Meaning |
|------|---------|
| `[needs input]` | A prompt waits and no attached client can answer it |
| `[running]` | A run is going |
| `[waiting]` | A run waits on a prompt a client can answer |
| `[live]` | Open in a host and idle |

## What Differs from a Local Session

The theme and the rest of `ui` come from the global `init.lua` of this machine. Everything else is the host's: files, git, config, plugins, models, logins, MCP servers and permission rules. Your TUI draws the windows, lists and keymaps of the host's plugins. Plugins of this machine do not run.

| You type | What happens |
|----------|--------------|
| `-m` | Picks the model, except in a session that is already open there. Maki then says so, and `/model` switches it for everybody |
| `--yolo`, `/yolo` | Never comes back by itself, and neither do the permission rules you allowed for the session. Pass `--yolo` again, or type `/yolo` in a session that is already open |
| `/reload` | Ends the host and starts the next one, which reads config, plugins and `.env` anew. If anything works there, also for another client, nothing happens and the chat names it. `/reload!` is refused |
| `/trust` | Trusts the folder for the files the chat named, then does the same as `/reload` |
| `/cd ../lib` | Moves the session to the host of another folder. It can ask for a login or about trust. Refused while the session works and with more than one tab |
| `/new`, `/fork`, `/sessions` | Work as in a local session, for the folder of the host |
| `!`, `!!` | Run on the host in the folder of the session. If you quit, they go on for up to 5 minutes |
| `/login` | Runs `maki auth login` there. Where it may open a browser on that machine, pick the device code login |
| `/terminal` | Opens a shell there, see [below](#a-shell-on-the-host) |
| `Ctrl+O` | Opens the plan in the editor of this machine, as a copy. Maki writes it back only if the file on the host is still the one you opened |
| `↑` | Recalls the prompts you sent to that host and folder from this machine |

These do not work on a remote session yet:

| Missing | Instead |
|---------|---------|
| `/packupdate`, `/packdel` | Run `maki` in `/terminal`, then `/reload` |
| Tiers in `/model`, `/context model` | Run `maki` in `/terminal`, then `/reload` |
| Signing in to an MCP server | Run `maki mcp auth NAME` in `/terminal` |

If the host no longer has the model of a session, the chat says so and the session goes on with the host's default. In a very long session the oldest calls show their output as plain text.

### Folder trust

If the folder has a `.maki` config and no [trust decision](/docs/folder-trust/) there, Maki asks before the session starts, on the plain terminal. Over ssh the question and the session take a connection each, so with a password login you can type the password up to three times.

After "Not now" or "Never", on a port, in an editor or without a terminal to ask on, the session starts without the project config and the chat names the files that were left out. Type `/trust` to load them, or run `maki trust add` in the folder on that machine.

`maki trust remove` stops the hosts of the project at once. `maki trust add` stops those without work, and for the others the trust counts from their next start.

### A shell on the host

`/terminal` opens your login shell in the folder of the session, and `exit` brings the chat back. It uses the connection that is open, so it asks for no password and works in a container and on a port too. The session goes on meanwhile. Every key goes to the shell, `Ctrl+C` and `Ctrl+Z` included.

To leave a shell that hangs, press `Enter` and type `~.` as in ssh. `~~` behind an `Enter` is one `~`.

The shell ends when you quit, when the link drops or when the session ends. Use `tmux` or `nohup` in it for work that should stay. If it ends in another way than by `exit` with code 0, Maki says why and drops what you type until you press `Enter`, so a password for the shell never gets into the chat.

Nobody else on the session sees the shell, and Maki shows none of it to the model. A command that you allow the model runs as the same user though, and such a process can read and write your terminals on that machine. A hostile host can send escape codes to your terminal while the shell is open, as with ssh.

If the input comes back from the host with a command that only you may run, like `/terminal` or `/yolo`, type it again. Another client may have written it.

## When Something Is Wrong

### The link drops

The status bar says how long the host has been away, and why. Maki dials again by itself, and the run goes on meanwhile.

Prompts and answers you type wait, and go out once the host is back. A rewind, `/new`, `/fork` and `!` are refused until then. A `!` command that was on its way is not sent again, because a late `git push` is worse than a missing one. If the host does not show it, the chat says that it may have run.

Maki notices a link that went silent after about 20 seconds. Each 10 kB of a large upload, like a prompt with images, gives it 1 second more.

Maki gives up when ssh or the port refuses the login, when the host speaks [another wire](#versions), or when it fails to start five times in a row over at least 30 seconds. A container has no login, so there Maki dials until it is back. The status bar then says `Enter: connect again`. `Enter` dials as at the start, so ssh can ask for a password. All tabs come back, with what you typed or what was never sent in the input.

### The host ended

When the host was stopped or crashed, the TUI starts it again and opens the session by itself. A run that was going is cut off. Prompts that waited, and those you sent meanwhile, are in the input with their images, above what you were typing. None of them runs until you press `Enter`. If several terminals are on the session, each of them has the prompts that waited, so send them from one.

The chat names a `/compact` or `!` command that was lost. `/yolo` and the permission rules of the session are gone with the host. If the session cannot be opened again, the chat says why and the input keeps its text.

### The host does not start

The client shows the end of the host's log. The log lies in `~/.local/state/maki/hosts/`, beside the socket that only your user can reach.

`--remote` looks for Maki on the `PATH` of a non-interactive ssh shell, then in `~/.local/bin` and `~/.cargo/bin`. If it finds none, or one that is too old, it prints the command that installs or updates it. Commands in these docs like `ssh devbox maki serve status` need Maki on that `PATH`. Else write `ssh devbox .local/bin/maki serve status`.

What ssh, docker and the host print reaches your terminal as plain text, with the name of the host in front of each line. During a redial it goes to the log of Maki.

### No login, or an expired one

A host without any login starts too, and the chat says that there is no model. After `/login` the next prompt runs, and the model also reads what you sent before.

If a login expires in the middle of a run, the run waits and the chat names the host. Type `/login`, then press `Enter`, which retries every run of the session that waits, subagents included. `Esc` stops the run instead.

### Versions

The client and the host must speak the same wire. It changes with some releases, so update Maki on both machines together.

After an update, a host that runs keeps the old version. The next client you start replaces it if the two no longer understand each other and nothing runs in it. Maki never cuts off a run for this. It refuses to connect instead, names both versions, and prints these commands with your host and folder filled in:

| Situation | Run |
|-----------|-----|
| The host machine is older | `ssh -t devbox maki update` |
| This machine is older | `maki update` |
| You cannot update now | `ssh -t devbox maki --remote local:/srv/app`, which uses the Maki on the host |
| Both are up to date, and a run keeps the old host up | Wait for the end of the run, or `ssh devbox maki serve stop /srv/app`, which saves the session and cuts off the run |
