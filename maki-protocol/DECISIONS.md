# Remote maki: decision record

Internal record for the remote maki work (one session host, thin frontends, ACP v2 for
other clients and the `SessionApi` itself between maki processes). Recorded in WP1. Until WP11 (decision 2) a decision is edited in place. From
then on it changes only by a new entry here that names the one it replaces.

## Background

- The October remote sessions doc (parked) is kept for its host/client split: the seq
  log, stable ids, asks as host state, cancel watermark as data, named styles with no
  width on the wire, serializing loopback in CI. Its finding that the wire is not
  `AgentEvent` still holds. Its protocol decision (no ACP) is reversed by decision 1.
- It rejected ACP because attach, redelivery and multi-client were unspecified and a
  breaking v2 was coming. ACP v2 Preview (2026-11-20) now specifies them: `messageId` on
  `session/prompt` with held prompts, `idempotencyKey` and retry classes,
  `session/resume` with `replayFrom`/`replay_complete`, `state_update` with a background
  list, `tool_call/cancel`, `subagent_update` and child sessions, chunked terminal and
  tool output, open enums, `_meta` patches, standard `session/fork` and
  `cursor_update`.
- WP7 does the SDK-over-ACP work. Per-project child processes stay, and the relay
  becomes the `maki serve` supervisor (WP6, WP13). Both ACP issues (cancel stop reason,
  ask correlation) are fixed.

## 1. Wire

**Decision.** Clients of other makers (Zed, JetBrains, web, phone) speak ACP v2. Between
maki processes the wire is the `SessionApi` itself (decision 26), which a maki peer asks
for at `initialize`. Either way the in-memory model is `maki-protocol::SessionEvent`, and
v2 is one lossless codec of it. (Rev 8, WP11: maki peers spoke v2 before.)

**Why.** On v2, other clients see the same stream as the TUI, minus maki extensions.
`SessionEvent` is not a v2 mirror, because a mirror loses the committed provider
`Message`s that `-p --verbose` and the SDK print. Between maki processes v2 could not
keep a remote fold equal to a local one: it carried no subscription id, flattened error
codes, answered before the events of a command, served one subscriber per connection,
could not rebind, and had no method for many commands. Fixing that took a `_sh.maki/*`
method for every `SessionApi` call, and the tripwire of decision 12 fired.

**Consequences.**
- `SessionEvent` is `AgentEvent` minus pointers, plus ids, run lifecycle and origin.
- Both wires share the `Connection`, the daemon and the relay. `initialize` picks the
  frontend of each connection: `"sh.maki/session_api"` in the client's capability
  `_meta` gets the native wire, a protocol version gets ACP v1 or v2.
- `RemoteHost` speaks only the native wire. A host that answers with ACP is refused,
  and the error names the version it offered, so an older maki reads as one.
- On v2, `_meta` carries what v2 has no field for.
- Extension names:
  - methods: `_sh.maki/<area>/<verb>`
  - enum values: `_sh.maki/<name>`
  - `_meta` keys: `sh.maki/<name>`
  - capabilities: capability `_meta` entry `"sh.maki/<feature>": {version}`, the same map
    as `HostInfo.features` (decision 22)
- Extensions move to standard fields as v2 adds them (steering, queueing, seq cursors).
- An extension method's capability key is the host feature its command needs, or its
  own name when every host does it (`queue_move`, `auth_code`). A connection is served
  one only when the client is a maki peer that advertised its key, and the host does
  the command, so a command the host lacks is never offered. Everyone else gets
  `-32601`. The extensions serve v2 clients that know maki, never a maki peer.
- `_sh.maki/queue/move` breaks v2's rule that held prompts run in the order received.
  A client that sends it asked for that.
- Rewind is v2's `session/rewind` with `session_rewound`, never an extension, and is
  not served until the host rewinds.

## 2. Serde

**Decision.** Protocol types are reviewed as a schema snapshot diff until WP11. From
WP11 on, the first serialized consumer, they are append-only like `Message`. Every
protocol enum has an `Unknown(Value)` variant that is preserved and re-encoded.

**Why.** Shapes still move until a real client depends on them. After that, an old
client must read a new host and a relay must not drop what it does not understand.

**Consequences.**
- Each enum gets an `Unknown` round-trip test, and the schema snapshot is a checked-in
  test.
- Fields are added with defaults, variants only added, from WP11 on.
- The rule is permanent. `Unknown(Value)` is what makes it affordable.

## 3. Process

**Decision.** Plain `maki` stays in-process and its sessions end when it quits.
`maki serve` and `maki attach` are opt-in. A session has one live owner.

**Why.** Local use must not pay for a daemon or change lifetime semantics. Two owners of
one session would mean two writers of one session file.

**Consequences.**
- `maki -r X` on a session the daemon owns offers to attach.
- `maki session delete X` refuses while X is live.

## 4. Close versus detach

**Decision.** `close` stops the work (v2 `session/close`). `detach` only ends a
subscription.

**Why.** A dropped connection or a closed laptop must never kill a run.

**Consequences.**
- Quitting an attached TUI and `--remote` exit detach. A lost connection only drops the
  stream, and the client rebinds within the grace period (decision 15).
- A detach is final. The subscription leaves `Clients` at once and cannot be rebound.
- Nothing but an explicit close ends a hosted session.

## 5. Attendance is per subscriber

**Decision.** Attendance (`Interactive`, `Unattended`, `AutoAllow`) belongs to the
subscriber, not the session.

**Why.** A TUI and a `-p --remote` script can watch the same session with different
answering policies.

**Consequences.**
- An ask follows the policy of the client whose prompt started the run the asking work
  started in. A call or a subagent keeps that client for life, also once it moved to the
  background and the run ended, whoever's run is open by then. Else an `AutoAllow` script
  that starts a run would allow, unseen, what an interactive client's background work
  asks. A subagent nested in a call or another subagent has the client of what opened it.
- A client that messages a subagent gave it work too. So a subagent's asks are allowed at
  once only while every client that gave it work is `AutoAllow`. A message from an
  `Interactive` client holds for the subagent's life, also once that client left, and for
  what the subagent opens, which asks under its stamp or not at all. A message from an
  `AutoAllow` client never loosens the work of an `Interactive` one. An ask that is not
  allowed goes to whoever may answer it.
- The `task_message` tool follows the same rule: the message is the work of the client
  whose run's model sent it. The subagent's control notes that run, and the host reads its
  sender. A wake has no sender, so once its model messages a subagent, the asks of that
  subagent follow the session default. With only scripts attached they then wait, as the
  wake's own asks do.
- **A steer gives work to the run that reads it.** From its `Steered` on, the asks of that run,
  of its background work and of its subagents follow every client the run has work from. So
  they are allowed at once only while each of those is `AutoAllow`, and once an `Interactive`
  client steered into the run of a script, they go to whoever may answer. That holds for the
  subagents the run already had too, since no ask says which prompt it comes from. A steer that
  is still queued changes nothing, nor does it for an ask that is open. A woken run that reads
  one still follows the session default.
- The host finds the clients by the agent's id of the run, which every event of the work
  carries. The sender comes off that run in the fold, and who steered it is noted beside the fold
  as the steer lands. A question goes the same way.
- A run's end withdraws the asks of its own calls only. A question from a call that moved
  to the background waits until it is answered or that call ends.
- Once a client that gave the work is gone, the asks wait for any `Interactive`
  subscriber, else `unattended_asks` decides (decision 7). They never pass to an
  `AutoAllow` client whose run is open.
- A session a plugin opened by itself, by chat session id (decision 30), never asks: it
  has no answer channel, so the agent denies what would need one. The host's own check,
  which gives such an ask no sender, is defensive.
- Background wakes follow the session default: only `Interactive` subscribers attend
  their asks. With none attached, `unattended_asks` decides (decision 7).
- `AutoAllow` answers allow-once. It never writes `session_rules` or `yolo`.
- `AutoAllow` attends only the runs it started and the work they left behind, while no
  other client gave to that work. With only such scripts attached, all other asks count
  as unattended for `needs_input`, `AskPending` and `deny_after`.
- A subscriber changes its own attendance and `AskKinds` with `Command::Attend`, like
  an SDK permission-mode switch. It is a command on its subscription, not a new
  subscribe, so nothing replays and its queued items and asks keep their sender.
  `Clients` announces the change, pending asks reroute at once as on a detach, and a
  subscriber that is now `AutoAllow` allows once the pending permissions of runs it
  started and their background work, unless a client that is not gave to that work too.
  The SDK frontend's rebind-based switch moves to it in WP9 commit 2 or a follow-up.
- A rebind applies its `Subscriber` on that same path. So a reconnect never undoes an
  `Attend`, nor leaves its own run waiting on a permission it now allows. A
  reconnecting client sends its current attendance, so `RemoteHost` (WP11) remembers
  the last `Attend` it sent.
- `Attendance` stays a unit enum (decision 19). A mode that allows only some tools
  unasked, like an SDK `allowedTools`, is a sibling field `auto_allow_tools: Vec<String>`
  (tool keys spelled as in config, empty by default) on `Subscriber` and
  `Command::Attend`, never data on `AutoAllow`. It changes what `Attend` means, so it
  comes with its own feature key (decision 22).

## 6. Tool set frozen per frame

**Decision.** The tool set is fixed at open or resume. Attaching never changes
`ToolOverrides`.

**Why.** Requests are append-only. A client attaching mid-session must not rebuild
`tools` and void the prompt cache.

**Consequences.**
- Asks go only to subscribers that advertise the ask kind.
- If no subscriber can render an ask, it is queued unanswered (decision 7).

## 7. Asks with no subscriber

**Decision.** `unattended_asks = "wait" | { deny_after = "<dur>" }`, default `wait`.

**Why.** A detached session must survive until someone returns, and a user who prefers
progress over waiting can opt into a timed deny.

**Consequences.**
- Sessions expose `needs_input`.
- A bundled `AskPending` notifier hook ships. It fires only for an ask that waits, so a
  zero `deny_after` denies with no notice.
- Nested ctx sessions with no answer channel are still denied, not parked (82baf5d).

## 8. Which side applies each setting

**Decision.**
- Server: providers and auth, permissions and trust, plugins, init.lua tools, Lua
  keymaps and commands.
- Client: theme, notifications, editor, clipboard, image paste, terminal and keyboard
  protocol.
- A remote client reads its settings from the client machine's global `init.lua`, which
  the binary runs without plugins. Not a client toml. maki-ui gets a plain `UiConfig`
  and stays free of Lua.

**Why (the split).** Server-side settings decide what the agent may do and must be
the same for every client. Client-side settings depend on the terminal and person in
front of it.

**Why (the global init.lua).** What the code does today:
- `ui.*` keys reach maki-ui only as `maki_config::UiConfig`, built from
  `RawConfig.ui` (`maki-config/src/lib.rs:735,1355`). `RawConfig` comes from
  `maki.setup({...})` in init.lua (`maki-lua/src/api/util/setup.rs:42`). maki-ui never
  evaluates config itself.
- Editor, clipboard and keyboard protocol are not config keys. They come from
  `$VISUAL`/`$EDITOR` (`maki-ui/src/terminal.rs:776`), terminal and mux detection
  (`terminal.rs:461`) and flags pushed at startup (`terminal.rs:747`). They are client
  side by construction.

So the open question only concerns `ui.*`, and init.lua is already the one place users
set it. A client toml would be a second surface for the same keys: users would set
`ui.theme` twice, or see it ignored on attach. The planned client-side VM for
`kind = "ui"` plugins ("Later") also wants Lua on the client, so this run is its seed,
not a dead end.

**Consequences.**
- Every client already runs the global init.lua to find the daemon's socket (decision
  27). The `ui` table comes from that same run, so there is no second, restricted VM. It
  is the user's own file and runs with the full Lua API, as it does locally.
- No plugin is loaded and no `maki.pack` package is installed.
- Besides `ui`, a client reads the `serve`, `storage` and `telemetry` settings. The rest
  belong to the server.
- Project init.lua is not read on the client: the project lives on the server.
- A `ui` value out of range warns, and all of `ui` falls back to the defaults. An
  init.lua that fails to run stops the client, since the socket and the log settings it
  names would be unknown.
- `--no-plugins` is refused with `--remote`: it only shapes a local stack (decision 28).
- Known limit: a `ui` value computed from a plugin (`require("x").theme`) fails the run
  of the file. `ui` values must be literals or plain Lua.

## 9. Remote login

**Decision.** Credentials live on the server. Login uses standard ACP `auth/login` plus a
URL elicitation scoped by `requestId`.

**Why.** The server makes the provider calls. Secrets must never sit in a generic form a
third-party client may log.

**Consequences.**
- Code paste only through `_sh.maki/auth/code`, for maki clients. Form mode must not
  carry secrets.
- Loopback-callback flows are disabled for remote clients.
- Login is host-level, outside sessions: `SessionApi::login(LoginRequest { provider },
  site)` answers a `LoginFlow` once the user has a page (`LoginPage { url, code,
  paste }`, what `Ask::Auth` carries in a session), with a paste channel and a `done`
  future. `HostInfo::logins` lists the providers, which ACP v2 offers as `authMethods`
  to a client that opens URL elicitations. `logout(provider)` forgets one.
- One login per provider runs on the host at a time. A second is `login_in_progress`,
  so one client cannot flood a provider or hold its callback port.
- `LoginSite` comes from the transport's config, never from the client, and is not
  serde, so no relay can read a claim of one. `maki acp` over stdio is `Local`, a
  daemon's transport `Remote`. Providers
  pick the flow in one place (`oauth_loopback::select_login_method`): `Remote` gets a
  device code, `Local` a browser with a loopback unless the machine is reached over
  ssh or runs in a container, and only `maki auth login` at a terminal is asked.
- The v2 page is a URL elicitation scoped by the `auth/login` `requestId`, and
  `elicitation/complete` follows the login. A declined page gives the login up.
- Accepting a session's `Ask::Auth` page answers nothing. A pasted code
  (`_sh.maki/auth/code`) answers the ask, or the host resolves it once the provider
  signed the user in.
- `auth/logout` names no provider in v2. A maki client names one in `_meta`
  (`sh.maki/provider`). Any other signs out only of what it signed in to on that
  connection.
- Plugin providers' login hooks talk to a terminal, so they stay with `maki auth login`.

## 10. Trust

**Decision.** Trust is an `Ask`, routed to the attaching client before a worker builds
its stack. A trust change restarts the worker process.

**Why.** Trust gates code that runs while the stack is built, so it must be answered
first. Restarting keeps trust immutable for a process lifetime.

**Consequences.**
- A live worker never calls `set_var`.
- `Ask::Trust` is part of the ask set from WP1. It names the gated files, and its answer
  is the card's three-way `TrustAnswer`.

## 11. Session state is a fold of the log

**Decision.** Commands are intents and events are facts. Every client-observable change
to session state is an event, so `state = fold(events)` (after
tardigrade.sh/notes/why-tardigrade).

**Why.** Attach, replay, multi-client and catch-up then all reduce to one function.
Mutable host state kept beside the log drifts from what clients see.

**Consequences.**
- `SessionView::apply` is pure and deterministic: no clock, no I/O, no ids minted.
- There is no snapshot type. A subscriber with no valid resume point gets a prefix of
  ordinary events the host synthesizes from the fold (history, full-replace state
  events, open runs, pending asks), ending in `ReplayComplete` (decision 21). Folding the
  prefix, or replaying from a valid `seq`, gives the same view as staying connected.
- `SessionEvent::Ui` is the one variant that is no fact. It is a plugin UI delivery to
  one stream (decision 23): never logged, never in a catch-up, skipped by the fold. It
  carries the `seq` of the last logged event before it, so it is a valid resume point
  and live logged `seq`s still rise. Anything a reconnecting client needs back is fold
  state instead.
- No event restates what others imply. Running or idle follows from `RunStarted` and
  `RunEnded`, waiting on a person from `Ask` and `AskResolved`, the stop reason from
  `RunOutcome`. There is no `State` event. `Background` is the one exception
  (decision 30). Nor does an event restate its envelope: the subagent an ask is from is
  the `Sequenced::origin` it came in, which the fold keeps as `PendingAsk::origin`, and
  who answered is `Sequenced::by`.
- `Usage` carries the turn's spend, its provider stop reason, and the cumulative
  `SessionTotals` of the session its origin names. The root's totals include every
  descendant's, summed by the host, and start from what a stored session spent. A fold
  keeps the last value per session and never adds. `SessionEnded` carries the final ones.
- A stored session's spend shows from its first event. At open the host publishes a
  `Usage` whose turn spent nothing and whose totals carry it, so the prefix has it too.
  `RunEnded::spent` is what that run spent, itself and what it spawned, never a
  running total.
  It is priced at the model the session recorded, never the current one. The open does
  not wait on the catalog: a recorded model other than the current one is priced in the
  background, and a later `Usage` adds the cost. If no provider serves that model any
  more, the cost stays unknown.
- A turn cut mid-stream was still billed, so the agent reports it like any turn, at an
  estimate and with no stop reason. Every billed request is one `Usage`. Its message is
  what streamed (thinking and text). The note that tells the model its reply was cut
  lives in history only.
