//! What plugins show at the clients of a session, and what the users do there.
//!
//! [`route`] hands each window, list and flash to the session it is for, whose driver has
//! them. The end of a command or a key takes the same way, so its ack comes behind what the
//! handler did. What the clients were told is in the log's view and is kept nowhere else.
//!
//! [`route`]: super::asked::route

use std::collections::HashSet;
use std::future::poll_fn;
use std::mem;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use maki_agent::channel::try_recv;
use maki_agent::command::COMMAND_PREFIX;
use maki_agent::float::FloatConfig;
use maki_agent::pick::{PickDid, Then};
use maki_agent::{BufWatch, SnapshotLine, UiWaker};
use maki_lua::agent_autocmd::HostEvent;
use maki_lua::{
    CommandCaller, HintReader, InputMode, Key, KeybindTicket, KeymapEntry, KeymapReader,
    LuaCommandInfo, LuaCommandReader, PASTE, PluginHost, UiAction, WinCommand, WinEvent,
    changed_lines,
};
use maki_protocol::{
    ApiError, CommandAck, CommandInfo, CommandKey, OpenPick, OpenWindow, PendingCall, RejectCode,
    SessionEvent, SubscriptionId, ToolBodyPatch, UiAnswer, UiAsk, UiBinding, UiCallId, UiEvent,
    UiInput, UiKey, UiLists, WinId,
};
use maki_storage::id::MakiId;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::{oneshot, watch};
use tokio::time::{Instant, sleep_until};

use super::acks::Acks;
use super::log::EventLog;
use super::{mint, rejected};
use crate::lua::LuaHost;
use crate::projection::saturate;
use crate::services::commands::split;

/// From what was told last until the next, so a plugin that never stops writing is no flood.
const PACE: Duration = Duration::from_millis(50);
/// From the first change until all of them are told, as they are by then. A plugin sets the
/// lines, the config and the cursor one after the other, and this is enough to tell them
/// together.
const SETTLE: Duration = Duration::from_millis(3);
const NO_SUCH_COMMAND: &str = "no plugin has this command";

/// The plugins of a host whose clients draw their windows, see [`HostParams::ui`].
///
/// [`HostParams::ui`]: super::HostParams::ui
pub struct PluginUi {
    pub(super) shown: UnboundedReceiver<UiAction>,
    pub(super) direct: Option<UnboundedSender<UiAction>>,
    pub(super) readers: Readers,
}

impl PluginUi {
    /// `direct` hears what is about the input box and the terminal of this process, `None`
    /// if it has no UI of its own. `None` when somebody else took what plugins show.
    pub fn of(plugins: &mut PluginHost, direct: Option<UnboundedSender<UiAction>>) -> Option<Self> {
        Some(Self {
            shown: plugins.take_ui_action_rx()?,
            direct,
            readers: Readers {
                commands: plugins.command_reader(),
                keys: plugins.keymap_reader(),
                hints: plugins.hint_reader(),
            },
        })
    }
}

/// What plugins publish for whoever has the keyboard and the status bar.
#[derive(Clone)]
pub(super) struct Readers {
    commands: LuaCommandReader,
    keys: KeymapReader,
    hints: HintReader,
}

/// A command that is acked once a handler of its client is over, or once the client is shown
/// the next thing to act on. Then it hears where its next keys go.
struct Held {
    key: CommandKey,
    by: SubscriptionId,
    ack: CommandAck,
    /// Of a key bound for a window with the focus, which reads it if the handler passes it on.
    passes: Option<(UnboundedSender<WinEvent>, WinEvent)>,
}

/// What a plugin waits for a client to do.
struct Call {
    call: UiCallId,
    to: SubscriptionId,
    /// An edited text goes back to the file, which says how the call ends.
    writes: bool,
    reply: oneshot::Sender<(UiCallId, UiAnswer)>,
}

/// The windows of one session, and all else plugins show there.
pub(super) struct Windows {
    lua: LuaHost,
    readers: Readers,
    /// Plugins changed their keys, hints or commands.
    published: watch::Receiver<()>,
    chat: MakiId,
    /// Who told the size of its terminal, and so draws what plugins show.
    screens: HashSet<SubscriptionId>,
    /// Who looks at which task of the session.
    looks: Vec<(SubscriptionId, String)>,
    /// See [`Registry::looked_at`].
    ///
    /// [`Registry::looked_at`]: super::Registry
    looked_at: watch::Sender<Option<MakiId>>,
    /// The clients are in this process, so there is one user, whatever he looks at.
    is_here: bool,
    open: Vec<Window>,
    calls: Vec<Call>,
    held: Vec<Held>,
    /// Rings when the lines of a window change.
    waker: UiWaker,
    /// When to tell what changed. `None` while nothing did.
    due: Option<Instant>,
    /// Not before this, see [`PACE`].
    paced: Option<Instant>,
    /// A user did something, and nothing was told since.
    is_awaited: bool,
}

impl Windows {
    pub(super) fn new(
        lua: LuaHost,
        readers: Readers,
        chat: MakiId,
        looked_at: watch::Sender<Option<MakiId>>,
        is_here: bool,
    ) -> Self {
        Self {
            lua,
            published: readers.keys.changes(),
            readers,
            chat,
            screens: HashSet::new(),
            looks: Vec::new(),
            looked_at,
            is_here,
            open: Vec::new(),
            calls: Vec::new(),
            held: Vec::new(),
            waker: UiWaker::default(),
            due: None,
            paced: None,
            is_awaited: false,
        }
    }

    /// `offered` with the commands of plugins, but for those whose name it has already.
    pub(super) fn beside(&self, mut offered: Vec<CommandInfo>) -> Vec<CommandInfo> {
        let mut commands = self.readers.commands.load().commands.clone();
        commands.sort_by(|a, b| a.name.cmp(&b.name));
        for command in &commands {
            let name = bare_name(command);
            let mut known = offered.iter();
            if known.any(|known| known.name.eq_ignore_ascii_case(name)) {
                continue;
            }
            offered.push(CommandInfo {
                name: name.to_owned(),
                description: command.description.to_string(),
                hint: None,
                // Any number is `usize::MAX`, which does not fit.
                max_args: u32::try_from(command.max_args).ok(),
                plugin: true,
            });
        }
        offered
    }

    /// `None` leaves the ack to [`Acks::done`].
    pub(super) fn command(
        &mut self,
        by: &SubscriptionId,
        key: &CommandKey,
        input: UiInput,
        log: &mut EventLog,
        acks: &mut Acks,
    ) -> Result<Option<CommandAck>, ApiError> {
        self.is_awaited = true;
        self.due = self.due.map(|_| Instant::now());
        match input {
            UiInput::Screen { cols, rows } => {
                self.lua.set_screen(by, Some((cols, rows)));
                self.screens.insert(by.clone());
            }
            UiInput::Focus { task } => self.look(by, task),
            UiInput::Keys { win, keys, normal } => {
                let keys = keys.into_iter().map(key_event).collect::<Result<_, _>>()?;
                return Ok(self.typed(by, key, &win, keys, mode_of(normal)));
            }
            UiInput::Press { key: lhs, normal } => {
                let mode = mode_of(normal);
                let caller = self.caller(by, key);
                let press = |ticket: KeybindTicket| self.lua.press(ticket.for_client(caller));
                if !self.readers.keys.dispatch(parsed(&lhs)?, mode, None, press) {
                    return Ok(Some(CommandAck::Took { count: 0 }));
                }
                return Ok(self.hold(by, key, CommandAck::Took { count: 1 }));
            }
            UiInput::Resize { win, width, height } => {
                if let Some(window) = self.shown_to(by, &win) {
                    let _ = window.events.send(WinEvent::Resize { width, height });
                }
            }
            UiInput::Close { win } => {
                if let Some(window) = self.shown_to(by, &win) {
                    window.is_over = true;
                    self.take_in(log, acks);
                }
            }
            UiInput::Pick { win, did } => {
                let told = log.view.picks.iter().find(|pick| pick.win == win);
                let closes = match (&did, told) {
                    (PickDid::Key { key, .. }, Some(told)) => told.list.then(key) != Then::Stay,
                    _ => false,
                };
                if let Some(list) = self.shown_to(by, &win) {
                    let _ = list.events.send(WinEvent::Pick(did));
                    list.is_over |= closes;
                    // No command is behind a list for all.
                    let waits = closes && list.to.is_some();
                    self.take_in(log, acks);
                    if waits {
                        return Ok(self.hold(by, key, CommandAck::Accepted));
                    }
                }
            }
            UiInput::Reply { call, answer } => {
                let is_it = |asked: &Call| asked.call == call && asked.to == *by;
                if let Some(at) = self.calls.iter().position(is_it) {
                    let Call { writes, reply, .. } = self.calls.remove(at);
                    let has_text = matches!(answer, UiAnswer::Edited { text: Some(_), .. });
                    if !(writes && has_text) {
                        call_over(call.clone(), log);
                    }
                    let _ = reply.send((call, answer));
                }
            }
            UiInput::Run { line } => {
                self.run(by, key, &line)?;
                return Ok(self.hold(by, key, CommandAck::Accepted));
            }
        }
        Ok(Some(CommandAck::Accepted))
    }

    fn shown_to(&mut self, client: &SubscriptionId, win: &WinId) -> Option<&mut Window> {
        let mut open = self.open.iter_mut();
        open.find(|window| window.win == *win && window.to.as_ref().is_none_or(|to| to == client))
    }

    /// A binding for the text of the window goes ahead of its `recv`, and ends the batch, as
    /// what is typed behind it may be for something else by then. A plugin that binds keys
    /// need not read any, so nothing waits for that there.
    fn typed(
        &mut self,
        by: &SubscriptionId,
        key: &CommandKey,
        win: &WinId,
        keys: Vec<WinEvent>,
        mode: InputMode,
    ) -> Option<CommandAck> {
        let bindings = self.readers.keys.load();
        let window = self.shown_to(by, win).filter(|_| !keys.is_empty());
        let shown = window.and_then(|window| {
            let float = window.float.as_ref()?;
            Some((Arc::clone(float.buf.buf()), float.focus, window))
        });
        let Some((buf, focus, window)) = shown else {
            return Some(CommandAck::Took { count: 0 });
        };
        if !bindings.entries.iter().any(|bound| bound.is_of(&buf)) {
            let batch = Batch::hand(key.clone(), keys, &window.events);
            window.typed.push(batch);
            return None;
        }
        let events = window.events.clone();
        let mode = if focus { InputMode::Normal } else { mode };
        let total = saturate(keys.len());
        for (at, event) in keys.into_iter().enumerate() {
            let press = |ticket: KeybindTicket| {
                let ticket = ticket.for_client(self.caller(by, key));
                self.lua.press(match &event {
                    WinEvent::Paste { text } => ticket.with_text(text.clone()),
                    _ => ticket,
                })
            };
            let pressed = match &event {
                WinEvent::Key { key } => *key,
                _ => PASTE,
            };
            if self.readers.keys.dispatch(pressed, mode, Some(&buf), press) {
                let passes = focus.then_some((events, event));
                let count = saturate(at + 1);
                self.held.push(Held {
                    key: key.clone(),
                    by: by.clone(),
                    ack: CommandAck::Took { count },
                    passes,
                });
                return None;
            }
            let _ = events.send(event);
        }
        Some(CommandAck::Took { count: total })
    }

