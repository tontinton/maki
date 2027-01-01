# Why sessions, hosts and clients are as they are

For who changes them. The first part explains the whole, and the decisions behind it say why each
part is as it is. What a type or a method does stands at its code. Code comments cite decisions by
number, so a number keeps its meaning. When a decision changes, edit it here in place, so that all of
this stays true of the code. Merged are 12, 40 and 41 into 1 and 28, 14 into 45, 19 into 18, 30 and 31
into 29, 33 into 16, 37 and 43 into 34. Gone are 13, 20, 23 and 42. git has them.

## The whole

A **host** runs sessions. A **client** shows them to somebody. Between them is one trait,
`SessionApi`, with plain data from `maki-protocol`. Every frontend is a client: the TUI, `maki -p`,
the SDK mode and ACP. Mostly the host is in the same process. It can also be a process of its own,
on this machine or another one, and the client does not care.

```
TUI  -p  SDK  ACP        clients: fold events, send commands
      │
  SessionApi             in the process, or over the native wire
      │
  LocalHost ── Driver ── agent loop
                 │  └─── log of events ──► each subscriber
                 └────── Recorder ──► session file
```

**The host.** `LocalHost` has one `Driver` task for each open session. The driver is the one place
where a session changes. It hands work to the agent, turns what the agent says into `SessionEvent`s,
folds them, sends them to all subscribers and tells the recorder. The queue, the asks, the
settings, the title, the draft and the plan offer are the host's.

**The fold.** An event is a fact. `SessionView::apply` takes the events in order, and the result is
all there is to know of a session. Host and clients run the same function, so they agree. A client
that comes late gets ordinary events that fold to the same view (11, 21).

**A client.** It subscribes, folds, draws, and sends commands. A command is an intent: the client
changes nothing by itself and waits for the event. Each command has a key, so a client that lost
the answer sends it again without harm (15). The TUI draws its tabs in this way on every host, also
on the one in its own process. `maki-ui` builds without `maki-server`.

**What is stored when.** The host writes the session file, and no client does. A new prompt, a first
answer, the end of a run and a cut go out at once, anything else within a quarter of a second. A
crash loses what came after the last write (36). The log of events is in memory only and goes with
the session. The next host tells a stored session from its file (39).

**Who may do what.** Whoever reaches a host is its user: by a process of his own, his socket, his ssh
login or a secret he was given. All clients of a session have the same rights. Permission rules and
trust guard against the model and a project, not against a client. Two things take a person who
typed the command, since they reach past the session: to trust a folder (10) and to open a
terminal (46). A plugin has what its manifest grants. The model has what the rules allow.

**The ways in.**

| Way | Host | Wire |
|---|---|---|
| `maki`, `maki -p`, SDK | in the process | none |
| `maki acp` | in the process, and one child per other folder | ACP v1 on stdio |
| `maki --remote local` | `maki host` of the folder | native, on its unix socket |
| `maki acp --attach` | the same | ACP v1 to the editor, native to the host |
| `maki --remote box`, `docker://box`, `podman://box` | the same, over there | native, by `maki attach --stdio` |
| `maki --remote maki://box` | the same, over there | native in TLS, by `maki serve --listen` |

**Where it lives.**

| What | File |
|---|---|
| `SessionApi`, the requests, the errors | `maki-protocol/src/session.rs` |
| Events, commands, asks, plugin UI | `event.rs`, `command.rs`, `ask.rs`, `ui.rs` beside it |
| The fold | `maki-protocol/src/view.rs` |
| What a client sent and nobody answered | `maki-protocol/src/outbox.rs` |
| The host, its settings | `maki-server/src/host/mod.rs`, `params.rs` beside it |
| One session | `maki-server/src/host/driver.rs` and `driver/` |
| Agent events to session events | `maki-server/src/projection.rs` |
| Log, subscribers, catch-up | `maki-server/src/host/log.rs` |
| Asks | `maki-server/src/asks.rs` |
| The session file | `maki-server/src/persist/recorder.rs`, `persist.rs`, `maki-storage/src/sessions.rs` |
| The native wire | `maki-acp/src/native/`, and its client `maki-acp/src/remote_host.rs` |
| One host per folder | `maki-acp/src/daemon/` |
| ssh, containers, the port | `src/cmd/link.rs`, `way.rs`, `listen.rs`, `port.rs` beside it |
| ACP | `maki-acp/src/server.rs`, `pump.rs`, `router.rs` |
| A tab of the TUI | `maki-ui/src/agent/task.rs`, `maki-ui/src/app/` |
| `maki --remote` | `src/cmd/remote_tui.rs` |
| `-p` and the SDK | `src/print.rs`, `src/sdk_mode.rs`, `src/claude_stream/` |

