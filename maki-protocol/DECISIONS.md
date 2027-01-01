# Remote maki: decision record

Internal record for the remote maki work (one session host, thin frontends, ACP v1 for
other clients and the `SessionApi` itself between maki processes). Recorded in WP1. Until
WP11 (decision 2) a decision is edited in place. From then on it changes only by a new entry
here that names the one it replaces.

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
  serves an editor alone (WP6, decision 27). Both ACP issues (cancel stop reason,
  ask correlation) are fixed.

## 1. Wire

**Decision.** Clients of other makers (Zed, JetBrains) speak ACP v1. ACP v2 is parked
(decision 41). Between maki processes the wire is the `SessionApi` itself (decision 26),
which a maki peer asks for at `initialize`. Either way the in-memory model is
`maki-protocol::SessionEvent`.

**Why.** `SessionEvent` is no ACP mirror, because a mirror loses the committed provider
`Message`s that `-p --verbose` and the SDK print. Between maki processes ACP v2 could not
keep a remote fold equal to a local one: it carried no subscription id, flattened error
codes, answered before the events of a command, served one subscriber per connection,
could not rebind, and had no method for many commands (decision 12).

**Consequences.**
- `SessionEvent` is `AgentEvent` minus pointers, plus ids, run lifecycle and origin.
- Both wires share the `Connection` and are never served in one place: `maki acp` speaks
  ACP v1 on stdio, and the socket of a host the native wire.
- `RemoteHost` speaks only the native wire. A peer that answers with ACP is refused,
  and the error names the version it offered, so a plain `maki acp` or an older maki
  reads as one.

## 2. Serde

**Decision.** Dec 29. Protocol types change freely, reviewed as a schema snapshot diff. Both
sides of a wire are of the same schema, or they do not talk (decision 26). This replaces the
append-only rule.

**Why.** Every tolerant line has to be right for two versions nobody tests together. The
snapshot changed in 21 commits in the 12 days the protocol was built.

**Consequences.**
- The schema snapshot is a checked-in test, and its hash is the version of the wire.
- Session files are not touched by this. Only the host writes them, and a client keeps none.
  `Message`, `ContentBlock::Unknown` and `LOG_FORMAT_VERSION` keep their rules, as an older maki
  reads the file of a newer one.
- No protocol enum has a variant for what it cannot name, but for `StoredWriters`, which is that
  of the session file (decision 18). A tag nobody knows is an error of its
  line, as a known tag with a bad body always was. Decision 26 says what the connection does with
  it. A field nobody knows is still read past, as serde does.
- What a client passes on from others gets a name of its own. `StopReason::Refusal` is a model
  that declines, and `McpServerConfig::Unspoken { name, transport }` is an MCP server of an editor
  that maki does not speak, `sse` above all. No other `Unknown` carried anything.
- No protocol type is read from a session file, an editor, a plugin or the SDK, but for the two of
  decision 18. Each of these has its own types, which take what they do not know as they always
  did: `ContentBlock::Unknown` in a session file, `Inbound::Unknown` of the SDK, and the schema
  crate of ACP.
- A test reads the variants of each enum out of serde's own error, and wants an example of each.
  Without one the hash of the schema would not see the variant.

## 3. Process

**Decision.** Plain `maki` stays in-process and its sessions end when it quits. A host in
the background (decision 27) is opt-in, by `--remote` or `maki acp --attach`. A session has
one live owner.

**Why.** Local use must not pay for a host or change lifetime semantics. Two owners of
one session would mean two writers of one session file.

**Consequences.**
- `maki -r X` refuses a session that a host has open. If the host runs on this machine, the
  refusal names the command that opens it there, `maki --remote local:DIR -r X`.
- `maki session delete X` refuses while X is live.

## 4. Close versus detach