- A subagent's runs end on its own stamped `Done` or `Error`, so each ends with its real
  outcome and bill. A nested session's ends stay with the subagent above it, whose stamp
  its events carry. A subagent ends as a session on its own stamped `StreamClosed`, the
  last event it sends, never by polling its control, so its end never overtakes its last
  commit. A frontend never takes a stamped end for the root's. One still open when the
  root's stream closes was stopped with it, so the host ends it as cancelled, its open run
  first, ahead of `SessionEnded`.
- Every session of the tree, root or child, runs between a `RunStarted` and its one
  `RunEnded`. A root run starts when the host dispatches its items, so a run that fails
  to start still ends. An error with no run to carry it ends the session as
  `EndReason::Failed`. A run's end and a `Retry` fail the session's open calls.
- The transcript is the agent's history. `MessageCommitted` comes from the history's own
  report of each append (`AgentEvent::HistoryAppended`), never from a host diff.
- `HistoryReset { keep_through, messages }` keeps the committed messages through
  `keep_through` (none when `None`) and appends `messages`. A rewind is a cut with no
  messages. A compaction, or any other rewrite of the history, keeps none and sends the
  history as it now is. A fork or replace sends what it needs. The fold drops the settled
  calls it leaves without a name (decision 31).
- Host-side queue, pending asks, background list, config and title derive from the same
  fold. Whether a queued item is a steer changes where it queues and what joins a run,
  so it is fold state too (`QueueItem::steer`).
- The one exception is a hand-over between two facts: the items the run took off the
  queue and has not landed yet, and which of those a request named. The host keeps
  them beside the fold. A client sees only the `Steered` or `ItemDropped` they end in
  (decision 16). Until then the fold lists the item, though the host refuses to remove
  or move it.
- Tests are trajectories: fixture events in, view out.
- Scope is the session/host boundary. Agent loop internals stay as they are.
  Composing them over the log is listed under "Later" in the plan.

## 12. Tripwire for a native wire

**Decision.** The tripwire fired in WP11 (rev 8), so maki processes speak the native wire
(decision 26) and other clients stay on ACP v2. Clients of other makers move off v2 only
if v2 breaks things faster than both ends can be upgraded together.

**Why.** The tripwire was maki-only extensions dominating the traffic between maki
processes. Keeping a remote fold equal to a local one on v2 needed a `_sh.maki/*` method
for each `SessionApi` call, which is that. The native wire costs nothing to keep
lossless, because the `maki-protocol` types are its schema.

**Consequences.**
- Pin the v2 schema and upgrade host and client together. WP9's round trip and acp-tck
  catch drift. acp-tck is experimental, so its failures get triaged first.
- `SessionEvent` stays wire-independent: the native wire carries it as it is, and v2
  through its codec.
- The native wire changes only as the protocol types do, append-only from WP11
  (decision 2). An older peer reads a newer one, with `Unknown` for what it cannot name.

## 13. `/move` is not scheduled

**Decision.** Do not build `/move` (migrating a live local session to a remote host).
ssh plus tmux by hand covers the case until M3. M3 (headless `--remote`, Zed attach)
and M4 (TUI attach) replace it.

**Why.** Built now, it would be thrown away at M4.

**Consequences.**
- The `/move` design doc stays as a fallback if M4 slips.

## 14. Editing host files from a remote TUI

**Decision.** Plan and memory editing on a remote session use a temp file plus a
hash-checked write. They are not refused.

**What calls `open_editor`.**
- Prompt editing (`terminal::edit_temp_content`, `maki-ui/src/terminal.rs:755`): a temp
  file already. Stays local (WP17).
- Plan: `BuiltinAction::PlanEditor` (`maki-ui/src/app/mod.rs:1854`) and the plan form
  (`maki-ui/src/app/plan_form.rs:211`) emit `Action::OpenEditor(path)` for a host path.
- Plugins: `maki.ui.open_editor(path)` (`maki-lua/src/api/ui/mod.rs:1288`) becomes
  `UiAction::OpenEditor` (`maki-ui/src/event_loop.rs:1407`). The bundled memory picker
  uses it (`plugins/memory/init.lua:406`) on a host path.

**Why.** Plan review is a core plan mode flow. Refusing it would make the remote TUI a
lesser TUI, against the goal of no mode-specific TUI code. The client side already
exists: prompt editing is the same temp file round trip.

**Consequences.**
- The edit request carries path, content and content hash. A LocalHost client opens the
  path directly, as today. A remote client writes a temp copy that keeps the file name as
  suffix (for filetype detection), runs its own `$EDITOR`, and returns the new content.
- The host writes only if the file hash still matches, then replies with the editor exit
  code. `open_editor`'s contract ("read the file back") holds on both paths.
- On a hash mismatch nothing is written, the reply is `-1`, and the client keeps its
  temp file and flashes its path. User edits are never dropped.
- Non-UTF-8 or oversized files are refused with `-1`, as is a client that detaches
  mid-edit.
- The request goes to the client that caused it (`Lineage.client`, WP16).

## 15. Commands carry their sender and key

**Decision.** `subscribe` takes a `SubscribeRequest` and returns a
`Subscription { id, epoch, events }`. `send(sub, key, cmd)` takes that `SubscriptionId`
instead of a `SessionId`: the subscription names both the session and the sender. `key`
is a client-minted `CommandKey` that makes every command idempotent. `Sequenced::by`
names the subscription whose command caused an event. A full-replace `Clients` event
lists every attached subscription with its `Subscriber`.
`SubscriptionId` is a host-minted string, never reused, even across host restarts.

**Why.** Decision 5 routes an ask by the client whose prompt started the run, and
"answered on <client>" and "changed by another client" need a source. With a bare
`SessionId` the host cannot tell two clients apart. One envelope field covers every
event a command causes, so no event grows its own `by`. Likewise any command can be
resent after a lost ack, so the key sits on the envelope, not on a few variants.

**Consequences.**
- Every command needs a subscription. A frontend subscribes before it sends.
- Each `QueueItem` names its sender. `RunStarted` names its items, and its `by` is the
  first item's sender, so the fold knows whose attendance the run follows (decision 5).
  Host-queued items have no sender and follow the session default.
- A run opens when the agent starts it, not when the host hands over the work, so a run
  the agent starts first (a compaction a plugin asked for) keeps its own cause. Work that
  fails before its run starts still gets one run, which ends in the error.
- `AskResolver::Answered` takes its answerer from `by`. Asks route by the `Clients` fold,
  which is how decision 11 keeps the routing table out of side state.
- A counter would start over with the host, and a logged `by` would then name the wrong
  client. Hence a string.
- The host applies one session's commands one at a time, in the order their `send` calls
  began, whatever each waits on first (a model switch warming the catalog, a path on a
  slow disk). A remote host keeps the order its connection delivered them in. Commands of different
  sessions do not wait for each other.
- The host caches the ack per key and answers a resend with it, acting once. The same
  key with a different command is rejected with `RejectCode::KeyReused`.
- The host puts the events a command caused on the streams before it returns the
  command's ack. So a frontend that holds the ack finds those events in its stream
  already, and once it read what its stream holds, its fold tells what the command did.
  Frontends rely on this: the v2 pump settles a resent prompt key this way (the prompt
  waits, runs, ran, or left the queue before this client heard of it). Any
  `RemoteHost` must keep the order, so it hands over a command's events before its ack.
- **The ack of `Command::Background`** can take seconds, as the hook of a plugin decides and
  the receipt is told after that. No other command waits for it, or an Esc sent right after
  would. So its ack can come after those of later commands. The host asks the plugin in the
  order the commands came. A resend that comes before the ack gets the same one, and moves
  nothing again.
- **`ReadPermissionRules` and the removal of a saved rule** are acked late too, once the files were
  read or written, since a disk may never answer. No other command waits for them, so a prompt
  sent right behind a removal can still run under the rule. Only the ack says that it is gone.
- **The ack of a cancel** says that the stop is on its way, for a run, a call and a command line
  alike. Their end follows once the work is really over.
- `Command::Ui` is the exception to both rules above. A keystroke is no retried
  intent, so it keeps no ack and never evicts a prompt's. And it does not wait behind a
  command still resolving, so typing in a float never stalls on a model switch.
- `Command::HoldWakes` keeps no ack either. The hold went with its subscription, so a client that
  comes back as a new one and sends it again must not hear that it holds already.
- Acks last one epoch (decision 21), but a prompt outlives it: its message keeps its key
  as `Message.message_id` (decision 17). A prompt resent after a host restart, or from
  another connection, is known by its message, answered `Queued { item }` and not run
  again. Any other command resent after a restart acts again, so a client checks the
  prefix before it resends one.
- A resend is known only while its prompt is in the transcript. Once a compaction drops
  the prompt, a resend after a restart runs again. That is fine: a client resends right
  after a lost ack, long before a compaction.
- So a key must be unique in its session forever, never a per-process counter: a resumed
  session would take a counter's `1` for the prompt it stored under `1`. Clients mint
  `MakiId`s.
- The cache holds a digest of each command, not the command, and a bounded number of
  keys, oldest out first. A resend of a key that left the cache acts as a new command,
  unless the key names an item still queued, one the agent runs, or a committed prompt.
  So a client resends only right after a lost ack.
- `QueueItemId` is the key of the command that queued the item. No command carries an
  idempotency field of its own.
- A subscription whose stream dropped (connection lost, or the host dropped a slow
  subscriber) stays in `Clients` and rebindable for a grace period. Its length is a host
  setting, not on the wire. `SubscribeRequest::rebind` takes the id over, so the asks
  routed to it and the items it queued stay live across a reconnect. After the grace
  period its asks and items follow the session default.
- An explicit `detach` is final. The subscription leaves `Clients` at once, its pending
  asks reroute at once per `unattended_asks` (decision 7) and its items follow the
  session default. A detached, unknown or expired id gets a fresh one.

## 16. Queue items are the unit of work

**Decision.** A client `/compact` is a queue item named by its command's key, like a
prompt. `RunCause::Prompt { items }` and `RunCause::Compact { item }` name the items a
run consumed. A plugin's compaction request is an item the host minted, with no sender.
A queued prompt keeps the mode and workflow it was sent under. `CancelTarget::Item`
cancels the run holding an item, or drops the item if it is still queued, and does
nothing once it finished.

**Why.** SDK and ACP must tell their own compaction from a plugin's, and a prompt's
answer from a background wake. Esc right after Enter must stop that prompt and never a
later run, which the agent's input-id watermark does today.

**Consequences.**
- Mode is a permission boundary and workflow picks the tool catalog, so items only share
  a run when both match, as `shared_queue` batches them today. They must also share a
  sender and an `InputSource`, since asks follow the sender's attendance and plugins
  read the source. Only an explicit steer crosses these lines.
- Every queued item ends with exactly one terminal fact: the `RunEnded` of the run that
  names it, or `ItemDropped { item, reason }` when it leaves the queue without running
  (`DropReason`: cancelled, removed, session ended, failed). The fold removes a dropped
  item, so no `Queue` restates it. Frontends resolve their prompts on these facts and
  never diff `Queue` snapshots.
- The queue is the host's alone, and the run in flight steers on it: the host offers the
  prompts at its front that would share the run, and the steers, to a buffer the agent
  polls at each turn boundary. One it takes is announced as
  `Steered { kind: Interrupted, item }` once it lands, which the fold removes from the
  queue and adds to the open run's `RunCause::Prompt::items`, so that run's `RunEnded`
  ends it. A run a result woke has no items, so its first one makes the cause a `Prompt`
  of that item. A client that attaches later then no longer sees that a result started
  the run, but one that waits for the prompt hears its end. Until an item lands the fold
  still lists it. One the agent took but never landed (its run was cut first) stays queued.
- Only a `CancelTarget::Item` of a taken item cuts the run, as it cuts the run of any
  item that run holds. `QueueRemove` and `QueueMove` never cut a run: ACP's
  `$/cancel_request` is a remove, and must never stop a run. From the take on they are
  refused with `ItemNotQueued`, since the run reads the item unless something else cuts
  it first. The ack is due before the host knows which, so it says what is true then:
  the run has the item. A refused remove still names it, so if the run is cut before
  landing it, it drops `Removed` instead of queueing again. Named by a remove and a
  cancel, it drops once, for the first. What was taken and named stays host-only
  (decision 11).
- `QueueMove` names the item to go before, `None` for the end, never an index: an
  index lands wrong once another client changed the queue in flight. Both items must
  be queued in the same session, or it is refused with `ItemNotQueued`, as an unknown
  item is. The run may have taken the one named `before`, since that still sits in the
  queue until it lands.
- What the first interactive client types under the session's own mode and workflow steers a
  run a result woke, as if that client had sent the run. Its asks follow the session default
  all the same. Another client's prompt waits for the end of the run, and any client's steer
  joins. The host picks the client as the run starts, so one that attaches later has to steer
  too, like a phone that comes back.
- Compactions never steer. Prompts that queue up behind a run without steering it go
  out together as one run, as the TUI batched them.
- Every prompt commits its user message under its item, the one that drives a run and
  each that rides with it or joins it, so a client finds its prompt by the key it sent.
- `Command::Steer` queues its item behind earlier steers and ahead of the rest, marked
  `QueueItem::steer` so every client and the host's offer read it from the fold. The
  run in flight is offered it even under another mode, workflow or sender, a run that
  resolves an MCP prompt too, since the user asked for that run to read it now. It joins
  at the next turn boundary like any steered prompt. With no run in flight it runs next.
  It never cancels a run, that takes a `Cancel`.
- Slash commands are the host's. It publishes `Commands` (full replace) at open, when
  its MCP prompts arrive and when plugins change theirs. It is the one catalog: plugin
  commands ride it with `CommandInfo::plugin` and `max_args`, behind the host's own,
  and a plugin command whose name a host command has (case-blind) is left out. Only a
  host that serves plugin UI lists them, so an ACP v1 or SDK client is never offered a
  command that cannot run. A prompt led by a plugin command runs its handler for the
  sender and queues nothing (WP14 wires it). `PromptInput` stays plain text: the host queues a leading
  `/compact` as a compaction, expands any other command when the item runs, and refuses
  one that cannot run as typed with `RejectCode::CommandUsage`. A queued prompt names the
  command it was read as (`QueuedWork::Prompt::command`). If that command stopped being
  offered before its turn, the item drops as failed. Text that was no command when queued
  reaches the model as typed.
- Plugins read where a prompt came from (`InputSource`) by its sender's
  `ClientInfo::kind`, not the client's own name: an ACP client names itself, not maki's
  frontend. An item whose sender left reads as headless.

## 17. Cursors are message positions

**Decision.** A `Cursor` is a committed `MessageId` plus a side (`before` or `after`).
`Rewind` and `Fork` take one. This replaces WP1's opaque `CursorId`.

**Why.** Every committed message already has an id, so no event has to announce
cursors and a client can never hold one nobody told it about. ACP v2 cursors are
anchored next to a message, so the codec maps `cursorId` and `anchor` one to one.

**Consequences.**
- A message id is stable for the life of the session, across replays, reopens and host
  restarts, so the cursors and replay ids a client holds stay good.
  - The id is stored with the message, in `Message.message_id`. The agent's history
    names each message it adds, but only when a host hears its changes. The projection
    takes the id from the message and mints one only when none came.
  - `CommittedMessage::id` is the authoritative one, and `message.message_id` always
    equals it. Readers use `id`. `Message` serde is public API with its own rule, so it
    is not changed to drop the copy.
  - A prompt's message is named by its queue item, so `QueueItemId == MessageId` and a
    client finds its prompt by the key it sent (`SessionInput::Keyed`).
  - A reply is named when it starts streaming (`AgentEvent::ReplyStarted`), so its
    chunks, its `Usage` and its commit share the id. Each attempt gets a new one, since
    a `Retry` drops what the last one streamed.
  - A reply the provider refused to finish is void. An empty stand-in commits under its
    id, so it replaces what streamed in every fold, and a `Notice` says why. The `Usage` of
    that turn has the stop reason `refusal`, which `StopReason` has no variant for yet, so
    clients read it as `Unknown`. The run ends as `EndTurn`.
  - A message stored before ids were kept is named at open as `<session>-<index>`, the
    same at every open, and keeps that name once the history is saved again.
    `<session>` is the canonical id, never the client's spelling, since a UUID names the
    same session. `<index>` is its place in the file before the restore repairs it, so
    every open and every holder of the file name it alike. A name another message holds
    is never given again: the first free `-<n>` goes after it. What the repair adds gets
    a fresh id.
- The host checks a cursor against its own transcript, never one a client sends. A
  cursor naming no message of it was never announced and gets `invalid_cursor`. One it
  cannot cut at, like between a tool call and its result, gets `cursor_not_cuttable`.
  WP9's `cursor_update` advertises which ones it accepts.