Tests that hold it together: the API suite (`maki-server/src/testing/suite.rs`) runs against a host in
the process and against one behind the wire, `maki-ui/src/agent/model/` and
`maki-server/src/host/crash.rs` play random sessions, and `maki-ui/tests/boundary.rs` guards what the
UI may know.

## 1. Two wires

**Decision.** Between maki processes the wire is the `SessionApi` itself (26). Clients of other makers
speak ACP v1. In memory there is one model, `SessionEvent`.

**Why.** ACP loses what maki needs: who sent a command, its key, whole errors, several subscribers, the
committed `Message`s that `-p --verbose` prints. On ACP most of the traffic between two makis would
have been extensions of maki's own, so a fold over there could not be kept equal to one here.

- The two are never served in one place. `maki acp` speaks ACP on stdio, the socket of a host the
  native wire.
- ACP v2 was built and taken out, as no editor turns it on. The git tag `keep/acp-v2` has it. A client
  that asks for v2 is answered with v1 and decides.

## 2. Both sides have the same schema

**Decision.** Protocol types change freely, and two sides of a wire have the same schema or do not
talk (26).

**Why.** Every tolerant line has to be right for two versions that nobody tests together.

- The schema is a checked-in snapshot, and its hash is the version of the wire.
- A protocol enum has no variant for what it cannot name. An unknown tag is an error of its line. An
  unknown field is read past.
- What a client passes on from others has a name of its own, like `McpServerConfig::Unspoken` for a
  server of an editor that maki does not speak.
- **Session files are another matter.** An older maki reads the file of a newer one, so `Message`,
  `ContentBlock::Unknown` and `LOG_FORMAT_VERSION` keep their rules (`AGENTS.md`).
- A test reads the variants of each enum out of serde's own error and wants an example of each, or the
  hash would not see a new one.

## 3. A session has one live owner

**Decision.** Plain `maki` runs its sessions in its own process, and they end with it. A host in the
background is opt-in, by `--remote` or `maki acp --attach`.

**Why.** Local use must not pay for a host. Two owners would be two writers of one file.

- Whoever opens a session holds its claim, a lock on the file. `maki -r X` and `maki session delete X`
  refuse while another process has it. If that is a host here, the refusal names the command that
  opens the session there.

## 4. Close versus detach

**Decision.** `close` stops the work. `detach` only ends a subscription.

**Why.** A dropped connection or a closed laptop must never kill a run.

- Quitting a remote TUI detaches. A lost connection only drops the stream, and the client takes its
  subscription over again within a grace period (15). A detach is final.
- Nobody comes back to a session on the own host of a TUI, so there it ends once its last client left
  and it has no work (`HostSettings::ends_left`).
- An open waits for the same session on its way out, whose last write and claim go with it.

## 5. An ask goes to whoever can show it

**Decision.** A subscriber says which kinds of ask it can show (`AskKinds`), and nothing else decides.
While an attached client shows the kind, the ask waits for an answer. Else decision 7 holds. The host
never allows anything by itself.

- The first answer counts, whoever sent the prompt. Another one gets `already_resolved`.
- A client that answers by itself, as the SDK does in `bypassPermissions`, has a host in its own
  process. On a shared one it would allow what the work of others asks.
- The end of a run withdraws the asks of its own calls. A question of a call that moved to the
  background waits on.
- A session that a plugin opened by itself never asks. What would need an answer is denied.

## 6. The tool set is fixed as a session opens

**Decision.** `Policy` and the rest of the open hold for the whole frame. Attaching changes no tools,
and a `Resume` of a session that is live ignores the rest of the request.

**Why.** Requests are append-only. Other tools would void the prompt cache.

## 7. Asks that nobody can show

**Decision.** `unattended_asks = "wait" | { deny_after = "<dur>" }`, default `wait`.

**Why.** A session with nobody there has to last until somebody comes back.

- An ask that waits shows as `needs_input` in a listing and fires `AskPending` for plugins, which the
  bundled `ask_notify` uses. One that is denied at once fires nothing.
- `-p` denies at once.
- **A lapsed login never waits for a client to come.** The run fails with the login error, as editors,
  `-p` and the SDK show no such ask and would hang for good (9).

## 8. Which side reads which setting

**Decision.** The host reads all that decides what the agent may do: providers, logins, permissions,
trust, plugins. The client reads what depends on its terminal and its user: `ui`, and beside it
`trust`, `storage` and `telemetry`, from the global `init.lua` of its machine.