    fn run(&self, by: &SubscriptionId, key: &CommandKey, line: &str) -> Result<(), ApiError> {
        let known = self.readers.commands.load();
        let typed = split(line).and_then(|(name, args)| {
            let is_named = |known: &&LuaCommandInfo| bare_name(known).eq_ignore_ascii_case(name);
            Some((known.commands.iter().find(is_named)?, args))
        });
        let (command, args) =
            typed.ok_or_else(|| rejected(RejectCode::CommandUsage, NO_SUCH_COMMAND))?;
        self.lua.run_command(self.caller(by, key), command, args);
        Ok(())
    }

    fn caller(&self, by: &SubscriptionId, key: &CommandKey) -> CommandCaller {
        CommandCaller {
            session: self.chat,
            client: Arc::from(by.0.as_str()),
            run: Arc::from(key.0.as_str()),
        }
    }

    fn hold(
        &mut self,
        by: &SubscriptionId,
        key: &CommandKey,
        ack: CommandAck,
    ) -> Option<CommandAck> {
        self.held.push(Held {
            key: key.clone(),
            by: by.clone(),
            ack,
            passes: None,
        });
        None
    }

    fn let_go(&mut self, client: &SubscriptionId, acks: &mut Acks) {
        for Held { key, ack, .. } in self.held.extract_if(.., |held| held.by == *client) {
            acks.done(key, Ok(ack));
        }
    }

    fn look(&mut self, by: &SubscriptionId, task: Option<String>) {
        self.looks.retain(|(client, _)| client != by);
        let Some(task) = task else {
            return;
        };
        let previous = self.looked_at.send_replace(Some(self.chat));
        if previous != Some(self.chat) {
            let previous_session_id = previous.map(|session| session.to_string());
            self.fire(HostEvent::SessionFocusChanged {
                previous_session_id,
            });
        }
        self.fire(HostEvent::TaskFocusChanged { id: &task });
        self.looks.push((by.clone(), task));
    }

    pub(super) fn is_looked_at(&self) -> bool {
        !self.looks.is_empty()
    }

    /// The task on the screen of `client`, or of whoever looked last.
    pub(super) fn task_shown_to(&self, client: Option<&str>) -> Option<&str> {
        let is_it = |look: &&(SubscriptionId, String)| Some(look.0.0.as_str()) == client;
        let own = self.looks.iter().find(is_it);
        let (_, task) = own.or(self.looks.last())?;
        Some(task)
    }

    pub(super) fn fire(&self, event: HostEvent<'_>) {
        self.lua.fire(self.chat, event);
    }

    /// The commands, keys and hints plugins have by now, if the clients know others.
    pub(super) fn tell_lists(&self, log: &mut EventLog) {
        let known = log.view.commands.iter();
        let commands = self.beside(known.filter(|known| !known.plugin).cloned().collect());
        if commands != log.view.commands {
            log.publish(None, None, SessionEvent::Commands { commands });
        }
        let is_told = |bound: &KeymapEntry| bound.is_global() && !bound.key.edits_text();
        let keys = bound_keys(&self.readers.keys, is_told);
        let published = self.readers.hints.load_full();
        let hints = published.visible_in(self.chat);
        let segments = published.visible_segments(self.chat);
        let lists = UiLists {
            keys,
            hints: hints.flat_map(|hint| hint.spans.clone()).collect(),
            segments: segments
                .map(|segment| (segment.text.clone(), segment.style.clone()))
                .collect(),
        };
        if lists != log.view.ui_lists {
            tell(log, UiEvent::Lists(lists));
        }
    }

    /// Whatever the plugin did before `action` is told first, so also ahead of the acks that
    /// `action` lets go.
    pub(super) fn show(&mut self, action: UiAction, log: &mut EventLog, acks: &mut Acks) {
        self.take_in(log, acks);
        match action {
            UiAction::OpenWin {
                client,
                buf,
                config,
                keys,
                focus,
                event_tx,
                cmd_rx,
                ..
            } => {
                // Ahead of the first read, so no write falls between the two.
                buf.wake_on_change(&self.waker);
                let mut buf = BufWatch::new(buf);
                let written = buf.changed();
                let lines = written.map_or_else(Vec::new, |written| written.lines.to_vec());
                let float = Float {
                    buf,
                    focus,
                    config: config.clone(),
                    cursor: None,
                };
                let bound = float.bound(&self.readers.keys);
                let window = Window::new(client, Some(float), event_tx, cmd_rx);
                let opened = UiEvent::Open(OpenWindow {
                    win: window.win.clone(),
                    to: window.to.clone(),
                    focus,
                    keys: keys.iter().map(Key::notation).collect(),
                    bound,
                    config,
                    lines,
                    cursor: None,
                });
                self.open(window, focus, opened, log, acks);
            }
            UiAction::OpenPick {
                client,
                list,
                event_tx,
                cmd_rx,
                ..
            } => {
                let window = Window::new(client, None, event_tx, cmd_rx);
                let opened = UiEvent::Pick(OpenPick {
                    win: window.win.clone(),
                    to: window.to.clone(),
                    list,
                });
                self.open(window, true, opened, log, acks);
            }
            UiAction::FlashFor { client, text, .. } => {
                let to = client.map(subscription);
                tell(log, UiEvent::Flash { to, text });
            }
            UiAction::CommandDone {
                client, took: true, ..
            } => self.let_go(&subscription(client), acks),
            // It lets go of its key and may go on.
            UiAction::CommandDone { run, .. } => {
                for held in self.held.extract_if(.., |held| *held.key.0 == *run) {
                    let ack = match held.passes {
                        Some((window, key)) => {
                            let _ = window.send(key);
                            held.ack
                        }
                        None => CommandAck::Took { count: 0 },
                    };
                    acks.done(held.key, Ok(ack));
                }
            }
            // The host answers all else.
            _ => {}
        }
    }

    /// One that `takes_keys` waits for them, so there has to be somebody who can type.
    fn open(
        &mut self,
        window: Window,
        takes_keys: bool,
        opened: UiEvent,
        log: &mut EventLog,
        acks: &mut Acks,
    ) {
        let is_drawn = match &window.to {
            Some(client) => self.screens.contains(client),
            None => !takes_keys || !self.screens.is_empty(),
        };
        if !is_drawn {
            let _ = window.events.send(WinEvent::Close);
            return;
        }
        if window.float.is_none() {
            // Each client has one list, and the newest wins.
            let to = &window.to;
            for list in self.open.iter_mut().filter(|open| open.float.is_none()) {
                list.is_over |= to.is_none() || list.to.is_none() || list.to == *to;
            }
            self.take_in(log, acks);
        }
        tell(log, opened);
        if let Some(opener) = window.to.as_ref().filter(|_| takes_keys) {
            self.let_go(opener, acks);
        }
        self.open.push(window);
    }

    /// Who does `ask` for a plugin that runs for `client`. Without one it is whoever looks at
    /// the session, and in this process the tab of the session also behind another.
    pub(super) fn whom(&self, client: Option<&str>, is_behind: bool) -> Option<&SubscriptionId> {
        let mut screens = self.screens.iter();
        let anybody = screens.clone().next();
        match client {
            Some(client) => screens
                .find(|it| it.0 == client)
                // A session that opens behind takes nobody anywhere.
                .or(anybody.filter(|_| is_behind)),
            None => {
                let looks = self.looks.last().map(|(looks, _)| looks);
                looks.or(anybody.filter(|_| is_behind || self.is_here))
            }
        }
    }

    /// Without an answer nobody does it.
    pub(super) fn ask(
        &mut self,
        to: Option<SubscriptionId>,
        ask: UiAsk,
        reply: oneshot::Sender<(UiCallId, UiAnswer)>,
        log: &mut EventLog,
        acks: &mut Acks,
    ) {
        self.take_in(log, acks);
        let is_behind = matches!(ask, UiAsk::OpenSession { focus: false, .. });
        let to = to.as_ref().map(|to| to.0.as_str());
        let Some(to) = self.whom(to, is_behind).cloned() else {
            return;
        };
        let call = UiCallId(mint());
        let writes = matches!(ask, UiAsk::Edit { text: Some(_), .. });
        let asked = UiEvent::Call(PendingCall {
            call: call.clone(),
            to: to.clone(),
            ask,
        });
        tell(log, asked);
        self.let_go(&to, acks);
        self.calls.push(Call {
            call,
            to,
            writes,
            reply,
        });
    }

    /// Resolves once there is something to [`Self::take_in`]. A plugin that never stops
    /// writing is heard once per [`PACE`], so it keeps the session from nothing, and one that
    /// was quiet is heard at once.
    pub(super) async fn heard(&mut self) {
        let due = match self.due {
            Some(due) => due,
            None => {
                self.news().await;
                let settled = Instant::now() + SETTLE;
                let paced = self.paced.filter(|_| !self.is_awaited);
                *self.due.insert(paced.map_or(settled, |at| at.max(settled)))
            }
        };
        sleep_until(due).await;
    }

    async fn news(&mut self) {
        let open = &mut self.open;
        let acted = poll_fn(|cx| match open.iter_mut().any(|window| window.poll(cx)) {
            true => Poll::Ready(()),
            false => Poll::Pending,
        });
        tokio::select! {
            () = acted => {}
            () = self.waker.woken() => {}
            Ok(()) = self.published.changed() => {}
        }
    }

    /// Tells all that plugins did until now, and closes what is over.
    pub(super) fn take_in(&mut self, log: &mut EventLog, acks: &mut Acks) {
        self.due = None;
        for window in &mut self.open {
            if window.look(log, &self.readers.keys) {
                self.is_awaited = false;
                self.paced = Some(Instant::now() + PACE);
            }
            for read in window.typed.extract_if(.., |batch| batch.is_read()) {
                read.done(acks);
            }
        }
        for window in self.open.extract_if(.., |window| window.is_over) {
            window.close(log, acks);
        }
        self.tell_lists(log);
    }

    /// `client` is gone for good, and what it was shown and asked goes with it.
    pub(super) fn left(&mut self, client: &SubscriptionId, log: &mut EventLog, acks: &mut Acks) {
        if self.screens.remove(client) {
            self.lua.set_screen(client, None);
        }
        self.looks.retain(|(other, _)| other != client);
        self.let_go(client, acks);
        for Call { call, .. } in self.calls.extract_if(.., |call| call.to == *client) {
            call_over(call, log);
        }
        for window in &mut self.open {
            window.is_over |= window.to.as_ref() == Some(client);
        }
        self.take_in(log, acks);
    }

    /// The session is over, and with it the calls.
    pub(super) fn end(&mut self, log: &mut EventLog, acks: &mut Acks) {
        for client in mem::take(&mut self.screens) {
            self.lua.set_screen(&client, None);
        }
        for window in &mut self.open {
            window.is_over = true;
        }
        self.take_in(log, acks);
    }
}

struct Window {
    win: WinId,
    to: Option<SubscriptionId>,
    /// `None` for a list, which the client runs by itself.
    float: Option<Float>,
    commands: UnboundedReceiver<WinCommand>,
    /// Of `commands`, the one that said that there are any.
    first: Option<WinCommand>,
    events: UnboundedSender<WinEvent>,
    typed: Vec<Batch>,
    is_over: bool,
}

impl Window {
    fn new(
        client: Option<Arc<str>>,
        float: Option<Float>,
        events: UnboundedSender<WinEvent>,
        commands: UnboundedReceiver<WinCommand>,
    ) -> Self {
        Self {
            win: WinId(mint()),
            to: client.map(subscription),
            float,
            commands,
            first: None,
            events,
            typed: Vec::new(),
            is_over: false,
        }
    }