- `OpenSession::Fork { source, cwd, at }` copies the source's history up to `at`, under
  the source's ids. With no `at` it cuts at the latest point it can: the end, unless a
  call there still waits for its result. So a fork never fails for want of a cursor. A
  live source forks from its own copy, with the history its clients were told, which
  may be ahead of storage. Any other source forks from storage. `cwd` defaults to where
  the source runs or ran.
- `OpenSession::Fork` may propose the fork's `id`. An older host ignores it, so a
  client that proposes one checks the id it gets back, and deletes the fork the host
  made under its own.
- `Rewind` answers with a `HistoryReset` that keeps the history up to the cursor and
  carries no messages. Its `by` names the client that asked.
  - A run still open is cut first, and the agent cuts once it ended, ahead of any
    work sent after the rewind. Items still queued on the host stay queued and run
    after the cut.
  - The context the cut leaves follows as a `Usage` that spent nothing, as at open.
    After a cut to nothing it names no message: its `message` is empty.
  - A rewind the agent skips, because a compaction took the message it names, gets no
    `HistoryReset`. The client that asked gets a `Notice` under its `by` instead. One to a
    message the compaction kept goes ahead.
  - A rewind that empties the session takes it off storage only after that reset went
    to every subscriber, whoever wrote the file, unless a turn stored it again since
    the cut.

## 18. Protocol types own their data

**Decision.** No foreign closed enum and no pointer sits inside a protocol type, except an
immutable `Arc` around our own data, as in `ToolCall::output`. It saves copies in the process
and does not show on the wire. `TaskEnd`, `ImageMediaType` and `TokenUsage` have protocol
copies with `From` the `maki-providers` types. Prompt and queue images are plain
`Image { media_type, data }`. `Message` is the one foreign type (its own
`LOG_FORMAT_VERSION` rule).

**Why.** A foreign enum has no `Unknown`, so a new variant upstream would make an old
client drop the whole event (decision 2). `ImageSource` carries `Arc`/`Mutex` caches that
mean nothing across a wire.

**Consequences.** An image of a media type the host cannot send is refused with
`ApiError::Unsupported`. Tool results carry `ToolOutput { text, content }`: `text` is
always there, so a client that cannot read a newer `ToolContent` still shows the result.
`ToolContent` has a plain copy of every output kind a frontend renders or saves (diff,
read, write, todo list, grep, image, markdown, instructions).

## 19. Unit enums stay unit

**Decision.** An open enum with only unit variants is encoded as a bare string, and can
never gain a data variant. One that may need data later is tagged with `type` from the
start, even if every variant is unit today (`AskResolver`).

**Why.** Switching a bare-string enum to a tagged one changes the encoding of the
variants it already has, which breaks every older peer.

**Consequences.** When a unit enum needs data, the data goes in a sibling field or a new
enum. Reviewers check new unit enums against this when they land.

## 20. An unreachable host is a summary state

**Decision.** `LiveState::Unreachable` in `SessionSummary.state` means the host owning
the session stopped answering, like a crashed worker. It is ACP v2's `unknown` state,
named apart from the open-enum `Unknown(Value)`, which is a state this build cannot
name. The event stream has no state event.

**Why.** WP13 must report a worker crash in the session list without a client guessing.
Inside a stream the connection says it already: a stream that ends without
`SessionEnded` means "subscribe again from your last resume point".

**Consequences.**
- The relay or `RemoteHost` reports it. A session host never says it of itself.
- Live state inside a stream comes from the run and ask events (decision 11).

## 21. Log epochs and resume points

**Decision.** A host mints a `LogEpoch` each time it starts serving a session's log, and
`Seq` counts within it. `subscribe` resumes from a `ResumePoint { epoch, seq }`. In the
current epoch the host replays the logged events after `seq`. With no resume point, an
unknown or mismatched epoch, or a `seq` the log no longer holds, it sends the prefix of
decision 11 instead. Both end in `ReplayComplete`, whose `seq` is the next resume point.
`RunId` is a host-minted string like the other ids.

**Why.** `Seq` and a run counter restart with the host, so a resubscribe at `seq` 5000
or a stale `CancelTarget::Run` would silently hit the wrong log or run.

**Consequences.**
- Prefix events carry the `seq` the prefix folds up to, so a client takes its resume
  point only from `ReplayComplete` or a later event.
- The host drops a subscriber that falls too far behind instead of buffering without
  bound. Its stream ends without `SessionEnded`, and it resumes and rebinds like after
  any dropped connection.
- Each feed keeps a slot for `SessionEnded`, so a subscriber still attached at the end
  always reads it.
- A session that ended keeps its log for the rebind grace. A link can fail with neither
  end noticing, so even a stream live at the end may have lost it. Its subscription
  rebinds within its grace and reads the rest of the log, `SessionEnded` included. Only
  a resume point the log still holds is served, since no session is left to fold a new
  view. That log answers first even when the session was resumed under its id since, as
  the live one never had the subscription.
- Ended logs go as their grace ends, and the oldest go first once they hold more than
  `HostSettings::ended_log_bytes` together. That is 0, which keeps none, except in a
  worker of `maki serve` (64 MiB). An in-process TUI, `-p`, the SDK or an editor on a
  process's stdio has no link that can drop and be dialed again.
- The log keeps only its newest events, within a host budget of events and bytes. A
  resume from before them gets the prefix.

## 22. Capabilities and refusals

**Decision.** `SessionInfo.host` is `HostInfo { version, features, logins, message_format }`.
`features` is a map of feature name to version that mirrors the ACP capability `_meta` entries
`"sh.maki/<feature>": version`. A command the host does not know, or whose feature it
lacks, gets `ApiError::Unsupported { feature }`. A well-formed command the host refuses
gets `ApiError::Rejected { code, message }` with an open `RejectCode`.

**Why.** A newer client must learn what an older host can do before it sends, and must
tell a lost answer race from a bad cursor without parsing text.