**Why.** The first has to be the same for every client. A second file for the client would be a second
place for the same keys.

- The client runs that `init.lua` with the full Lua API and without plugins (`client_settings` in
  `src/cmd/serve.rs`). A `ui` value that comes from a plugin fails the run of the file.
- A `ui` value out of range warns, and all of `ui` falls back to the defaults.
- The project's `init.lua` is not read, as the project is on the host.

## 9. Logins stay on the host

**Decision.** Credentials are on the machine of the host, and the user signs in there, by
`maki auth login` or `/login`. No message of the wire carries a login. On a remote tab `/login` is that
command in a terminal (46).

**Why.** The host calls the providers. A secret must not sit in a message that a client may log.

- A run whose login lapsed says so, and the host raises `Ask::Auth`, which names the provider. The
  answer only says to read the credentials once more. The agent tries twice at most.
- Only the TUI shows that ask, and one Enter answers every one that waits. For all others the run ends
  with `FailureKind::Auth`.

## 10. Trust is settled before a session starts

**Decision.** Whether to trust a folder is asked on the plain terminal. A host asks nobody. It reads the
trust store as it starts and goes by that for its lifetime.

**Why.** Trust gates code that runs while the host is built, so an ask inside a session comes too late.

- **Nobody asked is a no.** Project files load after a yes in the store, a match of `trust.paths` or
  `--trust`, and on nothing else.
- A host without an answer runs restricted and tells the first user of each session which files it left
  out (`TrustState::open_notice`).
- Over the wire only `SessionApi::trust` says yes, for a `/trust` that a person typed. It covers the
  files the host told of and no later ones, and counts from the next host on. It gives no new right, as
  the same person may run `!`.
- A TUI answers for all its sessions at its start. One that went elsewhere by `/cd` keeps the trust, the
  rules and the MCP servers of the folder the TUI started in.

## 11. A session is the fold of its log

**Decision.** Commands are intents and events are facts. Every change that a client can see is an event,
so `state = fold(events)`.

**Why.** Attach, replay, several clients and catch-up become one function. State beside the log drifts
from what clients see.

- `SessionView::apply` has no clock, no I/O and mints no ids.
- There is no snapshot type. A client without a resume point gets a prefix of ordinary events that the
  host makes from its fold, up to `ReplayComplete`.
- **No event restates another.** Running or idle follows from `RunStarted` and `RunEnded`, waiting from
  `Ask` and `AskResolved`. `Background` is the exception, for clients that keep no calls.
- Every session of the tree, root or child, runs between a `RunStarted` and its one `RunEnded`. Work
  that fails before its run starts still gets one run, which ends in the error. An error that belongs to
  no work ends the session.
- **The transcript is the agent's history.** `MessageCommitted` comes from the history's own word of
  each append. `HistoryReset { keep_through, messages }` keeps what is up to `keep_through` and adds
  `messages`: a rewind adds none, a compaction keeps none.
- **Totals are the host's.** `Usage` has what the turn spent and the running total of its session, and
  the root's has all subagents in it. A client keeps the last one and never adds. `Spend` has it by
  model and follows each turn. Every billed request is one `Usage`, also one that was cut.
- **Beside the fold** the host keeps what lies between two facts: items it handed the agent whose run
  or message is not told yet (16).

## 15. Commands have a sender and a key

**Decision.** `send(subscription, key, command)`. The subscription names the session and the sender, and
`Sequenced::by` names it on every event the command causes. The client mints the key, and the host acts
on one key once.

**Why.** "Answered on Zed" needs a source. Any command can lose its answer, so the key is on the envelope
and not in some of them.

- **Order.** The host takes the commands of one session in the order their `send` began, whatever each
  waits for. Sessions do not wait for each other.
- **The events of a command come before its ack**, on every host. So a client that has the ack finds in
  its stream what the command did.
- **Some acks come late** and hold up no other command: a move to the background, as its plugin decides,
  and what reads or writes the rules files. The ack of a cancel only says that the stop is on its way.
- **The host keeps the last 1024 acks** of a session, those of drafts apart, as they come with every
  keystroke. They go with its epoch (21). A key names one command for good, so clients mint `MakiId`s
  and no counters. `QueueItemId` is the key of the command that queued the item, so
  a prompt is known by its message even once its ack is gone.
- **After a lost link** the client subscribes again, and then sends all that has no answer, in order and
  under the same keys (`Outbox`). Only a `!` line goes out once, as a late `git push` is worse than a
  missing one. What must not act late is refused while the host is out of reach.