    /// Whether the plugin did something, or read the last key of a batch.
    fn poll(&mut self, cx: &mut Context<'_>) -> bool {
        if let Poll::Ready(command) = self.commands.poll_recv(cx) {
            // Nobody has the window any more once nobody can send.
            self.first = Some(command.unwrap_or(WinCommand::Close));
            return true;
        }
        self.typed.iter_mut().any(|batch| batch.poll(cx))
    }

    /// Tells what the plugin changed since the last look, and answers whether that was
    /// anything. Its commands come first: it writes lines before it puts the cursor on one of
    /// them, so the lines are never older than the cursor.
    fn look(&mut self, log: &mut EventLog, keys: &KeymapReader) -> bool {
        let mut has_told = false;
        while let Some(command) = self.next_command() {
            match (command, &mut self.float) {
                (WinCommand::Close, _) => self.is_over = true,
                (WinCommand::Pick(patch), None) => {
                    let win = self.win.clone();
                    tell(log, UiEvent::PickChange { win, patch });
                    has_told = true;
                }
                (WinCommand::SetConfig(patch), Some(float)) => float.config.apply_patch(patch),
                (WinCommand::SetVisible(visible), Some(float)) => float.config.visible = visible,
                (WinCommand::SetCursor(line), Some(float)) => float.cursor = Some(saturate(line)),
                // One that the other kind has.
                _ => {}
            }
        }
        let float = self.float.as_mut().filter(|_| !self.is_over);
        let change = float.and_then(|float| float.change(&self.win, &log.view.ui, keys));
        if let Some(change) = change {
            tell(log, change);
            has_told = true;
        }
        has_told
    }

    fn next_command(&mut self) -> Option<WinCommand> {
        let first = self.first.take();
        first.or_else(|| try_recv(&mut self.commands).ok())
    }

    fn close(self, log: &mut EventLog, acks: &mut Acks) {
        let _ = self.events.send(WinEvent::Close);
        tell(log, UiEvent::Close { win: self.win });
        for batch in self.typed {
            batch.done(acks);
        }
    }
}

struct Float {
    buf: BufWatch,
    /// It opened with the keyboard, which it has whenever it is typed into.
    focus: bool,
    config: FloatConfig,
    /// Where the plugin put it since the last look.
    cursor: Option<u32>,
}

impl Float {
    /// What plugins bound for its text.
    fn bound(&self, keys: &KeymapReader) -> Vec<UiBinding> {
        bound_keys(keys, |bound| bound.is_of(self.buf.buf()))
    }

    fn change(&mut self, win: &WinId, told: &[OpenWindow], keys: &KeymapReader) -> Option<UiEvent> {
        let told = told.iter().find(|told| told.win == *win)?;
        let bound = Some(self.bound(keys)).filter(|bound| *bound != told.bound);
        let config = (self.config != told.config).then(|| self.config.clone());
        let written = self.buf.changed();
        let body = written.and_then(|written| splice(&told.lines, &written.lines));
        let cursor = self.cursor.take();
        let has_moved = cursor.is_some() && cursor != told.cursor;
        let has_changed = bound.is_some() || config.is_some() || body.is_some() || has_moved;
        has_changed.then(|| UiEvent::Change {
            win: win.clone(),
            bound,
            config,
            body,
            cursor,
        })
    }
}

/// The keys of one command. The plugin has all of them and says of each that it read it.
struct Batch {
    key: CommandKey,
    total: u32,
    count: u32,
    read: UnboundedReceiver<()>,
}

impl Batch {
    fn hand(key: CommandKey, keys: Vec<WinEvent>, events: &UnboundedSender<WinEvent>) -> Self {
        let (taken, read) = unbounded_channel();
        let total = saturate(keys.len());
        for event in keys {
            let (event, taken) = (Box::new(event), taken.clone());
            let _ = events.send(WinEvent::Typed { event, taken });
        }
        Self {
            key,
            total,
            count: 0,
            read,
        }
    }

    fn poll(&mut self, cx: &mut Context<'_>) -> bool {
        while let Poll::Ready(Some(())) = self.read.poll_recv(cx) {
            self.count += 1;
        }
        self.is_read()
    }

    fn is_read(&self) -> bool {
        self.count == self.total
    }

    fn done(mut self, acks: &mut Acks) {
        // From here on the plugin gets none of those it did not read.
        self.read.close();
        while try_recv(&mut self.read).is_ok() {
            self.count += 1;
        }
        acks.done(self.key, Ok(CommandAck::Took { count: self.count }));
    }
}

fn tell(log: &mut EventLog, event: UiEvent) {
    log.publish(None, None, SessionEvent::Ui(event));
}

fn call_over(call: UiCallId, log: &mut EventLog) {
    let failed = None;
    tell(log, UiEvent::CallOver { call, failed });
}

fn subscription(client: Arc<str>) -> SubscriptionId {
    SubscriptionId(client.to_string())
}

fn bare_name(command: &LuaCommandInfo) -> &str {
    let name = &*command.name;
    name.strip_prefix(COMMAND_PREFIX).unwrap_or(name)
}

fn mode_of(normal: bool) -> InputMode {
    match normal {
        true => InputMode::Normal,
        false => InputMode::Insert,
    }
}

/// Those of plugins that are `wanted`, one for each key and mode. The newest comes first, and
/// a key finds that one.
fn bound_keys(keys: &KeymapReader, wanted: impl Fn(&KeymapEntry) -> bool) -> Vec<UiBinding> {
    let mut told: Vec<UiBinding> = Vec::new();
    for bound in keys.load().entries.iter().filter(|bound| wanted(bound)) {
        let key = bound.key.notation();
        let normal = bound.mode == InputMode::Normal;
        if !told.iter().any(|it| it.key == key && it.normal == normal) {
            let desc = bound.desc.clone();
            told.push(UiBinding { key, normal, desc });
        }
    }
    told
}

fn key_event(key: UiKey) -> Result<WinEvent, ApiError> {
    match key {
        UiKey::Key(lhs) => parsed(&lhs).map(|key| WinEvent::Key { key }),
        UiKey::Paste(text) => Ok(WinEvent::Paste { text }),
    }
}

fn parsed(lhs: &str) -> Result<Key, ApiError> {
    Key::parse(lhs).map_err(|why| rejected(RejectCode::InvalidValue, &why))
}