**Consequences.**
- Codes so far: `already_resolved` (the ask was answered first), `cursor_not_cuttable`,
  `invalid_cursor` (the cursor names no message of the session), `key_reused`,
  `item_not_queued`, `not_movable`, `unknown_model` (no provider serves it, or the
  host's model policy refuses it), `session_exists`, `invalid_value`, `command_usage` and
  `not_running` (a cancel named a call or subagent that is unknown or finished),
  `login_failed` (the provider refused a login, or it ran out of time) and
  `login_in_progress` (a login to the provider is already running).
- `feature` is always a key from `maki_protocol::feature`, never prose. A command's key
  is its wire `type`. A variant of one of its fields adds its own name (`cancel_tool`,
  `config_thinking`). A variant the host cannot name is refused under its wire name,
  built the same way. What every host runs has no key: prompting, the queue,
  `EndInput`, cancelling a run, an item or all, and answering.
- A host that runs plugins lists `background` and `task_stop`, since only calls of plugins move
  and only plugins run tasks. The host of a TUI runs none itself, so it lists neither, and the TUI
  moves and stops what it shows on its own. A session opened with `BackgroundMode::Blocking`
  refuses each move as `not_movable`.
- `not_movable` comes with the reason of the plugin when it gave one. A call that waits for a
  permission, that is no longer in the foreground or that the session never made is refused by
  the host. So is one whose id a background call of another session of the process has, as an id
  is unique in its session alone (decision 32) and plugins settle a moved call by its id.
- `RejectCode` is a bare string enum and stays one (decision 19). Details go in
  `message`.
- A run or session that fails says what a client can do about it in
  `Failure::kind`, an open `FailureKind`: `auth` (a new login fixes it) or `other`.
  A kind joins only once the agent tells it apart. ACP maps `auth` to
  `auth_required` and anything else, `Unknown` included, to an internal error.
- An older host ignores a command field it does not know, without error. So a new
  field that changes what a command means (not one that only adds detail) comes with
  its own feature key, and a client sends it only to a host that lists that key.
- On the native wire a host that lacks a whole method answers `-32601`, which reads as
  `Unsupported` with the method's name (`maki/list`) as `feature` (decision 26).

## 23. Plugin UI is data the host owns

**Decision.** Plugin UI crosses as `UiRequest` (host to client) and `UiEvent` (client to
host). Both are plain data, with no shared buffer, channel or callback.
- **Windows over buffers**, as in neovim. A float is a window (`WinId`) showing a buffer
  (`BufId`), and one buffer can show in several windows. `FloatOpen` carries the
  buffer's lines. `BufLines` replaces a line range and changes the buffer in every
  window showing it. `FloatPatch`, `FloatCursor` and `FloatClose` change one window.
  Window ids are never reused, so a late `Closed` for an old window never closes a new
  one on the same buffer.
- **One order.** The host diffs a buffer against what it last sent, so streaming output
  sends only the new lines, and line changes in a row coalesce into one `BufLines`. All
  requests go out in the order the host made them, so lines a plugin changed go out
  before any later request about a window showing them. `set_lines` then `set_cursor`
  never lands the cursor on the old lines.
- **Keys and closes.** A key a client sends to a window that has closed comes back as
  `KeyReturned`, and the client handles it as if no window had taken it. The in-process
  client folds the host's requests as they are made, so a plugin's close reaches its
  window before the next key does.
- **Session end.** A session that ends closes its floats on the host, for every client.
- **Delivery.** Requests are not session facts. Each goes to the streams it is for as
  `SessionEvent::Ui`, never into the log (decision 11), so it is not replayed to other
  clients or after a reconnect. One stream keeps the order of requests and events, the
  wire needs no second channel, and `SessionApi` keeps its shape for `RemoteHost`. A
  request made while a subscription's stream is dropped is lost to it.
- **Only what a client renders.** A request goes only to subscribers whose `UiSupport`
  renders its kind (`UiSupport::renders`): floats need `floats`, calls and what
  follows them need `calls`, and a flash or title goes to all. A call that no client it
  reached can answer is refused at once, as if answered `Dropped`, so its caller never
  waits on clients that cannot answer. For UI nobody caused, that means no session had
  such a client attached.
- **Lists are fold state.** What a client reads (keymaps, hints and segments, plugin
  commands) is session state: logged full-replace `Keymaps`, `Hints` and `Commands`
  events the view folds and the prefix carries, so a reconnecting client gets them
  back. The plugin host's lists are process-wide. The session host keeps the last of
  each, starts every session with them, and publishes a change into every session's
  log. `Hints` of a session leave out the hints other sessions own. Input rules join
  as their own event once WP16 commit 2 gives them a wire type (a syntax rule is a
  compiled query today).
- **One catalog.** Plugin commands merge into `Commands` (decision 16). There is no
  second list.
- **Calls.** A question to a client (`OpenEditor`, `SaveView`) names a `UiCallId`. The
  client answers with `UiEvent::Reply { call, value }` or refuses with
  `Dropped { call }`. The host keeps one pending entry per id, with the client it asked.
  - An answer or refusal from another client is ignored, so one client cannot answer
    another's question.
  - A caller that stops waiting (its task is cancelled or collected) removes the entry
    and sends `Cancel { call }` to that client, so a late answer is dropped.
  - There is no deadline, because `$EDITOR` can rightly hold a call for minutes. A
    client that detaches fails the calls it was asked (WP10).
  - So a new call kind sits behind a new `UiSupport` flag that defaults to `false`.
    `UiRequest::call()` is `None` for a kind this build cannot name, so an older client
    would neither answer nor refuse it, and its caller would wait for good.
- **Keymaps.** A buffer-scoped keymap names the `BufId`, one per buffer however many
  handles wrap it, and reaches every window showing that buffer. Float events name the
  `WinId`. A key a client matches in the `Keymaps` snapshot goes back as
  `Keybind { ticket, keymap }`, and the host resolves the id. A binding removed in
  between takes the key and does nothing. The client holds the keys typed after a
  ticket until `KeybindDone { ticket }`, which the host sends to it after all the
  binding's own requests, as the in-process TUI waits for `UiAction::KeybindDone`.
  Until the host runs remote keybinds (WP16 commit 2), it answers each with
  `KeybindDone` at once, as for a removed binding.
- **Routing.** The host tags each request with the client that caused it
  (`Lineage.client` in maki-lua), through a keystroke, a command or a reply. A
  client's `UiEvent` comes as `Command::Ui` on its subscription, which names it.
  - UI with a cause goes to that client only.
  - UI with no cause (a spawned loop, a timer, a hook) goes to every subscriber of
    every session. A client attached to several sessions gets it once per
    subscription, and WP17 decides how it shows it once.
  - `BufLines` goes to every client with a window on the buffer.
  - `FloatClose` and `Closed` always go to every subscriber.
- **Plumbing.** The session host takes plugin UI through `maki_server::PluginUi`: a
  `UiHub` plugins publish requests and lists into, and a `UiEvents` sink that gets each
  client's input with its subscription, and the host's own refusals. `LuaHost` is that
  sink. Feeding the hub from
  the Lua side, which the in-process TUI still reads directly, is WP16 commit 2 and
  WP14. A host without plugin UI refuses `Command::Ui` as `ui`.

**Why.** A remote TUI cannot share an `Arc<SharedBuf>`, a `oneshot` or a Lua registry
key. And a `oneshot` owned by Lua is a hold the Lua collector can drop at any time.

**Consequences.**
- Completion and pickers (WP11 budget): the input text a client sends carries its input
  version as `seq`. A plugin answer planned against an older version is stale, and the
  client drops it with no round trip.
- Input rules, the input mode and cursor shape, and the host requests still left in
  `maki_lua::UiAction` (session, model, plan, task) move to the wire in WP16 commit 2
  and WP14.
- Open floats are not re-sent to a client that reconnects. WP17 decides whether a
  rebind re-opens the windows meant for it.

## 24. A session starts from the open request alone

**Decision.** `OpenSession` carries everything a frontend sets at start. Every variant
carries a `StartConfig` (model, mode, thinking, fast, yolo) and the client's own
`mcp_servers` (plain data mirroring ACP `session/new`). `New` may propose the id, and
`Resume` and `Fork` may name a new `cwd`. The host checks every model against its model policy with
the catalog warmed, at open and on `ConfigChange::Model`.

**Why.** Frontends used to open and then send config commands, or stage MCP servers on
the session factory beside the open. A remote client can do neither, and a session that
starts before its config lands runs with the wrong one.

**Consequences.**
- A proposed id a session already has (live, claimed or stored) is refused with
  `session_exists`, a malformed one with `invalid_value`.
- An MCP server the host would not run as given is refused with `invalid_value` naming
  it: a transport it cannot speak (`sse`, or one this build cannot read), or a name
  another of the client's servers has once made an `mcp.toml` name. Dropping it would
  leave the client looking for tools that never come.
- A `StartConfig` value the host refuses fails the open with the code its `ConfigChange`
  would get. That happens before the factory sets anything up, so no MCP server starts
  and no plan file is made. The model policy is the factory's
  (`SessionFactory::model_policy`), and the session runs under the one its open was
  checked against.
- `Resume { cwd }` runs the session there, like `maki -r X` from another folder.
  `SessionInfo::history_cwd` names the absolute folder the stored history ran in, which
  earlier tool inputs resolve against.
- A `Resume` of a session live in the host returns it as it runs and ignores the rest
  (decision 6).
- **A `Resume` or `Fork` goes on as the stored session was** with each value its
  `StartConfig` leaves out: the model, fast, the mode and the plan file. The thinking
  level has a rule of its own below. `yolo` never comes back, since whoever opens a
  session has to say anew that nobody is asked. A stored model that is gone gives way to
  the one the host gives a new session, and a `Notice` tells the first subscriber that
  answers asks, since no catch-up tells of one. A model the `StartConfig` names is
  refused all the same. `-p` and the SDK on a host of their own process name the model and
  fast of their startup, as they always resumed on those. `-p` names build mode too.
- `Mode::Plan { path: None }` asks the host for a fresh plan file. A client never names a
  host path it cannot know. What the host reports always names the file.
- **The thinking level follows the host's config** until somebody names one: the level
  `provider.models` states for the model, then the one for its provider, then
  `always_thinking`, then the last `/thinking` on that machine. So the `Config` that
  announces a new model can carry a new `thinking` too, and one that takes back a model the
  session could not connect gives the old level back. A level in a `StartConfig` or a
  `ConfigChange::Thinking` is a choice, which stays on every later switch and, once a run
  used it, on a `Resume`. A `ConfigChange::Thinking` that names no level takes the choice
  back, which a `Resume` knows once a run came after it. A session that a frontend attached
  leaves this to its frontend, which sends the level it wants as a change of its own.
- The host passes the open to its `SessionFactory` as one `SetupRequest`, MCP servers
  included, so no factory keeps per-open state.

## 25. Stopping one part of a run

**Decision.** `CancelTarget::Tool { call }` stops one running tool call of the root
session, and `CancelTarget::Subagent { child }` one subagent, by the `Origin::child` it
was announced under. The run goes on with what the stopped part answers. A target that
is unknown or finished gets `RejectCode::NotRunning`. A host that runs them advertises
`cancel_tool` and `cancel_subagent`.

**Why.** ACP v2's `tool_call/cancel` and a child session's `cancel` stop one part, and
the TUI already stops a subagent by its call. Stopping the run for them loses the work
around it. A silent no-op on a stale target would leave a client waiting for an end
that already came.

**Consequences.**
- The agent keeps one stop per running call in the session's mailbox, from before the
  call starts until it returns, or, for a call moved to the background, until its work
  settles. So the same cancel stops background work.
- **`Command::TaskStop { call }`** is what `/tasks` does to one of its rows, by the call that opened
  the task: a moved call, a subagent, or a session a plugin runs beside the chat, which goes by an
  id of its own. It is the user's stop, as the two targets are, so nothing wakes the model or tells
  it how to resume. It is no alias of them, for three reasons. It reaches a moved call of a
  subagent, which no target names. It works while a session whose input ended waits for its
  background work, when nothing is left to cancel. And plugins hear of it as `TaskStopped`, which
  they rely on to drop what they still have queued, so a remote `/tasks` does what the local one
  does. A plain call in the foreground is no task, so for that one it is `not_running`, as it is
  for a task that is over or was stopped before. The host lists it as `task_stop`.
- Subagents are stopped through the session's subagent cancel map, keyed by the call
  that opened them, as the TUI does. The run's end clears that map, so the subagent a
  moved call shares its id with is stopped through the call.
- That leaves two kinds the map misses: a session a plugin opened by chat session id, and
  one nested in a moved call whose run ended. The host stops them through their own
  control, as it reaches their inbox, and says the user did it. The call a nested one runs
  under goes on. A plugin that keeps an idle session open closes it in its own time, so
  its end can come after the ack, and a second cancel until then gets `NotRunning`.
- The host notes on a subagent's control that the user stopped it, before it cancels
  anything, and for `Tool` on every subagent that runs under the call. A bare cancel reads
  as a turn that was cut, and then the `task` plugin keeps its checkpoint and tells the
  model how to resume it. `Run`, `Item`, `All` and the close of a session stay such a cancel.
- A call holds the controls of its subagents itself. One that waits for a free slot has sent
  no event yet, so the host could not name it. One that opens after the stop, because its
  model took long to look up, hears of it from the call.
- Either way the moved call of a stopped `task` ends as cancelled and wakes nobody, and a task
  that was about to resume an older one leaves nothing of that either.
- Only root calls are named: before decision 32 ids could repeat across sessions of the
  tree, so a child's call is reached by cancelling the child.
- The host decides "not running" from what it can stop now, not from the fold alone, so
  a call that ended between the event and the cancel is refused, never acknowledged
  with nothing done.
- `Command::SubagentSend { child }` names a subagent the same way. Its message waits in
  the subagent's inbox for its next turn boundary, under the subagent's own settings, as
  a message typed in its TUI tab always did. A subagent that ended or was never
  announced gets `NotRunning`, so no client waits on a message nobody reads. A host
  that runs it advertises `subagent_send`.

## 26. The native wire

**Decision.** A maki peer asks for the native wire with capability `_meta`
`"sh.maki/session_api": <version>` in an `initialize` shaped as v2's. A host that serves
it answers with the same entry, naming the lower of the version asked and its own. From
then on the connection carries one JSON-RPC method per `SessionApi` call, and its params
and result are the `maki-protocol` types:

| Method | Params | Result |
|---|---|---|
| `maki/info` | `{}` | `HostInfo` |
| `maki/open` | `OpenSession` | `SessionInfo` |
| `maki/list` | `ListFilter` | `{ sessions: [SessionSummary] }` |
| `maki/send` | `{ subscription, key, command }` | `CommandAck` |
| `maki/subscribe` | `{ stream, request: SubscribeRequest }` | `{ id, epoch }` |
| `maki/detach` | `{ subscription }` | `{}` |
| `maki/close` | `{ session }` | `SessionTotals` |
| `maki/delete` | `{ session }` | `{}` |
| `maki/login` | `LoginRequest` | `{ login, page: LoginPage? }` |
| `maki/login/done` | `{ login }` | `{}`, once the login ended |
| `maki/logout` | `{ provider }` | `{}` |

The client also sends the notifications `maki/login/paste { login, text }` and
`maki/drop { stream }`. The host sends `maki/event { stream, sequenced }` and
`maki/end { stream }`.

**Why.** Nothing is mapped, so nothing is lost, and a type added to the protocol is on
the wire at once. Open enums keep what one side cannot name (decision 2).

Every result is an object, so it can grow, like a page cursor for `maki/list`. A client
ignores the fields it does not know. `ListFilter` defaults every field, so `{}` lists all.

**Consequences.**
- **Versions.** `session_api` changes only for a break the append-only rule cannot carry.
  A client takes only the version it speaks and refuses any other for good, naming it
  ("the maki host speaks session api v2"), so a newer host is never misread as this one.
  A host answers an older client in that client's version for as long as it keeps it.
- **Message format.** `HostInfo::message_format` is the host's `LOG_FORMAT_VERSION`.
  `Message` keeps its own rule (decision 18): `Role` and `MessageKind` have no `Unknown`,
  and a new variant of either bumps the format. So `RemoteHost` refuses for good a host
  whose format is newer than its own, naming both, rather than drop whole messages. A
  host that omits the field reads as this build's format.
- **Streams.** The client numbers each subscribe with a `stream`, unique on its
  connection, before the request goes out. So it can read the events that beat the
  answer, and a rebind that reuses a `SubscriptionId` never mixes in the old stream's
  last events. `maki/end` says the host ended the stream: a detach, `SessionEnded`, or a
  rebind that took it over.
- **Errors.** A refusal of the host is code `-32001` with the whole `ApiError` as `data`,
  so the client gets the very error back, an `Unknown` included. No such method
  (`-32601`) is an older host, which a resend never changes, so it reads as
  `ApiError::Unsupported` named by the method. Anything else (bad params, a lost
  connection) reads as `ApiError::Transport`, which a caller may send again.
- **Order.** One writer per connection writes all the host side owes. Before it answers
  a call, it writes the events already on the streams the call touched: the
  subscription's for `send` and `detach`, the session's for `close` and `delete`. So a
  command's events reach the client before its ack (decision 15). It reads them outside
  tokio's coop budget, which would otherwise report a full stream as empty. A
  subscribe's answer goes out before its stream's first event.
- **Backpressure.** Apart from that drain, which only writes what the host already holds,
  the writer reads a stream only while less than 1 MiB of output waits for the client. A
  slow client falls behind on the host, which drops it after `feed_capacity` events and
  lets it resume (decision 21). The host's process never buffers its events.
- **Command order.** A subscription's commands reach the host one at a time, in the order
  they came, so a client need not wait for an ack to send the next. Keystrokes
  (`Command::Ui`) keep their own order and never wait behind a command.
- **Detach versus drop.** `maki/detach` is final. `maki/drop`, a lost connection and the
  end of the client's input only drop the host's stream, and the subscription stays
  rebindable for the grace period (decision 4).
- **A subscribe given up** by a `maki/drop` before its answer, a `$/cancel_request` or
  the end of the client's input never attaches. If the host minted its id, the client
  never learned it, so the frontend detaches it rather than let it hold asks for the
  grace period. A rebind that got its own id back is only dropped.
- **Login.** The site is the transport's (decision 9), so `maki/login` carries none.
  Pastes go as notifications. Cancelling `maki/login/done`, or losing the connection,
  gives the login up, as dropping `LoginFlow::done` does.
- **`RemoteHost`** is a thin transport. Per stream it keeps only the resume point and the
  `Subscriber` it attends with. A lost connection is dialed again with backoff, and each
  stream rebinds from its resume point. Calls wait for that, and never get a connection
  that already closed. Calls in flight fail with `ApiError::Transport`, and the caller
  sends again under the same key.
- **A rebound stream goes on** only if the host takes the same id back in the same epoch
  and the catch-up is exactly the logged events after the resume point, so the caller
  has nothing new to fold. Else the stream ends and the caller subscribes again, as after
  any lost connection. A connection lost again mid-rebind leaves the stream to the next
  one. A caller that drops its stream cancels its rebind.
- **Attendance across a rebind.** A rebind sends the last `Attend` asked for, not the
  last one acked: the host may have applied one whose ack was lost, and `Attend` is
  idempotent. Only the host's refusal undoes it.
- **Open is idempotent.** `RemoteHost` sends every `OpenSession::New` under an id it
  proposes, so an open lost with its connection can go again as it was. If the host
  answers `SessionExists`, the first one made the session, and a `Resume` of that id
  returns it.
- **Reaching the host.** The dial, `initialize` and `maki/info` share one deadline. A
  peer that answers without the native wire (ACP v1 or v2), with another session api
  version, or with a newer `message_format` is refused for good with
  `ApiError::Incompatible`, which no resend changes: `RemoteHost` stops dialing, and every
  call fails with that error.
- A caller that leaves `feed_capacity` live events unread loses its stream, and
  `RemoteHost` drops it on the host too (decision 21). A catch-up is not live, a
  rebind's included, so a catch-up's length never costs the stream it rebinds. A rebind
  that finds the last rebind's catch-up still unread, or `feed_capacity` live events,
  drops the stream instead, so a caller that never reads on a link that keeps dropping
  buffers at most `feed_capacity` live events and one catch-up.
- A catch-up longer than a host's log keeps by default, plus its `ReplayComplete`, drops
  the stream too, the first one or a rebind's, so a host that never ends its catch-up
  cannot fill the client. The bound is the log rather than `feed_capacity`, since a
  rebind after a long drop rightly replays more than a caller may leave unread live.
- A redial's handshake deadline never runs past the rebind grace left, so a slow ssh
  login cannot keep dialing after the host let the subscriptions go.
- A native connection serves the host of its own process. Relaying a maki peer to another
  folder's worker is the daemon's job (WP13).
- Later versions add methods and fields under the same rules as the types. An unknown
  method gets `-32601`, which reads as `ApiError::Unsupported`.

## 27. The daemon

**Decision.** `maki serve` is a supervisor that runs no session itself. It serves the
native wire (decision 26) on a unix socket to maki clients only, one connection per
client, and runs every session in a worker per canonical project folder: a `maki acp`
that speaks the native wire on its stdio, driven through a single-connection
`RemoteHost`.

**Why.** Plugins, `init.lua`, `.env`, the process cwd and trust are per folder, so a
session must run in its folder's process. A `SessionApi` supervisor gets several
clients, subscriptions, ordering and backpressure from the native frontend and
`RemoteHost` as they are. A JSON relay would have to rewrite stream tags per client.

**Consequences.**
- **Socket.** `serve.socket` from the global `init.lua`, else
  `$XDG_RUNTIME_DIR/maki/serve.sock`, never a shared directory like `/tmp`. Its
  directory, made 0700 if missing, must be the user's, closed to others and no link.
  The socket is 0600. The daemon checks each peer's uid by `SO_PEERCRED` before
  reading from it. A client refuses a socket or directory another user owns or can
  reach, and a daemon whose `SO_PEERCRED` is another user's.
- **Lock.** While it runs the daemon holds an `flock` on the lock beside its socket,
  so a second daemon never replaces a live one's socket. The lock is named after the
  socket's whole file name (`serve.sock.lock` for `serve.sock`), so it is never the
  socket and no two sockets share one. At exit the daemon removes the socket only if
  its device and inode are still the ones it bound.
- **Socket taken away.** The daemon checks its socket's device and inode every 5
  seconds. Once the socket is gone or replaced, like when logind removes
  `/run/user/<uid>` at the last logout, no client can reach the daemon and another may
  serve there, so it drains and exits. Only a missing file or another device or inode
  counts. Any other error of the check is retried at the next one. A client still
  connected may answer an ask, so the drain waits on asks until no client was connected
  for a rebind grace, and from then on for `Running` sessions alone. Its sessions are
  saved, and the next daemon resumes them. `maki attach --stdio` warns on stderr when
  systemd reports `Linger=no` for the user.
- **Config.** The daemon and its clients read only the global `init.lua`, with
  `--no-plugins` too, in a Lua VM that loads no plugin and is gone before the daemon
  serves. No project file, `.env` or plugin decides where clients connect or what the
  daemon's env holds, and `maki session list` loads no plugin to find the socket.
- **Workers.** A worker runs a fixed command line (`acp --login-site remote
  --ask-trust`) in its folder, in a process group of its own, with the env `maki serve`
  started with, taken before it read any config. That is the user's login env when
  maki started the daemon (decision 28), and whatever a service manager or shell gave
  `maki serve --foreground`. A worker then reads its own folder's `.env`, so a key for
  one project belongs there. What a client sends reaches only the session it opens.
- **Stopping a worker.** One that outlives its grace at a shutdown or a restart gets
  SIGTERM first. The MCP servers, jobs and shells it started each called `setsid`, so
  a signal to its group misses them, but its SIGTERM handling has each child's guard
  kill that child's group. Its own group gets SIGKILL after a short grace.
- **Version skew.** A worker of another version than the daemon's is refused with
  `Incompatible`, naming both and asking for `maki serve restart`. Its folder stays
  refused until the daemon restarts, rather than each call starting a worker to refuse.
- **Idle workers.** A worker that runs no session and serves no call for 30s is let
  go, giving back its process and descriptors. A session that ended holds its worker
  for the rebind grace, since only that worker keeps its log (decision 21). No stream
  tells of one that ended with no client connected, so every 10 seconds the daemon asks
  each worker with an unwatched session what it still runs. Accepting backs off after an
  error like running out of descriptors.
- **Ended sessions.** A session that ended, by itself or closed or deleted by any client,
  leaves its log in its worker, and a subscription cut off from the end rebinds there
  wherever the session's id runs since. While a client may still come back for an end it
  was not sent, the daemon is busy and never idle, so a drain waits for it, at most the
  rebind grace. A client that was sent `SessionEnded`, or detached, holds nothing up. One
  that was sent the end may still rebind while the daemon runs, since a silent link can
  lose it.
- **Logins.** Every daemon client's login site is `Remote`, and a relay passes its own
  site to the children it spawns. The daemon loads no plugin, so it signs in only to
  the built-in providers. A plugin provider's login goes to the worker of the folder
  `LoginRequest::cwd` names, started if need be. ACP's `auth/login` names no session,
  so the v2 frontend sends the folder its connection's sessions share, if they share
  one. Without a folder a login is refused, naming the folders, once two folders ever
  offered the provider while the daemon ran, so it never lands on whichever happens to
  run. Otherwise it goes to the one listed folder that offers it now, never one being
  let go. A logout names no folder and follows the same rule.
- **Plugin login hooks.** This replaces the last consequence of decision 9. A plugin
  provider's `login` hook reaches the user only through the `LoginUi` it is handed, the
  terminal at `maki auth login` or a client's page and pastes, so a host offers it like
  a built-in login.
- **Trust ask.** A worker says in `HostInfo::trusted` the trust it chose at its start.
  Its session in a folder that ships gated files nobody answered for raises
  `Ask::Trust` before anything else and runs nothing until it is answered, so an
  answer never cuts a run. The answer is recorded against the question as asked, and
  only while the folder still has no answer, so a stale yes never overturns a later
  `Never`. Once one session of the worker got its answer, the others' trust asks are
  withdrawn and no new one is raised. Every session of the worker hears that answer,
  one opened before the folder shipped a gated file included. The ask holds side
  questions (`Btw`) like runs, since they call the model. It comes before any run, so
  its session stays `Idle`, as `RequiresAction` means a run waits on an ask, while
  `needs_input` still tells every client and `maki session list` it needs input.
- **Trust change.** A worker never changes its trust. An acked trust answer, every open
  and subscribe, and every prompt or steer before it goes out compare the store with
  the trust the folder's worker chose, and a worker that differs is let go. A prompt or
  steer that found it so is refused as a restart. That covers an answer that moved the
  trust, a `maki trust` change and an answer given while the worker started, so a live
  worker never runs a prompt under a trust `maki trust remove` took back. The worker
  saves and ends its sessions, their streams end without `SessionEnded`, and each
  session resumes in a new worker on its next open or subscribe.
- **A listing says `Running` from the ack on.** `SessionSummary::state` also counts what the fold does
  not show yet: a prompt that was handed over and whose run has yet to open, one that waits for a
  rewind, and a rewind on its way. Else a drain could end the daemon between the ack of a prompt and
  its run, and the prompt would be lost.
- **Settings across workers.** A host reads mode, model, `yolo`, `fast` and `workflow` of a session back
  from no file at a `Resume`. So the daemon keeps what the clients set, and the new worker opens the
  session with it (decision 38).
- **Queues across a trust change.** An answer that moved the trust holds every queue
  of the worker for good, so nothing runs under the trust being replaced. A host saves
  no queue, so before letting the worker go the daemon waits for the commands already
  on their way to it, then takes each queued item out with `QueueRemove`. Only what
  the worker gave up moves: an item it kept went to a run and must not run again. Only
  a session a client still watches keeps what was taken: one with a client subscribed,
  or subscribing, when its queue is taken, when the old worker is gone and when the
  items are sent. Otherwise they are dropped. Once the worker is gone the daemon
  resumes those sessions in the new worker and resends what it took under the original
  `CommandKey`s, by a subscription of its own that it then detaches, unless a client
  back first sent them. Until then that work counts as busy and never idle, so no drain
  or idle stop drops it. A session that ran nothing was never stored, so the new worker
  opens it anew under its id with the `StartConfig` it first opened with. Every call
  that resumes a session at once, the daemon's and any client's, shares one resume,
  since a second open in the new worker would find the session claimed. That resume
  waits until the old worker is gone and the session's claim is let go. A worker
  being let go refuses commands, and its clients' streams end before the daemon's
  removals, which they must not read as their prompts dropped. Held work used to run
  once after the yes whether or not a client came back. But a `-p` run that ended on a
  trust ask left its prompt queued, which then ran unattended, maybe under `--yolo`,
  once someone trusted the folder, and ran twice if the user ran it again. So a prompt
  never runs once its client left with nobody watching.
- **Worker crash.** A worker that dies fails its calls in flight with an error naming
  its folder, from its exit status and stderr tail. Its sessions list as `Unreachable`
  (decision 20) until the next subscribe or open resumes them in a new worker, with
  the policy and MCP servers they opened with. They hold what decision 36 had written.
- **Forks.** A fork runs in its target folder's worker, which forks from storage when
  the source is live in another folder's worker, so a fork always runs on its own
  folder's stack.
- **Listing and closing.** `list` is storage with a live mark from each worker. The
  daemon closes or deletes a session no worker runs as a host would. A subscription is
  forgotten once its client drops the stream, unless a rebind made another stream
  current.
- **Control.** `maki/serve/status` and `maki/serve/stop { drain }` share the client
  connection. A drain opens no session for a client and stops the daemon once no
  session is `Running` or `RequiresAction`, no held work waits for its new worker and no
  client may come back for the end of a session, so an unanswered trust ask never holds
  it. `serve.idle_timeout` stops a daemon that had no client, no session in a worker, no
  held work and no such end for that long.

## 28. Reaching the daemon

**Decision.** Every client of `maki serve` is a `RemoteHost` on one of two transports:
this user's socket, or ssh running `maki attach --stdio` on the host, a byte bridge to
that host's socket. `--remote <host>[:<folder>]|unix:<socket>` runs `-p` and the SDK on
it, `maki acp --attach` serves an editor from this machine's daemon, and `maki attach`
lists the daemon's sessions. A client builds no local stack.

**Why.** ssh already authenticates, encrypts and reaches hosts behind NAT, so the daemon
never opens a network port, and the socket's checks (decision 27) stay the only way in.
The native wire (decision 26) already redials and rebinds, so the transport only has to
carry bytes.

**Consequences.**
- **Starting.** A client of this machine's daemon starts it when none runs, and so does
  `maki serve`. The daemon runs on the user's login env, the env a fresh login has,
  since that is what the user set up for every program, while a client's own env may
  belong to one project or one moment. The starter runs `env -0` through `$SHELL -l -c`,
  in `/` and on its base env alone, with stdin null and stderr dropped, and starts the
  daemon with `env_clear` on what it prints. Two NUL-delimited markers bracket the env,
  so nothing the profile prints reaches a variable, and reading stops at the second one,
  so a job the profile left running holds nothing up. The shell gets a session of its
  own, which leaves it no terminal to read from, and its process group is killed once
  the env is read or the time is up. The base env is what an allowlist lets through of
  the starter's env: `HOME`, `USER`, `LOGNAME`, `SHELL`, `PATH`, `LANG`, `LC_*`, `TZ`,
  `TMPDIR`, `XDG_*`, `TERM` and `SSH_CONNECTION`. A base variable the login env lacks,
  like `XDG_RUNTIME_DIR`, is added, and a login value wins over a base one. When `SHELL`
  is unset, the shell prints no env between the markers, like one whose profile execs
  another shell, or it runs past 15 seconds, the daemon starts on the base env alone and
  the starter warns on stderr. So a key exported in a shell profile reaches every
  worker, and a project's direnv exports, a one-off `export` or a client's `AWS_PROFILE`
  never does. A key for one project belongs in that project's `.env`. The shell runs
  only when a start finds no daemon, so a client of a running one never waits on it. The
  login env may name another `XDG_RUNTIME_DIR` or config than the starter's, so the
  starter passes the socket it waits on with a hidden `--socket`, which the daemon binds
  under the same checks as any other. `unix:<socket>` never starts a daemon: whoever
  chose that socket runs it. Two starts that race both spawn a daemon. A daemon that
  finds the lock held waits until the holder answers on the socket, then exits with code
  75, and the client that spawned it connects to the holder. Code 75 means only that
  another daemon serves. A holder that never answers within the wait, like one that
  hangs while stopping, makes the new daemon exit with code 69 and an error naming the
  lock, which its start reports at once. A stopping daemon still holds the lock, so a
  restart waits for it rather than failing.
- **The log.** A start moves the last `serve.log` to `serve.log.1` before its daemon
  writes, so the log tail a failed start shows is its own. A start that lost a race
  moves the winner's log aside rather than wiping it.
- **What travels.** A session starts from its open request alone (decision 24), so a
  remote run sends `-m` and `--yolo` in `StartConfig`, and its session flags, policy and
  prompt as a local one does. Flags only a local stack reads (`--system-prompt`,
  `--append-system-prompt`, `--max-turns`, `--max-budget-usd`, the tool lists,
  `--no-commands`, `--trust`, `--no-plugins`) are refused rather than dropped.
- **A dropped link** leaves the run in the daemon. The headless client sends a command a
  drop cut off again under the same key (decision 15), up to 3 sends in all, and its
  stream rebinds from its resume point. `RemoteHost` dials again until the host's rebind
  grace would have run out, since past it no subscription is left to take back. A
  stream that ends without `SessionEnded` gives `-p` and the SDK an error result naming
  the session and `-r <id> --remote <target>`, and exit code 1, since the run may still
  go on there.
- **Stopping.** A stop of the client cancels the run on the host, as a stop does to a
  local one. ssh runs with SIGINT ignored, so Ctrl+C at the terminal leaves the link up
  to carry the `Cancel All`. The client waits 10s for the host to take it, then says on
  stderr that the run may still be going there, naming the session, and exits.
- **Asks.** A host follows its own `unattended_asks`, which may wait for a client that
  never comes. So on a remote host `-p` attends as `Interactive` and denies each
  permission ask itself, unless `--yolo`, and denies at once as it does locally. A trust
  ask holds every command and no headless run can answer it, so `-p` and the SDK end at
  once with an error naming the folder and `maki trust add`. Before they end they take
  their queued prompts back out with `QueueRemove`, and delete the session they made or
  close the one they resumed, so nothing is left to run once the folder is trusted.
- **ssh.** The first ssh keeps the terminal, so a password, second factor or key touch
  reaches the user. Its dial gets a handshake deadline of its own, 10 minutes, long
  enough for that and for the host's daemon to start cold. A socket keeps the short one. ssh runs with
  `-a -x -o ClearAllForwardings=yes`, so no agent, X11 or port forwarding reaches the
  daemon or the workers it spawns, and `-o ConnectTimeout=30`, so an unreachable host
  fails a redial in seconds. Its keepalives only see the network, so a stalled ssh or a
  host side that stopped answering leaves the link open and silent. The client sends
  `maki/info` every 10s over ssh, and gives up a link that leaves one unanswered while no
  byte moved either way for as long, which the redial then replaces. Bytes count inside
  a line too: on a slow link the probe waits behind a large upload, or its answer behind
  the host's output, and a redial would only start that over. ssh's stderr, which
  carries the host's, reaches the client terminal without escapes or control characters
  other than newline and tab, so a hostile host cannot drive it. A worker's stderr tail
  inside an error is cleaned the same way.
- **A redial over ssh** never asks, since a screen may be drawn by then. It runs with
  `BatchMode=yes`, in a session of its own and with no askpass, so neither it nor the ssh
  of a `ProxyJump` can prompt or read a key, and what it says goes to the log. The
  user's `StrictHostKeyChecking` stays: ssh refuses a new host key by itself where it
  would have asked, and whoever set `no` or `accept-new` chose that. It uses a
  `ControlMaster` that runs already but never becomes one, since other sessions on it
  would die with the link. It gets 30 seconds, and its whole process group is killed
  when the link is given up or the client exits during the login.
- **A refused login** ends the redial at once, for good, with ssh's own words, so
  nobody is banned for knocking. It counts only when ssh exits with 255, one of its own
  lines says so before it was logged in or as its last word, and the host sent nothing.
  Whatever cannot be told apart from a lost link is dialed again. So a run whose login
  needs a password, from a person, `SSH_ASKPASS` or `sshpass`, does not outlive a drop:
  the client ends with exit code 1 and the run goes on on the host.
- **Editors.** `maki acp --attach` takes the folders the editor sends as they are, so it
  only reaches this machine's daemon. A project on another machine runs its agent there,
  as Zed's remote projects do. A login before any session names the folder the process
  started in (`LoginRequest::cwd`) only while a session runs there. Otherwise it names
  none, and the daemon picks the one folder that offers the provider, so a sign-in never
  starts a worker in whatever folder the editor started in.
- **Versions.** A refusal at `initialize` names the maki version of both sides and which
  one to upgrade. A client shows `ApiError::Unsupported` as "`<feature>` is not
  supported by host v`<version>`" (`ApiError::describe`), keeping the error itself
  structured. ACP errors use it too, so an editor sees the host's version.

## 29. A call says all its row shows

**Decision.** What the TUI drew from agent events and no `SessionEvent` said is on the wire,
so a client can draw a call's row, its task tabs and its subagents from the fold alone:
- `ToolCall::header: Option<StyledLine>` is `summary` as the tool styled it.
- `ToolCall::duration_ms: Option<u64>` is how long the call ran until its result, or until
  it moved to the background.
- `ToolCall::moved_at: Option<u64>` and `ToolCall::ended_at: Option<u64>` are when the call
  moved and when a moved call ended, in epoch milliseconds by the host's clock.
- `ToolOutput::instructions: Vec<InstructionFile>` is what a text output loaded beside its
  text.
- `ToolOutput::images: Vec<Image>` is what a moved call's final result returned beside its
  text (decision 31).
- `SessionEvent::Subagent::plugin: Option<String>` is the plugin that opened the subagent.
- `SessionEvent::PartBody { call, part, body: ToolBodyPatch }` is a change to the body of one
  part of a moved call.

This extends decision 18, whose `ToolOutput` had `text` and `content` alone. All of it is
additive (decision 2): each field is left out when empty, and an older client reads
`PartBody` as `Unknown` and folds nothing from it.

**Why.** Until now a client had to guess these or go without. A row drawn from the fold
would have lost its colors, its time, the files its call loaded and the tabs of its parts.

**Consequences.**
- **Text and instructions.** `text` leaves out what `instructions` carries. If `text` held
  the files too, each client would have to strip a suffix the host built, and would show
  them twice whenever it got that wrong. A client that knows no `instructions` shows less,
  never something wrong. Only text outputs (plain, markdown, a folder listing) use the
  field. `ToolContent::ReadCode` keeps its own `instructions`, and there `text` still ends
  with them, since a client that reads the content never shows `text`.
- On ACP, v1 and v2, the standard fields join the two again in the words the model read
  (`maki_agent::types::append_instruction_file`), so what other clients see does not change.
- **Images.** Images beside a text output are not on the call. A client reads them from the
  committed message, where each names its call (decision 31). A copy on the call would put
  each one twice in the retained log and in the prefix, and would keep those that compaction
  freed. A moved call's final result is the one exception, since no message commits it.
- **Header.** Only its first line, which is all a row shows. A reply can bring a new one,
  and `summary` follows it, so the two never disagree.
- **Moved calls.** `backgrounded` means the call still runs in the background, so it is false
  again once the call ended. `moved_at` stays on every later upsert, and tells a moved call
  that ended from one that never moved. `ended_at` is for moved calls alone.
- **Duration.** `duration_ms` counts the wait for a permission answer too. A moved call's
  final result has no time of its own, so the one its receipt measured stands. A task's clock
  starts `duration_ms` before `moved_at` and stops at `ended_at`.
- **Annotation.** `annotation` is one string the host joins with ` · `: the note the call
  started with, then its result's own note, or the count of its lines without one. A moved
  call's final note takes the place of its receipt's, and its timeout note goes, since it has
  no deadline left. `allowed_by` stays apart. It names every plugin that allowed the call,
  each once, joined the same way.
- **Part bodies.** A part has a row only under a call that moved, so nothing is sent before
  the move. The first patch for a part is a `Replace`. The `ToolCall` that lists a part
  comes before the part's body, and the fold keeps bodies only for the parts the last
  `ToolCall` lists, so a part that left the list takes its body along. A part listed again
  starts over with a `Replace`. The prefix sends each body whole.
- **Late reports.** The last part report of a moved call can come after its final result, and
  nothing marks it as the last. The host keeps the newest 16 ended calls with parts per
  session for it, and an older one hears no more of its parts.
- **Owner.** `plugin` is set from the subagent's first event, moved or not. A client shows it
  as the owner once the call the subagent runs under has a `moved_at`, as `/tasks` does. It
  stays the owner after that call ended.
- **Nudge.** The host's push after a stalled turn is a `Notice`, since the prompt it adds to
  the history is the model's alone.
- On v2, `title` stays the plain `summary`. A maki client reads the header, the times and
  the plugin in the event its update's `_meta` already carries, and gets each `PartBody` as
  `_sh.maki/part_body`. Any other client gets neither, since v2 has no parts of a call.

## 30. Background work ends on the log

**Decision.** The end of a moved call is a `ToolCall` upsert on the log of every host, UI
or not, exactly one per move. Sessions that plugins run in the background report there as
any subagent does. The host publishes `Background` whenever the root's moved calls change.

This extends decisions 11, 21, 25 and 29.

**Why.** The end used to reach only the in-process TUI. On the log such a call ran forever,
and without a UI the model's notice was the one trace of it, or nothing was when a
`task_stop` took the output.

**Consequences.**
- **Status.** The upsert sets `ended_at`, clears `backgrounded` and carries the final output.
  A call that finished is `Done`, one that failed `Error`, and one that anybody stopped
  `Cancelled`, though a killed process mostly exits with an error. A lost call, whose work
  died with its plugin host, is `Error`, and the observation its next run commits says
  `TaskEnd::Lost`. A call that left no result keeps its receipt as its output.
- **One end.** Whatever takes the call's entry out of the plugins' registry tells the host
  and settles the receipt. Only one taker finds the entry, so a cancel, a waiter or a dying
  plugin host never adds a second end. The projection ends only a call that is in the
  background.
- **Order.** The work races its receipt, so its end can come first. The projection holds it
  until the receipt and tells both in order. A receipt an output layer denied never moved
  the call for anyone, and the held end goes with it.
- **Before the notice.** The host hears of the end before the receipt settles, since a
  keep-alive session may end right after, and its log takes nothing more.
- **Session end.** Ending a session stops its background work, whose own word would come too
  late. So once the agent's stream closed, and ahead of `SessionEnded`, the host ends each
  subagent still open, then each call still in the background, as `Cancelled`. The calls
  come last, since a subagent may run under one. A subagent that closes ends the calls it
  moved the same way.
- **A host's cancel** (decision 25) of a moved call reads as the user's stop: the call ends
  `Cancelled`, and its result waits for the next run rather than waking one.
- **`Background`** lists the moved calls of the root, in the order they moved, each
  `Running` since its `moved_at`. A child's moved calls stay in the child's thread, since
  ids repeat across the tree.
- **It restates the calls**, the one exception to "no event restates what others imply"
  (decision 11). v2 tells an idle session's background work as one whole list, and a
  client that keeps no calls still shows what runs. It cannot drift from the calls, since
  the host derives it from the fold right after the upsert that changed it. A maki client
  has the calls and draws from those.
- **A plugin's own sessions**, opened by chat session id, have no call to name, so the list
  leaves them out. `SessionView::is_plugin_session` tells them from the other subagents,
  and is the one place that does: `plugin` is set on a call's subagent too. It asks only of
  a running session, whose call would still be in the fold however many settled ones are
  let go. A reader that needs the answer after the session ended keeps it.
- **In the prefix** `Background` follows the root's calls, unlike the other full-replace
  state, so it never names a call the client was not told of, which v2 asks for.
- **Memory.** The projection forgets a call once it ended, except the 16 newest with parts
  (decision 29).
- **Sessions plugins open by chat session id** are announced as they open, before any
  prompt. No run's bill holds what they spend, nor does the budget cap. They bill a ledger
  of their own, `SessionSpend::apart`, which the totals of `SessionEnded` and the stored
  usage both add once, as the root's `Usage` totals already have it. So a resume starts
  from what the close said. The recorder of a TUI tab bills and stores these turns too.
- **Nested sessions.** A nested session whose call moved reports through the session it was
  opened in, under that one's stamp, with a UI attached or not.
- **ACP v1** ends a moved call twice: `completed` with the receipt, then an update with the
  result, maybe after the turn. v1 allows an update at any time, and a client replaces the
  fields it names.
- **`-p` and the SDK** show no moved call's end, as before, and leave out the sessions
  plugins open by chat session id, since Claude Code names every subagent by its tool call.
- **One source.** What runs in the background speaks on the stream of the session it came
  from, permission requests included, so the host asks once and every client can answer. A
  TUI tab draws this work from the same events, not from a channel of its own.

## 31. Images name their call, and a reset drops the calls it cut

**Decision.** Three additions let a client draw from the fold what a tab drew from agent
events, for as long as the transcript shows it:
- `ContentBlock::Image::tool_use_id: Option<String>` is the call that returned the image,
  whose result is in the same message. `ToolOutput::images` holds those of a moved call's
  final result.
- `SubagentEnd::ended_at: Option<u64>` is when the subagent ended, in epoch milliseconds by
  the host's clock.
- `SessionView` drops the settled calls a `HistoryReset` leaves without a name in the
  transcript.

This extends decisions 11, 29 and 30. The fields are additive (decision 2) and left out when
empty.

**Why.** A client draws a tool's images under its row, `/tasks` shows how long a subagent
ran, also after a resync, and a long session would keep every call it ever made.

**Consequences.**
- **A field, not a variant.** What an older build must not lose goes in a new variant of
  `ContentBlock`. Here an older build that rewrites a session loses only the link. The image,
  the result and what the model reads stay, and the image is then drawn under no row, as one
  stored before the link. A new variant would cost an older build the image itself.
- **An unmatched link is no link.** The repair of a history can take a result and leave its
  image, and a plugin can write any id. So a reader that finds no result of that call in the
  same message treats the image as one without a link.
- **Stored.** The link is in the session file, so it survives a reload, which no event would.
- **Never sent.** No request carries the link, and its bytes are what they were, so no prompt
  cache is lost. The Anthropic codec, the only one that sends blocks as they serialize,
  writes an image without it. Eviction and repair work on the copy a request carries, and
  history keeps the image and its link. `-p --verbose` and the SDK leave it out too, since
  they print what Claude Code does.
- **Moved calls.** The final result of a moved call reaches the model as a notice of text
  alone, so its images were in no message. They ride the call's last upserts. Putting them in
  the notice would have changed what the model reads and pays for.
- **An image output** (`ToolContent::Image`) carries its image on the call already, moved or
  not. The committed result of one that did not move holds it too, and names the call. So a
  client draws the images on the call when it has any, and the linked ones otherwise, and
  shows each once. After a reload only the linked ones are left.
- **ACP**, v1 and v2, shows a tool's images as content of its call, live and on replay, and
  never as a user message, so v2 offers no fork there. Content is replaced whole, so the
  output goes along with the images. v2 sends them once per result of a call, and a later
  upsert leaves the content out. A stored session has no calls in the fold, so v2 tells a
  call with images from the transcript. A v1 load tells the ends of the moved calls after
  it, since the transcript has only their receipts. An image with no link stays a user
  message. A maki peer has the images in the events, and gets them nowhere else.
- **A subagent's end** has one place in the projection, whether its stream closed or the
  session ended first, so every end has a time. It is never before `started_at`, since the
  clock may step back.
- **What a reset drops.** A settled call, with its body and those of its parts, that the
  remaining transcript has no `tool_use` for. A call stays while something may still be said
  of it: it is open, it runs in the background, a subagent runs under it, or its `tool_use`
  has no result yet. The next reset asks again, so none stays for good.
- **Turns a compaction kept** (`agent.compaction_keep_recent`) come again in its reset, under
  the ids they had. So the fold keeps their calls, and v2 tells a plain client nothing of a
  message it has as it is, its cursor and its images included.
- **What stays.** Pruning a `task` call leaves the thread of its subagent in the fold, since
  the TUI keeps those chats. So a long session still gathers child threads.
- **Prefix.** The rule reads the view and the event alone, so a client folded from the prefix
  drops the same calls as one that stayed connected.
- **Readers.** None needs a dropped call. An ask stands only on an open one. Plugin sessions
  are told from a call's subagents while they run, and that keeps the call. ACP offers to
  cancel, and lists as background, only open and moved ones. `-p` and the SDK keep their own
  record of the calls they started.
- **A late report** of a dropped call's parts (decision 29) brings it back until the next
  reset. No `tool_use` names it, so it has no row, but its task tab may still be open. The
  fold dropped the part bodies with the call, so after a reset the host sends each one as a
  `Replace` again. ACP v1 then tells the call's end once more, with the same fields.

## 32. A tool call id names one call

**Decision.** Within one session, its subagents included, a tool call id names one call.
When a provider sends an id the session already used, the agent replaces it as the reply
enters maki, before any event, dispatch or history sees it. An id that is not repeated
stays as it is.

This backs decisions 11, 25, 29, 30 and 31, which all name a call by its id.

**Why.** Some local and OpenAI-compatible servers number their calls from zero on every
turn. With `call_0` still in the background, the next `call_0` took its row, its asks and its
end, and no client could tell the two apart. A session also keeps the outputs of all its
conversations in one map and names a subagent by the bare id of its call. So after a reload
a subagent's `call_0` could show its output in place of the root's.

**Consequences.**
- **Where.** `stream_with_retry`, which every provider passes, plugins included. The streamed
  start of a call and the finished reply get the same id. Two calls of one reply that share
  an id come apart by their order.
- **What counts as used.** Every id a history of the session held since it was opened, also
  after a compaction or a rewind took it out, and every id a cancelled reply announced. A
  resume starts from the loaded history and the ids of the stored tool outputs, subagents,
  their transcripts and open receipts. The work of the old process is gone, but its state is
  not: a moved `task` that a compaction took out of the history can still have a tab, a
  transcript and an output under its id.
- **Subagents** share the set of their session, also while they run in parallel. So do
  nested ones and the sessions plugins open on a chat. A reader still keeps threads apart,
  for sessions stored before this.
- **Requests** stay append-only. The call and its result both carry the new id from the
  start, and nothing sent before changes.
- **The new id** is the old one with a number behind it, cut to the 40 characters OpenAI
  takes: `call_0` becomes `call_0_7`. Its characters stay, since the first id went out with
  them anyway.
- **Kimi's ids** keep their shape and are never cut: `functions.bash:0` becomes
  `functions.bash:57`. Servers such as vLLM count them by the calls in the request, so after
  a compaction they start at 0 again, and the parser there needs `.+:\d+`. Ids of another
  shape in the history teach the model calls that fail to parse.
- **Mistral's** 9-character ids get no rule of their own, since none of its servers repeats
  an id.
- **A retry** gives the same ids as the attempt it replaces, so its calls land on the rows
  that attempt announced. No other conversation can take them in between, and those the
  retry does not use are free again.
- **Older sessions** can hold an id twice. They stay as they are, so a reader of a stored
  transcript still has to expect it.

## 33. A message a subagent reads is told as `Steered`

**Decision.** When a subagent takes a message, one typed for it (`Command::SubagentSend`) or
a prompt of the plugin that keeps it open, the host publishes
`Steered { kind: Interrupted, text, item: None }` under the subagent's origin.

This extends decision 16, whose `Steered` named only queue items of the root. No type
changes.

**Why.** A client draws the user's bubbles in a subagent's chat, and nothing on the stream
said where they go. The commits of the thread cannot stand in: a nested session commits
under the stamp of the subagent above it, so its prompts would read as the user's.

**Consequences.**
- `item` is `None`, since the message was never in the session's queue. No run's cause
  changes and no terminal fact follows.
- The first prompt of a call's subagent is still `Subagent::prompt`, and is not repeated.
- It is no fold state, like any `Steered`. After a rebuilt catch-up a client reads the
  subagent's messages from its transcript.
- Images sent with the message are only in the committed message.
- ACP v1 and v2 show it to no plain client, and neither `-p` nor the SDK prints it.

## 34. The client lays out what needs a width

**Decision.** `StyledLine::layout: Option<LineLayout>` marks the part of a tool body that
cannot be drawn without a width. The client lays it out for its own screen, again after each
resize:
- `Markdown { lines, max_width }`: this line and the ones below it, `lines` in all, are the
  source of one markdown document.
- `Fold { lines, max_lines, open_lines, tail, dropped }`: the `lines` above this one show at
  most `max_lines` of what they draw. This line stands for the note that counts the rest, and
  the `dropped` lines the plugin had no room to keep.

This extends decision 18. The field is additive (decision 2) and left out when empty.

**Why.** A table, a rule and the bar of a wrapped code line need a width when they are
drawn. A plugin drew them for the terminal of the host's process, which is wrong for a
client with another width, for two clients at once, after a resize, and on a host with no
terminal. A body can hold several documents between plain lines, as a `batch` does, so
`ToolContent::Markdown`, which speaks for a whole output, is not enough.

**Consequences.**
- **Folding moves along.** Only the client knows how many lines a document takes, so it also
  folds and counts them. The click stays the plugin's for now: it sends the body again with
  the larger cap. A view without markdown is folded by its plugin as before.
- **Whether a fold is open** belongs to a view, so the fold carries what a client needs to open
  it alone. `open_lines` is the cap once it is open, showing the first lines. A fold without it
  opens no further, and its note says how many lines are omitted. The body is still shared, so
  one client's click opens the row for all of them until WP17 lets a client open it itself.
- **Highlighting** costs nearly all of a render and moves no row. The client lays code out
  plain, and colors only the rows a fold keeps, off the thread that draws.
- **An older client** ignores the field and shows the source of the document, whole and
  unfolded, with an empty line where the note would be. That is why the source sits in the
  lines themselves and not in the layout. A plain ACP client reads the same.
- **An unknown layout** draws its line as it is. So a new one keeps its content in the lines
  too.
- **Counts, not positions.** A layout counts lines relative to its own, so a plugin can move
  and indent the lines of another body, as `batch` does, and only has to keep the field. The
  spans before the source are that indent, and the client repeats it on every row.
- **Clicks** name a line of the body. Every row of a document names the first line of its
  source, and the note its own line. Plugins count the same lines: `Buf:len()` and
  `Buf:get_lines()` give them as they were set, never the rows somebody drew.
- **Errors and headers** have no layout. A header is one line.
- **Floats** carry `StyledLine`s too. The client lays them out for the width of the window.
  `FloatCursor::row`, `reserved_top` and `reserved_bottom` are lines of the buffer, and the
  client finds the rows they drew.
- **Size.** A folded body carries its whole source, since the count needs all of it. Every
  line is a list of styled spans, which makes a source 2 to 3.5 times its size in JSON. So a
  change costs what changed, by `ToolBodyPatch::Splice { head, start, end, lines }`: the lines
  `start..end` of the body make way for `lines`. A `batch` of 24 finished children of 10 KB
  sends 176 bytes for a line of the one that still runs, instead of 424 KB.
- **The range** is 0-based with `end` exclusive, like that of `UiRequest::BufLines`, and names
  lines of the body as the last patch left it. `head` is the one of the body after the splice,
  as in `Replace`, so an empty range with no lines moves the head alone. An `Append` leaves the
  head as it is.
- **A range that does not fit** is cut to the body: `end` to its length, then `start` to `end`.
  Every client does it with `splice_lines`, so none panics and all of them end up with the same
  lines. A client that folds every event never sees one. One that missed an event shows lines
  in the wrong place until the next `Replace` or the prefix of a resume.
- **The host picks the patch.** It compares the last body it sent with the new one and trims
  what is equal at both ends, so every tool gains and no plugin says what it changed. It sends
  `Append` when lines were only added below, `Replace` when nothing was kept, `Splice`
  otherwise and nothing when nothing changed. A buffer that was only appended to is not
  compared at all. Two changes far apart in one look are one splice over what lies between.
- **Markers stay right.** A line is compared with its layout, so a document that got longer
  sends its marker again. Each patch leaves exactly the body the host had, so a count can be
  no more wrong than the plugin made it.
- **A client that writes to a row itself**, as the TUI does with a restore after a theme change
  or a copy of the row in a task tab, may not splice into those lines. It takes the folded body
  at the next patch.
- **An older client** reads a splice as `Unknown` and keeps the body it had. No released build
  speaks this protocol without it.
- **On ACP v2** content can be added to but not changed in part, and an added item would be a
  fence of its own. So a splice sends the whole text, or the whole output of a terminal, as a
  `Replace` did. One that moves the head alone sends no text, except to a terminal, which shows
  what is below the head. A maki client reads the splice in the `_meta`.

## 35. What a client sets on a session the host saves

**Decision.** The host is about to write the session files of every client, the TUI's
included. What only the TUI knew until now gets a command:
- `Command::SetTitle { title }`, told as the `Title` that exists.
- `Command::SetCwd { cwd }`, told as `SessionEvent::Cwd { cwd }`.
- `Command::SetPlanFile { path, shown }`, told as `SessionEvent::PlanFile { path, shown }`.
- `Command::TaskForget { call, part }`, told as `SessionEvent::TaskForgotten { call, part }`.
- `Command::HoldWakes { on }`, told by no event.
- `writers: Option<DraftWriters>` on `Command::SetDraft` and `SessionEvent::Draft`.
- `BackgroundMode::Wake`: a result wakes the idle session while input may still come.
- `RejectCode::StillRunning`: `TaskForget` named a task, or a part, that is not finished.

This extends decisions 11, 16, 22, 25 and 29. All of it is additive (decision 2).

**Why.** Two writers of one session file lose data, so the TUI has to say what it used to
write. A host that cannot start a run by itself would also leave a TUI's background results
waiting for the next prompt.

**Consequences.**
- **What is served.** Every host does `SetTitle`, `SetPlanFile`, `TaskForget`, `HoldWakes` and
  an open with `Wake`, and the host of a TUI does `SetCwd` too. No client opens with `Wake` yet,
  and a TUI still starts the runs its results wake by itself. A host that can name `Wake` and
  cannot start those runs must refuse the open as `background_wake`, or it would leave a client
  waiting for runs that never start. An older host cannot name it: it
  reads `Unknown`, falls back to `Blocking` and says nothing. So a client looks for the key in
  `SessionApi::info` before it opens with `Wake`.
- **What is stored.** A title, a folder and the end of a forgotten task reach the file of any
  session. The draft and the plan file go only into a tab's (decision 36). Other sessions tell
  them to their clients and forget them at the end. As a tab's session opens, `Draft` and
  `PlanFile` say what its file has.
- **Keys.** Each command has its wire `type` as its key. `Wake` has `background_wake`, after
  the field of `Policy` it goes in. `writers` changes what a draft may do, so it has
  `set_draft_writers` (decision 22). A client keeps a draft a plugin wrote to itself when the
  host lacks that key.
- **Who may send them.** Any subscriber, as with every command, since none is read-only. What
  a client sets is the session's, and the last one wins. `by` names who changed the title, the
  folder, the plan file, the draft or the task list. A hold is the exception and belongs to its
  sender.
- **A client says only what its own user changed.** It never answers what another one set, or two
  tabs on one session would answer each other for good. The one exception is the thinking level
  after a switch of the model, which the host leaves to its frontend (decision 24). Each tab names
  its own once, and nobody answers a level. A TUI sends its draft when its input box changed, at
  once and then at most every 200 ms, and what was held back before it leaves the session. It does
  not show another client's draft, plan file or folder yet, and says nothing about them.
- **Drafts have acks of their own.** One comes with every keystroke, and they would push out the
  acks of prompts. A draft that is resent sets nothing again, or it would replace what another
  client typed since.
- **A resend** after the ack was lost for good, as over a host restart, sets the same value
  again, also over what another client set since. A second `TaskForget` finds nothing and is
  accepted without an event. So is one for a call the session never had, since what the sender
  wants holds already.
- **Title.** The host makes it one line without control characters, because a title reaches
  terminals as it is. Marks that turn the text around go too, and those nobody sees, unless
  they join an emoji or two letters. The host keeps at most 256 bytes of it. A blank one is
  `invalid_value`. The event says what the host kept. A title the host takes from the first
  prompt is not told. `New session` stands for no title, so a client that sets it leaves the next
  prompt to name the session. Plugins read the new title, but only the TUI fires
  `SessionTitleChanged`.
- **A path** is looked up before its command reaches the session's driver, since the disk of one
  may never answer. After 2 s it is `invalid_value`. Later commands of the session wait for it,
  while its saves, its close and all other sessions do not. A look that hangs keeps its thread,
  so at most 16 are at it at a time. The driver goes by what was found and never by the client's
  spelling.
- **Folder.** It is absolute, exists on the host and is UTF-8, or it is `invalid_value`. The
  event names it as the host resolved it. `SessionView::cwd` is `None` until the first `Cwd`,
  and until then `SessionInfo::cwd` holds. Plugins, project config and trust belong to the folder the
  process started in (decisions 10 and 27), so a worker of `maki serve` never lists `set_cwd`.
  A TUI's own host does, as `/cd` always kept them too. A listing goes by the new folder, and
  the usage log names it for each round from then on.
- **The folder is no grant.** The root of the session's permissions stays the folder it opened
  in, as with `/cd` in the TUI today: writes there go on unasked, and a write to the new folder
  asks. The host must not rebuild the `PermissionManager` of a live session with the new folder.
  Its built-in rule allows writes under its root, so any client could then give the agent a
  folder by moving there. An open is another matter: it takes its root from the folder it opens
  in, which is the recorded one for a `Resume` that names none.
- **Who changes the directory.** Tools run in the cwd of the host's process, which every session
  of that process shares. The host only records the folder and tells it. The TUI, whose host runs
  in its own process, changes the directory itself, for all its tabs, and then tells the host. So
  `/cd` answers at once, and a `!ls` typed right behind it runs in the new folder. The system
  refuses nearly all the paths the host would, and then nothing is sent. If the host refuses one
  all the same, like a name that is no UTF-8, the TUI says so and stays where it went. A host whose
  process no client shares would have to change the directory itself before it could list `set_cwd`.
- **Plan file.** It is what the TUI stores as `plan_path` and `plan_written`: the file, and
  whether the user was shown the finished plan. The event tells other clients, also after a
  reconnect, that there is a plan to offer, and that there is none once one of them implemented
  it. It is named after the file, since `SessionEvent::Plan` is the todo list.
- **The mode leads.** `Mode::Plan` names the file too, but the plan outlives a switch to build
  mode. So in plan mode the path in `Config` leads and no `PlanFile` repeats it. The fold sets
  `SessionView::plan_file` from it, as not shown if it is another file than before, and a
  `PlanFile` that names another one changes nothing about the path. The host refuses such a
  `SetPlanFile` as `invalid_value`, one without a path included, so a client that implements the
  plan leaves plan mode first. In build mode `PlanFile` alone says it.
- **Which plan paths.** In plan mode the agent may write the plan file without asking, also after
  a later open. So a path a client could pick freely would be a grant to write anywhere. The host
  takes only one inside the folder it keeps plans in, or the one the session was stored with,
  compared as the write would land, with links and `..` followed. Any other is `invalid_value`.
  One check covers `SetPlanFile`, `Mode::Plan` in a `Config` and in an open. The TUI that attached
  a session may name any plan for it, as it is the same process. The host goes on with its own
  spelling of the path, so a link the client named cannot lead elsewhere later. The file need not
  exist, since the agent may not have written it yet.
- **Forgetting a task** names the call that opened it, as `TaskStop` and the TUI do. `part` names
  one piece of a moved call by its `ToolPart::id`, since `/tasks` lists and deletes each on its
  own. One that still runs, or that a plugin keeps open, is `still_running`: its agent would go on
  writing to a task that is gone. With `part` only that piece has to be finished, and the others
  may run on. `not_running` says the opposite, hence a code of its own. A task of an earlier
  process is in no fold, only in the file, and is told as forgotten all the same. A TUI shows a
  task as ended from the stop on, so its user can delete one that still winds down. It then waits
  with the command until its fold says that the work is over.
- **What the fold keeps of it.** The subagent and its thread go. The call stays, since the
  transcript still draws its row. `SessionView::forgotten` holds the mark, for the call or for a
  part, and a forgotten call takes its parts along. A subagent of one piece of the call is a task
  of its own and stays. The totals of the root still count what the task spent.
- **Forgotten for good.** An id names one call (decision 32), so a mark never has to go, and the
  order of events does not matter. A later `Subagent` of the call, and what its child says, fold
  to nothing. The marks are not in `CallState`, since a reset can drop the call (decision 31)
  while its subagent, or a late report of its parts (decision 29), would still list the task. An
  ask of the child still stands, as somebody may wait on it. The host's projection lets go of the
  call too (`Projection::forget`), so its last part report says nothing.
- **In the prefix**, `Cwd`, `PlanFile`, `Draft` and a `TaskForgotten` for each mark go with the
  other state, ahead of the calls and the subagents.
- **Draft writers.** It is what the TUI stores: not which part of the text a plugin wrote, but
  what its writers were allowed. Any plugin text can turn a line into a command, so Enter weighs
  the whole draft. `agent` means that each writer could send a prompt. `unvouched` means that
  one could not or that nobody knows, and is what the session file calls `unknown`, a name every
  open enum reserves. A value this build cannot name reads as `unvouched`. Names and exact
  grants stay in the client that saw the plugin write, since they may change before the draft
  comes back.
- **The host cannot check** who wrote a draft, and takes the client's word as for any input.
  An older client ignores `writers` and shows the text as the user's. No released build speaks
  this protocol without it.
- **An empty draft has no writers**, whatever the event says, so a view built from the prefix is
  the same as a live one.
- **When a result wakes.** Only an idle session, and the user goes first: not while a prompt is
  queued, an ask waits (but for a login, which only parks the subagent that needs it), the
  folder's trust is open, a rewind is on its way or a client holds wakes. A compaction a plugin
  asked for waits for the same, and runs before the wake. A result wakes a session once. It leaves
  the mailbox only as its run reads it, and stays owed in the file until the transcript has it
  (decision 36). So a wake that never runs loses no result, the next run reads it, and one whose
  call a rewind cut on the way goes with that. A wake that finds nothing any more ends without
  asking the model. A run that fails or is stopped starts no second one. A result the
  user stopped, or whose call a rewind cut, wakes nobody. Once the input ended nothing wakes,
  and the session ends with a compaction that is still queued, held or not. A
  session that closes hands no run over, so after a reload the new host takes what is left.
- **An ask nobody attends** holds wakes for as long as it waits. With `unattended_asks` at its
  default `wait` (decision 7) one background task that asks for a permission over night also
  holds back the results of all others until somebody answers. No result is lost by it, and
  `deny_after` limits it.
- **Holding wakes.** A TUI starts no woken run while a form or question of its own is open, or
  while the user has text to recover after an error. A compaction a plugin asked for waits for
  the same moments, so a hold covers it too. Only the client knows of those. The host
  keeps the hold beside the fold, as nothing a client draws changes with it. A hold is not
  counted, and wakes wait while any subscription has one. It ends with its subscription, after
  the rebind grace if only the stream dropped, so a client that is gone never holds a session for
  good. A client that gets a new subscription says it again, after a host restart or once it was
  away longer than the grace. So a hold keeps no ack (decision 15). The host knows its own asks,
  the queue and the open run, so nobody holds for those. A prompt runs all the same and takes the
  results along. A `KeepAlive` wait runs on under a hold.
- **On ACP** `still_running` is invalid params, as `not_running` is.
- **On ACP v2** a maki client gets the events as `_sh.maki/cwd`, `_sh.maki/plan_file` and
  `_sh.maki/task_forgotten`, and `writers` in `_sh.maki/draft`. A plain client gets none of them.
  The commands have no extension method yet. Their keys are in the agent's capability `_meta`,
  like any host feature.

## 36. A host saves a session as it goes

**Decision.** A host has one `Recorder` per session it owns. It takes in every agent event
before the fold does, and after each step of the driver it hands the writer a snapshot when
something changed. The first one goes out as soon as the disk had its rest and the next ones
1 s apart. The end of a run, the start of a compaction, a rewind and the close of a session
wait for neither.

After each flush the writer lets the disk rest for 10 times as long as its writes took, at
most 30 s, so a slow disk is not kept busy. All sessions of the host share that rest, but a tab
does not wait for it.

The recorder adds no record, field or format version to the file. Files of older builds load,
and those builds open ours.

**Why.** A hosted session was saved when a run ended, so a crash lost the whole run. Nothing
saved the tool outputs, the subagents or the cost by model, so a `-p` session looked empty in
a tab.

**Consequences.**
- **A crash loses** what came after the last write that reached the disk: about the last
  second, or the rest of a slow disk if that is longer. An agent that panics loses nothing,
  since its session is stored before the panic goes on.
- **Each write is an fsync**, and every 512 of them rewrite the whole file. That is why a host
  nobody watches writes once a second and not every frame.
- **The transcript is copied**, by the agent and not by the recorder. `History::change` copies
  the list on a push while a reader holds the published one, and the recorder does. Messages
  behind an `Arc` each would end that.
- **`Keep::Headless`** is every session but those of a TUI's tabs. It gets its file with the first
  answer of a model. Its queue, draft, rules, yolo and plan stay as they were loaded, since a
  host that never loaded them would wipe them. Its mode, thinking and model are those the last
  run that got going ran under. A title a client sets is stored.
- **`Keep::Tab`** is written from the first message on, with all a tab keeps: its queue, draft,
  plan file, rules and yolo, the title and the folder. It goes out 16 ms after the last write at
  the earliest, or 1 s when only the session's meta moved. A prompt a run took counts as queued
  until the transcript has its `message_id`, so each write holds it once. One without a text,
  which a tab sends to wake its session, is not stored. The TUI's tabs use it. They read the
  session from their recorder and write nothing. So saving goes on while the TUI waits for an
  editor or a slow terminal.
- **A tab that leaves its session** tells the recorder what only it knows (`Leaving`): the draft in
  the box, the prompts that wait behind a rewind or that the host may not have got to, those the
  user took back, the tasks he deleted, and the settings and the plan file he changed that the host
  has yet to show. What the host showed already is not in there, so a tab that is behind undoes
  nothing another client set. A thinking level or fast mode another client set goes over the tab's
  until its user picks again. Prompts keep the order they were typed in, and one a plugin dropped is
  not stored. The agent names that one (`AgentEvent::Steered::item`). The host then stores what the
  session still says until it ended, also after `/new`. A quit and a `/reload` wait 3 s for that.
  Then they take each session as it is, and whatever its agent says later goes nowhere.
- **A restored prompt of an MCP server** is resolved again, since the file has only its text. If the
  server is not up yet, the text goes into the input box and nothing is sent.
- **What the user asked his model for** is what a tab's file keeps of the thinking level and fast
  mode. `Config` says what the model runs, and one that cannot do the level yet runs another. So the
  TUI tells its host the wish with a request in process (`LocalSession::ask_for`), which no wire has:
  for any other client the host settles the level (decision 24).
- **A session somebody only looks at** keeps its file byte by byte. What the open changed, like
  a repaired message, a price, or in a tab a model that is gone, stays in memory and goes out
  with the first real change. `maki -c` still goes on with it, since a TUI that opens it moves the
  folder's entry in the index. That holds only if the file has the session, so whoever opens a
  `Recorder` says whether it does. One forked in memory, or taken back while its last write
  failed or was still on its way, is written as it opens.
- **A stored subagent names its plugin** only once it left the turn: the call it runs under
  moved, or a plugin runs it beside the chat. A restore goes by that. Older hosts stored the
  plugin for every one.
- **Cost by model** adds up to the session's bill in every write, since both come from the same
  events. A turn that is cut as the session closes has no event, so the close bills it to the
  session's model. What an older build billed and put in no row goes to the model the file
  names, at today's list price, once, as the session opens. Clients are told the same.
- **One writer.** The recorder holds the session's claim. The driver closes it as the session
  ends and drops its clone, which frees the claim unless somebody else has one.
  `Recorder::take` hands session and claim back once, says whether the file has the session, and
  seals it. `Recorder::delete` seals it too. A sealed one never writes, however late it is asked. A
  closed one still stores a title, a folder and a draft, as a tab whose agent died still has its
  user. It keeps the prompts that never ran, also those only the host knew of.
- **A driver that hangs** loses no turns, unless it hangs through a compaction or a rewind:
  `take`, `close` and `save_now` read the transcript the agent publishes. They leave one that lost
  turns alone, since only a driver knows what went with them, and then the turns after the cut are
  missing too. A permission ask waits at most 2 s for the file it is about, and says so if it
  could not read it. A relative path is one under the folder of the process, as for tools.
- **A disk that hangs through a `/reload`** keeps the writer of the last generation busy, and
  nobody can call off a write that began. So the writers of a TUI process share a `Pen`, and the
  next one touches no file until the last one is done. A number in the claim that makes older
  writes void would lose the turns that only a queued snapshot from before a cut still has. A
  headless host needs no pen, since an owed write holds the claim, and nobody opens the session
  before it landed. Where the filesystem has no locks, nothing protects that one.
- **A compaction, a rewind and a fork** store no more than something still reaches: a call
  of the transcript, one of a kept subagent, or work that still runs. A subagent is reached
  through the call it ran under, stored as `parent_call`. A rewind and a fork also keep the
  tasks whose call nobody knows, like the session a plugin runs beside the chat. A compaction
  keeps of those only the ones an older build stored without that call, since it may still be
  in the chat. The archive of the old log has the rest. Naming or repairing the messages of
  an older file as it opens is no compaction. The turns a compaction kept as they were are
  part of the transcript, so what hangs off their calls stays and a receipt in them is owed as
  before. Two compactions in a row can ask the same question at the same time over the same
  turns. Its message id tells them apart, so the archive has the first summary too. A message
  that a plugin's compaction hands back from the old transcript gets a new id for that reason.
- **What a cut drops is on disk first.** The recorder hands over the session as it was right
  before a compaction or a rewind, and no later snapshot takes the place of one the disk never
  got, so on a slow disk the archive has those turns too. Neither the agent nor the client waits
  for that write, so a crash in between can still take it. A file this process has only read
  so far goes to the archive as it is.

  Two things never get to the archive: what a run says once a rewind was asked for, and turns
  that a plugin's summary replaces before the host read them.
- **Records only a newer build can read** are in no rewrite. So the first write over a file that
  has some, cut or not, puts it in the archive as it was found, once. A whole record this build
  cannot read counts. A torn one does not, nor a tool output in a shape only old builds wrote,
  nor a meta or frame record with a later one behind it. A field this build does not know is
  lost without an archive. Fields are only added where an older build may lose them, and files
  of older builds have some that were retired since, so each of those would get an archive.
- **A rewind** cuts the outputs and subagents of the calls it drops, and what those calls
  still say later is not stored. The model is owed no answer to them any more. An answer it
  cuts without its receipt goes back to the mailbox. It wakes nobody, and the next run reads it
  again. A fork that leaves turns out drops all of that too, but tells its model that such an
  answer is lost.
- **A rewind to nothing** cuts every call of the chat and what runs under it, also those a
  summary took and no message names. No result of them is owed or starts a run any more. One
  that keeps the summary keeps them, since the model knows of them from there. The job of a
  cut call runs on until it ends or a client stops it, and `Background` lists it until then.
  What a plugin runs beside the chat stays, and so does a notice that answers no call.
- **A result on its way** to the model stays owed in the file until the transcript has it, so
  a crash in between tells the model that it was lost.
- **A write cut short** by a crash keeps its whole records and loses the meta behind them.
  Loading the file settles what the last meta could not know: a receipt found behind it is
  owed, one answered there is not, and a prompt found there leaves the queue. The queue has no
  message ids, so a prompt goes by its text. The session list takes title and time from the
  last meta that is whole, or the time from the file.
- **A disk that fails** loses nothing in memory. The write is tried again after 1 s, then after
  twice as long each time up to 30 s, or with the next thing the session has to save. Other
  sessions do not wait for it. The warning comes once. A log due for a rewrite that does not fit
  goes on with appends.
- **A session that ends** waits at most 30 s for its last write, and is named on stderr if that
  is still owed. Only that end waits. `maki serve` and `maki acp` give a worker 10 s more than
  that before they kill it.
- **A file that is gone** or was replaced under an open session is written in full with the
  next write. A file of another process in its place goes to the archive first. A delete
  through the host or the CLI takes the session's claim, so it cannot happen under a writer.
  Where the filesystem has no locks it can, and the writer then leaves the session deleted and
  reports the write as failed.
- **Files are private.** Each rewrite gives a session file mode 0600, whatever it had before. A
  directory maki makes for it has 0700, and one that is there keeps its mode. A new usage
  log and a new output log of `bash` start with 0600 too.

## 37. Text that types out has a style name

**Decision.** A span whose `SpanStyle::Named` name is `reveal:<key>:<style>` holds text a
client may type out like streamed text, drawn in `<style>`. `key` is a number that names the
text: the same key with longer text types on from where it was, and a new key starts from
nothing. The live card of a subagent uses it for thoughts and written text. Three plain names
are new too: `tool_success_dim`, `tool_error_dim` and `tool_cancelled`.

This extends decisions 18 and 34. The protocol has no new type or field, since a style name is
an open string.

**Why.** Only the client that draws a row knows how much of it is on screen, so the host cannot
send the text letter by letter. A field of its own would only help a client that is not maki,
and none has asked for it.

**Consequences.**
- **The whole text is always there.** A client that does not know a name, or does not want the
  effect, draws the text at once in its default style. Nothing is lost but the color.
- **A row that ended** shows its text in full, whatever the name says.
- **Keys** are unique in one host process, so rows that `batch` merges never share one. They
  mean nothing after a restart of the host.
- **The card wraps at a fixed width.** Its rows are cut or wrapped to 72 columns and a `batch`
  cuts the rows of a folded child the same way, which decision 34 leaves to the client. They
  never read the size of a terminal, so all clients get the same rows, and 72 columns fit
  a terminal of 80 with the indents. A wider client shows them no wider.
- **Clicks** on the card name a line of the body, as in decision 34, so none of its lines ever
  has a `layout`. A `batch` that shows only a part of a child's body drops the `layout` of
  those lines, since the counts in it would reach into the next child.

## 38. What the pickers and `!` need of the host

**Decision.** A client that shares no process with the host needs these for `/mcp`,
`/usage`, `/permissions`, `/reload`, `!` and the plan form:
- `Command::Shell { command, hide_from_model }`, told as
  `SessionEvent::Shell { id: ShellId, update: ShellUpdate }` with `Started { command,
  hide_from_model, after }`, `Output { delta }` and `Ended { status, message }`.
  `CancelTarget::Shell { id }` stops it.
- `Command::ReadQuota`, told as `SessionEvent::Quota { providers }`.
- `Command::ReadPermissionRules` and `Command::RemovePermissionRule { rule }`, told as
  `SessionEvent::PermissionRules { rules, project_read_only, error }`.
- `Command::Reload { force }`.
- `content` on `SessionEvent::PlanFile`, `error` on `SessionEvent::Mcp`, `transport` on
  `McpServer`, `prompts` on `McpStatus::Connected`, and `McpStatus::NeedsAuth`.

This extends decisions 11, 16, 22, 25 and 35. All of it is additive (decision 2).

**Why.** The TUI reads each of these from its own process or its own disk, which for a remote
session is the wrong machine.

**Consequences.**
- **What is served.** Every host does `ReadPermissionRules`, `RemovePermissionRule`, `Shell`, its
  cancel and `ReadQuota`, that of a TUI too. The `!` and the `/usage` of the TUI itself do not use
  them yet. Only the daemon does `Reload`. A worker and any other host refuse it as `Unsupported`
  under its key, since a process cannot replace itself. The daemon adds the key to what its workers
  say of themselves. Every host but that of a TUI sends the text of a plan. The keys are the wire
  `type`s and `cancel_shell`. `shell` and `reload` were never served before their fields came, so
  `hide_from_model` and `force` need no keys of their own.
- **Who gets the quota and the rules.** Nobody until a client asks. Then every client of the
  session that reads maki's events, also one that attaches later. Both say more than the session
  does: what the account spent everywhere, and which commands and paths the user allowed. But
  only the user reaches the host (decisions 27 and 28), and each client may send the same command
  or run `!`, so hiding an answer from one would protect nothing. A plain ACP client gets neither,
  nor the output of `!`, since an editor may log or share what a thread shows.
- **Who may remove a rule or run `!`.** Any client, as with every command. A rule goes only if all
  its fields match one the host has, never by its place in the list, so a client with an old list
  removes nothing else. One that is gone is `invalid_value`, and so is one in the file of an
  untrusted project. A layer or an effect the host cannot name is `Unsupported`.
- **What keeps others from running `!`.** It takes a subscription, and with it the user's own
  socket, ssh login or pipe (decisions 27 and 28). A plain ACP client is served no `_sh.maki/shell`.
  The host reads no `!` out of the text of a prompt, a draft or a command, so neither the model nor a
  plugin can have it run a line that way. No permission rule and no `Attendance` is asked, since the
  user typed the line: a script that attends as `AutoAllow` may send one too, and a session nobody
  attends has nobody who could. It is refused as `invalid_value` while the folder's trust is asked,
  and for good once the answer restarts the process, as `Btw` is. In a folder the user does not
  trust it runs, as maki reads nothing of the project for it. Keys of providers are not in its
  environment.
- **Where `!` runs.** In the folder of the session as the command arrives, so in the new one after a
  `SetCwd`, and never in the one of the process.
- **How `!` ends.** `CancelTarget::Shell` and the end of the session kill its process group. The
  ack of the cancel comes first and `Ended` once the processes are gone, or after five seconds, and
  names who cancelled. Neither a detach nor `CancelTarget::Run` or `All` stops it, so a client whose
  Esc should has to name it. It ends by itself after 300 s. What a command left running in the
  background with its output closed lives on, as after a `bash` call.
- **`!` is work.** While one runs `SessionView::state` is never `Idle`, so a drain of the daemon
  waits for it. A `Reload` without `force` counts it as it counts a run. After `EndInput` the
  session ends only once it did, and takes no new one. It holds no wake and no prompt back.
- **When the model hears of `!`.** With the next prompt of the root that a run reads, also one that
  joins a run on its way, ahead of the oldest message of it. A woken run leaves it, and so does a
  compaction. One that still runs goes with a later prompt. A prompt that never reached the model
  leaves it to the next. It is told once. Only if a rewind cuts its message and leaves the command
  is it told again, since the model no longer knows what the clients still show. A rewind to before
  the command drops what the model has not heard. So does the end of the process. A prompt sent
  right behind a rewind waits for the cut, since only that tells which results it brings.
- **The message of a result** has the command line, `! ls`, as its `display_text`. So a plain ACP
  client, and whoever else shows only what the user typed, gets it without the output, also after a
  restart.
- **`!` is no tool call.** The end of a run and a `Retry` fail the open calls of the session, and
  a reset drops calls that no message names. A command of the user has none of these ties.
- **The id of a command** is its key, as a queue item's is. Once the model is told of the result,
  that message has the `ShellId` as its `MessageId`. So a client shows the command or the message,
  not both, and a resend after a host restart finds it and runs nothing again.
- **Hidden from the model only.** `hide_from_model` is `!!`. Every client still sees the command,
  which the name `private` would have denied.
- **What the fold keeps of it.** The command, its whole output and its end, in the order they
  started. `after` names the last message committed as it started, so a client that joins later
  draws it where it ran. A `HistoryReset` drops the ended ones whose place it cut, and one that
  ran ahead of the first message goes once that message does. A command that still runs stays
  until the next reset. The host ends all of them before `SessionEnded`.
- **The end repeats no output.** `message` says what the output does not, like an exit code, a
  time limit or a command that never started. `status` is an open enum inside the one last
  update, so a client that cannot name it still knows that the command ended.
- **Quota** is the last answer and replaces the one before. `Loading` says which providers were
  asked. It is not the session's state and gets old, so a client asks each time it shows it. A read
  while another one runs joins it. The host asks the provider of the current model and those of the
  session's bill at once, and says the list again as each answers. The ack comes before any did. One
  that says nothing for 30 s is `failed`, or every later read would join a dead one.
- **Rules** are `None` in the view until somebody asked, which an empty list is not. The host reads
  no permissions file for a session nobody asks about, unless a rule is removed. Once somebody
  did, it says the list again when it changes: by an answer or a removal in any session of the
  process. It does not watch the files, so a client asks again to hear what an editor or another
  process wrote. The session goes by each list it reads, or a rule that somebody took out of the
  file could hold on without a client that sees it.
- **A saved rule that is removed** is gone from every session of the process at once. The host reads
  the file it was in again for each session that goes by that file, so whatever else changed there
  counts from then on too. No session reads the file of another project, whose disk may be gone. A
  file that cannot be read counts as it did before, or a typo would take its denies away. A link to
  nowhere is such a file, a missing one is empty.
- **Copies.** An "always" answer also leaves its rule in the session it was given in. That copy goes
  with the saved rule: for a rule of the user in every session, for one of the project in the
  sessions that trust the same project. The host cannot tell a copy from an equal rule the session
  has on its own, so that one goes too. A stored session that is not open keeps its copy.
- **An untrusted project's file** is read once, as the session opens, for the denies it may set. The
  list shows those, the client is told `project_read_only`, and the host never looks at the file
  again. The TUI's own `/permissions` still reads it each time. The same holds for a file that came
  into a trusted project after the user answered for it, until a new start asks about it.
- **Several processes** may change one file. Each takes `permissions.lock` in the state directory
  before it reads the file and keeps it until the new one is in place. It waits two seconds for
  the lock and then changes nothing and says so, as the holder may hang on a dead disk. An editor
  and an older maki do not know the lock.
- **An "always" answer that cannot be saved**, as its file is broken or busy, holds for the session.
  A `Notice` says why, and the file stays as it is.
- **A rewind** changes neither the quota nor the rules.
- **Reload** ends the work of every session in the folder, and a client sees only its own. So
  without `force` the host refuses with `still_running` while any of them has a run or background
  work, the sender's included, and `message` says how many. The client asks its user and sends it
  again with `force`.
- **What a reload counts.** Runs, also one that waits for an answer, prompts and rewinds that were
  acked and wait for their turn, `!`, calls that moved to the background, those of subagents too, and
  subagents that run on or that a plugin keeps open. It is refused in the same way, without a number,
  while a session of the folder is being opened, while a login runs in its worker and when the worker
  does not say in time what it runs. A prompt held for the trust ask cuts nothing and goes along. A
  side question (`Btw`) is cut and not counted, and so is the result of a `!` that the model has yet
  to hear.
- **Nothing starts while the daemon looks.** It keeps back all commands of the folder, has every
  session hold its wakes, asks the worker what it runs, and lets it go only then. A command that came
  meanwhile goes to the worker that stays, or is refused as after a trust change. A folder that is at
  work at the first look keeps nobody waiting. The daemon waits for the commands already on their way,
  but not for one whose ack waits for a plugin or a disk (decision 15), as that may never come.
- **How it reloads.** As a trust change does (decision 27): the streams end without `SessionEnded`,
  each session resumes at its next subscribe, and a prompt that was queued runs in the new worker
  while a client watches. The ack comes once no session can open in the old worker any more. The new
  one starts at the next use. It reads `init.lua`, plugins, `.env`, commands, MCP servers and
  credentials anew, on the env the daemon started with (decision 28). A client's own env never goes
  there. The servers a client brought with its open go back to its session, with the env it gave
  them. If the new config does not load, the subscribe says why, and the next one tries again. A
  prompt that was queued is dropped then, so its client has to send it again.
- **A worker that hangs** goes only by `force`. The daemon gives it 10 seconds to finish the commands on
  their way, 10 to give up its queues and 40 to end, and then kills it. Until then the streams stay
  open, so a client waits about a minute for the end of its own. What the worker had queued is lost.
- **Two reloads at once** are one. Whoever sends it while the worker is on its way out gets the ack,
  as long as the next one has yet to start. After that the command is refused as any other of the old
  worker is, and the client subscribes again. The daemon keeps the key of each reload with the
  session, so one sent again after a lost ack does nothing, also on the new subscription. A daemon
  that drains refuses it, since no session could come back.
- **What a session keeps over a reload,** or another change of its worker: its history and title, its
  mode with the plan file, its model once it answered or a client picked it, and what a client set of
  `yolo`, `fast`, `workflow` and the thinking level. The rest follows the new config. If that has the
  model no more, the session goes on with the model of the config, and `Config` says so. Its runs, the
  output of its `!`, its draft and the text of its plan are gone (decision 35). A worker that died
  told nobody the path of a plan file it made itself, so the session plans in a new one. Of what a
  client set, the old worker's last word goes, as two clients may have set it at once. A session that
  ended and was opened again since keeps nothing of its earlier life.
- **Plan text** belongs to the path beside it. A `PlanFile` says all three fields each time, and
  another path in `Config` drops the text. Without `content` a client says where the file is.
- **When the host reads the plan.** As a root run ends and the session is in plan mode, unless the
  next run starts right behind it. Then the end of that one reads it, as a text read meanwhile may be
  half written. The read has two seconds and holds nothing up. One session never has two reads at a
  disk at once, so a disk that hangs costs it one thread. The host says the text only if it
  changed, and `shown` is `false` then, as nobody saw the new one. A file that is gone, that is no
  UTF-8 or no plain file, or that the disk does not give in time has no text any more. `SetPlanFile`
  of the same path keeps it, and a rewind changes nothing, as the file stays as it is. So a client
  offers the plan at a `PlanFile` with `content` that is not `shown`, up to two seconds after the end
  of the run. No event says that the text is as it was.
- **The host of a TUI reads no plan.** Its tab reads the file itself and says when the plan was shown.
  A host that took that back at each new text would have the next start offer the plan again.
- **MCP counts** are in `Connected`, as no other state has any. `NeedsAuth` carries no URL, since
  the login runs on the host. A config file that cannot be read has no server to show the error at,
  and a `Notice` at open would reach nobody, as no client is attached yet. So `Mcp` has `error`,
  which names the file and not what is in it.
- **Sizes.** The host cuts the output of `!` as it cuts a tool's (50 KiB by default), a single
  long line included. The limit is on the sum of the deltas, and `message` says that some is
  missing. There are ten deltas in a second at most, and one command never takes more than a
  sixteenth of the log, whatever the config allows a tool. A session runs eight at once at most
  and refuses more as `invalid_value`, so they never push the session out of its log. The
  host leaves `content` out above 256 KiB. Rules are as many as their files have, since a client
  that got only some could not remove the others.
- **Who tells `Models` and `Mcp`.** A host says each as a session opens and when it changed, and
  nothing when it is as it was. `Mcp` comes from every host. `Models` comes from the one that looks
  for models anyway, `maki acp`, which the workers of `maki serve` are too. `-p`, the SDK and the
  TUI tell none, so they ask no provider for more than today. An ACP client of either version is
  offered what the session's host told. The ack of `McpToggle` does not wait for the server, and
  the `Mcp` that follows names no sender. A session on its way out says nothing of the servers it
  shuts down.
- **An older client** reads the new events as `Unknown`, folds nothing from them and hands them on
  as they came. A server that is `needs_auth` it lists with a status it cannot name. It reads past
  the new fields.
- **On ACP v2** a maki client gets the events as `_sh.maki/shell`, `_sh.maki/quota`,
  `_sh.maki/permission_rules` and `_sh.maki/mcp`. `_sh.maki/shell` takes `hideFromModel` and
  `_sh.maki/reload` takes `force`. The other commands have no extension method.

## 39. A stored session tells what its earlier turns did

**Decision.** As a host opens a stored session it says what the turns before did, with the events
of a live one: a `ToolCall` with its output for each call of the transcript, and for each subagent
its `Subagent`, its chat as a `HistoryReset`, its calls and a `Usage` with what it cost. They come
behind the transcript and ahead of the first client, the newest first, up to
`HostSettings::earlier_bytes` on the wire (2 MiB).

This extends decisions 11, 21 and 31. Nothing on the wire is new.

**Why.** The transcript has the text the model read of a call and nothing else. So a client that
opened a session in a new process saw no diff, no name of a call, no end of one that had moved, and
no subagent at all. The TUI reads those from the file, which no remote client can.

**Consequences.**
- **They are settled.** Each call is over and each subagent has an `ended`, so a reset drops them as
  any other (decision 31), and nobody can cancel them or write to them. A call that moved has its
  `moved_at` and `ended_at`. The one that answered it says how it ended, and its text is the output.
  One the session still owed an answer was lost with its process, which is `Error`. One that nobody
  answered and nobody waits for was stopped by the model, which is `Cancelled`.
- **They are no work of this process.** They only go to the log. The recorder, the projection and
  the plugins hear nothing of them, so no file changes, no autocmd fires, nothing is billed and no
  run starts.
- **The log starts behind the opening.** No client can resume from before it, so a host keeps none of
  what it says at an open in its log, the transcript included. Each client gets it in its prefix, and
  a long session pushes no live event out.
- **Over the budget** the oldest have no `ToolCall`. A client shows the result the transcript has, as
  for a call whose output was never stored. One output that is too large by itself is left out and
  the ones before it still go. A subagent goes with its whole chat or not at all.
- **What the file does not have** is left out: how long a call ran, who allowed it, the parts of a
  moved call and its body as a plugin drew it. A subagent that failed says why, and of any other the
  file knows only that it ended. One whose process went first is `Cancelled` and has no `ended_at`.
- **Names.** The host asks the plugins for the headers of the newest 200 calls, as a live call does,
  for half a second in all. Any other call goes by its tool, and a client has its input.
- **Images.** A call whose image its message names has none itself, or each client would get it twice.
- **Ids.** A subagent gets a new `child` in each process, since the file keeps none. Its
  `parent_tool_call` is the same.
- **Spend.** The root's `Usage` at open has the totals of the session, with the list price of what a
  subscription paid, and that of a subagent has its cost. The file has no tokens of one. No event has
  the split by model, which `/usage` shows.
- **Who does not.** `-p` and the SDK print what happens from there on, and a TUI draws its tab from
  the file. Both tell none of it.

## 40. `--remote` is the TUI's alone

**Decision.** `-p` and the SDK refuse `--remote` before they dial, and name what works: `ssh <host>
maki -p`, with the input on stdin.

This replaces what decision 28 says of headless runs: that `--remote` runs `-p` and the SDK, the
second half of "A dropped link" (3 sends, an error result with a hint to resume), "Stopping" and
"Asks". The client in the example of decision 5 is an editor now. The TUI, `maki acp --attach` and
`maki attach` reach the daemon as before.

**Why.** Such a script joined the session a person had open, denied his asks and ended it. ssh runs
the same script on the host without any of that, and nothing needed more.

**Consequences.**
- `-p` and the SDK always run on a host of their own process. So their link never drops, trust is
  settled before the session starts, and they own every session they open.
- A run no longer goes on when the link of its script drops. Whoever needs that runs `maki -p` in
  `tmux` or under a service manager on the host.
- What stays refused with `--remote` and `maki acp --attach` is one list, for one reason: the flag
  does not reach a session of `maki serve`. `--session-id`, `--fork-session` and `--exit-on-done` are
  on it for the editor too, which dropped them before.
