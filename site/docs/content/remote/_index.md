+++
title = "Remote Sessions"
weight = 26
[extra]
group = "Guides"
+++

# Remote Sessions

A session can run in a background process, a host, so a run goes on after the client that started it is gone. `maki --remote` opens a [preview of the TUI](#the-tui-on-a-host-preview) on such a session, over ssh, in a [container](#containers), on a [port](#a-port-preview) or on this machine. `maki acp --attach` connects an [editor](#editors) on the same machine.

A script needs no host. It [runs `maki -p` over ssh](/docs/headless/#on-another-machine).

```
laptop                                         devbox
maki --remote devbox:/srv/app ──── ssh ───► maki attach --stdio
                                                    │
                                                    ├── host of /srv/app
                                                    └── host of /srv/lib
```

Each project folder has a host of its own. It runs all of the folder's sessions, with that folder's plugins, config, `.env` and [trust](/docs/folder-trust/).

## Hosts

Clients start the host of a folder when none runs, so there is nothing to set up. Two clients that start it at the same moment both reach the same one.

```bash
maki serve status        # one line per host: folder, pid, version, sessions, working or idle
maki serve stop          # stop all hosts, saving every session
maki serve stop /srv/app # stop the host of one folder
maki session list -g     # every session, with a mark on those that run in a host
```

A host ends by itself 30 minutes after it was last needed. It stays while a client is connected, and while a session has a run, a queued prompt, an open question, a `!` command, a background task or a result that is about to start a run. So a dev server that the model started in the background keeps its host up until the task ends or you run `maki serve stop`. In a session of an editor a result waits for your next prompt, and does not keep the host up once the editor is gone. A host also stays while its disk refuses a session, as when it is full, and goes on trying. `maki serve status` names these sessions, and `maki serve stop` can lose them.

`maki serve stop` cuts off a run. A TUI or an editor that is still open connects again and starts a new host, which reads the config anew.

A host gets the env you have after `ssh`, because your shell starts it as an interactive login shell (`$SHELL -l -i -c`). So a key you export in `~/.profile`, like `ANTHROPIC_API_KEY`, reaches every session, and so do the tools that `.bashrc` or `.zshrc` sets up, like those of nvm or pyenv. As after `ssh`, bash reads `.bashrc` only if your profile sources it.

Variables that only the starting shell has, like a project's direnv exports or a one-off `export`, stay out. From that shell your shell takes `HOME`, `USER`, `LOGNAME`, `SHELL`, `PATH`, `LANG`, `LC_*`, `TZ`, `TMPDIR`, `XDG_*`, `TERM` and `SSH_CONNECTION`.

Your shell runs without a terminal here. An rc file that starts tmux or another shell, or that waits for something, never gets to Maki. The host then takes the next way in this list, and Maki warns on stderr:

1. The interactive login shell, for up to 10 seconds
2. A plain login shell (`$SHELL -l -c`), until 15 seconds after the start
3. The variables above alone

What a shell started before it was given up on is ended with it. To keep such a line in your rc file, run it only on a terminal: `[ -t 0 ] && exec fish`. What the shell printed on stderr is in the log of the host.

Where `SHELL` is unset or empty there is no login shell to ask, as in most containers. The host then gets every variable of the client that starts it.

The host then loads its folder's config, `.env` files included. Put a key for one project in that project's `.maki/.env`, or sign in with `maki auth login`.

A host listens on a socket that only your user can reach, in `~/.local/state/maki/hosts/`. Its log lies beside it. When a host does not start, the client shows the end of that log.

### Your ssh agent

`git push` in a session can log in with the ssh agent of a client, as it does in your terminal. For a client on the same machine that is the agent of your desktop. Over ssh your `~/.ssh/config` decides, and ssh forwards no agent by default:

```
Host devbox
    ForwardAgent yes
```

The host asks the agent of the client that connected last. When that client quits, one that is still connected takes over within 5 seconds. With no client left, a run that goes on has only the keys that lie on the host. An agent that your profile always sets itself is used instead.

While you are connected, every command, plugin and session in that folder can log in with the keys of your agent, and so can root on that machine. The keys themselves never leave the agent. Forward it only to machines you trust, as with plain `ssh`.

## The TUI on a host (preview)

```bash
maki --remote devbox                           # a new session there, in the same folder as here
maki --remote devbox:src/app                   # in ~/src/app there
maki --remote devbox:/srv/app -c               # the newest session of /srv/app
maki --remote devbox -r                        # pick one from the list of that folder
maki --remote devbox -r <id>                   # one by id
maki --remote devbox:/srv/app "fix the tests"  # with a first prompt
maki --remote -c                               # the newest session where you were last
```

`--remote` takes one target:

| Target | Reaches |
|--------|---------|
| none | The machine and folder where `--remote` last opened a session. Maki prints which one it is |
| `host` | `host` over ssh, in the same folder as here. From `~/src/app` that is `~/src/app` there, and outside of your home it is the same absolute path |
| `host:src/app`, `host:~/src/app` | `src/app` in your home there |
| `host:/srv/app` | `/srv/app` there |
| `docker://box` | The container `box`, in its `WORKDIR` |
| `docker://box/srv/app` | `/srv/app` in the container `box` |
| `podman://box/srv/app` | The same with podman |
| `maki://box`, `maki://box:80`, `maki://[::1]` | The machine `box` by a [port](#a-port-preview), in the same folder as here, like `host` over ssh. The port is 7777 if you name none |
| `maki://box/srv/app` | `/srv/app` there |
| `maki://box/~/src/app` | `src/app` in your home there |
| `local` | This machine, in this folder |
| `local:../lib`, `local:/srv/lib` | This machine, in another folder. A relative one starts from here |

`host` is anything `ssh` takes, like `me@devbox` or a `Host` alias from `~/.ssh/config`. An ssh host that is named `local` is `me@local` here.

Maki reads the word behind `--remote` as the target. To send a prompt to the last one, put it ahead of the flag: `maki "fix the tests" --remote`.

Beside the target, the TUI takes `-c`, `-r`, `--fork-session`, `--session-id`, `-m`, `--yolo` and a prompt. Any other flag that shapes a run is refused with a message. The theme and the rest of `ui` come from this machine's global `init.lua`, and everything else comes from the host.

Quitting leaves the session as it is, and a run goes on. Maki then prints the command that opens the session again, and any prompt that never got there. The draft in the input comes back with the session.

The host saves the draft and the prompts that wait. If it stops or crashes while nobody is attached, those prompts are in the input when you open the session again, below the draft. None of them runs until you press `Enter`. They come back as text, so attach their images again.

When a [background task](/docs/background-tasks/) ends, its result starts a run by itself, as in a local TUI. This also happens after you quit, with no client attached. Each such run costs money, and it can start tasks whose results start more runs. There is no limit on how many. To stop one task, press `Ctrl+S` on it in `/tasks`. `maki serve stop /srv/app` on that machine stops the session and all its tasks.

If a woken run needs a permission while nobody is attached, it waits, and the results of all other tasks wait with it. `deny_after` in [`unattended_asks`](/docs/configuration/#top-level) limits that.

`-c` and `-r` open a session with the model, thinking level, fast mode, mode and plan file it had. `-m` picks another model, except in a session that is already open there. Maki then says so, and `/model` switches it for everybody on that session. If the host can no longer use the model, the chat says so and the session goes on with the default model of the host. `--yolo` never comes back by itself, so pass it again. It counts only where the host has to open the session first. On one that is already open there it changes nothing, and Maki says so. `/yolo` turns it on.

A session runs in one place at a time. If the host of another folder has the one you name with `-r`, Maki refuses and prints the command that opens it there. A plain `maki -r` does the same for a session that a host of this machine has.

A second terminal can open the same session. A permission prompt or a question shows in both until one of them answers. With no client attached that can answer, it waits as the host's [`unattended_asks`](/docs/configuration/#top-level) says.

Prompts that wait behind a run show in both too, in the order they run. The queue panel marks what another client sent, for example with `sent on Zed`. `Ctrl+Q` and `/queue` remove those like your own, and the terminal that sent one says that it was dropped.

If the folder has a `.maki` config and no [trust decision](/docs/folder-trust/) on the host, Maki asks about that before the session starts, on the plain terminal. Over ssh it opens a second connection for the question and a third for the session. So with a password login you type the password up to three times, once per folder. A key in your ssh agent or a `ControlMaster` connection avoids that. After "Not now" or "Never" the session starts without the project config. Without a terminal to ask on, like behind a pipe, it does the same. A [port](#a-port-preview) never asks.

A session never asks about trust once it runs, and neither does a reconnect. When the host leaves project files out because nobody decided yet, the chat names the files. Type `/trust` to load them. It covers the files the chat named, and not what the project added since. Then the host starts anew, as with `/reload`.

`/reload` has the host end, and your TUI starts the next one, which reads config, plugins and `.env` anew and opens the session again. What you were typing stays in the input. If anything works on the host, also in the session of another client, nothing happens and the chat names what it is. The same goes for a session that the host could not save yet. `/reload!` is refused, since others may work there. `maki serve stop` on that machine ends the host whatever it does.

`/cd ../lib` moves the session to another folder. A relative folder starts from the one of the session, and `~` is your home on the host. Each folder has a host of its own, so the TUI steps aside, reaches that host and opens the session there. You can be asked for a login or about trust, as at the start. If the folder does not open, the session stays where it was. All tabs of a TUI share one host, so `/cd` is refused with more than one tab, and while the session works.

`/new` and `/fork` open another session over the same connection. A new session takes the place of the one on screen, which stays on the host. If that one still works, it keeps its tab behind the new one. A fork opens beside it.

`↑` recalls the prompts you sent to that host and folder from this machine, also in a new session. They stay on this machine, apart from those of a local Maki.

`/sessions` (`Ctrl+P`) lists the sessions of the folder on the host. `Enter` opens one beside the session on screen, or goes to it if it is open already. Only an empty tab is replaced. `Ctrl+N` starts a new one. The draft you leave in the input stays with its session.

`/tasks` (`Ctrl+X`) lists the main chat, the tasks that run and those that ended. `Enter` opens the tab of one, and `Ctrl+S` stops it. A call of a moved `batch` cannot stop alone, so Maki asks before it stops the whole batch.

`@` at the start of a word opens the same [popup](/docs/context/#pointing-at-a-file-with) as in a local session, and `Ctrl+S` the file picker. Both search the files of the folder on the host, without those `.gitignore` leaves out. The host sends the 100 best matches for what you typed so far, so a large repository is no slower on a thin link. The todo list of the agent shows above the input until a turn finishes with nothing left to do on it, and `Ctrl+T` hides it. After the host restarted, it shows again once the agent writes the list anew.

`/usage` shows the tokens and the cost of the session by model, and what is left of your plans. The host asks the providers for that with its own login. Providers go by the names that the `providers.toml` of the host [gives them](/docs/providers/).

`/model` lists the models of the host, and marks [a provider without a key or offline](/docs/providers/#missing-keys-and-offline-providers). The host asks its providers again each time you open it.

When the agent finished a plan, every terminal on the session shows it and asks what to do. The first answer counts for all of them. `Ctrl+O` opens the plan in the editor of this machine, as a copy. Maki writes it back only if the file on the host is still the one you opened. A plan over 256 kB is not offered.

A `!` or `!!` command runs on the host, as the user of the host, in the folder of the session. It gets the env of the host and not that of your terminal here, without the API keys of the providers. Maki asks for no permission, since you typed the command. Every terminal on the session shows it with its output. `Esc Esc` during a run stops it too. If you quit, it goes on, and it ends by itself after 5 minutes. When the session ends, as with `maki serve stop`, the command ends with it.

`/terminal` opens a shell on the host, in the folder of the session. The TUI steps aside for it, as it does for `$EDITOR`, and `exit` brings the chat back. It is your login shell there (`$SHELL -l`), with the env of a `!` command. Every key goes to the shell, `Ctrl+C` and `Ctrl+Z` included. It uses the connection that is open, so it asks for no password and works in a container and on a [port](#a-port-preview) too. Nobody else on the session sees it, and Maki shows none of it to the model. A command that you allow the model runs as the same user though, and such a process can read and write your terminals on that machine. The session goes on meanwhile.

The shell ends when you quit, when the link drops or when the session ends. Use `tmux` or `nohup` in it for work that should stay. If it ends in another way than by `exit` with code 0, Maki says why and drops what you type until you press `Enter`, so a password for the shell never gets into the chat.

To leave a shell that hangs, press `Enter` and type `~.` as in ssh. `~~` behind an `Enter` is one `~`. A program that has your terminal send each key as an escape code hides this, and then only closing the window helps.

Like any shell you reach by ssh, a hostile host can send escape codes to your terminal while it is open. Only you can open one, by typing the command. If the input comes back from the host with a command that only you may run, like `/terminal` or `/yolo`, type it again. Another client may have written it.

When the host was stopped or crashed, the TUI starts it again and opens the session by itself. The chat says so. A run that was going is cut off. Prompts that waited are in the input, above what you were typing, and so are those you sent while the host was away. They keep their images. None of them runs until you press `Enter`. If several terminals are on the session, each of them has the prompts that waited, so send them from one.

A queued `/compact` is dropped, and the chat names it, like a `!` command that may have run. `/yolo` and the permission rules of the session are gone with the host. If the next host cannot open the session after ten tries, or five hosts in a row end within a minute of being asked for it, the chat says why and the input keeps its text.

### When the link drops

The run goes on in the host. The status bar, which names the host before the folder and its git branch, shows how long the host has been away and the last error from ssh, docker or podman. You can keep typing: prompts and answers wait, and go out once the host is back. If the host itself ended meanwhile, the prompts are in the input instead. A rewind, `/new`, `/fork` and `!` commands are refused until then, since the session may have moved on. A `!` command that was on its way as the link dropped is not sent again, because a late `git push` is worse than a missing one. If the host does not show it, the chat says that it may have run.

A link can also go silent while it stays open, like when ssh stalls. So Maki asks the host for a sign of life every 10 seconds. If no answer comes and nothing arrives from the host for 10 seconds, Maki treats the link as dropped. While a large prompt uploads, for example one with images, Maki waits longer: 1 second more for each 10 kB. An upload needs a link of at least 10 kB per second.

Maki dials again for as long as the TUI runs. Only the first dial can ask you for a password, a second factor or a new host key. The ones it makes by itself have no terminal and skip `SSH_ASKPASS`, so they need a key that logs in by itself, like one in your ssh agent, or a `ControlMaster` connection that already runs.

Maki gives up when ssh refuses the login, when the host takes the login and hangs up five times in a row, or when the host now speaks [another wire](#versions). For a host that hangs up it tries for at least 30 seconds. The status bar then says `Enter: connect again`. Press `Enter`, and the TUI steps aside and dials as at the start, so ssh can ask for a password. All tabs come back, and what you typed or what was never sent stands in the input. None of it runs until you press `Enter` again. If you stop at the login with `Ctrl+C`, Maki prints what waited and how to come back.

A container has no login, so Maki dials until it is back. On a port Maki gives up when the secret is refused, or when the host fails to start five times in a row over at least 30 seconds.

### What does not work yet

Maki says so when you try something that does not work on a remote session yet:

| Missing | Instead |
|---------|---------|
| `/packupdate`, `/packdel` | Run `maki` in `/terminal`, then `/reload` |
| Tiers in `/model`, `/context model` | Run `maki` in `/terminal`, then `/reload` |
| Signing in to an MCP server | Run `maki mcp auth NAME` in `/terminal` |

The host's plugins run there, and your TUI draws their windows, lists, keymaps, hint lines and commands. Plugins of this machine do not run in a remote session. The popup of `@` also shows what [completion sources](/docs/hooks/#completion-sources) on the host offer, and the `completion` settings of the host apply.

When a host opens a stored session, its plugins draw a call again once its row comes into view, so it looks as it did before. In a very long session the oldest calls show their output as plain text. Notes that a plugin put beside a result, like the number of matches of a `grep`, are not stored and become a count of lines. The same goes for a session that a plain `maki -c` opens. The lines an edit added and removed, and the turns and calls of a subagent that ended in its turn, stay.

## Containers

`docker://` and `podman://` run Maki in a container that is up, by `docker exec` or `podman exec`. The container needs no port and no sshd. Your user here needs the right to run `docker exec`.

```bash
docker run -d --init --name box -e ANTHROPIC_API_KEY -v "$PWD:/srv/app" -w /srv/app IMAGE sleep infinity
maki --remote docker://box
```

- **Maki** has to be on the `PATH` of the container. If it is missing or too old, Maki prints the one command that puts it into `/usr/local/bin` there. With a release for Linux that command is a `docker cp` of your own Maki. Otherwise it runs the installer there, which needs `curl`. To keep it when the container is made anew, install it in the image.
- **Keys and tools** come from the container. A host gets every variable of `docker run -e` and of the image, and no login shell runs, so `.bashrc` and `.profile` are not read. Nothing of the env here goes in. You can also sign in there, with `/login`.
- **The user** is the one the container runs as, which is often root. Its home has the sessions, logins and trust decisions of the container. Put `~/.local/state/maki` on a volume to keep the sessions when the container is made anew.
- **The folder** is an absolute path in the container. A name is that of a container that runs, or its id.

The host stays in the container when you quit, and ends with it. `docker stop` kills it, which can lose the last second of a session. `docker exec box maki serve stop` ends it in order. When the container restarts while the TUI is open, the TUI waits, starts a new host and opens the session again. A run that was going is cut off, and prompts that waited are in the input.

`--init` clears away hosts that ended. Without it they stay in the process list, unless the first process of the container does that itself.

For a script, run `docker exec -i -w /srv/app box maki -p`.

## A port (preview)

For a machine without ssh, `maki serve --listen` lets other machines reach the hosts on a port. Prefer ssh where you have it: sshd checks a login in a process without rights and knows a key per person. The port has one secret, and its TLS code runs as you.

```bash
maki serve --listen 100.64.0.5              # on the machine with the project
maki --remote maki://100.64.0.5/srv/app     # on yours
```

The listener prints the second command and the secret. Maki asks for that once, without showing it, and keeps it for this host and port in `~/.local/state/maki/auth/`. It never goes into the command, since that ends up in the history of your shell. In a folder name write `%23` for `#` and `%40` for `@`.

`--listen` takes one IP address of the machine, or `0.0.0.0` for every network, and maybe a port, as in `100.64.0.5:80`. It has no default, because who can knock is your choice.

**Whoever has the secret can run commands as you**, with `!` for example. Permission prompts and folder trust guard against the model and the files of a project, and they do not limit a client. All connections use TLS 1.3, and the secret names the key of the listener, so Maki sends nothing to a machine that only poses as it. For a team, give each person an account or a container.

```bash
maki serve secret         # show the secret again
maki serve secret --new   # make a new one, which revokes the old one
```

After `--new` everybody who is connected is out within 2 seconds. Hosts and what runs in them go on, and `maki serve stop` ends those. An open TUI says that the key is another one, and asks for the new secret once you press `Enter` to connect again. Replace the secret on every client at once, because somebody who copied the old key can still pose as this machine to a client that keeps the old secret.

`--new` prints the file it wrote, and the listener prints the file it uses when it starts. If the two differ, the old secret stays valid. This happens under `sudo`, or when your shell sets `XDG_STATE_HOME` and the systemd unit of the listener does not.

Whoever had the secret had a shell as you, so a new secret alone does not keep a hostile person out. If it got into the wrong hands, do this in order:

1. End the listener.
2. Run `maki serve stop`, which ends the hosts and what runs in them.
3. Look for what was left behind, like processes, cron jobs, systemd units, lines in your shell profile and keys in `~/.ssh/authorized_keys`.
4. Run `maki serve secret --new`, then start the listener again.
5. Replace the logins and keys that your user can read on that machine.

The port never asks about folder trust. A session starts without the project config, and the chat names the files that were left out. Run `maki trust add` in the folder on that machine to load them.

The listener stays in the foreground, and `Ctrl+C` ends it and its connections. Hosts and their runs go on. An update of Maki needs no restart of the listener.

### In a container

```bash
docker run -d --init --name box -p 127.0.0.1:7777:7777 -e ANTHROPIC_API_KEY \
  -v "$PWD:/srv/app" -v maki-state:/root/.local/state/maki \
  IMAGE maki serve --listen 0.0.0.0
docker exec box maki serve secret
maki --remote maki://127.0.0.1/srv/app
```

The volume keeps the secret and the sessions. `-p 7777:7777` without an address opens the port to every network, and docker does that past `ufw`.

Without a terminal the listener does not print the secret. `docker run -t` gives it one, and then the secret stays in `docker logs`.

### With systemd

As `~/.config/systemd/user/maki.service`:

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

## Editors

`maki acp --attach` serves an [ACP](/docs/acp/) editor from the hosts of this machine. Each folder the editor opens gets its own. The editor's threads keep running when the editor quits, and opening them again picks them up.

```json
"agent_servers": {
  "Maki": {
    "type": "custom",
    "command": "maki",
    "args": ["acp", "--attach"]
  }
}
```

The editor's folders are used as they are, so `--attach` only reaches the machine it runs on. For a project on another machine, run the agent there, as Zed's remote projects do.

Pick the model in the editor, since `--attach` [refuses `-m`](/docs/acp/#flags) and other flags that would not reach the host.

An editor is never asked whether to trust a folder. In a folder with a `.maki` config and no [trust decision](/docs/folder-trust/), a thread runs without that config, and its chat names the files that were left out. Run `maki trust add` in the folder to load them.

Several clients can share one session. When another client answers a permission prompt first, the editor gets `$/cancel_request` for the request it was sent.

After `maki serve stop` or a crash Maki starts a new host while the editor is open, but the editor says that the thread is lost. Open the thread again to go on.

## List sessions

`maki session list` shows the sessions of this folder, `-g` those of all folders. For another machine, run it there: `ssh devbox maki session list -g`. One that runs in a host leads its title with what it does:

| Mark | Meaning |
|------|---------|
| `[needs input]` | A prompt waits and no attached client can answer it |
| `[running]` | A run is going |
| `[waiting]` | A run waits on a prompt a client can answer |
| `[live]` | Open in a host and idle |

## On the host

- `--remote` looks for Maki on the `PATH` of a non-interactive ssh shell, then in `~/.local/bin` and `~/.cargo/bin`. If it finds none, or one that is too old, it prints the command that installs or updates it.
- Commands in these docs like `ssh devbox maki serve status` need Maki on that `PATH`. Else write the full path, as in `ssh devbox .local/bin/maki serve status`.
- Some systems end all processes of a user at logout (`KillUserProcesses=yes` of systemd). There a dropped link ends the host too. Run `loginctl enable-linger` once, or set `KillUserProcesses=no`.
- `maki trust remove` stops the hosts of the project before it returns. `maki trust add` stops those without work, so the next client gets one that loads the project config. A host at work goes on as it is, and the trust counts from its next start.
- What ssh, docker and the host print on stderr reaches your terminal as plain text, with the name of the host in front of each line. During a redial it goes to the log.
- What you type on the plain terminal before the TUI shows is dropped, so it never reaches the host as a draft.
- Hosts run on unix systems, like Linux and macOS.

A host opens no network port. From another machine it is reached over ssh, or by a [listener](#a-port-preview) that you start. It refuses a connection from another user, and a client refuses a socket another user owns or can reach.

Credentials stay on the host. `/login` runs `maki auth login` there in place of the chat, and brings the chat back at its end. What you type goes to that command alone. On a machine with a browser it may open the page there, so pick the device code login where there is one.

A host without any login starts too. The chat says that there is no model, and so does the answer to each prompt. After `/login` the next prompt runs on the model of that login, and the model also reads what you sent before.

If the host cannot reach the model of a session as it opens, the session stays open and the chat says why. Sign in with `/login`, or pick another model with `/model`.

If a login expires in the middle of a run, the run waits and the chat names the host. Sign in with `/login`, then press Enter. One Enter retries every run of the session that waits, subagents included. Esc stops the run instead. If no TUI is attached when the login expires, the run fails with the login error.

## Versions

The client and the host must speak the same wire. It changes with some releases, so update Maki on both machines together.

After an update, a host that runs keeps the old version. If the two no longer understand each other, the next client you start replaces the host, as long as nothing runs in it. The sessions are saved first. A client that was connected to the old host ends, and its session opens again with the new Maki.

Maki never cuts off a run for this. When a host of another wire is still at work, or only one of the two machines was updated, Maki refuses to connect. The error names both versions and has these commands with your host and folder filled in. For a container they start with `docker exec`, and the older side gets a new Maki by the command from [Containers](#containers). For a port they are for a shell on that machine, without the `ssh`.

| Situation | Run |
|-----------|-----|
| The host machine is older | `ssh -t devbox maki update` |
| This machine is older | `maki update` |
| You cannot update now | `ssh -t devbox maki --remote local:/srv/app`, which uses the Maki on the host |
| Both are up to date, and a run keeps the old host up | Wait for the end of the run, or `ssh devbox maki serve stop /srv/app`, which saves the session and cuts off the run |

If this comes up while the TUI reconnects, the TUI stops dialing and shows the same text. The session stays on the host.