/// What makes `new` of `old`, `None` when they are the same.
fn splice(old: &[SnapshotLine], new: &[SnapshotLine]) -> Option<ToolBodyPatch> {
    let (gone, added) = changed_lines(old, new, 0);
    if gone.is_empty() && added.is_empty() {
        return None;
    }
    Some(ToolBodyPatch::Splice {
        head: 0,
        start: saturate(gone.start),
        end: saturate(gone.end),
        lines: new[added].to_vec(),
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::pin::pin;
    use std::{fs, iter};

    use futures::future::join;
    use futures::{FutureExt, StreamExt};
    use maki_agent::SharedBuf;
    use maki_agent::pick::{PickKey, PickList, PickPatch, PickRow, RowId, RowSplice};
    use maki_agent::tools::{MAIN_TASK_ID, ToolRegistry};
    use maki_config::PluginsConfig;
    use maki_lua::session_snapshot::{STATUS_IDLE, STATUS_NEEDS_INPUT, STATUS_WORKING};
    use maki_lua::{EventHandle, Interaction, NO_UI_ERR, SessionRequest, UiReply};
    use maki_protocol::{
        AskKinds, BackgroundMode, CancelTarget, ClientInfo, ClientKind, Command, ConfigChange,
        ExcludedTools, ListFilter, Mode, OpenSession, PlanAct, Policy, PromptInput, QuestionMode,
        RunOutcome, SessionApi, SessionId, StartConfig, Subscriber, feature,
    };
    use maki_providers::Role;
    use maki_providers::test_support::isolated_home;
    use maki_storage::StateDir;
    use serde_json::json;
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::task::yield_now;
    use tokio::time;

    use super::*;
    use crate::host::asked::{CHANGED_SINCE, DELETES_FOCUSED};
    use crate::host::{HostParams, HostSettings, LocalHost, unsupported};
    use crate::testing::{ScriptedProvider, ScriptedStack, Turn, Watch};

    const PLUGIN: &str = "asks";
    const MEMORY: &str = "memory";
    const RUN_MEMORY: &str = "/memory";
    const ALPHA: &str = "alpha.md";
    const BETA: &str = "beta.md";
    const CTRL_D: &str = "<C-d>";
    const FILTER: &str = "bet";
    const ENTER: &str = "<CR>";
    const ASK: &str = "/ask";
    const PARKS: &str = "/parks";
    const HANGS: &str = "/hangs";
    const LISTS: &str = "/lists";
    const EDITS: &str = "/edits";
    const GOES: &str = "/goes";
    const MAKES: &str = "/makes";
    const STARTS: &str = "/starts";
    const DELETES: &str = "/deletes";
    const REGISTERS: &str = "/registers";
    const NEWCOMER: &str = "newcomer";
    const HEARD: &str = "/heard";
    const PROMPTS: &str = "/prompts";
    const GOADER: &str = "goader";
    const GOADED: &str = "and now the docs";
    const GOADS: &str = r#"
local is_sent = false
maki.api.create_autocmd("TurnEnd", { callback = function(ev)
  if not is_sent then
    is_sent = true
    assert(maki.session.prompt("and now the docs", { session = ev.data.session_id }))
  end
end })
"#;
    /// It says for no command how many arguments it takes, so for none.
    const ECHOES: &str = "/echoes a  b";
    const ECHOED: &str = "a  b";
    const POPS: &str = "/pops";
    const BINDS: &str = "/binds";
    const NEEDS: &str = "/needs";
    const CTRL_X: &str = "<C-x>";
    const TODO: &str = "todo_write";
    const TODO_KEY: &str = "<C-t>";
    /// Told of its session, bound to nothing, and one whose handler lets go of it.
    const TELLS: &str = "<C-g>";
    const UNBOUND: &str = "<C-y>";
    const LETS_GO: &str = "<M-g>";
    const TELLS_WHAT: &str = "tells";
    const PRESSED_HERE: &str = "pressed here without a box";
    const ANSWERED: &str = "answered: ";
    const NO_CALL: &str = "the plugin asks a client";
    const NOTE: &str = "note.txt";
    const SENT: &str = "as it was";
    const EDITED: &str = "as it is to be";
    const MEANWHILE: &str = "as somebody else left it";
    const WHY: &str = "no such tab";
    const PARKED: &str = "parked";
    const ENTERED_AB: &str = "entered ab";
    const CLOSED_UNREAD: &str = "closed after ";
    const ON_SCREEN: &str = "on 100x30";
    const SCREEN: (u16, u16) = (100, 30);
    const REPLY: &str = "done";
    const CLIENT: &str = "ui-tests";
    const HANG_GUARD: Duration = Duration::from_secs(60);
    /// The clock of tokio goes by it.
    const TICK: Duration = Duration::from_millis(1);
    const HUNG: &str = "the test hung: what it waited for never came";
    const CLOSED_ONCE: &str = "each window closes once";
    const NO_WINDOW: &str = "the plugin has a window open";
    const NO_LIST: &str = "the plugin has one list open";
    const HELD_UP: &str = "a command waited for the handler of another";
    const ACK_FIRST: &str = "the ack came ahead of what the handler did";

    /// `/ask` shows what is typed until Enter or a close. `/parks` stops reading behind the
    /// first key, and `/hangs` opens nothing and never ends.
    const ASKS: &str = r#"
-- Held, or the GC takes the callback and fails the wait.
local parked = {}
local function park()
  maki.ui.flash("parked")
  maki.async.await(1, function(done)
    table.insert(parked, done)
  end)
end
local function ask(parks)
  local size = maki.ui.terminal_size()
  maki.ui.flash("on " .. size.cols .. "x" .. size.rows)
  local buf = maki.ui.buf()
  local win = maki.ui.open_win(buf, { title = "ask" })
  local typed = ""
  while true do
    local ev = win:recv()
    if not ev or ev.type == "close" then
      maki.ui.flash("closed after " .. typed)
      return
    elseif ev.key == "<CR>" then
      win:close()
      maki.ui.flash("entered " .. typed)
      return
    elseif ev.type ~= "resize" then
      typed = typed .. (ev.key or ev.text)
      buf:set_lines({ { { typed, "item" } } })
      win:set_cursor(1)
      if parks then
        park()
      end
    end
  end
end
maki.api.register_command({ name = "/ask", handler = function() ask(false) end })
maki.api.register_command({ name = "/parks", handler = function() ask(true) end })
maki.api.register_command({ name = "/hangs", handler = park })
maki.api.register_command({
  name = "/lists",
  nargs = 1,
  handler = function()
    local stored, err = maki.session.list()
    local live = maki.session.live()
    local tasks = maki.task.list()
    maki.ui.flash(err or (#stored .. " " .. live[1].status .. " " .. tasks[1].id))
  end,
})
local function answered(done, err)
  maki.ui.flash("answered: " .. tostring(err or done))
end
maki.api.register_command({
  name = "/goes",
  nargs = 1,
  handler = function(opts) answered(maki.session.focus(opts.args)) end,
})
maki.api.register_command({
  name = "/deletes",
  nargs = 1,
  handler = function(opts) answered(maki.session.delete(opts.args)) end,
})
maki.api.register_command({
  name = "/makes",
  handler = function() answered(maki.session.new({ focus = true })) end,
})
maki.api.register_command({
  name = "/starts",
  handler = function() answered(maki.session.new({ prompt = "go" })) end,
})
maki.api.register_command({
  name = "/edits",
  nargs = 1,
  handler = function(opts) answered(maki.ui.open_editor(opts.args)) end,
})
maki.api.register_command({
  name = "/prompts",
  handler = function() answered(maki.session.prompt("go")) end,
})
maki.api.register_command({
  name = "/registers",
  handler = function()
    maki.api.register_command({ name = "/newcomer", handler = function() end })
  end,
})
maki.api.register_command({
  name = "/echoes",
  handler = function(opts) maki.ui.flash(opts.args) end,
})
maki.api.register_command({ name = "/rests", nargs = "*", handler = function() end })
maki.api.register_command({
  name = "/needs",
  handler = function() maki.ui.open_win(maki.ui.buf(), { focus = false, needs_input = true }) end,
})
-- Opened first and bound then, like the popup of `@`.
local function bind(focus)
  local buf = maki.ui.buf()
  local win = maki.ui.open_win(buf, { title = "bound", focus = focus })
  local mode = focus and "n" or "i"
  maki.keymap.set(mode, "<CR>", function(ev)
    maki.ui.flash("bound " .. ev.key .. (ev.session_id and " here" or ""))
  end, { buffer = buf })
  maki.keymap.set(mode, "<C-x>", function(ev) ev.fallback() end, { buffer = buf })
  maki.keymap.set(mode, "<Paste>", function(ev) maki.ui.flash(ev.text) end, { buffer = buf })
  return win
end
maki.api.register_command({ name = "/pops", handler = function() bind(false) end })
maki.api.register_command({
  name = "/binds",
  handler = function()
    local win = bind(true)
    maki.ui.flash("read " .. win:recv().key)
  end,
})
maki.keymap.set("i", "<C-g>", function(ev)
  local where = ev.session_id == maki.session.current() and "here" or "elsewhere"
  maki.ui.flash("pressed " .. where .. (ev.input and "" or " without a box"))
end, { desc = "tells" })
maki.keymap.set("i", "<M-g>", function(ev)
  ev.fallback()
  park()
end)
maki.keymap.set("i", "<CR>", park)
-- Told one by one, a flash would push out the last.
local heard = {}
for _, event in ipairs({ "SessionStatusChanged", "TaskFocusChanged", "SessionTitleChanged", "PlanReady" }) do
  maki.api.create_autocmd(event, {
    callback = function(ev)
      heard[#heard + 1] = ev.data.status or ev.data.id or ev.data.title or ev.data.path
    end,
  })
end
maki.api.register_command({
  name = "/heard",
  handler = function() maki.ui.flash(table.concat(heard, ",")) end,
})
"#;

    struct Rig {
        host: LocalHost,
        plugins: PluginHost,
        session: SessionId,
        /// Asks the host as a plugin does.
        shown: UnboundedSender<UiAction>,
        cwd: TempDir,
        _state: TempDir,
    }

    impl Rig {
        /// Without a wire and a folder of its own, as for the tabs of this process.
        async fn new(turns: Vec<Turn>, has_plugin_ui: bool) -> Self {
            Self::with(turns, has_plugin_ui, false, false).await
        }

        /// `has_folder` as a host of clients elsewhere, and `is_tui` as one that opens no
        /// session by itself.
        async fn with(
            turns: Vec<Turn>,
            has_plugin_ui: bool,
            has_folder: bool,
            is_tui: bool,
        ) -> Self {
            let (cwd, state) = (TempDir::new().unwrap(), TempDir::new().unwrap());
            let registry = Arc::new(ToolRegistry::new());
            let mut plugins =
                PluginHost::start(Arc::clone(&registry), Interaction::Clients, true).unwrap();
            let memory = PluginsConfig {
                enabled: true,
                names: vec![MEMORY.into(), TODO.into()],
                packages: Vec::new(),
                opts: HashMap::new(),
            };
            plugins.load_builtins(&memory).unwrap();
            plugins.load_source(PLUGIN, ASKS).unwrap();
            let stack = ScriptedStack::with_registry(ScriptedProvider::new(turns), registry);
            let storage = StateDir::from_path(state.path().to_path_buf());
            let folder = cwd.path().canonicalize().unwrap();
            let (shown, to_host) = unbounded_channel();
            let mut ui = PluginUi::of(&mut plugins, None).unwrap();
            let mut asked = mem::replace(&mut ui.shown, to_host);
            let feed = shown.clone();
            tokio::spawn(async move {
                while let Some(action) = asked.recv().await {
                    let _ = feed.send(action);
                }
            });
            let host = LocalHost::new(HostParams {
                lua: Some(LuaHost::shared(plugins.event_handle())),
                ui: has_plugin_ui.then_some(ui),
                settings: HostSettings {
                    folder: has_folder.then(|| folder.clone()),
                    rebind_grace: Duration::ZERO,
                    ..HostSettings::default()
                },
                is_tui,
                ..HostParams::new(Arc::new(stack), storage)
            });
            let open = OpenSession::New {
                id: None,
                cwd: folder,
                policy: Policy {
                    background: BackgroundMode::Detached,
                    questions: QuestionMode::Excluded,
                    tools: ExcludedTools::default(),
                },
                config: StartConfig::default(),
                mcp_servers: Vec::new(),
            };
            let session = host.open(open).await.unwrap().id;
            Self {
                host,
                plugins,
                session,
                shown,
                cwd,
                _state: state,
            }
        }

        async fn watch(&self) -> Watch {
            Watch::attach(&self.host, &self.session, subscriber()).await
        }

        async fn drawing(&self) -> Watch {
            let watch = self.watch().await;
            let (cols, rows) = SCREEN;
            let told = self.ui(&watch.id, UiInput::Screen { cols, rows });
            assert_eq!(told.await, Ok(CommandAck::Accepted));
            watch
        }

        async fn send(
            &self,
            by: &SubscriptionId,
            key: CommandKey,
            command: Command,
        ) -> Result<CommandAck, ApiError> {
            let sent = self.host.send(by, key, command);
            time::timeout(HANG_GUARD, sent).await.expect(HUNG)
        }

        async fn ui(&self, by: &SubscriptionId, input: UiInput) -> Result<CommandAck, ApiError> {
            self.send(by, CommandKey(mint()), Command::Ui(input)).await
        }

        /// Runs `line`, whose window is open by its ack.
        async fn open(&self, watch: &mut Watch, line: &str) -> WinId {
            let acked = self.ui(&watch.id, run(line)).await;
            assert_eq!(acked, Ok(CommandAck::Accepted));
            watch.ready();
            focused(watch).expect(NO_WINDOW).win.clone()
        }

        /// Runs `line`, which asks its client something by its ack.
        async fn call(&self, watch: &mut Watch, line: &str) -> (UiCallId, UiAsk) {
            let acked = self.ui(&watch.id, run(line)).await;
            assert_eq!(acked, Ok(CommandAck::Accepted));
            watch.ready();
            let asked = watch.view.ui_calls.first().expect(NO_CALL);
            assert_eq!(asked.to, watch.id);
            (asked.call.clone(), asked.ask.clone())
        }

        /// Until plugins heard all of `events`, which come to them by another way than a
        /// command.
        async fn hears(&self, watch: &mut Watch, events: &str) {
            let me = watch.id.clone();
            let asking = async {
                while !flashed(watch, &me, events) {
                    self.ui(&me, run(HEARD)).await.unwrap();
                    watch.ready();
                    yield_now().await;
                }
            };
            time::timeout(HANG_GUARD, asking).await.expect(HUNG);
        }

        /// Goes to plan mode, and returns the file the host picked.
        async fn plan(&self, watch: &mut Watch) -> PathBuf {
            let mode = Mode::Plan { path: None };
            let change = ConfigChange::Mode { mode };
            let sent = self.send(&watch.id, CommandKey(mint()), Command::Config { change });
            sent.await.unwrap();
            watch.ready();
            watch.view.plan_file.clone().unwrap().path
        }

        async fn act(&self, watch: &Watch, act: PlanAct) {
            let sent = self.send(&watch.id, CommandKey(mint()), Command::Plan { act });
            assert_eq!(sent.await, Ok(CommandAck::Accepted));
        }

        /// Opens a list as the plugin of `to` would.
        async fn list(&self, watch: &mut Watch, to: &SubscriptionId, title: &str) -> PickEnds {
            let session = self.session.0.parse().ok();
            let (opened, ends) = opened_list(session, Some(to), listed(title));
            assert!(self.shown.send(opened).is_ok());
            until(watch, |watch| list_of(watch, title).is_some()).await;
            ends
        }
    }

    type PickEnds = (UnboundedSender<WinCommand>, UnboundedReceiver<WinEvent>);

    fn opened_list(
        session: Option<MakiId>,
        to: Option<&SubscriptionId>,
        list: PickList,
    ) -> (UiAction, PickEnds) {
        let (event_tx, events) = unbounded_channel();
        let (commands, cmd_rx) = unbounded_channel();
        let opened = UiAction::OpenPick {
            session,
            client: to.map(|to| Arc::from(to.0.as_str())),
            list,
            event_tx,
            cmd_rx,
        };
        (opened, (commands, events))
    }

    fn row(label: &str) -> PickRow {
        PickRow {
            id: row_id(label),
            label: label.into(),
            icon: Vec::new(),
            detail: Vec::new(),
            elastic: None,
            section: None,
            section_detail: Vec::new(),
            depth: 0,
            locked: None,
            confirm: Vec::new(),
        }
    }

    fn row_id(label: &str) -> RowId {
        let key = label.into();
        RowId { key, nth: 0 }
    }

    /// `<C-d>` leaves it open.
    fn listed(title: &str) -> PickList {
        PickList {
            title: title.into(),
            keys: vec![PickKey {
                key: CTRL_D.into(),
                then: Then::Stay,
                confirm: None,
                prompt: None,
            }],
            rows: [ALPHA, BETA].map(row).into(),
            ..PickList::default()
        }
    }

    fn list_of<'a>(watch: &'a Watch, title: &str) -> Option<&'a OpenPick> {
        let mut picks = watch.view.picks.iter();
        picks.find(|pick| pick.list.title == title)
    }

    fn picked(key: &str) -> PickDid {
        PickDid::Key {
            key: key.into(),
            row: Some(row_id(BETA)),
            query: String::new(),
            text: None,
        }
    }

    fn pressed(key: &str) -> UiInput {
        UiInput::Press {
            key: key.into(),
            normal: false,
        }
    }

    fn looks_at(task: Option<&str>) -> UiInput {
        let task = task.map(str::to_owned);
        UiInput::Focus { task }
    }

    fn answered(watch: &Watch, to: &SubscriptionId, what: &str) -> bool {
        flashed(watch, to, &format!("{ANSWERED}{what}"))
    }

    fn subscriber() -> Subscriber {
        Subscriber {
            asks: AskKinds::default(),
            client: ClientInfo {
                name: CLIENT.into(),
                version: CLIENT.into(),
                kind: ClientKind::Tui,
            },
        }
    }

    fn run(line: &str) -> UiInput {
        UiInput::Run { line: line.into() }
    }

    fn keys(win: &WinId, keys: &[&str]) -> UiInput {
        let keys = keys.iter().map(|&key| UiKey::Key(key.into())).collect();
        UiInput::Keys {
            win: win.clone(),
            keys,
            normal: false,
        }
    }

    fn took(count: u32) -> Result<CommandAck, ApiError> {
        Ok(CommandAck::Took { count })
    }

    fn focused(watch: &Watch) -> Option<&OpenWindow> {
        watch.view.ui.iter().rfind(|window| window.focus)
    }

    fn text(window: &OpenWindow) -> String {
        let spans = window.lines.iter().flat_map(|line| &line.spans);
        spans.map(|span| span.text.as_str()).collect()
    }

    fn told(watch: &Watch) -> impl Iterator<Item = &UiEvent> {
        watch.seen.iter().filter_map(|told| match &told.event {
            SessionEvent::Ui(event) => Some(event),
            _ => None,
        })
    }

    /// Whether `text` flashed for `to`.
    fn flashed(watch: &Watch, to: &SubscriptionId, text: &str) -> bool {
        let flash = UiEvent::Flash {
            to: Some(to.clone()),
            text: text.into(),
        };
        told(watch).any(|event| *event == flash)
    }

    fn opened(watch: &Watch) -> usize {
        let is_open = |event: &&UiEvent| matches!(event, UiEvent::Open(_));
        told(watch).filter(is_open).count()
    }

    async fn until(watch: &mut Watch, holds: impl Fn(&Watch) -> bool) {
        while !holds(watch) {
            let next = time::timeout(HANG_GUARD, watch.find(|_| Some(()))).await;
            next.unwrap_or_else(|_| panic!("{HUNG}: {:#?}", watch.seen));
        }
    }

    fn write_note(id: &'static str, path: &str) -> Turn {
        let input = json!({ "command": "write", "path": path, "content": REPLY });
        Turn::tool(id, MEMORY, input)
    }

    fn prompt() -> Command {
        Command::Prompt {
            input: PromptInput {
                text: REPLY.into(),
                images: Vec::new(),
            },
        }
    }

    #[tokio::test]
    async fn memory_opens_filters_deletes_and_closes() {
        let _home = isolated_home();
        let turns = vec![
            write_note("toolu_alpha", ALPHA),
            write_note("toolu_beta", BETA),
            Turn::Text(REPLY),
        ];
        let rig = Rig::new(turns, true).await;
        let mut watch = rig.drawing().await;
        let me = watch.id.clone();
        let mut commands = watch.view.commands.iter();
        let offered = commands.find(|command| command.name == MEMORY).unwrap();
        assert!(offered.plugin && offered.hint.is_none());
        rig.send(&me, CommandKey(mint()), prompt()).await.unwrap();
        time::timeout(HANG_GUARD, watch.run_ended())
            .await
            .expect(HUNG);

        let accepted = Ok(CommandAck::Accepted);
        assert_eq!(rig.ui(&me, run(RUN_MEMORY)).await, accepted);
        watch.ready();
        let shown = |watch: &Watch| {
            let [open] = &watch.view.picks[..] else {
                panic!("{NO_LIST}: {:#?}", watch.view.picks);
            };
            let rows = open.list.rows.iter().map(|row| row.label.clone());
            (open.win.clone(), rows.collect::<Vec<_>>())
        };
        let (list, rows) = shown(&watch);
        assert_eq!(rows, [ALPHA, BETA]);
        let open = &watch.view.picks[0];
        assert_eq!(open.to.as_ref(), Some(&me));
        // The client filters by itself and asks for a yes, and the plugin wants to hear of
        // neither. So the first word of both is the key that deletes.
        assert!(!open.list.says_moves);
        let mut bound = open.list.keys.iter();
        let deletes = bound.find(|bound| bound.key == CTRL_D).unwrap();
        assert!(deletes.confirm.is_some() && deletes.then == Then::Close);

        let did = PickDid::Key {
            key: CTRL_D.into(),
            row: Some(row_id(BETA)),
            query: FILTER.into(),
            text: None,
        };
        let win = list.clone();
        let deleted = rig.ui(&me, UiInput::Pick { win, did }).await;
        assert_eq!(deleted, accepted);
        watch.ready();
        let (left, rows) = shown(&watch);
        assert_eq!(rows, [ALPHA]);
        assert_ne!(left, list);

        let win = left.clone();
        assert_eq!(rig.ui(&me, UiInput::Close { win }).await, accepted);
        until(&mut watch, |watch| watch.view.picks.is_empty()).await;
        for win in [list, left] {
            let closed = UiEvent::Close { win };
            let closes = told(&watch).filter(|event| **event == closed).count();
            assert_eq!(closes, 1, "{CLOSED_ONCE}");
        }
    }

    #[tokio::test]
    async fn keys_behind_the_one_that_closes_stay_with_the_client() {
        let rig = Rig::new(Vec::new(), true).await;
        let mut watch = rig.drawing().await;
        let me = watch.id.clone();
        let win = rig.open(&mut watch, ASK).await;

        let typed = keys(&win, &["a", "b", ENTER, "c", "d"]);
        assert_eq!(rig.ui(&me, typed).await, took(3));
        // The plugin does both at once, so either may be told first.
        let is_done = |watch: &_| flashed(watch, &me, ENTERED_AB) && watch.view.ui.is_empty();
        until(&mut watch, is_done).await;
        assert!(flashed(&watch, &me, ON_SCREEN));
        assert_eq!(rig.ui(&me, keys(&win, &["e"])).await, took(0));
    }

    #[derive(Clone, Copy)]
    enum Over {
        ClosedByClient,
        Detached,
        GraceEnded,
        Unloaded,
        SessionClosed,
    }

    #[test_case(Over::ClosedByClient ; "as_the_client_closes_it")]
    #[test_case(Over::Detached ; "as_its_client_detaches")]
    #[test_case(Over::GraceEnded ; "as_the_grace_of_its_client_ends")]
    #[test_case(Over::Unloaded ; "as_the_plugin_unloads")]
    #[test_case(Over::SessionClosed ; "with_its_session")]
    #[tokio::test]
    async fn a_window_ends_with_keys_unread(over: Over) {
        let rig = Rig::new(Vec::new(), true).await;
        let mut watch = rig.drawing().await;
        let mut other = rig.drawing().await;
        let me = watch.id.clone();
        let win = rig.open(&mut watch, PARKS).await;

        let mut typing = Box::pin(rig.ui(&me, keys(&win, &["a", "b", "c"])));
        assert!(typing.as_mut().now_or_never().is_none());
        until(&mut other, |other| flashed(other, &me, PARKED)).await;
        assert_eq!(other.view.ui.len(), 1);

        match over {
            Over::ClosedByClient => {
                let closed = rig.ui(&me, UiInput::Close { win }).await;
                assert_eq!(closed, Ok(CommandAck::Accepted));
            }
            Over::Detached => rig.host.detach(&me).await.unwrap(),
            Over::GraceEnded => drop(watch),
            Over::Unloaded => rig.plugins.unload(PLUGIN).unwrap(),
            Over::SessionClosed => {
                let closed = rig.host.close(rig.session.clone());
                time::timeout(HANG_GUARD, closed)
                    .await
                    .expect(HUNG)
                    .unwrap();
            }
        }
        assert_eq!(typing.await, took(1));
        until(&mut other, |other| other.view.ui.is_empty()).await;
    }

    #[tokio::test]
    async fn a_window_is_only_its_clients() {
        let rig = Rig::new(Vec::new(), true).await;
        let mut watch = rig.drawing().await;
        let mut other = rig.drawing().await;
        let me = watch.id.clone();
        let win = rig.open(&mut watch, ASK).await;
        other.ready();
        assert_eq!(focused(&other).unwrap().to.as_ref(), Some(&me));

        assert_eq!(rig.ui(&other.id, keys(&win, &["a"])).await, took(0));
        let close = || UiInput::Close { win: win.clone() };
        let accepted = Ok(CommandAck::Accepted);
        assert_eq!(rig.ui(&other.id, close()).await, accepted);
        watch.ready();
        assert!(focused(&watch).is_some());

        assert_eq!(rig.ui(&me, close()).await, accepted);
        until(&mut watch, |watch| flashed(watch, &me, CLOSED_UNREAD)).await;
        assert!(watch.view.ui.is_empty());
    }

    #[tokio::test]
    async fn a_client_without_a_screen_gets_no_window() {
        let rig = Rig::new(Vec::new(), true).await;
        let mut watch = rig.watch().await;
        let me = watch.id.clone();
        let ran = rig.ui(&me, run(ASK)).await;
        assert_eq!(ran, Ok(CommandAck::Accepted));
        until(&mut watch, |watch| flashed(watch, &me, CLOSED_UNREAD)).await;
        assert_eq!(opened(&watch), 0);
    }

    #[tokio::test]
    async fn a_handler_that_hangs_holds_up_only_its_own_ack() {
        let rig = Rig::new(vec![Turn::Text(REPLY)], true).await;
        let mut watch = rig.drawing().await;
        let mut other = rig.drawing().await;
        let me = watch.id.clone();
        let mut hanging = pin!(rig.ui(&me, run(HANGS)));
        assert!(hanging.as_mut().now_or_never().is_none());
        until(&mut watch, |watch| flashed(watch, &me, PARKED)).await;

        let prompted = rig.send(&me, CommandKey(mint()), prompt()).await;
        assert!(matches!(prompted, Ok(CommandAck::Queued { .. })));
        time::timeout(HANG_GUARD, watch.run_ended())
            .await
            .expect(HUNG);
        let target = CancelTarget::All;
        let cut = rig.send(&me, CommandKey(mint()), Command::Cancel { target });
        assert_eq!(cut.await, Ok(CommandAck::Accepted));
        let win = rig.open(&mut other, ASK).await;
        assert_eq!(rig.ui(&other.id, keys(&win, &[ENTER])).await, took(1));
        assert!(hanging.as_mut().now_or_never().is_none(), "{HELD_UP}");
    }

    #[tokio::test]
    async fn a_command_sent_again_acts_once() {
        let rig = Rig::new(Vec::new(), true).await;
        let mut watch = rig.drawing().await;
        let me = watch.id.clone();
        let twice = async |input: UiInput| {
            let key = CommandKey(mint());
            let send = || rig.send(&me, key.clone(), Command::Ui(input.clone()));
            let (first, second) = join(send(), send()).await;
            assert_eq!((&second, &send().await), (&first, &first));
            first
        };

        assert_eq!(twice(run(ASK)).await, Ok(CommandAck::Accepted));
        watch.ready();
        let win = focused(&watch).unwrap().win.clone();
        assert_eq!(twice(keys(&win, &["a", "b"])).await, took(2));
        assert_eq!(twice(keys(&win, &[ENTER])).await, took(1));
        until(&mut watch, |watch| flashed(watch, &me, ENTERED_AB)).await;
        assert_eq!(opened(&watch), 1);
    }

    #[test_case("/nope" ; "of_no_plugin")]
    #[test_case("lists" ; "without_its_slash")]
    #[tokio::test]
    async fn a_line_that_is_no_command_is_refused(line: &str) {
        let rig = Rig::new(Vec::new(), true).await;
        let watch = rig.drawing().await;
        let refused = rig.ui(&watch.id, run(line)).await;
        assert_eq!(
            refused,
            Err(rejected(RejectCode::CommandUsage, NO_SUCH_COMMAND))
        );
    }

    #[tokio::test]
    async fn a_command_gets_whatever_arguments_there_are() {
        let rig = Rig::new(Vec::new(), true).await;
        let mut watch = rig.drawing().await;
        let me = watch.id.clone();
        let ran = rig.ui(&me, run(ECHOES)).await;
        assert_eq!(ran, Ok(CommandAck::Accepted));
        until(&mut watch, |watch| flashed(watch, &me, ECHOED)).await;
    }

    fn typed(win: &WinId, key: UiKey) -> UiInput {
        UiInput::Keys {
            win: win.clone(),
            keys: vec![key],
            normal: false,
        }
    }

    /// Once the keys that `line` binds for its window are told.
    async fn bound_window(rig: &Rig, watch: &mut Watch, line: &str) -> WinId {
        let ran = rig.ui(&watch.id, run(line)).await;
        assert_eq!(ran, Ok(CommandAck::Accepted));
        let has_keys = |window: &OpenWindow| window.bound.len() == 3;
        until(watch, |watch| watch.view.ui.iter().any(has_keys)).await;
        watch.view.ui[0].win.clone()
    }

    /// Its plugin reads nothing, so what nobody bound must not hold up what is.
    #[tokio::test]
    async fn a_popup_has_the_keys_bound_for_its_text() {
        let rig = Rig::new(Vec::new(), true).await;
        let mut watch = rig.drawing().await;
        let me = watch.id.clone();
        let win = bound_window(&rig, &mut watch, POPS).await;
        let enter = &watch.view.ui[0].bound[2];
        assert_eq!((enter.key.as_str(), enter.normal), (ENTER, false));

        assert_eq!(rig.ui(&me, keys(&win, &["a"])).await, took(1));
        assert_eq!(rig.ui(&me, keys(&win, &[ENTER])).await, took(1));
        until(&mut watch, |watch| flashed(watch, &me, "bound <CR> here")).await;
        // Its handler passes it on, so the client does with it what it would.
        assert_eq!(rig.ui(&me, keys(&win, &[CTRL_X])).await, took(0));
        let paste = typed(&win, UiKey::Paste(NOTE.into()));
        assert_eq!(rig.ui(&me, paste).await, took(1));
        until(&mut watch, |watch| flashed(watch, &me, NOTE)).await;
    }

    /// It reads what no binding took, or passed on. What comes behind a bound key may be for
    /// something else.
    #[tokio::test]
    async fn a_window_with_the_focus_has_its_bound_keys_ahead_of_its_recv() {
        let rig = Rig::new(Vec::new(), true).await;
        let mut watch = rig.drawing().await;
        let me = watch.id.clone();
        let win = bound_window(&rig, &mut watch, BINDS).await;
        assert_eq!(rig.ui(&me, keys(&win, &[ENTER, "a"])).await, took(1));
        until(&mut watch, |watch| flashed(watch, &me, "bound <CR> here")).await;
        assert_eq!(rig.ui(&me, keys(&win, &[CTRL_X])).await, took(1));
        until(&mut watch, |watch| flashed(watch, &me, "read <C-x>")).await;
    }

    #[tokio::test]
    async fn a_prompt_of_a_plugin_is_nobodys_own() {
        let rig = Rig::new(vec![Turn::Text(REPLY)], true).await;
        let mut watch = rig.drawing().await;
        let ran = rig.ui(&watch.id, run(PROMPTS)).await;
        assert_eq!(ran, Ok(CommandAck::Accepted));
        time::timeout(HANG_GUARD, watch.run_ended())
            .await
            .expect(HUNG);
        let queued = watch.seen.iter().find_map(|told| match &told.event {
            SessionEvent::Queue { items } => items.first(),
            _ => None,
        });
        let by = queued.and_then(|item| item.by.as_ref());
        assert!(by.is_some_and(SubscriptionId::is_plugins));
    }

    /// Its handler hears of the end ahead of all clients, as the host still has the run open.
    #[tokio::test]
    async fn a_prompt_a_plugin_sends_as_a_turn_ends_runs_next() {
        let rig = Rig::new(vec![Turn::Text(REPLY), Turn::Text(REPLY)], true).await;
        rig.plugins.load_source(GOADER, GOADS).unwrap();
        let mut watch = rig.watch().await;
        let sent = rig.send(&watch.id, CommandKey(mint()), prompt());
        sent.await.unwrap();
        for _ in 0..2 {
            let ended = time::timeout(HANG_GUARD, watch.run_ended()).await;
            let (outcome, _) = ended.expect(HUNG);
            assert!(matches!(outcome, RunOutcome::Done { .. }));
        }
        let transcript = watch.view.root.transcript.iter().map(|told| &told.message);
        let prompts = transcript.filter(|message| message.role == Role::User);
        let said = prompts.filter_map(|message| message.user_text());
        assert_eq!(said.collect::<Vec<_>>(), [REPLY, GOADED]);
    }

    /// As a hook or a timer asks.
    fn goes_somewhere() -> (UiAction, oneshot::Receiver<UiReply>) {
        let (reply_tx, reply) = oneshot::channel();
        let asked = UiAction::Session {
            session: None,
            client: None,
            req: SessionRequest::Focus {
                id: MakiId::generate().to_string(),
            },
            reply_tx,
        };
        (asked, reply)
    }

    #[test_case(true ; "in_this_process")]
    #[test_case(false ; "elsewhere")]
    #[tokio::test]
    async fn a_call_without_a_client_is_for_the_one_that_looks(is_tui: bool) {
        let rig = Rig::with(Vec::new(), true, false, is_tui).await;
        let _other = rig.drawing().await;
        let mut watch = rig.drawing().await;
        rig.ui(&watch.id, looks_at(Some(MAIN_TASK_ID)))
            .await
            .unwrap();
        let (asked, _reply) = goes_somewhere();
        assert!(rig.shown.send(asked).is_ok());
        until(&mut watch, |watch| !watch.view.ui_calls.is_empty()).await;
        assert_eq!(watch.view.ui_calls[0].to, watch.id);
    }

    /// The tab of the session stands behind another one.
    #[test_case(true, true ; "in_this_process")]
    #[test_case(false, false ; "elsewhere")]
    #[tokio::test]
    async fn a_call_with_nobody_looking_is_for_the_tab_of_this_process(is_tui: bool, asks: bool) {
        let rig = Rig::with(Vec::new(), true, false, is_tui).await;
        let mut watch = rig.drawing().await;
        for task in [Some(MAIN_TASK_ID), None] {
            rig.ui(&watch.id, looks_at(task)).await.unwrap();
        }
        let (asked, reply) = goes_somewhere();
        assert!(rig.shown.send(asked).is_ok());
        if asks {
            until(&mut watch, |watch| !watch.view.ui_calls.is_empty()).await;
        } else {
            let reply = time::timeout(HANG_GUARD, reply).await.expect(HUNG);
            assert_eq!(reply, Ok(Err(NO_UI_ERR.into())));
        }
    }

    /// `init.lua` runs before the first tab is there.
    #[tokio::test]
    async fn what_a_plugin_asks_ahead_of_the_first_tab_waits_for_it() {
        let rig = Rig::with(Vec::new(), true, false, true).await;
        let flash = UiAction::FlashFor {
            session: None,
            client: None,
            text: NOTE.into(),
        };
        let (reply_tx, mut reply) = oneshot::channel();
        let current = UiAction::Session {
            session: None,
            client: None,
            req: SessionRequest::Current,
            reply_tx,
        };
        for early in [flash, current] {
            assert!(rig.shown.send(early).is_ok());
        }
        let mut watch = rig.drawing().await;
        assert!(reply.try_recv().is_err());
        rig.ui(&watch.id, looks_at(Some(MAIN_TASK_ID)))
            .await
            .unwrap();
        let for_all = UiEvent::Flash {
            to: None,
            text: NOTE.into(),
        };
        until(&mut watch, |watch| told(watch).any(|it| *it == for_all)).await;
        let current = time::timeout(HANG_GUARD, reply).await.expect(HUNG);
        assert_eq!(current, Ok(Ok(json!(rig.session.0))));
    }

    #[tokio::test]
    async fn a_window_that_needs_input_needs_the_user() {
        let rig = Rig::new(Vec::new(), true).await;
        let mut watch = rig.drawing().await;
        let me = watch.id.clone();
        rig.ui(&me, run(NEEDS)).await.unwrap();
        rig.hears(&mut watch, STATUS_NEEDS_INPUT).await;
        let win = watch.view.ui[0].win.clone();
        rig.ui(&me, UiInput::Close { win }).await.unwrap();
        let first = format!("{STATUS_NEEDS_INPUT},{STATUS_IDLE}");
        rig.hears(&mut watch, &first).await;
    }

    /// Without a word from any client.
    #[tokio::test]
    async fn the_host_answers_what_it_knows() {
        let rig = Rig::new(Vec::new(), true).await;
        let mut watch = rig.drawing().await;
        let me = watch.id.clone();
        let ran = rig.ui(&me, run(LISTS)).await;
        assert_eq!(ran, Ok(CommandAck::Accepted));
        let known = format!("0 {STATUS_IDLE} {MAIN_TASK_ID}");
        until(&mut watch, |watch| flashed(watch, &me, &known)).await;
        assert!(told(&watch).all(|event| !matches!(event, UiEvent::Call(_))));
    }

    #[test_case(UiAnswer::Done, "true" ; "it_went")]
    #[test_case(UiAnswer::Refused { why: WHY.into() }, WHY ; "it_could_not")]
    #[tokio::test]
    async fn a_call_is_answered_by_the_client_it_is_for(answer: UiAnswer, heard: &str) {
        let rig = Rig::new(Vec::new(), true).await;
        let mut watch = rig.drawing().await;
        let other = rig.drawing().await;
        let me = watch.id.clone();
        let line = format!("{GOES} {}", rig.session);
        let (call, ask) = rig.call(&mut watch, &line).await;
        let session = rig.session.clone();
        let focus = true;
        assert_eq!(ask, UiAsk::OpenSession { session, focus });

        let reply = |answer: UiAnswer| UiInput::Reply {
            call: call.clone(),
            answer,
        };
        let accepted = Ok(CommandAck::Accepted);
        assert_eq!(rig.ui(&other.id, reply(UiAnswer::Done)).await, accepted);
        watch.ready();
        assert_eq!(watch.view.ui_calls.len(), 1);

        assert_eq!(rig.ui(&me, reply(answer.clone())).await, accepted);
        until(&mut watch, |watch| answered(watch, &me, heard)).await;
        assert_eq!(rig.ui(&me, reply(answer)).await, accepted);
        let over = UiEvent::CallOver {
            call: call.clone(),
            failed: None,
        };
        assert_eq!(told(&watch).filter(|event| **event == over).count(), 1);
        assert!(watch.view.ui_calls.is_empty());
    }

    #[test_case(true ; "that_its_client_shows")]
    #[test_case(false ; "that_its_client_refuses")]
    #[tokio::test]
    async fn a_new_session_is_there_before_a_client_goes_to_it(is_shown: bool) {
        let rig = Rig::new(Vec::new(), true).await;
        let mut watch = rig.drawing().await;
        let me = watch.id.clone();
        let (call, ask) = rig.call(&mut watch, MAKES).await;
        let UiAsk::OpenSession { session, .. } = ask else {
            panic!("{NO_CALL}");
        };
        let is_live = async || {
            let filter = ListFilter {
                live_only: true,
                ..ListFilter::default()
            };
            let live = rig.host.list(filter).await.unwrap();
            live.iter().any(|listed| listed.id == session)
        };
        assert!(is_live().await);

        let (answer, heard) = match is_shown {
            true => (UiAnswer::Done, session.to_string()),
            false => (UiAnswer::Refused { why: WHY.into() }, WHY.into()),
        };
        rig.ui(&me, UiInput::Reply { call, answer }).await.unwrap();
        until(&mut watch, |watch| answered(watch, &me, &heard)).await;
        assert_eq!(is_live().await, is_shown);
    }

    /// Plugins do it on their own, while the user types.
    #[test_case(true, 1 ; "that_only_a_client_can_open")]
    #[test_case(false, 0 ; "that_the_host_opens")]
    #[tokio::test]
    async fn a_new_session_with_a_prompt_moves_nobody(is_tui: bool, calls: usize) {
        let rig = Rig::with(vec![Turn::Text(REPLY)], true, false, is_tui).await;
        let mut watch = rig.drawing().await;
        let ran = rig.ui(&watch.id, run(STARTS)).await;
        assert_eq!(ran, Ok(CommandAck::Accepted));
        watch.ready();
        let asked = &watch.view.ui_calls;
        assert_eq!(asked.len(), calls);
        let stays = |ask: &UiAsk| matches!(ask, UiAsk::OpenSession { focus: false, .. });
        assert!(asked.iter().all(|asked| stays(&asked.ask)));
    }

    /// Nobody answers it any more, so nothing may wait for that.
    #[test_case(Over::Detached ; "as_its_client_detaches")]
    #[test_case(Over::GraceEnded ; "as_the_grace_of_its_client_ends")]
    #[tokio::test]
    async fn a_call_and_a_list_end_with_their_client(over: Over) {
        let rig = Rig::new(Vec::new(), true).await;
        let mut watch = rig.drawing().await;
        let mut other = rig.drawing().await;
        let me = watch.id.clone();
        rig.call(&mut watch, &format!("{GOES} {}", rig.session))
            .await;
        let (_commands, mut events) = rig.list(&mut other, &me, ALPHA).await;
        match over {
            Over::Detached => rig.host.detach(&me).await.unwrap(),
            _ => drop(watch),
        }
        until(&mut other, |other| {
            other.view.ui_calls.is_empty() && other.view.picks.is_empty()
        })
        .await;
        assert!(matches!(events.recv().await, Some(WinEvent::Close)));
    }

    #[test_case(false ; "as_it_was")]
    #[test_case(true ; "that_changed_meanwhile")]
    #[tokio::test]
    async fn an_edit_is_written_only_to_a_file(has_changed: bool) {
        let rig = Rig::with(Vec::new(), true, true, false).await;
        let mut watch = rig.drawing().await;
        let me = watch.id.clone();
        let path = rig.cwd.path().canonicalize().unwrap().join(NOTE);
        fs::write(&path, SENT).unwrap();
        let line = format!("{EDITS} {}", path.display());
        let (call, ask) = rig.call(&mut watch, &line).await;
        let text = Some(SENT.to_owned());
        assert_eq!(
            ask,
            UiAsk::Edit {
                path: path.clone(),
                text
            }
        );

        if has_changed {
            fs::write(&path, MEANWHILE).unwrap();
        }
        let reply = Command::Ui(UiInput::Reply {
            call: call.clone(),
            answer: UiAnswer::Edited {
                code: 0,
                text: Some(EDITED.into()),
            },
        });
        let (left, heard, failed) = match has_changed {
            true => (MEANWHILE, "-1", Some(CHANGED_SINCE.to_owned())),
            false => (EDITED, "0", None),
        };
        let key = CommandKey(mint());
        for _ in 0..2 {
            let replied = rig.send(&me, key.clone(), reply.clone()).await;
            assert_eq!(replied, Ok(CommandAck::Accepted));
        }
        until(&mut watch, |watch| answered(watch, &me, heard)).await;
        assert_eq!(fs::read_to_string(&path).unwrap(), left);
        let over = UiEvent::CallOver { call, failed };
        assert_eq!(told(&watch).filter(|event| **event == over).count(), 1);
        assert!(watch.view.ui_calls.is_empty());
    }

    #[tokio::test]
    async fn an_edit_by_a_tab_of_this_process_opens_the_file_itself() {
        let rig = Rig::new(Vec::new(), true).await;
        let mut watch = rig.drawing().await;
        let (_, ask) = rig.call(&mut watch, &format!("{EDITS} {NOTE}")).await;
        let path = PathBuf::from(NOTE);
        assert_eq!(ask, UiAsk::Edit { path, text: None });
    }

    #[test_case(TELLS, 1 ; "bound")]
    #[test_case(UNBOUND, 0 ; "to_nothing")]
    #[test_case(LETS_GO, 0 ; "whose_handler_lets_go_and_hangs")]
    #[tokio::test]
    async fn a_key_without_a_window_is_taken_once(key: &str, count: u32) {
        let rig = Rig::new(Vec::new(), true).await;
        let mut watch = rig.drawing().await;
        let me = watch.id.clone();
        assert_eq!(rig.ui(&me, pressed(key)).await, took(count));
        if key == TELLS {
            until(&mut watch, |watch| flashed(watch, &me, PRESSED_HERE)).await;
        }
    }

    #[tokio::test]
    async fn clients_hear_of_the_keys_that_type_nothing() {
        let rig = Rig::new(Vec::new(), true).await;
        let mut watch = rig.watch().await;
        let bound = |watch: &Watch, key: &str| {
            let mut keys = watch.view.ui_lists.keys.iter();
            keys.find(|bound| bound.key == key).cloned()
        };
        assert_eq!(
            bound(&watch, TELLS),
            Some(UiBinding {
                key: TELLS.into(),
                normal: false,
                desc: TELLS_WHAT.into()
            })
        );
        assert_eq!(bound(&watch, ENTER), None);
        rig.plugins.unload(PLUGIN).unwrap();
        until(&mut watch, |watch| bound(watch, TELLS).is_none()).await;
    }

    #[tokio::test]
    async fn plugins_hear_of_what_a_client_looks_at_and_how_the_session_does() {
        let rig = Rig::new(vec![Turn::Text(REPLY)], true).await;
        let mut watch = rig.drawing().await;
        let me = watch.id.clone();
        let looked = rig.ui(&me, looks_at(Some(MAIN_TASK_ID))).await;
        assert_eq!(looked, Ok(CommandAck::Accepted));
        rig.hears(&mut watch, MAIN_TASK_ID).await;
        let title = Command::SetTitle {
            title: NOTE.to_owned(),
        };
        rig.send(&me, CommandKey(mint()), title).await.unwrap();
        let named = format!("{MAIN_TASK_ID},{NOTE}");
        rig.hears(&mut watch, &named).await;
        rig.send(&me, CommandKey(mint()), prompt()).await.unwrap();
        time::timeout(HANG_GUARD, watch.run_ended())
            .await
            .expect(HUNG);
        let all = format!("{MAIN_TASK_ID},{NOTE},{STATUS_WORKING},{STATUS_IDLE}");
        rig.hears(&mut watch, &all).await;
    }

    /// Of each new text, also in the same file. The session is not done before the user was
    /// asked.
    #[tokio::test]
    async fn plugins_hear_of_each_plan_the_user_is_asked_about() {
        let turns = [REPLY; 3].map(Turn::Text);
        let rig = Rig::new(turns.into(), true).await;
        let mut watch = rig.drawing().await;
        let me = watch.id.clone();
        let title = NOTE.to_owned();
        let named = rig.send(&me, CommandKey(mint()), Command::SetTitle { title });
        named.await.unwrap();
        let path = rig.plan(&mut watch).await;
        let ready = format!("{STATUS_WORKING},{},{STATUS_NEEDS_INPUT}", path.display());
        let left = format!("{STATUS_WORKING},{STATUS_IDLE}");
        let mut heard = NOTE.to_owned();
        for (text, told) in [(SENT, &ready), (SENT, &left), (EDITED, &ready)] {
            fs::write(&path, text).unwrap();
            rig.send(&me, CommandKey(mint()), prompt()).await.unwrap();
            heard = format!("{heard},{told}");
            rig.hears(&mut watch, &heard).await;
            if *told == ready {
                rig.act(&watch, PlanAct::Dismiss).await;
                heard = format!("{heard},{STATUS_IDLE}");
                rig.hears(&mut watch, &heard).await;
            }
        }
    }

    /// The way a plugin has a file edited.
    #[test_case(true, Some(SENT) ; "elsewhere_as_a_copy")]
    #[test_case(false, None ; "in_this_process_as_it_is")]
    #[tokio::test]
    async fn a_client_edits_the_plan(has_folder: bool, text: Option<&str>) {
        let rig = Rig::with(Vec::new(), true, has_folder, false).await;
        let mut watch = rig.drawing().await;
        let path = rig.plan(&mut watch).await;
        fs::write(&path, SENT).unwrap();
        rig.act(&watch, PlanAct::Edit).await;
        until(&mut watch, |watch| !watch.view.ui_calls.is_empty()).await;
        let asked = &watch.view.ui_calls[0];
        assert_eq!(asked.to, watch.id);
        let text = text.map(str::to_owned);
        assert_eq!(asked.ask, UiAsk::Edit { path, text });
    }

    /// The panel of the real plugin, which lists what the model wrote.
    #[tokio::test]
    async fn a_key_hides_the_todo_panel_of_the_session() {
        let _home = isolated_home();
        let todos = json!({ "todos": [{ "content": NOTE, "status": "in_progress" }] });
        let turns = vec![Turn::tool("toolu_todo", TODO, todos), Turn::Text(REPLY)];
        let rig = Rig::new(turns, true).await;
        let mut watch = rig.drawing().await;
        let me = watch.id.clone();
        rig.ui(&me, looks_at(Some(MAIN_TASK_ID))).await.unwrap();
        rig.send(&me, CommandKey(mint()), prompt()).await.unwrap();
        let shows = |watch: &Watch, visible: bool| {
            let mut open = watch.view.ui.iter();
            open.any(|panel| text(panel).contains(NOTE) && panel.config.visible == visible)
        };
        until(&mut watch, |watch| shows(watch, true)).await;
        assert_eq!(watch.view.ui[0].to, None);
        assert_eq!(rig.ui(&me, pressed(TODO_KEY)).await, took(1));
        watch.ready();
        assert!(shows(&watch, false), "{ACK_FIRST}");
    }

    #[tokio::test]
    async fn each_client_has_one_list_and_the_newest_wins() {
        let rig = Rig::new(Vec::new(), true).await;
        let mut watch = rig.drawing().await;
        let other = rig.drawing().await;
        let me = watch.id.clone();
        let (_first, mut first) = rig.list(&mut watch, &me, ALPHA).await;
        let (_theirs, mut theirs) = rig.list(&mut watch, &other.id, BETA).await;
        let win = list_of(&watch, BETA).unwrap().win.clone();
        let esc = rig.ui(&me, UiInput::Close { win }).await;
        assert_eq!(esc, Ok(CommandAck::Accepted));

        let (_newest, _events) = rig.list(&mut watch, &me, NOTE).await;
        assert!(matches!(first.recv().await, Some(WinEvent::Close)));
        assert!(theirs.try_recv().is_err());
        let open = watch.view.picks.iter();
        let titles: Vec<_> = open.map(|pick| pick.list.title.as_str()).collect();
        assert_eq!(titles, [BETA, NOTE]);
    }

    /// The handler that has the list open hangs once a key closed it, so what is typed waits
    /// until there is something new to type into.
    #[tokio::test]
    async fn a_key_that_closes_a_list_is_acked_with_what_comes_next() {
        let rig = Rig::new(Vec::new(), true).await;
        let mut watch = rig.drawing().await;
        let me = watch.id.clone();
        let mut opening = Box::pin(rig.ui(&me, run(HANGS)));
        assert!(opening.as_mut().now_or_never().is_none());
        let (_commands, mut events) = rig.list(&mut watch, &me, ALPHA).await;
        assert_eq!(opening.await, Ok(CommandAck::Accepted));

        let win = list_of(&watch, ALPHA).unwrap().win.clone();
        let press = |key: &str| {
            let (win, did) = (win.clone(), picked(key));
            UiInput::Pick { win, did }
        };
        let stays = rig.ui(&me, press(CTRL_D)).await;
        assert_eq!(stays, Ok(CommandAck::Accepted));
        watch.ready();
        assert!(list_of(&watch, ALPHA).is_some());

        let mut closing = Box::pin(rig.ui(&me, press(ENTER)));
        assert!(closing.as_mut().now_or_never().is_none());
        until(&mut watch, |watch| watch.view.picks.is_empty()).await;
        for key in [CTRL_D, ENTER] {
            let did = picked(key);
            assert!(matches!(events.recv().await, Some(WinEvent::Pick(it)) if it == did));
        }
        assert!(closing.as_mut().now_or_never().is_none());
        let _next = rig.list(&mut watch, &me, BETA).await;
        assert_eq!(closing.await, Ok(CommandAck::Accepted));
        assert_eq!(rig.ui(&me, press(ENTER)).await, Ok(CommandAck::Accepted));
    }

    #[tokio::test]
    async fn a_list_closes_as_its_plugin_goes() {
        let rig = Rig::new(Vec::new(), true).await;
        let mut watch = rig.drawing().await;
        let me = watch.id.clone();
        drop(rig.list(&mut watch, &me, ALPHA).await);
        until(&mut watch, |watch| watch.view.picks.is_empty()).await;
    }

    #[tokio::test]
    async fn only_a_session_nobody_looks_at_is_deleted_from_its_own_list() {
        let rig = Rig::new(vec![Turn::Text(REPLY)], true).await;
        let mut watch = rig.drawing().await;
        let me = watch.id.clone();
        rig.send(&me, CommandKey(mint()), prompt()).await.unwrap();
        time::timeout(HANG_GUARD, watch.run_ended())
            .await
            .expect(HUNG);
        rig.ui(&me, looks_at(Some(MAIN_TASK_ID))).await.unwrap();
        let delete = || rig.ui(&me, run(&format!("{DELETES} {}", rig.session)));
        assert_eq!(delete().await, Ok(CommandAck::Accepted));
        until(&mut watch, |watch| answered(watch, &me, DELETES_FOCUSED)).await;

        rig.ui(&me, looks_at(None)).await.unwrap();
        let session = rig.session.clone();
        assert_eq!(delete().await, Err(ApiError::Ended { session }));
        until(&mut watch, |watch| {
            let mut seen = watch.seen.iter();
            seen.any(|told| matches!(told.event, SessionEvent::SessionEnded { .. }))
        })
        .await;
    }

    /// The palette of a client knows no other commands than these.
    #[tokio::test]
    async fn a_command_that_a_plugin_registers_later_is_offered() {
        let rig = Rig::new(Vec::new(), true).await;
        let mut watch = rig.drawing().await;
        let me = watch.id.clone();
        let is_offered = |watch: &Watch| {
            let mut commands = watch.view.commands.iter();
            commands.any(|command| command.name == NEWCOMER)
        };
        assert!(!is_offered(&watch));
        assert_eq!(rig.ui(&me, run(REGISTERS)).await, Ok(CommandAck::Accepted));
        until(&mut watch, is_offered).await;
    }

    #[test_case(MEMORY, Some(0) ; "none")]
    #[test_case("lists", Some(1) ; "one")]
    #[test_case("rests", None ; "any_number")]
    #[tokio::test]
    async fn clients_hear_how_many_arguments_a_command_takes(name: &str, max_args: Option<u32>) {
        let rig = Rig::new(Vec::new(), true).await;
        let watch = rig.drawing().await;
        let mut commands = watch.view.commands.iter();
        let offered = commands.find(|command| command.name == name).unwrap();
        assert_eq!(offered.max_args, max_args);
    }

    #[tokio::test]
    async fn the_settings_say_whether_plugins_have_a_ui() {
        let rig = Rig::new(Vec::new(), false).await;
        let watch = rig.watch().await;
        assert!(watch.view.commands.iter().all(|command| !command.plugin));
        let refused = rig.ui(&watch.id, run(ASK)).await;
        assert_eq!(refused, Err(unsupported(feature::UI)));
    }

    /// One window without a plugin behind it, so the clock and each step are the test's.
    struct Bare {
        windows: Windows,
        log: EventLog,
        acks: Acks,
        buf: Arc<SharedBuf>,
        _commands: UnboundedSender<WinCommand>,
        events: UnboundedReceiver<WinEvent>,
    }

    impl Bare {
        fn new() -> Self {
            let lua = LuaHost::shared(EventHandle::disconnected_for_test());
            let readers = Readers {
                commands: LuaCommandReader::empty(),
                keys: KeymapReader::empty(),
                hints: HintReader::empty(),
            };
            let looked_at = watch::Sender::default();
            let mut windows = Windows::new(lua, readers, MakiId::generate(), looked_at, false);
            let mut log = EventLog::new(&HostSettings::default(), unbounded_channel().0);
            let mut acks = Acks::default();
            let buf = Arc::new(SharedBuf::new());
            let (event_tx, events) = unbounded_channel();
            let (commands, cmd_rx) = unbounded_channel();
            let opened = UiAction::OpenWin {
                session: None,
                client: None,
                buf: Arc::clone(&buf),
                config: FloatConfig::default(),
                keys: Vec::new(),
                focus: false,
                event_tx,
                cmd_rx,
            };
            windows.show(opened, &mut log, &mut acks);
            Self {
                windows,
                log,
                acks,
                buf,
                _commands: commands,
                events,
            }
        }

        fn write(&mut self, text: &str) {
            self.buf.set_lines(vec![SnapshotLine::plain(text.into())]);
            self.hear();
        }

        fn hear(&mut self) {
            while self.windows.heard().now_or_never().is_some() {
                self.windows.take_in(&mut self.log, &mut self.acks);
            }
        }

        fn shown(&self) -> String {
            text(&self.log.view.ui[0])
        }

        fn input(&mut self, input: UiInput) -> Option<CommandAck> {
            let (by, key) = (SubscriptionId(CLIENT.into()), CommandKey(mint()));
            let (log, acks) = (&mut self.log, &mut self.acks);
            let acked = self.windows.command(&by, &key, input, log, acks);
            acked.unwrap()
        }

        /// Types a key, and hands out what the plugin would tell as it reads it.
        fn typed(&mut self) -> UnboundedSender<()> {
            let win = self.log.view.ui[0].win.clone();
            assert_eq!(self.input(keys(&win, &["a"])), None);
            match self.events.recv().now_or_never() {
                Some(Some(WinEvent::Typed { taken, .. })) => taken,
                _ => panic!("{HUNG}"),
            }
        }
    }

    #[test_case(false ; "by_itself")]
    #[test_case(true ; "after_a_key")]
    #[tokio::test(start_paused = true)]
    async fn what_a_plugin_changes_is_told_together_and_at_once(is_answer: bool) {
        let mut bare = Bare::new();
        let _taken = is_answer.then(|| bare.typed());
        bare.write(ALPHA);
        bare.write(BETA);
        assert_eq!(bare.shown(), "");
        time::advance(SETTLE + TICK).await;
        bare.hear();
        assert_eq!(bare.shown(), BETA);

        // It goes on, and not as an answer.
        bare.write(ALPHA);
        time::advance(SETTLE + TICK).await;
        bare.hear();
        assert_eq!(bare.shown(), BETA);
        time::advance(PACE).await;
        bare.hear();
        assert_eq!(bare.shown(), ALPHA);
    }

    /// The client gives the key to somebody else, so no plugin may get it as well.
    #[tokio::test]
    async fn a_key_of_a_closed_window_is_taken_back() {
        let mut bare = Bare::new();
        let taken = bare.typed();
        let win = bare.log.view.ui[0].win.clone();
        bare.input(UiInput::Close { win });
        assert!(taken.send(()).is_err());
        let next = bare.events.recv().now_or_never();
        assert!(matches!(next, Some(Some(WinEvent::Close))));
    }

    /// Each builds on the one before it.
    #[tokio::test(start_paused = true)]
    async fn the_changes_of_a_list_are_told_as_they_are() {
        let mut bare = Bare::new();
        let (cols, rows) = SCREEN;
        bare.input(UiInput::Screen { cols, rows });
        let (opened, (commands, _events)) = opened_list(None, None, listed(ALPHA));
        bare.windows.show(opened, &mut bare.log, &mut bare.acks);
        let mut client = bare.log.attach(subscriber(), None, None);
        let added = |at: u32, label: &str| PickPatch {
            rows: Some(RowSplice {
                start: at,
                end: at,
                rows: vec![row(label)],
            }),
            ..PickPatch::default()
        };
        let patches = [added(1, NOTE), added(2, SENT)];
        for patch in patches.clone() {
            assert!(commands.send(WinCommand::Pick(patch)).is_ok());
        }
        bare.hear();
        time::advance(PACE + TICK).await;
        bare.hear();

        let rows = [ALPHA, NOTE, SENT, BETA].map(row);
        assert_eq!(bare.log.view.picks[0].list.rows, rows);
        let told = iter::from_fn(|| client.events.next().now_or_never().flatten());
        let told: Vec<PickPatch> = told
            .filter_map(|told| match told.event {
                SessionEvent::Ui(UiEvent::PickChange { patch, .. }) => Some(patch),
                _ => None,
            })
            .collect();
        assert_eq!(told, patches);
    }
}