- **After a lost host** nothing is sent by itself. The tab opens the session again on the next host and
  puts into its input what never ran: the draft of the host, its own prompts, then what the user was
  typing (`maki-ui/src/reopen.rs`). It gives up after ten tries, or after five hosts in a row that ended
  within a minute of being asked for the session, as the session may be what ends them.
- **The grace period.** A subscription whose stream dropped stays in `Clients`, and
  `SubscribeRequest::rebind` takes it over, with its asks and items. Its end counts as a detach. Ids are
  strings and never used twice, or an old `by` could name another client.

## 16. What waits is the host's queue

**Decision.** A prompt and a `/compact` are queue items, named by the key of their command. A compaction
that a plugin asks for is an item of the host, without a sender. A run names the items it answers
(`RunCause`). The host alone decides what runs when.

**Why.** The SDK and ACP have to know which answer is theirs. Esc right after Enter must stop that prompt
and never a later run.

- **Each item ends once**: with the `RunEnded` of the run that names it, or as `ItemDropped`. An item is
  in the queue until its message is in the transcript or it ended, and the fold takes it out by itself.
- **What shares a run** has the same sender, mode, workflow and source. The mode is a permission boundary,
  the workflow picks the tools, and plugins read the source.
- **Joining a run.** The host offers the prompts at the front of the queue to the run in flight, which
  takes them at a turn boundary. One that lands is told as `Steered` and belongs to that run from then
  on. One that was taken and not landed as the run was cut queues again. A compaction never joins.
- What the first client that shows permissions types joins a run that a result woke, as if that client
  had sent it.
- `CancelTarget::Item` cuts the run that has the item, or drops it from the queue. `QueueRemove` never
  cuts a run, and is refused once the run has the item.
- **Slash commands are the host's.** A client sends what was typed. The host expands it as the item runs,
  and drops it as failed if the command is gone by then. Text that was no command when it was queued
  reaches the model as typed.
- A message a subagent read is a `Steered` under its origin, without an item. What still waits there is
  its `Inbox`.

## 17. Messages keep their names

**Decision.** Every committed message has an id for the life of the session, stored with it
(`Message::message_id`). A `Cursor` is such an id and a side. `Rewind` and `Fork` take one.

**Why.** No event has to announce cursors, and a client can only hold one that it was told of.

- The message of a prompt has the id of its queue item, so a client finds it by the key it sent. A reply
  is named as it starts to stream, so its chunks, its `Usage` and its commit share the id.
- A message from before ids were stored is named `<session>-<index>`, the same at every open.
- The host checks a cursor against its own transcript: `invalid_cursor` if it names nothing,
  `cursor_not_cuttable` between a call and its result.
- **A rewind** cuts an open run first. Prompts that wait stay queued and run after the cut. If a
  compaction took the message meanwhile, the sender gets a `Notice` and nothing is cut. A session that
  a rewind emptied leaves the disk only once every client heard of it.
- **A fork** copies the history up to `at` under the ids of the source. Without `at` it cuts at the last
  point it can. The draft and the queue stay with the source, or both would send them.
- A reply that the provider refused to finish commits empty under its id, so it replaces what streamed.

## 18. Protocol types own their data

**Decision.** No channel, closure or pointer is in a protocol type, but for an immutable `Arc`, which
saves copies and does not show on the wire. Some types of other crates cross as they are. The list is at
the top of `maki-protocol/src/lib.rs`.

**Why.** A copy of `ToolOutput` cost a conversion on each side and the memory twice, for the same
variants. A foreign type could change the wire unseen, so the schema test lists those too.

- `told_output` in `maki-server/src/projection.rs` takes out what must not cross, like the state of a
  plugin.
- An enum with only unit variants is a bare string and gains no data. One that may need data later has a
  `type` tag from the start.

## 21. Epochs and resume points

**Decision.** A host mints a `LogEpoch` each time it opens a session, and `Seq` counts within it. A client
resumes from `{ epoch, seq }`. In the same epoch it gets the events after `seq`, else the prefix (11).
`Subscription::resumed` says which.

**Why.** `seq` starts over with the host, so a bare number could hit another log.

- The events of a prefix all have the `seq` it folds up to, so none of them is a resume point.
- The log keeps its newest events within a budget (`HostSettings`). The own host of a TUI keeps none, as
  no link drops there.
- A subscriber that falls too far behind is dropped rather than buffered without end, and comes back like
  after a lost link. One slot of each feed is kept for `SessionEnded`.
- A prefix tells a long transcript in pieces of about 1 MiB, each a `HistoryReset` that goes on behind
  the last one.

## 22. Refusals have a code