**Decision.** `close` stops the work (ACP's `session/close`). `detach` only ends a
subscription.

**Why.** A dropped connection or a closed laptop must never kill a run.

**Consequences.**
- Quitting an attached TUI and `--remote` exit detach. A lost connection only drops the
  stream, and the client rebinds within the grace period (decision 15).
- A detach is final. The subscription leaves `Clients` at once and cannot be rebound.
- Nothing but an explicit close ends a hosted session, except on a host nobody comes back to, the
  own one of a TUI (`HostSettings::ends_left`). There it ends once its last client left it and it has
  no work, or each `/new` would leave one behind with its lock.
- A tab of the TUI goes for `/new` only if its session is done, and for a pick only if it is blank.
  Else it stays, so nothing works where nobody sees it.
- **An open waits for the same session on its way out**, as its last write and its claim go with it.

## 5. An ask goes to whoever can show it

**Decision.** Dec 29. A subscriber says which asks it can show (`AskKinds`), and nothing else
decides. An ask is attended while an attached client shows its kind, whoever's work it comes from.
Else it waits or is denied (decision 7). The host never allows anything by itself.

This replaces `Attendance`, `Command::Attend` and the notes on who gave a run its work. They were
for a script and a person in one session, which `--remote` no longer allows (decision 40).

**Consequences.**
- A client that answers by itself, as the SDK does in `bypassPermissions`, has a session of its
  own, on a host in its own process. On a shared one it would allow what the work of others asks.
- A rebind applies its `Subscriber`, and the pending asks follow at once.
- A run's end withdraws the asks of its own calls only. A question from a call that moved to the
  background waits until it is answered or that call ends.
- With the `question` plugin off no session has the tool, whoever calls it.
- A session a plugin opened by itself (decision 30) never asks. It has no answer channel, so the
  agent denies what would need one.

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
- **A lapsed login never waits for a client to come** (decision 9). The host raises one only
  while an attached client shows it, and else the run fails with the login error, whatever
  `unattended_asks` says. Editors, `-p` and the SDK show none, and the default `wait` would hang
  them for good. One that was raised waits on after its client left, as every ask does.
- Nested ctx sessions with no answer channel are still denied, not parked (82baf5d).

## 8. Which side applies each setting

**Decision.**
- Server: providers and auth, permissions and trust, plugins, init.lua tools.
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
- A client runs the global init.lua for the `ui` table with no second, restricted VM. It
  is the user's own file and runs with the full Lua API, as it does locally.
- No plugin is loaded and no `maki.pack` package is installed.
- Besides `ui`, a client reads the `trust`, `storage` and `telemetry` settings. The rest
  belong to the server.
- Project init.lua is not read on the client: the project lives on the server.
- A `ui` value out of range warns, and all of `ui` falls back to the defaults. An
  init.lua that fails to run stops the client, since the socket and the log settings it
  names would be unknown.
- `--no-plugins` is refused with `--remote`: it only shapes a local stack (decision 28).
- Known limit: a `ui` value computed from a plugin (`require("x").theme`) fails the run
  of the file. `ui` values must be literals or plain Lua.

## 9. Remote login

**Decision.** Credentials live on the server, and the user signs in there, with
`maki auth login` at a terminal or `/login` in a TUI on that machine. No message of the wire
carries a login (decision 41). `/login` from elsewhere is that command in a terminal (decision 46).

**Why.** The server makes the provider calls. Secrets must never sit in a generic form a
third-party client may log.

**Consequences.**
- The `login` hook of a plugin provider runs in `maki auth login` alone and talks to its
  terminal.
- A run whose login expired says so to its host, which raises `Ask::Auth` for it, the
  session's own run or the subagent it came from. The ask names the provider, with no page or
  code to sign in with, and `AskAnswer::Auth` only says to try again: the agent reads the
  credentials of its machine once more. It tries twice at most.
- Only a client that says `AskKinds::auth` is asked, which the TUI alone does, local and with
  `--remote`. It shows the row with the host in it, and one Enter answers every login that
  waits. For all others the host tells the agent to give up, so a bad key costs one request
  and ends the run with `FailureKind::Auth`, as it always did (decision 7).
- An ask that is withdrawn, as by Esc, tells the agent nothing. Any word on its channel would
  read as the answer to the next login that lapses.

## 10. Trust

**Decision.** Dec 29. Whether to trust a folder is asked on the plain terminal, before a
session starts there. A host asks nobody: it reads the trust store at its start and keeps
that for its lifetime. Decision 27 says when a trust change ends it.

This replaces `Ask::Trust`, `AskAnswer::Trust`, `TrustAnswer` and `AskKinds::trust`, which
were in no release.

**Why.** Trust gates code that runs while the stack is built, so it must be answered
first. An ask inside a session came too late for that. It held every run, side question
and `!` of the session until somebody answered, and an editor could not even show it.

**Consequences.**
- A live host never calls `set_var`.
- **Nobody asked is a no.** Project files, plugins and `.env` load after a yes in the store,
  a match of `trust.paths` or `--trust`, and on nothing else. The answer lands in the store of the
  machine, by the card, `/trust` or `maki trust add`. Over the wire only `SessionApi::trust` says
  yes, for a `/trust` that a person typed in a TUI. No plugin, tool or link gets there. It covers
  the files the session was opened without and no later ones, and counts from the next host on.
  It gives no new right, as the same person may type `!`.
- **A host with an open question** runs restricted, and each session it opens says so once to
  the first client with a user, as a `Notice` with the files it left out and `maki trust add`
  (`TrustState::open_notice`). An editor shows it in the chat. A `Never` is not repeated.
- **A TUI answers for all its sessions at its start** (`StackFactory::fixed`). One in another folder
  after a `/cd` keeps the trust, the rules and the MCP servers of the folder the TUI started in. A
  "not now" is stored nowhere, so nobody could look it up.
- The question over ssh is in decision 28.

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
- `Spend` has what the session spent on each model, as its file has it. It follows each turn,
  one of a subagent too, so a client shows a cost as it is spent. The root's `Usage` counts
  that turn only with the root's next one.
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
  fold.
- The one exception is a hand-over between two facts: the items the host handed the agent
  whose run has not started yet, those a run took and has not landed yet, and which of
  the latter a request named. The host keeps them beside the fold. A client sees only the
  `RunStarted`, `Steered` or `ItemDropped` they end in (decision 16). Until then the fold
  lists the item as if it waited, though the host refuses to remove it.
- Tests are trajectories: fixture events in, view out.
- Scope is the session/host boundary. Agent loop internals stay as they are.
  Composing them over the log is listed under "Later" in the plan.

## 12. Tripwire for a native wire

**Decision.** The tripwire fired in WP11 (rev 8), so maki processes speak the native wire
(decision 26) and other clients stay on ACP.

**Why.** The tripwire was maki-only extensions dominating the traffic between maki
processes. Keeping a remote fold equal to a local one on ACP v2 needed a `_sh.maki/*` method
for each `SessionApi` call, which is that. The native wire costs nothing to keep
lossless, because the `maki-protocol` types are its schema.

**Consequences.**
- `SessionEvent` stays wire-independent: the native wire carries it as it is, and ACP
  through its translation.
- The native wire changes as the protocol types do, and each change makes another wire
  (decisions 2 and 26).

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

## 15. Commands carry their sender and key

**Decision.** `subscribe` takes a `SubscribeRequest` and returns a
`Subscription { id, epoch, resumed, events }`. `send(sub, key, cmd)` takes that `SubscriptionId`
instead of a `SessionId`: the subscription names both the session and the sender. `key`
is a client-minted `CommandKey` that makes every command idempotent. `Sequenced::by`
names the subscription whose command caused an event. A full-replace `Clients` event
lists every attached subscription with its `Subscriber`.
`SubscriptionId` is a host-minted string, never reused, even across host restarts.

**Why.** "Answered on <client>" and "changed by another client" need a source. With a bare
`SessionId` the host cannot tell two clients apart. One envelope field covers every
event a command causes, so no event grows its own `by`. Likewise any command can be
resent after a lost ack, so the key sits on the envelope, not on a few variants.

**Consequences.**
- Every command needs a subscription. A frontend subscribes before it sends.
- Each `QueueItem` names its sender. `RunStarted` names its items, and its `by` is the
  first item's sender. Host-queued items have no sender.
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
- The host caches the ack per key and answers a resend with it, acting once. The key alone
  says that it is a resend. Every client is maki's and mints a new key for each command, so
  nobody looks whether the command is the same one.
- The host puts the events a command caused on the streams before it returns the
  command's ack. So a frontend that holds the ack finds those events in its stream
  already, and once it read what its stream holds, its fold tells what the command did.
  Frontends rely on this, so `RemoteHost` keeps the order and hands over a command's
  events before its ack.
- **The ack of `Command::Background`** can take seconds, as the hook of a plugin decides and
  the receipt is told after that. No other command waits for it, or an Esc sent right after
  would. So its ack can come after those of later commands. The host asks the plugin in the
  order the commands came. A resend that comes before the ack gets the same one, and moves
  nothing again.
- **`ReadPermissionRules` and the removal of a saved rule** are acked late too, once the files were
  looked at or written, since a disk may never answer. No other command waits for them, so a prompt
  sent right behind a removal can still run under the rule. Only the ack says that it is gone.
- **The ack of a cancel** says that the stop is on its way, for a run, a call and a command line
  alike. Their end follows once the work is really over.
- `Command::HoldWakes` keeps no ack. The hold went with its subscription, so a client that
  comes back as a new one and sends it again must not hear that it holds already.
- Acks last one epoch (decision 21), but a prompt outlives it: its message keeps its key
  as `Message.message_id` (decision 17). A prompt resent after a host restart, or from
  another connection, is known by its message, answered `Queued { item }` and not run
  again. Any other command resent after a restart acts again, so a client checks the
  prefix before it resends one.
- **A tab whose host ended starts over.** It does so if the epoch is another one, or if the host
  knows the session no more and told of no other end. Nothing it sent goes to the next host by
  itself. The tab has the session opened as the TUI does after a `/reload` in its own process
  (`TabLeft`): by `Resume`, which names no setting and no yolo, or anew under its id with the
  settings of the tab if it never had a message. A yolo goes along then only if the tab heard the
  rules and none of them is a deny of the session. It tries ten times, as the last process may
  still hold the session for a moment, and then says so and keeps its chat and its input. So it
  does after five hosts in a row that were gone within a minute of being asked for the session,
  which may be what ends them.
- **What waited stands in the input then.** First what the host tells as the draft (decision 36),
  then each prompt of the tab that never ran, in the order typed, then what the user was typing.
  A prompt never ran if the tab heard of no run with it, the transcript of the next host lacks its
  key, and the user did not take it back. One that stands in the draft already is not added. The
  file has no ids of what waited, so this alone goes by the text. The pictures of a prompt stay,
  though the file has none. Of a `/compact`, a `!` line and a stop on their way the user hears that
  nobody knows what became of them. Two tabs on one session each have all of it in their input. A
  prompt that ran unheard and that a summary took stands there too, and nothing runs before Enter.
- **After a lost link** a client subscribes again first, and then sends all that has no ack, in
  order and under its keys, a rewind too. So the events of a resend have a stream to come on.
  A `Shell` that was on its way goes out no second time, since a late `git push` is worse than a
  missing one. If the catch-up does not tell of it, the user hears that it may have run.
  Nothing else sends a command again: a host that refuses one with `Ended` or `NotSubscribed`
  ends the stream too, and that leads to the next subscription. A prompt that was taken back
  meanwhile stays away, and only its removal goes. It may still wait on the host ahead of that, so
  the client counts it as over only once the removal is answered. Out of reach of the host a
  command waits, but for a few that must not act late, like a rewind, which are refused at once.
  Once the client read all the host tells, a prompt the host took is over if neither the queue nor
  the open run has it.
- A resend is known only while its prompt is in the transcript. Once a compaction or a rewind
  drops the prompt, a resend after a restart runs again. So a client that does resend looks for a
  summary first. A tab never does over a restart.
- So a key must be unique in its session forever, never a per-process counter: a resumed
  session would take a counter's `1` for the prompt it stored under `1`. Clients mint
  `MakiId`s.
- The cache holds a bounded number of keys, oldest out first, and those of drafts apart, as
  they come with every keystroke. A draft needs its ack too: one sent again after another
  client typed would undo that. A resend of a key that left the cache acts as a new command,
  unless the key names an item still queued, one the agent runs, or a committed prompt.
  So a client resends only right after a lost ack. How many commands wait has no limit of its
  own, since a person makes each of them, and far fewer than the host keeps acks for.
- `QueueItemId` is the key of the command that queued the item. No command carries an
  idempotency field of its own.
- A subscription whose stream dropped (connection lost, or the host dropped a slow
  subscriber) stays in `Clients` and rebindable for a grace period. Its length is a host
  setting, not on the wire. `SubscribeRequest::rebind` takes the id over, so the asks
  routed to it and the items it queued stay live across a reconnect. The end of the
  grace period counts as a detach.
- An explicit `detach` is final. The subscription leaves `Clients` at once, its pending
  asks reroute at once per `unattended_asks` (decision 7) and its items still run. A
  detached, unknown or expired id gets a fresh one.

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
  sender and an `InputSource`, since the run goes by the name of its sender and plugins
  read the source.
- Every queued item ends with exactly one terminal fact: the `RunEnded` of the run that
  names it, or `ItemDropped { item, reason }` when it leaves the queue without running
  (`DropReason`: cancelled, removed, session ended, failed). Frontends resolve their
  prompts on these facts and never diff `Queue` snapshots.
- A prompt is in the queue until its message is in the transcript, the run that names it
  ends, or it drops. The fold takes it out by itself, so only a command that queues
  something publishes a `Queue`. A message can be long in coming, as while its run waits
  for an MCP server or a plugin judges the text, and a client that attaches meanwhile
  still sees what was asked. What waits is the queue without what the open run names. A
  compaction has no message, nor has a prompt a plugin dropped, so the end of their run
  takes them out.
- The queue is the host's alone, and the run in flight steers on it: the host offers the
  prompts at its front that would share the run to a buffer the agent
  polls at each turn boundary. One it takes is announced as
  `Steered { kind: Interrupted, item }` once it lands, which the fold adds to the open
  run's `RunCause::Prompt::items`, so that run's `RunEnded` ends it. A run a result woke
  has no items, so its first one makes the cause a `Prompt` of that item. A client that attaches later then no longer sees that a result started
  the run, but one that waits for the prompt hears its end. One the agent took but never
  landed (its run was cut first) stays queued.
- Nobody but the host lets a prompt into a run, not even a frontend in its own process. The
  order of its commands is then all that counts, so a prompt behind a rewind or a cancel
  cannot join the run they cut. A prompt sent in the last moment before a turn boundary, which
  the host has yet to read, joins at the next boundary. If that was the last one, the prompt
  gets a run of its own.
- Only a `CancelTarget::Item` of a taken item cuts the run, as it cuts the run of any
  item that run holds. `QueueRemove` never cuts a run. From the hand-over or the take on
  it is refused with `ItemNotQueued`, since the run reads the item unless something else cuts
  it first. The ack is due before the host knows which, so it says what is true then:
  the run has the item. It still names one the run took, so if the run is cut before
  landing it, it drops `Removed` instead of queueing again. Named by a remove and a
  cancel, it drops once, for the first. What was taken and named stays host-only
  (decision 11).
- What the first client that shows permissions types under the session's own mode and workflow
  steers a run a result woke, as if that client had sent the run. Another client's prompt waits
  for the end of the run. The host picks the client as the run starts, so a prompt of one that
  attaches later waits too, like that of a phone that comes back.
- Compactions never steer. Prompts that queue up behind a run without steering it go
  out together as one run, as the TUI batched them.
- Every prompt commits its user message under its item, the one that drives a run and
  each that rides with it or joins it, so a client finds its prompt by the key it sent.
- No command sends a prompt ahead of the queue or into a run that is not like it, such as one of
  another client, in another mode, or one that resolves an MCP prompt. A `Command::Steer` for that
  was there and no client sent it, so it went. It can come back with the client that needs it.
- Slash commands are the host's. It publishes `Commands` (full replace) at open and when
  its MCP prompts arrive. The commands of plugins are marked
  `plugin` and run by `UiInput::Run` (decision 45), so a client that shows no windows leaves
  them out. `PromptInput` stays plain text: the host queues a leading
  `/compact` as a compaction, expands any other command when the item runs, and refuses
  one that cannot run as typed with `RejectCode::CommandUsage`. A queued prompt names the
  command it was read as (`QueuedWork::Prompt::command`). If that command stopped being
  offered before its turn, the item drops as failed. Text that was no command when queued
  reaches the model as typed.
- A frontend in the host's own process has no other way in. It sends the same `PromptInput`, and
  the host expands it, gives it the mode and workflow of the session, and names its run. A tab
  still counts what it sent, for itself alone: an Esc or a rewind is meant for the prompts the
  user saw go out by then, and the host may start their run before or after it hears of that.
- Plugins read where a prompt came from (`InputSource`) by its sender's
  `ClientInfo::kind`, not the client's own name: an ACP client names itself, not maki's
  frontend. An item whose sender left reads as headless.

## 17. Cursors are message positions

**Decision.** A `Cursor` is a committed `MessageId` plus a side (`before` or `after`).
`Rewind` and `Fork` take one. This replaces WP1's opaque `CursorId`.

**Why.** Every committed message already has an id, so no event has to announce
cursors and a client can never hold one nobody told it about.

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
    that turn has the stop reason `refusal`. The run ends as `EndTurn`.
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
- A fork is titled "fork of" and the title of its source. The draft and the queued prompts
  stay with the source, or they could be sent in both.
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

**Decision.** No pointer sits inside a protocol type, except an immutable `Arc`, as in
`ToolCall::output`. It saves copies in the process and does not show on the wire. `TokenUsage`
has a protocol copy with `From` the `maki-providers` type, as the field names differ. Prompt and
queue images are plain `Image { media_type, data }`.

Some foreign types cross as they are: `Message` (its own `LOG_FORMAT_VERSION` rule), since
Dec 30 `ToolOutput` and `SnapshotLine` of `maki-agent`, with all they hold, and since Jan 1
`TaskEnd`, `StopReason` and `ImageMediaType` of `maki-providers` and `StoredWriters` of
`maki-storage`. Their copies had the same variants, and took eight conversions.

**Why.** A foreign enum is no part of our schema, so a new variant upstream would change the
wire and not its hash (decision 2). For the types that cross the schema test closes that hole:
it lists them beside our own, and fails on a kind of output, layout or style without an example.
Serde does not name the variants of `SpanColor`, `ImageMediaType` and `StoredWriters`, so a new
one of these needs somebody to think of its example.

The copy of `ToolOutput` cost a conversion in the host and one back in the TUI, whose rows draw
the agent's type, and each output twice in memory. The other direction, rows that draw a type of
the protocol, would have kept two types: session files have the agent's, and their bytes do not
change. Lines were turned the same way twice, for no reason but the names.

**Consequences.**
- What is written of `ToolOutput` is a session file first. So it changes by the rules of those,
  and a change is a change of the wire too.
- `told_output` in `maki-server/src/projection.rs` takes out what must not cross: the state of a
  plugin, the names of loaded tools, and images that a message carries. An output that has none
  of these is shared by the session, the log and the clients of the process.
- `ToolOutput::as_text` is what the model read, for a client that shows only text.

## 19. Unit enums stay unit

**Decision.** An enum with only unit variants is encoded as a bare string, and gains no
data variant. One that may need data later is tagged with `type` from the start, even if every
variant is unit today (`AskResolver`).

**Why.** One enum has one encoding, and one that is matched as a string in many places stays
that. No older peer depends on it any more (decision 2).

**Consequences.** When a unit enum needs data, the data goes in a sibling field or a new
enum. Reviewers check new unit enums against this when they land.

## 20. An unreachable host is a summary state

Replaced by decision 27: a session whose host crashed is a stored one.

## 21. Log epochs and resume points

**Decision.** A host mints a `LogEpoch` each time it starts serving a session's log, and
`Seq` counts within it. `subscribe` resumes from a `ResumePoint { epoch, seq }`. In the
current epoch the host replays the logged events after `seq`. With no resume point, an
unknown or mismatched epoch, or a `seq` the log no longer holds, it sends the prefix of
decision 11 instead. `Subscription::resumed` says which of the two it is, so no client
guesses it. Both end in `ReplayComplete`, whose `seq` is the next resume point.
`RunId` is a host-minted string like the other ids.

**Why.** `Seq` and a run counter restart with the host, so a resubscribe at `seq` 5000
or a stale `CancelTarget::Run` would silently hit the wrong log or run.

**Consequences.**
- Prefix events carry the `seq` the prefix folds up to, so a client takes no resume point
  from one. It folds a prefix once it is whole. A replay is as good as live: the tab
  follows it event by event, and one that breaks off goes on where it stopped.
- The host drops a subscriber that falls too far behind instead of buffering without
  bound. Its stream ends without `SessionEnded`, and it resumes and rebinds like after
  any dropped connection.
- Each feed keeps a slot for `SessionEnded`, so a subscriber still attached at the end
  always reads it.
- The log goes with its session. A link can fail just as the session ends, with neither end
  noticing. That client subscribes again and hears `Ended`, or `NotFound` once the session is
  deleted, or gets the prefix of one opened under the id since. A tab starts over then (decision
  15), or else ends with a reason. An editor does not
  subscribe again. Its prompt fails as its stream ends, and it loads the session again.
- The log keeps only its newest events, within a host budget of events and bytes. A
  resume from before them gets the prefix. The own host of a TUI keeps none, since no link
  drops there and its tabs read all the time.
- The prefix tells each transcript in pieces of about 1 MiB: a `HistoryReset` that keeps
  none, then each one with the last id of the piece before as its `keep_through`. So a
  transcript of any length fits the lines of a wire (decision 26). A client still holds
  all of it, a few times over for a moment as it attaches.

## 22. Refusals

**Decision.** `SessionInfo.host` is `HostInfo { version }`, for people. A command the host cannot do
by its nature gets `ApiError::Unsupported { feature }`. A well-formed command the host refuses
gets `ApiError::Rejected { code, message }` with a `RejectCode`. Dec 29: the map of features
is gone, since a host of the same wire knows every command, and no client ever read it.

**Why.** A client must tell a lost answer race from a bad cursor without parsing text.

**Consequences.**
- Codes so far: `already_resolved` (the ask was answered first), `cursor_not_cuttable`,
  `invalid_cursor` (the cursor names no message of the session), `key_reused`,
  `item_not_queued`, `not_movable`, `unknown_model` (no provider serves it, or the
  host's model policy refuses it), `session_exists`, `invalid_value`, `command_usage` and
  `not_running` (a cancel named a call or subagent that is unknown or finished).
- `feature` is always a key from `maki_protocol::feature`, never prose: the wire `type` of the
  command. Five are refused by some hosts: `background` and `task_stop` by one without plugins,
  since only their calls move and only they run tasks, `set_cwd` by one that keeps one process
  per folder, `mcp_toggle` by a session without MCP servers, and `read_permission_rules`.
- The host of a TUI runs no plugins itself, so the TUI moves and stops what it shows on its own. A
  session opened with `BackgroundMode::Blocking` refuses each move as `not_movable`.
- `not_movable` comes with the reason of the plugin when it gave one. A call that waits for a
  permission, that is no longer in the foreground or that the session never made is refused by
  the host. So is one whose id a background call of another session of the process has, as an id
  is unique in its session alone (decision 32) and plugins settle a moved call by its id.
- `RejectCode` is a bare string enum and stays one (decision 19). Details go in
  `message`.
- A run or session that fails says what a client can do about it in
  `Failure::kind`, a `FailureKind`: `auth` (a new login fixes it) or `other`.
  A kind joins only once the agent tells it apart. ACP maps `auth` to
  `auth_required` and `other` to an internal error.

## 23. Plugin UI is data the host owns

Replaced by decision 45.

## 24. A session starts from the open request alone

**Decision.** `OpenSession` carries everything a frontend sets at start. Every variant
carries a `StartConfig` (model, mode, thinking, fast, workflow, yolo, context cap) and the
client's own `mcp_servers` (plain data mirroring ACP `session/new`). `New` may propose the id, and
`Resume` and `Fork` may name a new `cwd`. The host checks every model against its model policy with
the catalog warmed, at open and on `ConfigChange::Model`.

**Why.** Frontends used to open and then send config commands, or stage MCP servers on
the session factory beside the open. A remote client can do neither, and a session that
starts before its config lands runs with the wrong one.

**Consequences.**
- A proposed id a session already has (live, claimed or stored) is refused with
  `session_exists`, a malformed one with `invalid_value`.
- An MCP server the host would not run as given is refused with `invalid_value` naming
  it: a transport it cannot speak (`McpServerConfig::Unspoken`, like `sse`), or a name
  another of the client's servers has once made an `mcp.toml` name. Dropping it would
  leave the client looking for tools that never come.
- A `StartConfig` value the host refuses fails the open with the code its `ConfigChange`
  would get. That happens before the factory sets anything up, so no MCP server starts
  and no plan file is made. The model policy is the factory's
  (`SessionFactory::model_policy`), and the session runs under the one its open was
  checked against.
- `Resume { cwd }` runs the session there, like `maki -r X` from another folder.
  `SessionInfo::history_cwd` names the absolute folder the stored history ran in, which
  earlier tool inputs resolve against. The file names the new folder from the first change on.
- **`maki -c` goes on with the session a person had open last** in the folder, also if he only
  looked at it, on every host. One opened with `QuestionMode::Ask` was opened by a person.
  `ListFilter::last_only` asks for it, and names one the host cannot read too, so the client can say
  why it starts a new one.
- A `Resume` of a session live in the host returns it as it runs and ignores the rest
  (decision 6).
- `New` knows nothing of the session it comes after. So the client hands on the settings, and no
  yolo if that session has a deny of its own, since its rules stay behind.
- **A `Resume` or `Fork` goes on as the stored session was** with each value its
  `StartConfig` leaves out: the model, fast, workflow, the mode and the plan file. The thinking
  level has a rule of its own below. Its permission rules and `yolo` come back only on the own host
  of a TUI (`HostParams::is_tui`), whose user opened the session. They never do on a host that
  serves a wire, since whoever opens a session there has to say anew that nobody is asked. A stored
  model that is gone gives way to the one the host gives a new session, and a plan file that was
  shown and is gone to a new one. A `Notice` tells the first subscriber that
  answers asks, since no catch-up tells of one. A model the `StartConfig` names is
  refused all the same. `-p` and the SDK on a host of their own process name the model and
  fast of their startup, as they always resumed on those. `-p` names build mode too.
- `Mode::Plan { path: None }` asks the host for a fresh plan file, or in a `Fork` of a
  session in plan mode for the copy of its plan. A client never names a host path it
  cannot know. What the host reports always names the file.
- **The thinking level follows the host's config** until somebody names one: the level
  `provider.models` states for the model, then the one for its provider, then
  `always_thinking`, then the last `/thinking` on that machine. So the `Config` that
  announces a new model can carry a new `thinking` too, and one that takes back a model the
  session could not connect gives the old level back. A level in a `StartConfig` or a
  `ConfigChange::Thinking` is a choice, which stays on every later switch and on a `Resume`.
  `SessionConfig::thinking_picked` says so, and a client that opens another session on the same
  settings names no other level. A `ConfigChange::Thinking` that names no level takes the choice
  back. A switch to a model the config has no level for moves none. No client works out a level.
- **`Config` says what was asked for**, also if the model does less of it. The agent cuts it to
  the model for each request, and a client for what it shows. So a level outlives a model that
  does not think. Fast mode does not: a switch to a model without it turns it off, or it would
  come back later at its price.
- **A client offers what `ModelInfo` says** of the model: its window, its levels, fast mode and
  images. A fact the host left out is not known yet, and then the client goes by its own catalog.
- **A model switched to in mid-run answers the next turn** of that run, on every host. It
  waits for the next run if it is of another provider, if only one of the two models thinks,
  or if it needs another frame. One that cannot be reached leaves the session on the model it
  had, and a `Notice` says why, which the SDK sends its client as a `system` message.
- **A session whose first model cannot be reached stays open.** A `Notice` says why, also to
  a user who attaches later, and each run fails with the reason until a switch connects.
  `-p` and the SDK end it with the error, since nobody there switches.
- **Every run reads the date anew**, so a session that lives past midnight tells the model in
  a context update. The `system` it opened with stays.
- What goes wrong before a run asks its model, like a list of models that cannot be read, is
  a `Notice` on every host. `-p` and the SDK print it on stderr until the model answers, but
  not what nobody can act on, like a rebuilt frame.
- The host passes the open to its `SessionFactory` as one `SetupRequest`, MCP servers
  included, so no factory keeps per-open state.

## 25. Stopping one part of a run

**Decision.** `CancelTarget::Tool { call }` stops one running tool call of the root
session, and `CancelTarget::Subagent { child }` one subagent, by the `Origin::child` it
was announced under. The run goes on with what the stopped part answers. A target that
is unknown or finished gets `RejectCode::NotRunning`. A host that runs them advertises
`cancel_tool` and `cancel_subagent`.

**Why.** The TUI already stops a subagent by its call. Stopping the run for them loses the work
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
- `Inbox { messages }` under the subagent's origin has all that waits there, also what a
  plugin or another client sent. Each goes by the key of its command, so any client takes one
  back with `QueueRemove`. What the subagent never read as it ended stays in the last list.

## 26. The native wire

**Decision.** A maki peer asks for the native wire with capability `_meta`
`"sh.maki/session_api": <wire>` in an `initialize` shaped as v2's, where the wire is the hash of
its schema. A host answers with the same entry and its own. If the two are equal, from
then on the connection carries one JSON-RPC method per `SessionApi` call, and its params
and result are the `maki-protocol` types:

| Method | Params | Result |
|---|---|---|
| `maki/info` | `{}` | `HostInfo` |
| `maki/open` | `OpenSession` | `SessionInfo` |
| `maki/list` | `ListFilter` | `{ sessions: [SessionSummary] }` |
| `maki/send` | `{ subscription, key, command }` | `CommandAck` |
| `maki/subscribe` | `{ stream, request: SubscribeRequest }` | `{ id, epoch, resumed }` |
| `maki/detach` | `{ subscription }` | `{}` |
| `maki/close` | `{ session }` | `SessionTotals` |
| `maki/delete` | `{ session }` | `{}` |
| `maki/files` | `FileSearch` | `FoundFiles` |

The client also sends the notification `maki/drop { stream }`. The host
sends `maki/event { stream, sequenced }` and `maki/end { stream }`. Only the socket of a
host serves this wire (decision 27).

**Why.** Nothing is mapped, so nothing is lost, and a type added to the protocol is on
the wire at once. `ListFilter` defaults every field, so `{}` lists all.

**Consequences.**
- **Versions.** Dec 29. `WIRE` in `maki-acp/src/native/mod.rs` is the FNV hash of the schema
  snapshot, the method names, one sample of each type of that module, `LOG_FORMAT_VERSION`
  (decision 18) and one word that a person changes when a meaning changes and no shape does. A
  test computes it and says what to paste. A number that a person raises would be forgotten, or
  raised to the same value by two branches with different wires.
- **Another wire** is refused for good by the client, at the first dial and on a redial alike. A
  hash does not say which side is newer, so the refusal prints both maki versions and the ways
  out (decision 28). The host answers a maki client of any wire with its own, and never refuses
  one by itself. A build from before the hash names 1, and reads a hash as a newer version, so it
  gives up too. For that the shape of `initialize` never changes.
- **Streams.** The client numbers each subscribe with a `stream`, unique on its
  connection, before the request goes out. So it can read the events that beat the
  answer, and a rebind that reuses a `SubscriptionId` never mixes in the old stream's
  last events. `maki/end` says the host ended the stream: a detach, `SessionEnded`, or a
  rebind that took it over.
- **Errors.** A refusal of the host is code `-32001` with the whole `ApiError` as `data`,
  so the client gets the very error back. No such method (`-32601`) is no resend's to
  change, so it reads as `ApiError::Unsupported` named by the method. Anything else, like a lost
  connection, reads as `ApiError::Transport`, which a caller may send again.
- **What one side cannot read**, like an unknown tag, ends with a text and is never asked for again.
  Two builds of one wire say no such thing, so it is a bug.
  - A call the host cannot read is refused (`-32602`), and an answer or a refusal the client cannot
    read counts the same: that call fails with `ApiError::Incompatible`, which says what was wrong.
    The connection serves the others. If it was a subscribe, the tab ends with that text.
  - An event or the end of a stream that the client cannot read gives up the link: every stream
    ends, `LinkState::Gone` says why, and nobody dials again. Skipping it would hide a gap, and a
    resume would bring the same event for ever. The session goes on on the host. `maki acp
    --attach` dials anew at the next open.
- **Order.** One writer per connection writes all the host side owes. Before it answers
  a call, it writes the events already on the streams the call touched: the
  subscription's for `send` and `detach`, the session's for `close` and `delete`. So a
  command's events reach the client before its ack (decision 15). It reads them outside
  tokio's coop budget, which would otherwise report a full stream as empty. A
  subscribe's answer goes out before its stream's first event.
- **Long lines.** Dec 30. A line is as long as its message, since a limit of 32 MiB cost the user
  real ones. Dec 31. At 512 MiB the reader hangs up all the same, or a hostile box could fill the
  memory of its client with a line that never ends. No real message comes near that. The client
  then gives the host up, as with a line it cannot read. Only a catch-up comes in pieces, so one
  message or output is the longest line there is. Nothing else crosses in its direction meanwhile.
  The probe of the link
  allows for that both ways (decision 28), so it does not take it for a dead link.
- **Noise.** A peer may say 1 MiB ahead of its first message, like the greeting of a shell behind
  ssh. If no message is in it, the connection ends and says so. That bounds what another program
  there can fill the memory with. Only the user can get to the socket (decision 27).
- **Backpressure.** The writer reads a stream only while less than 1 MiB of output waits
  for the client, also as it writes what comes ahead of an answer. A slow client falls
  behind on the host, which drops it after `feed_capacity` events and lets it resume
  (decision 21). The host's process never buffers its events.
- **Command order.** A subscription's commands reach the host one at a time, in the order
  they came, so a client need not wait for an ack to send the next.
- **Detach versus drop.** `maki/detach` is final. `maki/drop`, a lost connection and the
  end of the client's input only drop the host's stream, and the subscription stays
  rebindable for the grace period (decision 4).
- **A client that hung up** gets the answers of its last calls for 2 more seconds. A call
  that hangs would else keep its connection, and a host with a client never ends as idle.
- **A subscribe given up** by a `maki/drop` before its answer, a `$/cancel_request` or
  the end of the client's input never attaches. If the host minted its id, the client
  never learned it, so the frontend detaches it rather than let it hold asks for the
  grace period. A rebind that got its own id back is only dropped.
- **`RemoteHost`** is a thin transport. A lost connection ends every stream at once, and calls
  in flight fail with `ApiError::Transport`. There is one way back: the caller subscribes again
  from its resume point, with `rebind`, and sends again under the same keys. A short outage
  costs it a replay and nothing on screen.
- **Who dials again.** Every client dials with backoff until it is dropped, and its calls wait
  for that. The dial of an editor on `acp --attach` starts the host of its folder again, as that
  of a local TUI does, so one that `maki serve stop` ends comes back while either is open. The
  editor still has to load its threads again. A host that was given up on is dialed anew once the
  user of a TUI asks for it, and at the next open of an editor, which has no way to ask.
- **Open is idempotent.** `RemoteHost` sends every `OpenSession::New` under an id it
  proposes, so an open lost with its connection can go again as it was. If the host
  answers `SessionExists`, the first one made the session, and a `Resume` of that id
  returns it.
- **Reaching the host.** The dial, `initialize` and `maki/info` share one deadline. A
  peer that answers without the native wire (ACP v1 or v2) or with another one is refused for
  good with `ApiError::Incompatible`, which no resend changes: `RemoteHost` stops dialing, and
  every call fails with that error. An `initialize` answered with an error is as final.
- **Unread events** are not counted on the client. Its callers, the tab and the pump of ACP,
  hand each event on at once, so a slow client shows on the wire, where the host drops it.
- A native connection serves the host of its own process. Relaying a maki peer to another
  folder is nobody's job: each folder has a host of its own (decision 27).

## 27. One host per folder

**Decision.** Dec 29. Sessions that outlive their client run in one process per canonical folder,
`maki host DIR`: a `LocalHost` with that folder's plugins, `.env`, cwd and trust, which serves the
native wire (decision 26) on a unix socket. Nothing stands between it and its clients. This
replaces the `maki serve` daemon and its workers.

**Why.** All of that is per folder, so a session has to run in its folder's process anyway. The
daemon on top decoded and encoded each event once more, and kept tables of what each worker
runs, to move queues and settings from one to the next. The client that sent them knows them.

**Consequences.**
- **Files.** `<state>/hosts/<hash>.sock`, `.lock` and `.log`. The hash is of the node name and the
  folder, without the node name on macOS, where it changes with the network. The directory is 0700
  and the socket 0600, both the user's and no link. Host and client check that, and each checks the
  uid of the other by `SO_PEERCRED`. There is no other place and no fallback to `/tmp`. 103 bytes,
  the limit of macOS, leave room for a home folder of 50.
- **The lock** is an `flock` that ends with the process. A host takes it before it loads anything
  of the folder, writes its pid, its wire and the folder into it, binds the socket and only then
  loads plugins.
  Whoever connects waits meanwhile. The host says one byte to each connection it serves, so a
  client whose connection ends without it knows that it reached a host on its way out, and dials
  again. On a file system without locks a host warns and goes on, like a session.
- **Leaving.** The socket goes first, then the connections, then the sessions are saved, and then
  the lock is let go. So clients do not take it for the end of their session, and the next host
  waits until the files are whole.
- **One folder.** The host refuses to open, resume or fork a session into any other folder. The
  check is `HostSettings::folder` and nowhere else, however a request spells the folder. A
  session that the host of another folder runs is `AlreadyOpen`. The client finds its folder in
  `maki/list` and names the command that opens it there.
- **Idle.** It ends after 30 minutes without a client, a run, a prompt that waits, an ask, a `!`, a
  task in the background or a result that is about to start a run (decision 35). Since Jan 1 a
  session that the disk refused keeps it up too, or it would be lost with the process. Then
  `/reload` and `maki trust add` name it (`Status::unsaved`), and `maki serve stop` ends the host all
  the same. A result that
  waits for a prompt, as in a session of an editor, counts only while a client is there. Without
  one it does not, or a host nobody comes back to would stay for good, and the model hears at the
  next open that the result is lost. With one it does, or `maki trust add` would end the host and
  lose the result under an open editor.
  `LocalHost::is_busy` is the whole list. A session that does not answer counts as busy. Since it
  runs as long as a dev server does, `maki serve status` says which host works.
- **Trust** is fixed for a process (decision 10). `maki trust remove` ends the hosts under the
  project root before it returns, whatever they do. `maki trust add` and a yes at the card end only
  those without work, and say of the others that the trust counts from their next start. Files that
  a `git pull` brings and `/trust` in a TUI count from the next start as well.
- **What a new host does not know:** `--yolo`, and the yolo and the rules of a session. What else a
  client set is in its file. The draft and the prompts that waited are in the file (decision 36). A
  session list shows only what runs or is stored.
- **`maki serve status` and `stop`** find the hosts by the lock files. `maki/host/status` is the one
  method beside the `SessionApi`: whether a host has work is not on the wire, and the same call can
  end one that has none. Makis of any two builds ask each other this, so its shape never changes
  and it needs no `initialize`. The host first waits for the commands on their way into sessions
  and lets no other in, then looks for work, and only then says that it goes. So no run starts
  between the question and the end. A command that comes meanwhile gets no answer, and a prompt
  then stands in the input of its tab (decision 15). `stop` sends SIGTERM,
  which has each child's guard kill that child's group, and SIGKILL to the group of the host after
  40 seconds. It uses the pid of the lock file only once the socket answered.

## 28. Reaching a host

**Decision.** Every client of a host is a `RemoteHost` on one of two transports: the socket of its
folder, or a command that runs `maki attach --stdio -- <folder>` there, a byte bridge to that socket.
The command is ssh, or `docker exec` and `podman exec` for a container.
`--remote <host>[:<folder>]`, `--remote docker://<name>[/<folder>]` and `--remote
local[:<folder>]` open the TUI on it, and `maki acp --attach` serves an editor. A client builds no local stack. A script runs over ssh (decision 40).

**Why.** ssh already authenticates, encrypts and reaches hosts behind NAT, so a host never opens a
network port, and the socket's checks (decision 27) stay the only way in. The native wire already
redials, so the transport only has to carry bytes. For a machine without ssh, decision 44 puts a
listener in front of the same bridge.

**Consequences.**
- **Starting.** A client that finds no host starts one, by `$SHELL -l -c "exec maki host ..."` in `/`,
  with `env_clear`, in a session of its own, with no stdin and the log for stderr. So it has the
  keys of the user's profile, and nothing that belongs to the client's project or moment. The shell
  runs on an allowlist of the client's env: `HOME`, `USER`, `LOGNAME`, `SHELL`, `PATH`, `LANG`,
  `LC_*`, `TZ`, `TMPDIR`, `XDG_*`, `TERM` and `SSH_CONNECTION`. `maki host` first says so on its
  stdout. If that does not come within 15 seconds, or the shell ends before, as with a `tcsh` or a
  profile that execs another shell, its group is killed and the host starts on the allowlist
  alone, with a warning.
- **Without a `SHELL`** there is no login to get keys from, so the host gets the whole env of the
  client that starts it. That is the case in a container, where keys come from `docker run -e`. It
  is safe since that client runs as the same user on the same side of the link, and `docker exec`
  carries no env over. An image may name a shell all the same, whose login would drop those keys and
  reset the `PATH` of the image. So the client runs `docker exec -e SHELL=`, and an empty one
  counts as none. A marker like `/.dockerenv` would also match an sshd in a container, which
  has a login.
- **A container** gets the same dialer without what is about ssh alone: no quotes, as no shell reads
  the folder, no keepalives, and no login to refuse. So no exit code and no words of docker end the
  redials, as a restart takes as long as it takes. Without a folder it is the `WORKDIR`. A name with
  other characters than docker allows is refused, so none reads as an option. If maki is
  missing or too old, the client prints a `docker cp` of itself to `/usr/local/bin`, or the installer
  if it is no static build, since few images have curl.
- **A race.** Two clients both start a host. The one without the lock exits once the other answers.
  A host that ended is dialed once more, and then its client shows the end of the log.
- **What a client decides** is the folder, one quoted word behind `--`, canonicalized over there.
  Over ssh a relative one starts from the home there, where ssh starts, and a bare host means the
  folder of the client with the home cut off. `maki/host/status` tells the client the full path.
  Never the env, the command line, the socket or the state directory.
- **The log** of the last start moves to `.log.1`, so the end a failed start shows is its own.
- **What travels.** A session starts from its open request alone (decision 24): `-m` and `--yolo` go in
  `StartConfig`. Flags only a local stack reads are refused rather than dropped. A session that is
  live already ignores the `StartConfig` (decision 6). If yolo is off there, the TUI says that
  `--yolo` did nothing. The host does not turn it on, since other clients may be on the session.
- **A dropped link** leaves the run in the host, and its client dials again (decision 26).
- **A host that does not come up** is given up on after five starts in a row, and never within 30
  seconds, as an update or a full machine may keep it from starting for that long.
- **The trust question.** The bridge has no terminal, since its stdio is the wire. So the
  first dial of a `--remote` whose user has one names the folder of the session and `--ask`:
  `maki attach --stdio --ask -- <folder>`. If a start in the folder would ask, by the store
  and the global `init.lua` of that host, the bridge exits with code 78 and starts nothing.
  The client then runs `maki trust ask -- <folder>` by `ssh -t` on the plain terminal. That
  hidden command draws the card of a local start and records the answer. After any answer,
  "not now" too, the client dials once more without `--ask`, and the host does what its store
  says. Ctrl+C at the card, a question that fails or a second code 78 end the client.
  Whoever logs in with a password types it three times, once per folder. The folder is one
  quoted word for the shell of the host, behind `--`. The card drops what was typed before it
  was drawn, as one `y` runs code. For `local` the client asks by itself before it dials.
  While it asks, the other machine has the terminal and nothing filters what it draws. That is what
  a plain `ssh box` or `docker exec -it` gives it too. A port never asks (decision 44).
- **No redial asks.** It has no terminal and never sends `--ask`. A host that has to start
  then goes on without an answer (decision 10), and so does one for `maki acp --attach`.
- **Finding maki.** ssh runs no login shell, so its `PATH` often lacks `~/.local/bin`, where
  `install.sh` puts maki. Each ssh runs `sh -c 'exec env PATH=... maki "$@"' maki ...` with that
  folder and `~/.cargo/bin` behind the `PATH`. Commands for a person to type carry the same `env
  PATH=...`, which sh, fish and tcsh read alike. If the first ssh ends with 126 or 127, or with 2 as
  a maki from before the bridge does, the client prints the one command that installs or updates it.
- **No target** is the last one a session opened on, from the file `last-remote` in the state
  directory of the client, with the full folder.
- **ssh.** The first ssh keeps the terminal, so a password, second factor or key touch
  reaches the user. Its dial gets a handshake deadline of its own, 10 minutes, long
  enough for that and for a host that installs its plugins. `local` gets 2 minutes. ssh runs with
  `-x -o ClearAllForwardings=yes`, so no X11 or port forwarding reaches the host. Whether the
  agent does is for `~/.ssh/config` to say, and with `ForwardAgent yes` the host can log in with
  its keys while a client is there. `-o ConnectTimeout=30` has an unreachable host
  fail a redial in seconds. Its keepalives end a dead link after 60s, but they only see
  the network, and an ssh that goes through a `ControlMaster` of the user sends none. So a
  stalled ssh or a host side that stopped answering leaves the link open and silent. The client
  sends `maki/info` every 10s over ssh, and gives up a link that leaves one unanswered while no
  byte came for as long, which the redial then replaces. Bytes count inside a line too, as the
  answer may wait behind the host's output. The probe itself waits behind a large upload, and
  ssh takes 2 MiB of that before the network carried any. So a write proves nothing, and the
  probe gets 1s more for each 10 kB sent since the last one that was answered. A dead link shows
  within 20s, and after an upload once ssh notices or that time is over. An upload over a slower
  link starts over for ever.
- **Words of the host on the plain terminal.** The stderr of the command, which carries the host's,
  reaches it without escapes, control characters and marks that reorder text, and with the name of
  the host in front of each line. So it cannot drive the terminal or pass for maki or ssh. What it
  names beside a command to copy, like a folder, is cleaned to one line, and one function quotes
  each command, for sh, bash, zsh and fish. The host can still ask for a password, so what was
  typed before the TUI starts is dropped and never becomes a draft. Only the trust question leaves
  the terminal to the other machine.
- **A redial over ssh** never asks, since a screen may be drawn by then. It runs with
  `BatchMode=yes`, in a session of its own and with no askpass, so neither it nor the ssh
  of a `ProxyJump` can prompt or read a key, and what it says goes to the log. The
  user's `StrictHostKeyChecking` stays: ssh refuses a new host key by itself where it
  would have asked, and whoever set `no` or `accept-new` chose that. It uses a
  `ControlMaster` that runs already but never becomes one, since other sessions on it
  would die with the link. It gets 30 seconds, and its whole process group is killed
  when the link is given up or the client exits during the login.
- **The first ssh may be the master** of the user's other sessions there, by a `ControlMaster auto`
  of his. So maki kills it only until the host said something, as it may still ask for a password.
  From then on maki closes its pipes and waits for nothing. The bridge ends, and then ssh, once the
  last other session is over. Its keepalives end it on a dead link.
- **A refused login** ends the redial at once, for good, with ssh's own words, so
  nobody is banned for knocking. It counts only when ssh exits with 255, one of its own
  lines says so before it was logged in or as its last word, and the host sent nothing.
  Whatever cannot be told apart from a lost link is dialed again. So a run whose login
  needs a password, from a person, `SSH_ASKPASS` or `sshpass`, does not outlive a drop by itself.
  The run goes on on the host.
- **Connecting again.** On a link that is gone Enter ends the TUI, and the same process dials with
  the plain terminal as at its start and opens all tabs again (`Exit::Redial`, `Rounds` in
  `src/cmd/remote_tui.rs`). A link never asks for anything itself. The next tab puts into its input
  what the last one had typed or sent, less what the host has by the ids of its queue, its runs and
  its transcript. Nothing is sent. `/cd` is the same with another target: the host of that folder
  has to answer before the session is closed on the one before, so an error changes nothing. A
  host has one folder and a TUI one host, so `/cd` takes a TUI with one tab.
- **Editors.** `maki acp --attach` serves the sessions of its own folder from that folder's host, and
  relays each other folder to a child of its own, as `maki acp` does. It takes the folders the
  editor sends as they are, so it only reaches this machine. A project on another machine runs its
  agent there, as Zed's remote projects do.
- **A host of another wire**, as after an update, is ended by the next client if it has no work, in
  the way `maki trust add` does, and a new one starts. The bridge compares the lock file of the host
  with its own wire, and so does a client on the same machine. So an update costs something only
  while a run goes on. One at work is handed to the client as it is. The client alone knows
  whether the two understand each other, and what the user calls the machine. After an update of
  that machine a client that was not updated either goes on with the old host, until it ends.
- **Only the first dial ends a host.** A redial says `--redial` to the bridge. Two clients of two
  makis would else end each other's host in turn, each time the other dials.
- **The refusal** names both versions, then each way out as he types it, with his host and folder,
  and with the `env PATH=...` that is left out here:
  `ssh -t box maki update` or `maki update` for the older side, `ssh -t box maki --remote
  local:/srv/app` to work at once, since the maki over there speaks the wire of its host, and `ssh
  box maki serve stop /srv/app` for a run that keeps an old host up. At the first dial it stands on
  the plain terminal. On a redial the tab ends with it, and the session is stored. The transport
  words it (`Dialer::ways_out`).
- **`Unsupported`.** A client shows it as "`<feature>` is not
  supported by host v`<version>`" (`ApiError::describe`), keeping the error itself
  structured. ACP errors use it too, so an editor sees the host's version.

## 29. A call says all its row shows

**Decision.** What the TUI drew from agent events and no `SessionEvent` said is on the wire,
so a client can draw a call's row, its task tabs and its subagents from the fold alone:
- `ToolCall::header: Option<SnapshotLine>` is `summary` as the tool styled it.
- `ToolCall::duration_ms: Option<u64>` is how long the call ran until its result, or until
  it moved to the background.
- `ToolCall::moved_at: Option<u64>` and `ToolCall::ended_at: Option<u64>` are when the call
  moved and when a moved call ended, in epoch milliseconds by the host's clock.
- `TextOutput::instructions` is what a text output loaded beside its text.
- `TextOutput::images` is what a moved call's final result returned beside its text
  (decision 31).
- `SessionEvent::Subagent::plugin: Option<String>` is the plugin that opened the subagent.
- `SessionEvent::PartBody { call, part, body: ToolBodyPatch }` is a change to the body of one
  part of a moved call.

All of it is additive: each field is left out when empty.

**Why.** Until now a client had to guess these or go without. A row drawn from the fold
would have lost its colors, its time, the files its call loaded and the tabs of its parts.

**Consequences.**
- **Text and instructions.** `text` leaves out what `instructions` carries. If `text` held
  the files too, each client would have to strip a suffix the host built, and would show
  them twice whenever it got that wrong. A client that knows no `instructions` shows less,
  never something wrong. `ToolOutput::ReadCode` has `instructions` of its own.
- On ACP the standard fields join the two again in the words the model read
  (`ToolOutput::as_text`), so what other clients see does not change.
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
  `Cancelled`, though a killed process mostly exits with an error. One whose work died with
  its plugin host is `Lost`, as the observation its next run commits says with
  `TaskEnd::Lost`. A call that left no result keeps its receipt as its output.
- **One end.** Whatever takes the call's entry out of the plugins' registry tells the host
  and settles the receipt. Only one taker finds the entry, so a cancel, a waiter or a dying
  plugin host never adds a second end. The projection ends only a call that is in the
  background.
- **Order.** The work races its receipt, so its end can come first. The projection holds it
  until the receipt and tells both in order. A receipt an output layer denied never moved
  the call for anyone, and the held end goes with it.
- **With the notice.** The end goes to the host under the lock that settles the receipt, behind the
  result (`SessionMailbox::settle_telling`). So a host that hears of the end finds the result, and
  says in the same event that it wakes the session (decision 35). A keep-alive session, which may
  end once the receipt is settled, sees that only with the end on its way.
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
  (decision 11). A client that keeps no calls still shows what runs. It cannot drift from the calls, since
  the host derives it from the fold right after the upsert that changed it. A maki client
  has the calls and draws from those.
- **A plugin's own sessions**, opened by chat session id, have no call to name, so the list
  leaves them out. `SessionView::is_plugin_session` tells them from the other subagents,
  and is the one place that does: `plugin` is set on a call's subagent too. It asks only of
  a running session, whose call would still be in the fold however many settled ones are
  let go. A reader that needs the answer after the session ended keeps it.
- **In the prefix** `Background` follows the root's calls, unlike the other full-replace
  state, so it never names a call the client was not told of.
- **Memory.** The projection forgets a call once it ended, except the 16 newest with parts
  (decision 29).
- **Sessions plugins open by chat session id** are announced as they open, before any
  prompt. No run's bill holds what they spend, nor does the budget cap. They bill a ledger
  of their own, `SessionSpend::apart`, which the totals of `SessionEnded` and the stored
  usage both add once, as the root's `Usage` totals already have it. So a resume starts
  from what the close said.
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
  whose result is in the same message. `TextOutput::images` holds those of a moved call's
  final result.
- `SubagentEnd::ended_at: Option<u64>` is when the subagent ended, in epoch milliseconds by
  the host's clock.
- `SubagentEnd::error: Option<String>` is why it failed, for whoever sees its transcript. The
  `summary` is the report of its call, which can go on with the partial answer.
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
- **An image output** (`ToolOutput::Image`) carries its image on the call already, moved or
  not. The committed result of one that did not move holds it too, and names the call. So a
  client draws the images on the call when it has any, and the linked ones otherwise, and
  shows each once. After a reload only the linked ones are left.
- **ACP** shows a tool's images as content of its call, live and on replay, and never as a
  user message. Content is replaced whole, so the output goes along with the images. A load
  tells the ends of the moved calls after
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
  the ids they had. So the fold keeps their calls.
- **What stays.** Pruning a `task` call leaves the thread of its subagent in the fold, since
  the TUI keeps those chats. So a long session still gathers child threads.
- **Prefix.** The rule reads the view and the event alone, so a client folded from the prefix
  drops the same calls as one that stayed connected.
- **Readers.** None needs a dropped call. An ask stands only on an open one. Plugin sessions
  are told from a call's subagents while they run, and that keeps the call. `-p` and the SDK keep their own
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
- ACP shows it to no client, and neither `-p` nor the SDK prints it.

## 34. The client lays out what needs a width

**Decision.** `SnapshotLine::layout: Option<LineLayout>` marks the part of a tool body that
cannot be drawn without a width. The client lays it out for its own screen, again after each
resize:
- `Markdown { lines, max_width }`: this line and the ones below it, `lines` in all, are the
  source of one markdown document.
- `Fold { lines, max_lines, open_lines, tail, dropped }`: the `lines` above this one show at
  most `max_lines` of what they draw. This line stands for the note that counts the rest, and
  the `dropped` lines the plugin had no room to keep.
- `Row { tail, flush }`: this line is one row. Its last `tail` spans always show, at the right
  edge with `flush`, and what stands before them is cut to fit.

This extends decision 18. The field is additive (decision 2) and left out when empty.

**Why.** A table, a rule and the bar of a wrapped code line need a width when they are
drawn. A plugin drew them for the terminal of the host's process, which is wrong for a
client with another width, for two clients at once, after a resize, and on a host with no
terminal. A body can hold several documents between plain lines, as a `batch` does, so
`ToolOutput::Markdown`, which speaks for a whole output, is not enough.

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
- **A row** comes longer than a screen, for each client to cut. A flush tail starts with the
  least gap it wants, since a client that knows no rows draws the spans one after the other.
- **Counts, not positions.** A layout counts lines relative to its own, so a plugin can move
  and indent the lines of another body, as `batch` does, and only has to keep the field. The
  spans before the source are that indent, and the client repeats it on every row.
- **Clicks** name a line of the body. Every row of a document names the first line of its
  source, and the note its own line. Plugins count the same lines: `Buf:len()` and
  `Buf:get_lines()` give them as they were set, never the rows somebody drew.
- **Errors and headers** have no layout. A header is one line.
- **Plugin windows** of the TUI's own process show such lines too, laid out for the width of
  the window. Its cursor, `reserved_top` and `reserved_bottom` are lines of the buffer, and
  the TUI finds the rows they drew.
- **Size.** A folded body carries its whole source, since the count needs all of it. Every
  line is a list of styled spans, which makes a source 2 to 3.5 times its size in JSON. So a
  change costs what changed, by `ToolBodyPatch::Splice { head, start, end, lines }`: the lines
  `start..end` of the body make way for `lines`. A `batch` of 24 finished children of 10 KB
  sends 176 bytes for a line of the one that still runs, instead of 424 KB.
- **The range** is 0-based with `end` exclusive, and names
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

## 35. What a client sets on a session the host saves

**Decision.** The host is about to write the session files of every client, the TUI's
included. What only the TUI knew until now gets a command:
- `Command::SetTitle { title }`, told as the `Title` that exists.
- `Command::SetCwd { cwd }`, told as `SessionEvent::Cwd { cwd }`.
- `Command::Plan { act }`, told as `SessionEvent::PlanOffer` and, for the file,
  `SessionEvent::PlanFile { path, shown }`. Until the host offered the plan itself a client said
  both with a `SetPlanFile`, which went with its last sender.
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
- **What is served.** Every host does `SetTitle`, `Plan`, `TaskForget`, `HoldWakes` and
  an open with `Wake`, and the host of a TUI does `SetCwd` too. A TUI opens its sessions on
  another host with `Wake`, without a look at the key, as no released build lacks it. The host in
  its own process starts the woken runs of its tabs the same way. A host that can name `Wake` and
  cannot start those runs must refuse the open as `background_wake`, or it would leave a client
  waiting for runs that never start.
- **What is stored.** A title, a folder and the end of a forgotten task reach the file of any
  session, and so do the draft and the plan file (decision 36). As a session opens, `Draft` and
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
  tabs on one session would answer each other for good. A setting goes out as the user picks it,
  also if the tab shows it already, and the tab shows it until the host answered. A TUI sends
  its draft when its input box changed, at once and then at most every 200 ms, and what was held
  back before it leaves the session. It does not show another client's draft, plan file or
  folder yet, and says nothing about them.
- **Drafts have acks of their own.** One comes with every keystroke, and they would push out the
  acks of prompts. A draft that is resent sets nothing again, or it would replace what another
  client typed since.
- **A resend** after the ack was lost for good, as one that left the cache, sets the same value
  again, also over what another client set since. A second `TaskForget` finds nothing and is
  accepted without an event. So is one for a call the session never had, since what the sender
  wants holds already.
- **Title.** The host makes it one line without control characters, because a title reaches
  terminals as it is. Marks that turn the text around go too, and those nobody sees, unless
  they join an emoji or two letters. The host keeps at most 256 bytes of it. A blank one is
  `invalid_value`. The event says what the host kept. A title the host takes from the first
  prompt is told too, `by` nobody, so a listing, a notification and every client have the one that
  is stored. An older host does not tell it. `New session` stands for no title, so a client that
  sets it leaves the next prompt to name the session. Plugins read the new title, but only the TUI
  fires `SessionTitleChanged`.
- **A path** is looked up before its command reaches the session's driver, since the disk of one
  may never answer. After 2 s it is `invalid_value`. Later commands of the session wait for it,
  while its saves, its close and all other sessions do not. A look that hangs keeps its thread,
  so at most 16 are at it at a time. The driver goes by what was found and never by the client's
  spelling.
- **Folder.** It is absolute, exists on the host and is UTF-8, or it is `invalid_value`. The
  event names it as the host resolved it. `SessionView::cwd` is `None` until the first `Cwd`,
  and until then `SessionInfo::cwd` holds. Plugins, project config and trust belong to the folder the
  process started in (decisions 10 and 27), so a host with a socket never lists `set_cwd`.
  A TUI's own host does, as `/cd` always kept them too. A listing goes by the new folder, and
  the usage log names it for each round from then on.
- **What a client shows of the folder** is `SessionEvent::Location { folder, branch }`, told by every
  host as the session opens, after a `Cwd`, and when git has something else checked out there. Only
  the host can watch the disk and knows its home, which `folder` shows as `~`. It is to show, and
  `cwd` stays the path to use. A checkout is no work of the session, so it leaves its age alone.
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
  it.
- **The mode leads.** `Mode::Plan` names the file too, but the plan outlives a switch to build
  mode. So in plan mode the path in `Config` leads and no `PlanFile` repeats it. The fold sets
  `SessionView::plan_file` from it, as not shown if it is another file than before, and a
  `PlanFile` that names another one changes nothing about the path. So the host leaves plan mode
  first as it lets go of the plan for `PlanAct::Take`. In build mode `PlanFile` alone says it.
- **Which plan paths.** In plan mode the agent may write the plan file without asking, also after
  a later open. So a path a client could pick freely would be a grant to write anywhere. The host
  takes only one inside the folder it keeps plans in, or the one the session was stored with,
  compared as the write would land, with links and `..` followed. Any other is `invalid_value`.
  One check covers `Mode::Plan` in a `Config` and in an open, also those of the
  TUI in the process of the host. The host goes on with its own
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
- **After a reopen.** The transcript says for good that a call moved, and a host tells the calls of
  earlier turns with that. So the session file keeps the mark of a whole call
  (`SessionMeta::forgotten_tasks`), and the next host tells `TaskForgotten` for each as the session
  opens, with the draft and the plan file. A part needs none, since only a call at work has parts.
  The ids stay used for good (decision 32). An older build ignores the marks and writes the file
  without them, and then those tasks are listed again.
- **In the prefix**, `Cwd`, `PlanFile`, `Draft` and a `TaskForgotten` for each mark go with the
  other state, ahead of the calls and the subagents.
- **Draft writers.** It is what the TUI stores: not which part of the text a plugin wrote, but
  what its writers were allowed. Any plugin text can turn a line into a command, so Enter weighs
  the whole draft. `agent` means that each writer could send a prompt. `unknown` means that
  one could not or that nobody knows. The type and its words are those of the session file, so
  a word this build does not know reads as `unknown` too, which allows the least. Names and
  exact grants stay in the client that saw the plugin write, since they may change before the
  draft comes back.
- **The host cannot check** who wrote a draft, and takes the client's word as for any input.
  An older client ignores `writers` and shows the text as the user's. No released build speaks
  this protocol without it.
- **An empty draft has no writers**, whatever the event says, so a view built from the prefix is
  the same as a live one.
- **When a result wakes.** Only an idle session, and the user goes first: not while a prompt is
  queued, an ask waits (but for a login, which only parks the background subagent that needs it,
  as the session is not idle while its own run waits on one), a rewind is
  on its way or a client holds wakes. A compaction a plugin asked for waits for the same, and runs
  before the wake. A result wakes a session once. It leaves the mailbox only as its run reads it,
  and stays owed in the file until the transcript has it (decision 36). So a wake that never runs
  loses no result, the next run reads it, and one whose call a rewind cut on the way goes with that.
  A wake that finds nothing any more ends without asking the model. A run that fails or is stopped
  starts no second one. A result the user stopped, or whose call a rewind cut, wakes nobody. A run
  that is due or on its way has no name yet, so only `CancelTarget::All` stops it, and with no run
  open that also has what is due wait for the next prompt. A TUI sends it on Esc, but not while
  another client has a prompt queued, which would drop too. Once
  the input ended nothing wakes, and the session ends with a compaction that is still queued, held
  or not. A session that closes hands no run over, so after a reload the new host takes what is
  left. If it closes under a woken run that has yet to read its result, as while that waits for an
  MCP server, the host gives the wake back (`SessionMailbox::give_back_wake`), and the new one starts
  the run again. Not so for a run that ended or that a client stopped, as the host ends the wake with
  it (`SessionMailbox::end_wake`).
- **With nobody there.** A result wakes the session also once every client left, as it does in a TUI
  left open in `tmux`. The user pays for work he started. A woken run can start a task whose end
  wakes the next one, and nothing limits how often, since any number would stop somebody who has
  maki watch something over night. The docs and the farewell of `--remote` say so, and that `maki
  serve stop` ends it. An editor never asked for such runs, so in its sessions a result waits for
  a prompt.
- **A wake is told ahead.** Between the end of a task and the start of its run a client would see no
  task and no run, take the session for idle and notify its user. So `Background` has `wakes: bool`,
  left out when `false`: a result waits and will start a run by itself. The event that takes the
  task off the list says so. One ahead of a `RunEnded` says it for a run that left a result unread,
  and one ahead of any other woken run for a result of no task on the list, also while a hold or an
  ask puts that run off. The next `RunStarted`
  of the root clears it in the fold. It says the same of a compaction a plugin asked for, and the
  first catch-up of a session says it for what waited from before, as after a reload. The host says
  `false` when the result is gone, as after a
  rewind that cut its call, or when a run read what was said to wait. It is derived from the
  mailbox (`Driver::has_wake`), which no client sees, so it is no second word on what the calls say
  (decision 30). A client that holds wakes itself may well read as idle meanwhile.
- **An ask nobody attends** holds wakes for as long as it waits. With `unattended_asks` at its
  default `wait` (decision 7) one background task that asks for a permission over night also
  holds back the results of all others until somebody answers. No result is lost by it, and
  `deny_after` limits it.
- **Holding wakes.** A TUI starts no woken run while a form or question of its own is open, or
  while the user has text to recover after an error. A compaction a plugin asked for waits for
  the same moments, so a hold covers it too. Only the client knows of those. A tab
  looks on each pass whether one of them began or ended since it last said so, so no way out of a
  form leaves a hold behind. A tab in the process of its host starts with a hold, which it lifts
  behind the prompts of its restored queue, or a result would run ahead of them. As the process
  ends or reloads it holds wakes again, since the end would only cut their runs. The host
  keeps the hold beside the fold, as nothing a client draws changes with it. A hold is not
  counted, and wakes wait while any subscription has one. It ends with its subscription, after
  the rebind grace if only the stream dropped, so a client that is gone never holds a session for
  good. A client that gets a new subscription says it again, as once it was away longer than the
  grace. So a hold keeps no ack (decision 15). The host knows its own asks,
  the queue and the open run, so nobody holds for those. A prompt runs all the same and takes the
  results along. A `KeepAlive` wait runs on under a hold.
- **On ACP** `still_running` is invalid params, as `not_running` is.

## 36. A host saves a session as it goes

**Decision.** A host has one `Recorder` per session it owns. It takes in every agent event
before the fold does, and after each step of the driver it hands the writer a snapshot when
something changed. The first one goes out as soon as the disk had its rest and the next ones
250 ms apart, on every host. A prompt that lands, the first answer, the end of a run, the start of a compaction,
a rewind and the close of a session wait for neither.

After each flush the writer lets the disk rest for 10 times as long as its writes took, at
most 30 s, so a slow disk is not kept busy. All sessions of the host share that rest.

The recorder adds no record and no format version to the file, and one field, the marks of deleted
tasks (decision 35). Files of older builds load, and those builds open ours.

**Why.** A hosted session was saved when a run ended, so a crash lost the whole run. Nothing
saved the tool outputs, the subagents or the cost by model, so a `-p` session looked empty in
a tab.

**Consequences.**
- **A crash loses** what came after the last write that reached the disk: about the last
  quarter of a second, or the rest of a slow disk if that is longer. An agent that panics loses nothing,
  since its session is stored before the panic goes on.
- **A prompt is lost** if the host crashes after its run began and before it is on disk. So it goes
  out as it lands, one write more for each prompt, and the write and the request to the model start
  together. Nobody waits for the disk, so a gap is left. That is some milliseconds, on a slow disk
  as long as it takes, and the session then has nothing of what the model did in it. In a `-p` or SDK session without an answer the first write starts with the first
  answer, so there the first calls run beside it. To close the gap the agent would have to wait for the disk
  before a tool runs, and give up on one that hangs.
- **Each write is an fsync**, and every 512 of them rewrite the whole file. That is why a host
  writes four times a second at most and not every frame. A write appends what is new and the meta,
  and looks at the id of each call. So its cost grows with the number of calls and not with their
  text, and an answer that only streams costs none. The rest of the disk caps the time of all writes
  at one part in eleven.
- **The transcript is copied**, by the agent and not by the recorder. `History::change` copies
  the list on a push while a reader holds the published one, and the recorder does. Messages
  behind an `Arc` each would end that.
- **The draft and the queue** of every session are stored. A prompt that waits is written at once,
  as its client may be gone when the host crashes. Its queue is what the fold queues (decision 16)
  and the transcript lacks, so each write holds a prompt once. While a rewind is on its way the
  file takes in no message, and once the session is told to end or the agent is
  gone, the end of a run says nothing of what the user wants. So a prompt the fold lets go of then
  stays queued in the file until its message is there or the cut came. The file keeps no images of
  what waits, so one of images alone is not stored.
- **What waited does not run by itself** in the next process. The host that opens the session tells
  it as the draft, behind what the draft was. Only `--exit-on-done` sends it, as nobody is there to
  press Enter. A host leaves the draft and the queue apart in the file until a client that saw both
  in its input says a draft (`Held`), so no restart mixes them, and `maki -p -c` changes neither. A
  prompt that reads like a command, a `!` line or `exit` makes the draft one of the `agent`
  (decision 35), as a plugin or another client may have sent it.
- **When a session gets its file** (`Recording::is_lasting`): with its first message if somebody comes
  back for it, on the host of a folder and in a TUI. In a script with the first answer of a model,
  or one that failed would leave a session in the list.
- **Its rules and yolo** (`Recording::restores_rights`) are stored only where they were loaded, on the
  own host of a TUI. Anywhere else they stay as they were, since a host that never loaded them would
  wipe them.
- **What a client set** is stored without a run: a title, a folder, a plan file and each setting. What
  only the opener of a stored session named waits for the first prompt, or for the first thing a
  client sets, so a look and a `-p` that fails change nothing.
- **A restored command** is expanded again, since the file has only what was typed. If the server
  of an MCP prompt is not up yet, or the file of a custom command is gone, the text goes into the
  input box of the tab and nothing is sent.
- **A session somebody only looks at** keeps its file byte by byte. What the open changed, like
  a repaired message, a price, or in a tab a model that is gone, stays in memory and goes out
  with the first real change. `maki -c` still goes on with it, since a TUI that opens it moves the
  folder's entry in the index. That holds only if the file has the session, so whoever opens a
  `Recorder` says whether it does. One whose last write failed or is still on its way as the next
  host opens it is written then.
- **A stored subagent names its plugin** only once it left the turn: the call it runs under
  moved, or a plugin runs it beside the chat. A restore goes by that. Older hosts stored the
  plugin for every one.
- **Cost by model** adds up to the session's bill in every write, since both come from the same
  events. A turn that is cut as the session closes has no event, so the close bills it to the
  session's model. What an older build billed and put in no row goes to the model the file
  names, at today's list price, once, as the session opens. Clients are told the same.
- **One writer.** The recorder holds the session's claim. The driver finishes it as the session
  ends, and the claim is free once the last write landed. `LocalHost::shutdown` then seals each
  (`Recorder::let_go`), which gives it the input box of the session. A sealed one never writes,
  however late it is asked.
- **A driver that hangs** loses no turns, unless it hangs through a compaction or a rewind:
  `let_go` reads the transcript the agent publishes. It leaves one that lost
  turns alone, since only a driver knows what went with them, and then the turns after the cut are
  missing too. A permission ask waits for no disk, as the host does not read the file it is
  about. Only editors show the change, so `maki acp` reads the file itself. It runs on the machine
  and in the folder of its host, with `--attach` too.
- **A disk that hangs or is full through a `/reload`** keeps the writer busy, and nobody can call
  off a write that began. So a TUI process has one writer, which all its generations share, and a
  session goes on from what that still owes (`StorageWriter::unsaved`). Any other session is let
  go of and opened again from its file. Another process can take it in between, and then the tab
  says so and has a new session with what was in its input. A tab without a message has no file,
  so the process hands on its id, folder, settings and draft (`TabLeft`). A new writer for each
  generation could write something older over what the next one wrote. Any other process has one
  host, which ends its writer as the process goes (`LocalHost::end`) and names on stderr what no disk
  took. Until then it tries again, and a closed session opens there from what is owed. An owed write
  holds the claim, so no other process opens the session before it landed. Where the filesystem has
  no locks, nothing protects that one.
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
  sessions do not wait for it. Every client reads once that it failed and once that it works again,
  as a `Notice` of the session. What fails after the end of the session goes to stderr. A log due for a rewrite that does not fit
  goes on with appends.
- **A process whose hosts follow each other** has one writer for all of them (`HostParams::writer`). A
  session no disk took yet opens from that writer on the next host, and not from its file, which is
  older or not there. `LocalHost::shutdown` gives back the mailboxes, since a result no run read is
  only in there. A session that hangs at its limit is written as it is and sealed, so the next
  host can open it. From then on the mailbox is the next session's. The one that hung may go on,
  but it takes nothing out of it, closes it no more and gives no wake back.
- **Work that plugins start beside a chat** has the mode and the level of the session from before it
  starts (`ChatSettings`), and its rules and yolo too. Only the session's config changes them. A
  prompt that waited since before a switch to plan mode runs in its own mode, and that work still
  writes nothing.
- **A session that ends** waits at most 30 s for its last write, and is named on stderr if that
  is still owed. Only that end waits. `maki serve stop` and `maki acp` give a process 10 s more than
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
`/usage`, `/permissions`, `!` and the plan form:
- `Command::Shell { command, hide_from_model }`, told as
  `SessionEvent::Shell { id: ShellId, update: ShellUpdate }` with `Started { command,
  hide_from_model, after }`, `Output { delta }` and `Ended { status, message }`.
  `CancelTarget::Shell { id }` stops it.
- `Command::ReadQuota`, told as `SessionEvent::Quota { providers }`.
- `Command::ReadModels`, told as `SessionEvent::Models { models, providers, is_loading }`. Each
  provider is `live`, `no_key` or `offline` with the reason.
- `provider_name` on `ProviderQuota`, `ModelInfo` and `ModelProvider`, what the host calls the
  provider. It is there only if that is not the slug, and a client shows the slug without it.
- `Command::ReadPermissionRules` and `Command::RemovePermissionRule { rule }`, told as
  `SessionEvent::PermissionRules { rules, project_read_only, error }`.
- `error` on `SessionEvent::Mcp`, `transport` on `McpServer`, `prompts` on
  `McpStatus::Connected`, and `McpStatus::NeedsAuth`.

This extends decisions 11, 16, 22, 25 and 35. All of it is additive (decision 2).

**Why.** The TUI reads each of these from its own process or its own disk, which for a remote
session is the wrong machine.

**Consequences.**
- **What is served.** Every host does `ReadPermissionRules`, `RemovePermissionRule`, `Shell`, its
  cancel and `ReadQuota`, that of a TUI too. The `/mcp`, the `/usage` and the `!` of every tab go this way.
  The keys are the wire `type`s and
  `cancel_shell`. `shell` was never served before its field came, so `hide_from_model` needs no
  key of its own.
- **Who gets the quota and the rules.** Nobody until a client asks. Then every client of the
  session that reads maki's events, also one that attaches later. Both say more than the session
  does: what the account spent everywhere, and which commands and paths the user allowed. But
  only the user reaches the host (decisions 27 and 28), and each client may send the same command
  or run `!`, so hiding an answer from one would protect nothing. A plain ACP client gets neither,
  nor the output of `!`, since an editor may log or share what a thread shows.
- **Who may remove a rule or run `!`.** Any client, as with every command. A rule goes only if all
  its fields match one the host has, never by its place in the list, so a client with an old list
  removes nothing else. One that is gone is `invalid_value`, and so is one in the file of an
  untrusted project.
- **What keeps others from running `!`.** It takes a subscription, and with it the user's own
  socket, ssh login or pipe (decisions 27 and 28). The host reads no `!` out of the text of a
  prompt, a draft or a command, so neither the model nor a plugin can have it run a line that way.
  No permission rule is asked, since the user typed the line. In a folder the user does not trust
  it runs, as maki reads nothing of the project for it. Keys of providers are not in its
  environment.
- **Where `!` runs.** In the folder of the session as the command arrives, so in the new one after a
  `SetCwd`, and never in the one of the process.
- **How `!` ends.** `CancelTarget::Shell` and the end of the session kill its process group. The
  ack of the cancel comes first and `Ended` once the processes are gone, or after five seconds, and
  names who cancelled. Neither a detach nor `CancelTarget::Run` or `All` stops it, so a client whose
  Esc should has to name it. It ends by itself after 300 s. What a command left running in the
  background with its output closed lives on, as after a `bash` call.
- **`!` is work.** While one runs `SessionView::state` is never `Idle`, so a host
  waits for it (decision 27). After `EndInput` the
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
  not both, and a resend after a host restart finds it and runs nothing again. Maki's own client
  sends none again (decision 15).
- **Hidden from the model only.** `hide_from_model` is `!!`. Every client still sees the command,
  which the name `private` would have denied.
- **What the fold keeps of it.** The command, its whole output and its end, in the order they
  started. `after` names the last message committed as it started, so a client that joins later
  draws it where it ran. A `HistoryReset` drops the ended ones whose place it cut, and one that
  ran ahead of the first message goes once that message does. A command that still runs stays
  until the next reset. The host ends all of them before `SessionEnded`.
- **The end repeats no output.** `message` says what the output does not, like an exit code, a
  time limit or a command that never started.
- **Quota** is the last answer and replaces the one before. `Loading` says which providers were
  asked. It is not the session's state and gets old, so a client asks each time it shows it. The
  host asks the provider of the current model and those of the session's bill at once, and says the
  list again as each answers. The ack comes before any did. A read while another one runs asks no
  provider that still owes an answer, and every other one again. One that says nothing for 30 s is
  `failed`, or every later read would wait for a dead one.
- **Rules** are `None` in the view until somebody asked, which an empty list is not. The host reads
  no permissions file for a session nobody asks about, unless a rule is removed. Once somebody
  did, it says the list again when it changes, by an answer or a removal.
- **The list is what counts.** A session reads its files as it opens, and goes by that until it
  opens again. From then on its saved rules change in two ways: a rule its user saves with an
  "always" answer comes in, and one a client removes goes. What an editor, another process or
  another session writes to a file does not count and is not listed, or an allow that nobody gave in
  maki would count without a word. So to ask for the list changes no rule. The host only looks
  whether it can still read the files, and says so in `error` if not. Such a file counts as it did
  before, or a typo would take its denies away. A link to nowhere is such a file, a missing one is
  empty.
- **A part of a file that does not count**, as a misspelled key or a value of the wrong type, is
  named in `error` too. The rest of the file counts, but a section with a wrong value only denies,
  since that value may have been to forbid what the section allows. The first user of a session also
  gets a `Notice` of a file that was skipped, in full or in part, as the session opened.
- **Defaults** are listed beside the rules, as the tool `default` or `bash default`, which no rule
  can have. The host refuses to remove one with `InvalidValue`. A default of `prompt` is not listed,
  as `RuleEffect` has no word for it. The one of an MCP server is a rule, `github.*`, as before.
- **A saved rule that is removed** is gone from every session of the process at once, and nothing
  else changes for any of them. It can be removed also if somebody took it out of the file already.
  A session that opens while a rule goes reads its files once more. The tabs of a TUI share what
  they read, so a new tab never does. What a process goes by changes under the lock of the file, so
  an answer and a removal of one rule at the same time end up the same in both.
- **Copies.** An "always" answer is a rule of its session until the file has it, and then of the
  file alone. If the file cannot take all its rules it takes none, and they stay in the session. A
  copy that stayed behind came back with a stored session after the user had removed the rule. Those
  that older builds stored go with the saved rule in the sessions that are open: for a rule of the
  user in every one, for one of the project in those that trust the same project. The host cannot
  tell a copy from an equal rule the session has on its own, so that one goes too.
- **An untrusted project's file** is read once, as the session opens, for the denies it may set. The
  list shows those, the client is told `project_read_only`, and the host never looks at the file
  again. The same holds for a file that came
  into a trusted project after the user answered for it, until a new start asks about it.
- **Several processes** may change one file. Each takes `permissions.lock` in the state directory
  before it reads the file and keeps it until the new one is in place. It waits two seconds for
  the lock and then changes nothing and says so, as the holder may hang on a dead disk. An editor
  and an older maki do not know the lock.
- **An "always" answer that cannot be saved**, as its file is broken or busy, holds for the session.
  A `Notice` says why, and the file stays as it is.
- **A rewind** changes neither the quota nor the rules.
- **What a session keeps when its host ends:** its history and title, its mode with the plan file, and
  its model once it answered or a client picked it. The next host reads the config anew, and if that
  has the model no more, the session goes on with the model of the config, and `Config` says so. Its
  runs and the output of its `!` are gone (decision 35), and its draft and what waited are there
  (decision 36). A TUI that stayed goes on with what the file has of the settings (decision 15), so
  without the yolo of the session and its rules. A host that crashed told nobody the path of a plan file it made itself, so the session
  plans in a new one.
- **The host offers the plan.** `SessionEvent::PlanOffer { offer }` is `closed`, `reading` or
  `open { text }`, and `Command::Plan { act }` answers it: `offer`, `dismiss`, `take` or `edit`. No
  client reads the file, not even the TUI in the process of the host.
- **When the host reads the plan.** As a root run ends in plan mode and nothing is queued, dispatched
  or about to wake. A run that failed or was stopped offers nothing, as the plan may be half edited.
  One that a result started and that failed offers what was due before, if it left the text as it was.
  The read has two seconds and holds nothing up. One session never has two reads at a disk at once, so
  a disk that hangs costs it one thread. A file that is gone, over 256 kB, no UTF-8 or no plain file
  is not offered.
- **`reading` comes ahead of the `RunEnded`,** and what came of it always follows. Else a client would
  tell its user that the session is done, and ask him about the plan a moment later.
- **Each text is offered once.** A text the user was asked about already opens nothing by itself, but
  an offer that nobody answered stands through a run that leaves the plan. `PlanAct::Offer` reads the
  file and offers it whatever was said before. A rewind takes the offer back and leaves the file.
- **The first answer counts.** `take` is one step of the host: it checks that the offer is open and the
  file still there, tells the text if the user edited it, goes to build mode and lets go of the file.
  The next one is `already_resolved`. The prompt is the client's, since it can go to a new session.
- **The text is not stored.** A host that opens the session again knows the file and that the user was
  shown it (`shown`), and offers it when a client asks.
- **`PlanReady` of plugins** fires on the host with each new text it offers, also in the same file.
- **The rows plugins add** (`ui.plan_form*`) are still asked for by the tab, from the plugins of its own
  process.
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
  for models anyway: `maki acp`, a host with a socket and the TUI. `-p` and the SDK tell none, so
  they ask no provider for more than today. An ACP client is offered what the session's host told.
  The ack of `McpToggle` does not wait for the server, and the `Mcp` that follows names no sender.
  A session on its way out says nothing of the servers it shuts down.
- **A look for models is one for all sessions of a host.** `ReadModels` starts it over, since a
  login can be new. What a provider said stands until it answers again, so no list shrinks under
  a user who picks from it. The ack comes ahead of all that, also from a host that looks for none.
- **Sessions share MCP servers** when their configs name the same ones, so a toggle counts for all
  of them, as for the tabs of a TUI. The last session to end shuts them down. One that joins has the
  servers that are down started again.
- **Signing in as the servers start** (`SharedMcp::signing_in`) is for the own host of a TUI, whose
  user sits at the browser. Any other host says `NeedsAuth` and opens nothing.

## 39. A stored session tells what its earlier turns did

**Decision.** As a host opens a stored session it says what the turns before did, with the events
of a live one: a `ToolCall` with its output for each call of the transcript, and for each subagent
its `Subagent`, its chat as a `HistoryReset`, its calls and a `Usage` with what it cost. They come
behind the transcript and ahead of the first client, the newest first, up to
`HostSettings::earlier_bytes` on the wire (2 MiB). The own host of a TUI has no limit, as its
clients are all in its process. They share the outputs.

This extends decisions 11, 21 and 31. Nothing on the wire is new.

**Why.** The transcript has the text the model read of a call and nothing else. So a client that
opened a session in a new process saw no diff, no name of a call, no end of one that had moved, and
no subagent at all. The TUI reads those from the file, which no remote client can.

**Consequences.**
- **They are settled.** Each call is over and each subagent has an `ended`, so a reset drops them as
  any other (decision 31), and nobody can cancel them or write to them. A call that moved has its
  `moved_at` and `ended_at`. The one that answered it says how it ended, and its text is the output.
  One the session still owed an answer was lost with its process, which is `Lost`. One that nobody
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
- **Rows.** The plugins draw a row again once a client asks for it with `Command::DrawCall`, as it
  comes on its screen, so the age of a call does not matter and a call nobody looks at costs
  nothing. It comes as a `ToolBody`, so one that attaches later has it in its prefix. A plugin that
  hangs leaves the plain output. A diff has none, since clients draw it. A click on a finished call
  is the same command with a line. The host keeps the clicks of a call and plays them again on what
  the plugin draws next, so an unfolded row is unfolded for every client. It is no `UiInput`: that is
  about windows, which only `maki host` has and only a client with a `Screen` gets.
- **A tab of the same process** opens by the same events. No wire carries them, so there is no
  budget.
- **What the file does not have** is left out: how long a call ran, who allowed it, the parts of a
  moved call and the note its plugin gave its result. A subagent that failed says why, and of any other the
  file knows only that it ended. One whose process went first is `Cancelled` and has no `ended_at`.
- **Names.** No open waits for a plugin. The host asks for the headers of the newest 200 calls that
  moved, as `/tasks` lists those before anybody saw a row of them. Any other call goes by its tool
  until a client asks for its row, and the client has its input.
- **Images.** A call whose image its message names has none itself, or each client would get it twice.
- **Ids.** A subagent gets a new `child` in each process, since the file keeps none. Its
  `parent_tool_call` is the same.
- **Spend.** The root's `Usage` at open has the totals of the session, with the list price of what a
  subscription paid, and that of a subagent has its cost. The file has no tokens of one. `Spend` has
  the rows of the file, by model, for `/usage`.
- **Who does not.** `-p` and the SDK print what happens from there on, and a TUI draws its tab from
  the file. Both tell none of it.

## 40. `--remote` is the TUI's alone

**Decision.** `-p` and the SDK refuse `--remote` before they dial, and name what works: `ssh <host>
maki -p`, with the input on stdin.

This replaces what decision 28 says of headless runs: that `--remote` runs `-p` and the SDK, the
second half of "A dropped link" (3 sends, an error result with a hint to resume), "Stopping" and
"Asks". The client in the example of decision 5 is an editor now. The TUI and `maki acp --attach`
reach a host as before.

**Why.** Such a script joined the session a person had open, denied his asks and ended it. ssh runs
the same script on the host without any of that, and nothing needed more.

**Consequences.**
- `-p` and the SDK always run on a host of their own process. So their link never drops, trust is
  settled before the session starts, and they own every session they open.
- A run no longer goes on when the link of its script drops. Whoever needs that runs `maki -p` in
  `tmux` or under a service manager on the host.
- What stays refused with `--remote` and `maki acp --attach` is one list, for one reason: the flag
  does not reach a session that runs in a host. `--exit-on-done` is on it for the editor too, which
  dropped it before. `--session-id` and `--fork-session` are on it for the editor alone, which picks
  its sessions itself. The host does what they say for a TUI.

## 41. ACP v2 is parked

**Decision.** Dec 29. maki serves other makers' clients ACP v1 alone. ACP v2, its version
negotiation and its `_sh.maki/*` extensions are deleted, and so is what only they used: the
login over the wire (`SessionApi::login`, `HostInfo::logins`, `--login-site`),
`Command::Reload`, `Command::QueueMove` and `SessionEvent::Plan`. The git tag `keep/acp-v2`
is the last tree that has them. This replaces the v2 half of decision 1, the login of
decisions 9, 26 and 27 and the reload of decision 38.

**Why.** v2 is a preview that no editor turns on, and it cost a second codec, pump and
server for every change of the protocol. maki processes speak the native wire.

**Consequences.**
- Once an editor ships v2, port it back from the tag in one go, against the schema of then.
- A client that asks for v2 or later at `initialize` is answered with v1, and decides whether
  it speaks that.
- `/login` in the TUI of a remote session is decision 46. `/reload` has the host end
  (`SessionApi::end_if_idle`, by the `EndIfIdle` of `maki/host/status`), and the TUI starts the next
  one of the folder by its redial. A host with work of anybody stays, and no client can force it.
- The todo list is in the last `todo_write` call (`ToolOutput::TodoList`).

## 42. Plugin UI stays in the process of its plugins

Replaced by decision 45.

## 43. Code has the names of its scopes

**Decision.** Dec 31. A host sends highlighted code as `SpanStyle::Named` with the name
`syntax:<scopes>`: the TextMate scopes the code sits in, outermost first and parted by spaces.
A look can follow after a colon: `dim`, or the name of a style whose background lies behind the
code, like `diff_old`. The client runs its own theme over the scopes. This extends decision 37,
since a style name is an open string, so the wire has no new type or field.

**Why.** A host does not know the themes of its clients. It used the 16 colors of the terminal,
so code looked different from a local tab. One short name for each kind of code is not enough:
a theme picks a color by all scopes around a word, and themes differ in which of them they
color.

**Consequences.**
- **Exactly the local colors**, as the same selectors run over what they can match. Scopes of
  structure that no theme colors (`source`, `text`, most of `meta`) are left out. The table of
  Helix keys in `maki-ui/src/theme.rs` says which of `meta` stay. A theme of the user that names
  another one by its TextMate scope gets no color from it on a remote tab.
  A dim line of `grep` can be off by 1 of 255, since its plugin rounds and the client does not.
- **A new theme** colors what is on screen again, without asking the host.
- **A client that does not know the names** shows the text without colors.
- **Local tabs** still give plugins real colors, since plugins read and blend them.
- **A plugin on a host** that puts a color of its own beside the name gets a palette color for
  the code, as before.
- Nothing of it is in session files, which hold no styled lines.

## 44. A port beside ssh

**Decision.** Dec 31. `maki serve --listen ADDR` accepts clients on a port, and `--remote
maki://<host>[:<port>][/<folder>]` is the client. ssh stays the default. Each connection that shows
the secret gets a `maki attach --stdio` of its own, so hosts, their sockets and the native wire do
not know of it. This extends decision 28: the socket is still the only way into a host, and the
listener is a client of it, as ssh is.

**Why.** Some machines have no ssh. TLS with a key that the secret pins needs no certificates to set
up, and running the bridge again needs no second transport.

**Consequences.**
- **TLS 1.3 and the token**, always, on loopback too. No flag turns either off. There is no default
  address, since who can knock is the choice of the user.
- **The secret** is the token and the fingerprint of the certificate. It never stands in a command, a
  link, a log or the last target, and a target with `#` or `@` is refused. Without a terminal the
  listener names `maki serve secret` instead of printing it. Both ends keep it in a file of mode
  0600, the client one for each host and port and only after it worked.
- **First bytes.** ALPN `maki/1`. The client checks the certificate and the signature of the
  handshake, then sends one JSON line with the token, the folder and whether it is a redial. The
  listener answers with one line: `ok` with what the bridge warned of, `refused`, or `failed` with
  its last words. After `ok` comes the native wire. Another form of any of it is another ALPN name.
- **The token goes to no other key.** The client never tries another pin by itself. If a kept secret
  is refused at a start, it says whether the key or the token is wrong and asks for a new one.
- **Whoever has it is the user.** Permission prompts and trust guard against the model and a
  project, not against him. A team gives each person an account.
- **Revoking.** `maki serve secret --new` makes another key and token, and drops who is connected
  within 2 seconds. A redial then ends for good with words that say so. Hosts and what was started
  in them go on, and the command says so. It also names the file it wrote, as the listener does at
  its start, since another `XDG_STATE_HOME` or user has another file. Who copied the old key can
  still pose as the box to a client that keeps the old secret.
- **Strangers.** 16 may knock at once, for 10 seconds each. One more pushes out the oldest, so to
  keep others out takes more speed than a handshake. The log gets a count of who was kept out every
  2 seconds, and each one only at `debug`, or a stranger could push the rest out of it.
- **A lost link** is dialed again with the same secret, so unlike ssh with a password it gets back
  in by itself. Probes, limits and `--redial` are those of decision 28. Five failed starts of a host
  in a row end it. On both ends keepalives notice a peer that is gone within a minute, and on Linux
  so does `TCP_USER_TIMEOUT` while data is under way.
- **The listener** runs in the foreground and starts nothing before the token was right. It runs the
  maki on the disk and knows no wire, so it outlives updates.
- **No trust question**, no ssh agent and no forwarded port. The chat names the files that stay out,
  as in an editor (decision 10).
- **The folder** starts from the home there, as over ssh. In the link a folder begins with a slash,
  so `/~/src/app` is the one in the home.

## 45. Plugin UI runs on the host and is drawn by the client

**Decision.** Dec 31. A plugin runs in the process of the session, and what it shows goes to the
clients as `SessionEvent::Ui`. What a user does there comes back as `Command::Ui`. The tabs of the
TUI's own process go the same way. This replaces decisions 23 and 42.

**Why.** Windows that each client builds again for itself are two versions of one thing, and a
plugin of a third party had none. A plugin does not split into a half that draws and one that knows
the data, since its loop does both. So it stays whole, and only what it shows crosses.

**Consequences.**
- **Open windows are state of the session** (`SessionView::ui`), like its asks. A client that
  comes back or comes late finds them, by the log that is there. A window without an owner, like
  the todo panel, is shared by all clients of the session.
- **Lists are instant.** `UiEvent::Pick` gives the client all rows. It draws, filters and moves by
  itself, with the picker it has for its own lists, and sends only what was picked (`UiInput::Pick`).
- **Keys of other windows** go over the link in batches, one under way for each window. What is
  typed behind a command is held until its window is there, so nothing ends up in the wrong place.
- **The host answers** what a plugin asks about sessions, models, tasks and plans. A client is
  asked only for what it alone can do (`UiAsk`), and it is the one whose input led there.
- **Commands of plugins** are in `Commands` with `plugin: true` and run by `UiInput::Run`.
  `max_args` says how many words one takes, and a line with more is a prompt for the model.
- **A host whose plugins have no UI** (ACP, the SDK, `-p`) refuses `Command::Ui` as unsupported. A
  window reads as closed at once there, so a plugin that opens one goes on.
- **The popup of `@` is the client's**, for a host in its process and for any other, since it edits
  the input box. It asks the host what goes in (`maki/files` with a `mention`). The host ranks its
  folder for what was typed and sends the 100 best, as the whole list would be megabytes for a large
  repository. It also asks the completion sources of its plugins and sends their rows (`offers`), or
  says that nothing completes there. The client narrows the last answer itself until the next one is
  there, by the same ranking, so typing does not wait for the link or for a plugin.
- **Tools of plugins** work on any session. A call, its output, its live body (decision 34) and
  the asks it raises (decision 7) are session events.

## 46. One terminal over the wire

**Decision.** Jan 1. `/terminal` shows a login shell of the host's user in the folder of the
session, and `/login` on a host elsewhere shows `maki auth login` there. The TUI steps aside for it
as for `$EDITOR`. It goes by the link that is there (`SessionApi::terminal`), on every way in.

**Why.** It is one answer for all that is rare, like tiers, packages and logins. `ssh -t` would ask
for the password again, and a port has no ssh.

**Consequences.**
- **A client picks a program and never names one** (`TerminalProgram`), so no later bug makes it a
  free command. It gives no right that `!` does not give: the same user, folder and env.
- **Only the user opens one.** The bytes reach his terminal raw, as with ssh. The UI needs a
  `ByUser` for it, which only a command that he typed or picked has. ACP, the SDK and `-p` have no
  terminals to give (`HostParams::terminals`).
- **A command in a draft of a host elsewhere is nobody's.** The host or another client may have
  written it, so the user types again what only he may run, `/trust` and `/yolo` too.
- **It is no event.** Nothing of it is in the log or the view, nobody else sees it, and nothing is
  told again. After a lost link it is over. Maki gives none of it to the model, but a command that
  the model runs is of the same user and can open the pty.
- **Its life is that of one request** (`maki/terminal`), answered with the exit code. A cancel, a
  lost link, the same client on another link, the end of the subscription, of the session or of the
  host hangs it up. The shell and its job in front are killed a second later. A client has one at a
  time.
- **Each piece is a request too**, answered once it was taken, with 8 ahead at most. So a side that
  does not read stops the other one, and no event waits behind more than 32 KiB of output. One that
  sends more is hung up on.
- **No key for it reaches the chat.** Unless the user left by himself with code 0, the client says
  why it ended and drops all until an Enter that stands alone. Behind a code 0 the keys of the
  first second answer no prompt and send nothing.
- **The client has the way out**, `~.` behind an Enter by the rules of ssh. So no host that hangs
  keeps him.
- **A host without a login starts** and says so in each session. After `/login` every session
  connects to its model again, or to the one that was found only then. One that was switched
  meanwhile keeps the switch, and one that hangs keeps the user for five seconds at most.