**Decision.** What a host cannot do by its nature is `ApiError::Unsupported { feature }`. What it will not
do now is `ApiError::Rejected { code, message }`.

**Why.** A client must tell a lost race from a bad cursor without reading prose.

- `feature` is a constant of `maki_protocol::feature`, the wire `type` of the command. Nobody asks ahead
  what a host can do. A client that gets the refusal says that this host cannot.
- A run that fails says in `FailureKind` whether a new login would help.

## 24. An open says all a session starts with

**Decision.** `OpenSession` has the model, mode, thinking, yolo and the rest in a `StartConfig`, and the
MCP servers of the client. A value the host refuses fails the open before anything is set up.

**Why.** A session that starts before its settings are there runs with the wrong ones.

- **What the request leaves out** a `Resume` or `Fork` takes from the file: the model, fast, workflow, the
  mode and the plan file. If the model or a plan the user saw is gone, a `Notice` says so.
- **The rules and the yolo of a session come back only on the own host of a TUI** (`HostParams::is_tui`).
  On a shared host whoever opens the session has to say anew that nobody is asked.
- `New` does not know which session it follows, so the client hands the settings on, and no yolo if the
  last session had a deny of its own, as its rules stay behind.
- **`maki -c`** goes on with the session a person opened last in the folder, also if he only looked at it
  (`ListFilter::last_only`). If the host cannot read it, the client says why it starts a new one.
- **The thinking level** follows the host's config until somebody picks one (`thinking_picked`). A pick
  stays on every later model. `Config` says what was asked for, also if the model does less.
- A model switched to in mid-run answers the next turn, or the next run if it is of another provider,
  needs other tools or differs in whether it thinks. One that cannot be reached leaves the session on the last one.
- A session whose model cannot be reached as it opens stays open and says why. `-p` and the SDK end with
  the error, as nobody there switches.
- Plan mode without a path asks the host for a file. What the host reports always names it.

## 25. Stopping one part

**Decision.** `CancelTarget` stops a run, an item, one call, one subagent, a `!` line or all.
`TaskStop { call }` stops a row of `/tasks`. What is unknown or finished is `not_running`.

**Why.** Stopping the run for one slow call loses the work around it.

- A stop by call or by subagent is the user's: the model is told so and is not told how to go on. A stop
  of the run is a cut, and then the `task` plugin keeps a checkpoint to resume from.
- `TaskStop` is apart from the cancels: it reaches the moved call of a subagent and the sessions plugins
  run beside the chat, it works while a session waits only for its background work, and plugins hear of
  it as `TaskStopped`.
- `TaskForget` takes a finished task off the list for good. The mark is in the session file. An older maki
  drops it, and then the task is listed again.

## 26. The native wire

**Decision.** JSON-RPC lines, one method per `SessionApi` call, and params and results are the types of
`maki-protocol`. The names are in `maki-acp/src/native/mod.rs`. Only the socket of a host serves it.

**Why.** Nothing is mapped, so nothing is lost, and a new type is on the wire at once.

- **Version.** `WIRE` is the hash of the schema, the method names, the types of that module,
  `LOG_FORMAT_VERSION` and one word that a person changes when only a meaning changes. Each side says its
  own at `initialize`, whose shape never changes. The client refuses another wire for good and names both
  versions and the ways out (28).
- **What one side cannot read** is never asked for again. A call like that fails as `Incompatible` and the
  link goes on. An event like that ends the link for good, as skipping it would hide a gap.
- **Order.** One writer per connection writes all the host owes. Ahead of an answer it writes the events
  that are due on the streams the call touched, which keeps decision 15.
- **Backpressure.** The writer reads a stream only while less than 1 MiB waits for the client. A slow
  client falls behind on the host, which drops it (21).
- **Limits.** 1 MiB may come ahead of the first message, like the greeting of a shell. A line ends at
  512 MiB, so a hostile host cannot fill the memory. Real lines are as long as one output.
- **`RemoteHost`** dials again with backoff until it is dropped. A lost connection ends every stream at
  once, calls in flight fail as `Transport`, and the caller subscribes again. An open proposes its id, so
  it can go out twice.
- A client gives a host up if it speaks another wire, if the login is refused, or after five failed starts
  in a row over at least 30 seconds. Then the user of a TUI presses Enter, and an editor gets a new dial
  with its next open.

## 27. One host per folder

**Decision.** Sessions that outlive their client run in one process per canonical folder, `maki host DIR`,
a `LocalHost` behind a unix socket.

**Why.** Plugins, `.env`, cwd and trust are per folder and per process. So a session needs the process of
its folder anyway, and nothing has to stand above it.

- **Files.** `<state>/hosts/<hash>.sock`, `.lock` and `.log`, private to the user. Each side checks the
  uid of the other. There is no other place and no fallback to `/tmp`.
- **The lock** ends with the process. A host takes it before it loads anything of the folder. Of two that
  start at once one serves and the other exits.
- It opens no session in another folder (`HostSettings::folder`).
- **Idle.** It ends after 30 minutes without a client and without work. `LocalHost::is_busy` is the whole
  list of what work is, a session that the disk refused included.
- **Who ends it:** `/reload` and `maki trust add` only if it has no work, `maki trust remove` and
  `maki serve stop` always. `maki/host/status` is the one method for that, and any two builds speak it, so
  its shape never changes. The host lets no command in between its look for work and its end.
- On its way out the socket goes first, then the connections, then the sessions are saved, and then the
  lock is let go. So clients dial the next host, which waits until the files are whole.

## 28. Reaching a host

**Decision.** A client connects to the socket of its folder, or runs `maki attach --stdio -- <folder>`
over there, which carries the bytes to that socket. ssh, `docker exec` and `podman exec` run it. Only the
TUI takes `--remote`. A script runs `ssh host maki -p`.

**Why.** ssh authenticates, encrypts and gets through NAT already, and the socket stays the only way into
a host. A script on a shared session would answer a person's asks and end his session.

- **A client that finds no host starts it**, by the user's shell as an interactive login shell, then as a
  plain one, then without (`SHELL_TRIES` in `maki-acp/src/daemon/start.rs`). So it has the keys and tools
  of a login and nothing of the moment. Where no `SHELL` is named, as in a container, it gets the env of
  the client that starts it there.
- **What a client may say** is the folder, one quoted word behind `--`. Never an env, a command or a path of
  the socket. Flags that only a local stack reads are refused rather than dropped.
- **The plain terminal.** The first dial has it, so ssh can ask. Later ones have no terminal, no askpass
  and no process group in common, and fail where ssh would ask. What the host says reaches the terminal
  without escapes and with its name ahead. What was typed before the TUI is dropped, as the host could
  have asked for a password.
- **The trust question.** The first dial says `--ask`. If a start there would ask, the bridge exits with 78
  and starts nothing, and the client runs `maki trust ask` there on the terminal. A redial, an editor and
  a port never ask.
- **A dead link.** ssh's keepalives see only the network. So the client asks for `maki/info` every 10
  seconds and gives the link up if no byte came for as long, with a second more for each 10 kB on their
  way up.
- **A refused login ends the redials**, so nobody is banned for knocking. Whatever cannot be told from a
  lost link is dialed again. A container has no login, so there nothing ends them.
- **Another wire.** The first dial ends a host of another wire that has no work and starts a new one. A
  redial never does, or two clients of two makis would end each other's host in turn.
- **`/cd` and a reconnect** leave the TUI, dial with the plain terminal and open all tabs again (`Rounds`
  in `src/cmd/remote_tui.rs`). The other host has to answer before the session is closed here.
- **The user's ssh agent** is lent to the host by the client that came last (`daemon/agent.rs`).

## 29. Calls and background work are on the log

**Decision.** A `ToolCall` event has all that its row shows, and replaces the last one of its call. A call
that moved to the background ends by another `ToolCall`, exactly one per move, on every host. Images name
the call that returned them.

**Why.** A client would else have to guess, and work whose end is only in one process runs for ever in all
others.

- `moved_at` stays on a moved call, and `backgrounded` is true only while it runs. How it ended is `Done`,
  `Error`, `Cancelled`, or `Lost` if its process died.
- The end and the result for the model are settled under one lock, so the event that takes a task off the
  list can already say that its result will start a run (35).
- As a session ends, its subagents end first, then the calls they may run under, all ahead of
  `SessionEnded`.
- **An image** has the id of its call in the message (`tool_use_id`). It is a field and no new variant, as
  an older maki then loses the link and not the image. It is never sent to a provider. A moved call's last
  images are on the call, as no message has them.
- **A reset drops the settled calls** that the transcript names no more, by a rule that reads only the
  view and the event.
- Sessions that plugins run beside the chat bill a ledger of their own. The session's total has it once.

## 32. A tool call id names one call

**Decision.** Within a session, its subagents included, an id names one call. If a provider sends one that
was used, the agent replaces it as the reply comes in (`stream_with_retry`), ahead of every event.

**Why.** Some servers count their calls from zero each turn. With `call_0` still in the background, the next
`call_0` took its row, its asks and its end.

- Used is every id the session held since it was opened, also one a compaction took, and those in the file.
- The new id is the old one with a number behind it. Kimi's keep their shape (`functions.bash:57`), as its
  parser needs that.
- Sessions stored before this can have an id twice, so a reader of a stored transcript still expects it.

## 34. The client lays out what needs a width

**Decision.** A tool body is lines of spans with style names, no width and no colors.
`SnapshotLine::layout` marks a Markdown document, a fold or a row that has to fit, and each client lays it
out for its own screen.

**Why.** Two clients have two widths and two themes, and a host has neither.

- The source is in the lines, so a client that lays nothing out still shows the text. Folding goes along,
  as only the client knows how many rows a document takes.
- A click names a line of the body, never a row.
- `ToolBodyPatch` sends what changed. The host compares, so no plugin has to say.
- **Code** has the name `syntax:<scopes>`, and the client runs its theme over the scopes, so the colors are
  those of a local tab. In the process of the plugins they get real colors, as some blend them.
- **Text that types out** has the name `reveal:<key>:<style>`. The whole text is always there.

## 35. Settings, tasks and wakes

**Decision.** What a client sets goes to the host, which tells every client and stores it. The last one
wins. A result of background work starts a run of an idle session by itself where the open asked for it
(`BackgroundMode::Wake`).

**Why.** Two writers of one file lose data, and only the host is there for sure when a task ends.

- **A client says only what its own user changed.** It never answers what another client set, or two would
  answer each other for good.
- **A title** becomes one line without control characters, as it reaches terminals.
- **A path** of a client is looked up apart from the driver, as its disk may never answer.
- **`SetCwd`** is for the own host of a TUI, which changes the cwd of the process itself. The root of the
  permissions stays, or a client could give the agent a folder by going there.
- **A plan path** has to be in the folder for plans or the one the session was stored with, as the agent
  may write it without asking.
- **A draft** says who else wrote it, as Enter on a plugin's text can run a command.
- **A wake** comes only for an idle session, and the user goes first: not while a prompt is queued, an ask
  waits or a client holds wakes (`HoldWakes`), as the TUI does while a form of its own is open. A hold goes
  with its subscription. A result the user stopped wakes nobody.
- **A wake is told ahead** (`Background::wakes`), or a client would take the session for idle and notify.
- **With nobody attached** a result still starts its run, without a limit, as in a TUI left open in `tmux`.
  The docs and the farewell of `--remote` say so. In a session of an editor it waits for a prompt.

## 36. A host saves a session as it goes

**Decision.** One `Recorder` per session hears every agent event and hands the writer a snapshot when
something changed, 250 ms apart. A prompt that lands, a first answer, the end of a run, a compaction, a
rewind and a close do not wait for that.

**Why.** A session that is saved as its run ends loses the run in a crash.

- **The disk rests** for 10 times as long as the last write took, 30 seconds at most, so a slow one is not
  kept busy.
- **Nobody waits for the disk.** So a prompt can be lost in the moment between its run and its write.
- **When a session gets its file:** with its first message where somebody comes back to it, and in a script
  with the first answer, or a failed one would leave a session in the list.
- **Looking changes nothing.** A file is written only after a real change.
- **What waited does not run by itself.** The queue and the draft are in the file, without images. The next
  host tells them as the draft. Only `--exit-on-done` sends them, as nobody is there to press Enter.
- **Cuts.** The session as it was before a compaction or a rewind is handed over first, for the archive.
  What a run says once a rewind was asked for is in no archive. A cut drops the outputs and subagents that nothing reaches any more. An answer that was cut without its
  receipt is owed again and wakes nobody.
- **A result on its way** is owed in the file until the transcript has it, so after a crash the model hears
  that it was lost.
- **What only a newer maki can read** goes to the archive before the first write over it.
- **A failed write** is tried again, every client reads that it failed and that it works again, and the host
  stays up for it (27). As the process ends, stderr names what no disk took.
- **One writer.** The recorder holds the claim of the session until its last write landed. A TUI process has
  one writer for all its hosts, so after a `/reload` a session goes on from what that still owes.

## 38. What a client asks of the host's machine

**Decision.** `!`, the quota, the models, the MCP servers, the permission rules, the plan and the files are
read and run by the host, for a tab in its process too.

**Why.** For a remote tab the own process and the own disk are the wrong machine.

- **`!` is no tool call.** It runs in the folder of the session with no rule asked, as the user typed it.
  Every client sees it. The model hears of it with the next prompt, and never with `!!`. It ends with the
  session or after 300 s, and a detach leaves it running. The host never reads one out of a prompt, a
  draft or a plugin's text.
- **The quota and the rules** are told once a client asked. A plain ACP client gets neither, nor the output
  of `!`, as an editor may log what a thread shows.
- **The rules that count are those read as the session opened.** After that they change only by an "always"
  answer or a removal in maki. What somebody else writes into a file counts from the next open, or an
  allow would count that nobody gave here. `error` names a file that cannot be read.
- **A removed rule** goes from every session of the process at once, and is matched by all its fields, never
  by its place in the list. Processes that change one file take `permissions.lock`.
- **The plan.** As a run in plan mode ends with nothing left to do, the host reads the file and offers it.
  The first answer counts, and each text is offered by itself once. `take` leaves plan mode, and the client
  sends the prompt, as that can go to a new session.
- **Sessions share MCP servers** that are configured alike. Only the own host of a TUI opens a browser for
  a login. Any other says `NeedsAuth`.

## 39. A stored session tells what its turns did

**Decision.** As a host opens a stored session it tells the calls and subagents of earlier turns with the
events of a live one, the newest first, up to 2 MiB (`HostSettings::earlier_bytes`). In the process of a
TUI there is no limit.

**Why.** The transcript has only what the model read. A client in a new process would see no diff, no
subagent and no end of a moved call.

- All of it is settled and goes only to the log. Nothing is billed or stored again and no plugin hears of it.
- The log starts behind it, so a long session pushes no live event out.
- **Rows.** A plugin draws a row again once a client has it on its screen (`DrawCall`). A click is the same
  command with a line, and every client sees the row unfold.
- What the file does not have is left out, like how long a call ran or the note of its plugin.

## 44. A port beside ssh

**Decision.** `maki serve --listen ADDR` takes clients on a port, and `--remote maki://host` is the client.
Each connection that shows the secret gets a `maki attach --stdio`. So a host knows nothing of it.

**Why.** Some machines have no ssh. TLS with a key that the secret pins needs no certificates.

- **The secret** is a token and the fingerprint of the listener's key. It is in no command, link or log. The
  client checks the key first, so the token goes to nobody else, and it never tries another one by itself.
- **Whoever has it is the user.** A team gives each person an account.
- There is no default address and no flag without TLS, on loopback either.
- `maki serve secret --new` drops who is connected within 2 seconds. What was started in the hosts goes on,
  and the command says so.
- At most 16 may knock at once, for 10 seconds each, and one more pushes out the oldest.
- The listener starts nothing before the token was right, and runs the maki on the disk, so it outlives
  updates.

## 45. Plugins run on the host, and the client draws

**Decision.** A plugin runs whole in the process of the session. What it shows is `SessionEvent::Ui`, and
what a user does there is `Command::Ui`, also for the tabs of a TUI's own process.

**Why.** A plugin's loop draws and knows the data at once, so it does not split in two. Windows that each
client builds again are two versions of one thing.

- **Open windows are state of the session**, so a client that comes late finds them.
- **A list** (`UiEvent::Pick`) is sent with all rows. The client filters and moves by itself and sends only
  what was picked.
- **Keys** of other windows go in batches, one on its way per window. What is typed behind a command waits
  until its window is there.
- **What only a client can do** is a `UiAsk`: go to a session, show a task, edit a file. The client edits a
  copy, and the host writes it back only if the file is still the same. If not, the client keeps the copy
  and says where.
- **The popup of `@`** is the client's, as it edits the input. The host ranks the files and asks the plugins
  for their rows, and the client narrows the last answer until the next one is there.
- A host whose plugins have no UI refuses `Command::Ui`, and a window there reads as closed at once.

## 46. One terminal over the wire

**Decision.** `/terminal` shows a login shell in the folder of the session, and `/login` on a remote tab
shows `maki auth login` there. It goes by the link that is open (`SessionApi::terminal`).

**Why.** One answer for all that is rare. `ssh -t` would ask for the password again, and a port has no ssh.

- **A client picks a program and never names one** (`TerminalProgram`). It gives no right that `!` does not.
- **Only the user opens one** (`ByUser` in `maki-ui/src/app/commands.rs`), as the bytes reach his terminal
  raw. ACP, the SDK and `-p` have none. A command that came back in a draft of a remote host is nobody's,
  so he types it again.
- It is no event, so it is in no log and no view. It lives as long as one request and ends with the link,
  the subscription or the session.
- Each piece waits until the other side took it, with 8 ahead at most, so a flood holds up no event.
- **No key meant for it reaches the chat.** Unless the user left by himself, the client drops all until an
  Enter that stands alone. `~.` behind an Enter leaves one that hangs.
