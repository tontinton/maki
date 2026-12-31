//! What plugins show at the clients of a session, and what the users do there.
//!
//! [`route`] hands each window and flash to the session it is for, whose driver has the
//! windows. The end of a command takes the same way, so its ack comes behind what the
//! handler opened. What the clients were told is in the log's view and is kept nowhere else.

use std::collections::{HashSet, VecDeque};
use std::future::poll_fn;
use std::mem;
use std::sync::{Arc, Weak};
use std::task::{Context, Poll};
use std::time::Duration;

use futures::FutureExt;
use maki_agent::channel::try_recv;
use maki_agent::command::COMMAND_PREFIX;
use maki_agent::float::FloatConfig;
use maki_agent::{BufWatch, SnapshotLine, UiWaker};
use maki_lua::{
    CommandCaller, Key, LuaCommandInfo, LuaCommandReader, PluginHost, UiAction, WinCommand,
    WinEvent, changed_lines,
};
use maki_protocol::{
    ApiError, CommandAck, CommandInfo, CommandKey, OpenWindow, RejectCode, SessionEvent,
    SubscriptionId, ToolBodyPatch, UiEvent, UiInput, UiKey, WinId, feature,
};
use maki_storage::id::MakiId;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::sync::oneshot;
use tokio::time::{Instant, sleep_until};
use tracing::{info, warn};

use super::acks::Acks;
use super::log::{EventLog, wire_bytes};
use super::moves::Reply;
use super::{Registry, Request, mint, rejected, unsupported};
use crate::lua::LuaHost;
use crate::projection::saturate;
use crate::services::commands::split;

/// How long the windows of a session stay as they were told. Whatever changes meanwhile is
/// told once after that, as it is by then. Flashes keep the same pace.
const PACE: Duration = Duration::from_millis(50);
/// How many changes wait for nothing once the plugin read a batch or opened a window. It sets
/// the config, the lines and the cursor one after the other, and each may be told alone.
const AT_ONCE: u8 = 3;
const MAX_WINDOWS: usize = 32;
/// What the lines of one window may take on the wire.
const MAX_BYTES: usize = 1024 * 1024;
const NO_SUCH_COMMAND: &str = "no plugin has a command that runs as typed";

/// The plugins of a host whose clients draw their windows, see [`HostParams::ui`].
///
/// [`HostParams::ui`]: super::HostParams::ui
pub struct PluginUi {
    pub(super) shown: UnboundedReceiver<UiAction>,
    pub(super) commands: LuaCommandReader,
}

impl PluginUi {
    /// `None` when somebody else took it.
    pub fn of(plugins: &mut PluginHost) -> Option<Self> {
        Some(Self {
            shown: plugins.take_ui_action_rx()?,
            commands: plugins.command_reader(),
        })
    }
}

/// A window that is for no session here is dropped, and so it reads as closed.
pub(super) async fn route(mut shown: UnboundedReceiver<UiAction>, registry: Weak<Registry>) {
    while let Some(action) = shown.recv().await {
        let session = match &action {
            UiAction::OpenWin { session, .. } | UiAction::FlashFor { session, .. } => *session,
            UiAction::CommandDone { session, .. } => Some(*session),
            _ => None,
        };
        let requests = session.and_then(|session| registry.upgrade()?.requests_of(session));
        if let Some(requests) = requests {
            let _ = requests.send(Request::Shown(Box::new(action)));
        } else if let UiAction::FlashFor { text, .. } = action {
            info!("{text}");
        }
    }
}

/// A command whose ack comes later than those of the commands behind it.
struct Late {
    key: CommandKey,
    /// More than one once the command was sent again.
    replies: Vec<Reply>,
}

impl Late {
    fn new(key: CommandKey) -> Self {
        Self {
            key,
            replies: Vec::new(),
        }
    }

    fn answer(self, acks: &mut Acks, ack: CommandAck) {
        for reply in self.replies {
            let _ = reply.send(Ok(ack.clone()));
        }
        acks.keep(self.key, ack);
    }
}

/// A command of a plugin whose handler runs.
struct Run {
    late: Late,
    by: SubscriptionId,
}

/// The keys of one command.
struct Batch {
    late: Late,
    unread: VecDeque<WinEvent>,
    count: u32,
}

impl Batch {
    fn answer(self, acks: &mut Acks) {
        let ack = CommandAck::Took { count: self.count };
        self.late.answer(acks, ack);
    }
}

/// The windows of one session.
pub(super) struct Windows {
    lua: LuaHost,
    commands: LuaCommandReader,
    chat: MakiId,
    /// Who told the size of its terminal.
    screens: HashSet<SubscriptionId>,
    open: Vec<Window>,
    /// The newest for each receiver that is not told yet.
    flashes: Vec<(Option<SubscriptionId>, String)>,
    runs: Vec<Run>,
    /// Apart from the session's own, or keys would push out the ack of a prompt.
    acks: Acks,
    /// Rings when the lines of a window change.
    waker: UiWaker,
    quiet_until: Instant,
    /// Of [`AT_ONCE`], what is left.
    at_once: u8,
}

impl Windows {
    pub(super) fn new(lua: LuaHost, commands: LuaCommandReader, chat: MakiId) -> Self {
        Self {
            lua,
            commands,
            chat,
            screens: HashSet::new(),
            open: Vec::new(),
            flashes: Vec::new(),
            runs: Vec::new(),
            acks: Acks::default(),
            waker: UiWaker::default(),
            quiet_until: Instant::now(),
            at_once: 0,
        }
    }

    /// `offered` with the commands of plugins, but for those whose name it has already.
    pub(super) fn beside(&self, mut offered: Vec<CommandInfo>) -> Vec<CommandInfo> {
        let mut commands = self.commands.load().commands.clone();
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
                hint: (command.max_args > 0).then(String::new),
                plugin: true,
            });
        }
        offered
    }

    /// `None` leaves the ack to [`Self::wait`]. A command sent again does nothing more.
    pub(super) fn command(
        &mut self,
        by: SubscriptionId,
        key: CommandKey,
        input: UiInput,
        log: &mut EventLog,
    ) -> Result<Option<CommandAck>, ApiError> {
        if let Some(resent) = self.acks.resend(&key) {
            return Ok(Some(resent));
        }
        if self.late().any(|late| late.key == key) {
            return Ok(None);
        }
        let mut ack = CommandAck::Accepted;
        match input {
            UiInput::Screen { cols, rows } => {
                self.lua.set_screen(&by, Some((cols, rows)));
                self.screens.insert(by);
            }
            UiInput::Keys {
                win: Some(win),
                keys,
            } => {
                let unread: VecDeque<_> =
                    keys.into_iter().map(key_event).collect::<Result<_, _>>()?;
                if let Some(window) = self.shown_to(&by, &win)
                    && !unread.is_empty()
                {
                    window.typed.push_back(Batch {
                        late: Late::new(key),
                        unread,
                        count: 0,
                    });
                    window.feed();
                    return Ok(None);
                }
                ack = CommandAck::Took { count: 0 };
            }
            UiInput::Resize { win, width, height } => {
                if let Some(window) = self.shown_to(&by, &win) {
                    let _ = window.events.send(WinEvent::Resize { width, height });
                }
            }
            UiInput::Close { win } => {
                if let Some(window) = self.shown_to(&by, &win) {
                    window.is_over = true;
                }
                self.settle(log);
            }
            UiInput::Run { line } => {
                self.run(by, key, &line)?;
                return Ok(None);
            }
            // Nothing here opens a list, asks a client or tells of keys yet.
            UiInput::Keys { win: None, .. }
            | UiInput::Focus { .. }
            | UiInput::Pick { .. }
            | UiInput::Reply { .. } => return Err(unsupported(feature::UI)),
        }
        self.acks.keep(key, ack.clone());
        Ok(Some(ack))
    }

    /// Answers `reply` with the ack of `key`, once there is one. Hands it back when `key`
    /// does not wait here.
    pub(super) fn wait(&mut self, key: &CommandKey, reply: Reply) -> Option<Reply> {
        match self.late().find(|late| late.key == *key) {
            Some(late) => late.replies.push(reply),
            None => return Some(reply),
        }
        None
    }

    fn late(&mut self) -> impl Iterator<Item = &mut Late> {
        let batches = self.open.iter_mut().flat_map(|window| &mut window.typed);
        let runs = self.runs.iter_mut().map(|run| &mut run.late);
        batches.map(|batch| &mut batch.late).chain(runs)
    }

    fn shown_to(&mut self, client: &SubscriptionId, win: &WinId) -> Option<&mut Window> {
        let mut open = self.open.iter_mut();
        open.find(|window| window.win == *win && window.to.as_ref().is_none_or(|to| to == client))
    }

    fn run(&mut self, by: SubscriptionId, key: CommandKey, line: &str) -> Result<(), ApiError> {
        let known = self.commands.load();
        let typed = split(line).and_then(|(name, args)| {
            let is_named = |known: &&LuaCommandInfo| bare_name(known).eq_ignore_ascii_case(name);
            let command = known.commands.iter().find(is_named)?;
            (args.split_whitespace().count() <= command.max_args).then_some((command, args))
        });
        let (command, args) =
            typed.ok_or_else(|| rejected(RejectCode::CommandUsage, NO_SUCH_COMMAND))?;
        let caller = CommandCaller {
            session: self.chat,
            client: Arc::from(by.0.as_str()),
            run: Arc::from(key.0.as_str()),
        };
        self.lua.run_command(caller, command, args);
        let late = Late::new(key);
        self.runs.push(Run { late, by });
        Ok(())
    }

    fn end_runs(&mut self, is_over: impl Fn(&Run) -> bool) {
        for run in self.runs.extract_if(.., |run| is_over(run)) {
            run.late.answer(&mut self.acks, CommandAck::Accepted);
        }
    }

    pub(super) fn show(&mut self, action: UiAction, log: &mut EventLog) {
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
                let to = client.map(subscription);
                if !self.has_room(to.as_ref(), focus) || !fits(&lines) {
                    let _ = event_tx.send(WinEvent::Close);
                    return;
                }
                let win = WinId(mint());
                let opened = UiEvent::Open {
                    win: win.clone(),
                    to: to.clone(),
                    focus,
                    keys: keys.iter().map(Key::notation).collect(),
                    config: config.clone(),
                    lines,
                    cursor: None,
                };
                tell(log, opened);
                if focus && let Some(opener) = &to {
                    self.end_runs(|run| run.by == *opener);
                }
                self.open.push(Window {
                    win,
                    to,
                    config,
                    cursor: None,
                    buf,
                    commands: cmd_rx,
                    has_read: false,
                    has_news: false,
                    is_over: false,
                    events: event_tx,
                    typed: VecDeque::new(),
                    receipt: None,
                });
                self.hurry();
            }
            UiAction::FlashFor { client, text, .. } => {
                let to = client.map(subscription);
                self.flashes.retain(|(other, _)| *other != to);
                self.flashes.push((to, text));
            }
            UiAction::CommandDone { run: done, .. } => {
                self.end_runs(|run| run.late.key.0 == *done);
            }
            _ => {}
        }
    }

    /// Whether one more window for `to` may open. One with `focus` waits for keys, so there
    /// has to be somebody who can type them.
    fn has_room(&self, to: Option<&SubscriptionId>, focus: bool) -> bool {
        let is_drawn = match to {
            Some(client) => self.screens.contains(client),
            None => !focus || !self.screens.is_empty(),
        };
        let has_room = self.open.len() < MAX_WINDOWS;
        if is_drawn && !has_room {
            warn!(
                limit = MAX_WINDOWS,
                "too many plugin windows, closed the new one"
            );
        }
        is_drawn && has_room
    }

    /// What comes next is what the user waits for.
    fn hurry(&mut self) {
        self.quiet_until = Instant::now();
        self.at_once = AT_ONCE;
    }

    /// Resolves once there is something to [`Self::hear`]. A plugin that never stops writing
    /// is heard once per [`PACE`], so it keeps the session from nothing.
    pub(super) async fn heard(&mut self) {
        let Self {
            open,
            flashes,
            waker,
            quiet_until,
            ..
        } = self;
        let is_quiet = Instant::now() < *quiet_until;
        if !is_quiet && !flashes.is_empty() {
            return;
        }
        let news = poll_fn(|cx| {
            let has_news = open.iter_mut().any(|window| window.poll(cx, is_quiet));
            if has_news {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        });
        tokio::select! {
            () = news => {}
            () = sleep_until(*quiet_until), if is_quiet => {}
            () = waker.woken(), if !is_quiet => {}
        }
    }

    pub(super) fn hear(&mut self, log: &mut EventLog) {
        let mut open = self.open.iter_mut();
        if open.any(|window| mem::take(&mut window.has_read)) {
            self.hurry();
        }
        if Instant::now() >= self.quiet_until {
            let mut has_news = !self.flashes.is_empty();
            for (to, text) in self.flashes.drain(..) {
                tell(log, UiEvent::Flash { to, text });
            }
            for window in &mut self.open {
                has_news |= window.look(log);
            }
            if has_news {
                self.at_once = self.at_once.saturating_sub(1);
            }
            if has_news && self.at_once == 0 {
                self.quiet_until = Instant::now() + PACE;
            }
        }
        self.settle(log);
    }

    /// Closes the windows that are over and hands on what was typed into the others.
    fn settle(&mut self, log: &mut EventLog) {
        for window in self.open.extract_if(.., |window| window.is_over) {
            window.close(log, &mut self.acks);
        }
        for window in &mut self.open {
            if let Some(read) = window.read_batch() {
                read.answer(&mut self.acks);
            }
            window.feed();
        }
    }

    /// `client` is gone for good, and its windows go with it.
    pub(super) fn left(&mut self, client: &SubscriptionId, log: &mut EventLog) {
        if self.screens.remove(client) {
            self.lua.set_screen(client, None);
        }
        for window in &mut self.open {
            window.is_over |= window.to.as_ref() == Some(client);
        }
        self.settle(log);
    }

    /// The session is over.
    pub(super) fn end(&mut self, log: &mut EventLog) {
        for client in mem::take(&mut self.screens) {
            self.lua.set_screen(&client, None);
        }
        for window in &mut self.open {
            window.is_over = true;
        }
        self.settle(log);
    }
}

struct Window {
    win: WinId,
    to: Option<SubscriptionId>,
    config: FloatConfig,
    /// Where the plugin put it since the last look.
    cursor: Option<u32>,
    buf: BufWatch,
    commands: UnboundedReceiver<WinCommand>,
    /// The plugin read the last key of a batch since the last look.
    has_read: bool,
    has_news: bool,
    is_over: bool,
    events: UnboundedSender<WinEvent>,
    typed: VecDeque<Batch>,
    /// Goes off once the plugin read the key it was handed last.
    receipt: Option<oneshot::Receiver<()>>,
}

impl Window {
    fn poll(&mut self, cx: &mut Context<'_>, is_quiet: bool) -> bool {
        if let Some(receipt) = &mut self.receipt
            && let Poll::Ready(read) = receipt.poll_unpin(cx)
        {
            self.receipt = None;
            self.count(read.is_ok());
            // Each key of a long paste told on its own would be more than a client can follow.
            let batch = self.typed.front();
            self.has_read |= batch.is_none_or(|batch| batch.unread.is_empty());
            return true;
        }
        if is_quiet {
            return false;
        }
        let Poll::Ready(command) = self.commands.poll_recv(cx) else {
            return false;
        };
        self.obey(command);
        true
    }

    fn obey(&mut self, command: Option<WinCommand>) {
        self.has_news = true;
        match command {
            Some(WinCommand::SetConfig(patch)) => self.config.apply_patch(patch),
            Some(WinCommand::SetVisible(visible)) => self.config.visible = visible,
            Some(WinCommand::SetCursor(line)) => self.cursor = Some(saturate(line)),
            Some(WinCommand::Close) | None => self.is_over = true,
        }
    }

    /// Tells what changed since the last look, and answers whether the plugin did anything.
    /// Its commands come first: it writes lines before it puts the cursor on one of them, so
    /// the lines are never older than the cursor.
    fn look(&mut self, log: &mut EventLog) -> bool {
        while let Ok(command) = try_recv(&mut self.commands) {
            self.obey(Some(command));
        }
        let lines = self.buf.changed().map(|written| written.lines);
        self.is_over |= lines.as_ref().is_some_and(|lines| !fits(lines));
        let has_news = mem::take(&mut self.has_news) || lines.is_some();
        if has_news
            && !self.is_over
            && let Some(change) = self.change(lines, &log.view.ui)
        {
            tell(log, change);
        }
        has_news
    }

    fn change(
        &mut self,
        lines: Option<Arc<Vec<SnapshotLine>>>,
        told: &[OpenWindow],
    ) -> Option<UiEvent> {
        let told = told.iter().find(|told| told.win == self.win)?;
        let config = (self.config != told.config).then(|| self.config.clone());
        let body = lines.and_then(|lines| splice(&told.lines, &lines));
        let cursor = self.cursor.take();
        let has_moved = cursor.is_some() && cursor != told.cursor;
        (config.is_some() || body.is_some() || has_moved).then(|| UiEvent::Change {
            win: self.win.clone(),
            config,
            body,
            cursor,
        })
    }

    /// Hands the plugin the next key once it read the last. So when the window closes there
    /// is one at most to take back.
    fn feed(&mut self) {
        if self.receipt.is_some() {
            return;
        }
        let Some(event) = self
            .typed
            .front_mut()
            .and_then(|batch| batch.unread.pop_front())
        else {
            return;
        };
        let (taken, receipt) = oneshot::channel();
        let event = Box::new(event);
        let _ = self.events.send(WinEvent::Typed { event, taken });
        self.receipt = Some(receipt);
    }

    /// A key that comes back unread says that the plugin let go of the window.
    fn count(&mut self, is_read: bool) {
        match self.typed.front_mut() {
            Some(batch) if is_read => batch.count += 1,
            _ => self.is_over = true,
        }
    }

    /// The oldest batch, once the plugin read all of it.
    fn read_batch(&mut self) -> Option<Batch> {
        let is_read = self.receipt.is_none() && self.typed.front()?.unread.is_empty();
        if is_read {
            self.typed.pop_front()
        } else {
            None
        }
    }

    fn close(mut self, log: &mut EventLog, acks: &mut Acks) {
        if let Some(mut receipt) = self.receipt.take() {
            // From here on the plugin does not get the key, unless it read it before.
            receipt.close();
            self.count(receipt.try_recv().is_ok());
        }
        let _ = self.events.send(WinEvent::Close);
        tell(log, UiEvent::Close { win: self.win });
        for batch in self.typed {
            batch.answer(acks);
        }
    }
}

fn tell(log: &mut EventLog, event: UiEvent) {
    log.publish(None, None, SessionEvent::Ui(event));
}

fn subscription(client: Arc<str>) -> SubscriptionId {
    SubscriptionId(client.to_string())
}

fn bare_name(command: &LuaCommandInfo) -> &str {
    let name = &*command.name;
    name.strip_prefix(COMMAND_PREFIX).unwrap_or(name)
}

fn key_event(key: UiKey) -> Result<WinEvent, ApiError> {
    match key {
        UiKey::Key(lhs) => Key::parse(&lhs)
            .map(|key| WinEvent::Key { key })
            .map_err(|why| rejected(RejectCode::InvalidValue, &why)),
        UiKey::Paste(text) => Ok(WinEvent::Paste { text }),
    }
}

fn fits(lines: &[SnapshotLine]) -> bool {
    let bytes = wire_bytes(&lines);
    let fits = bytes <= MAX_BYTES;
    if !fits {
        warn!(
            bytes,
            limit = MAX_BYTES,
            "a plugin window has too much text, closed it"
        );
    }
    fits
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
    use std::iter;
    use std::pin::pin;

    use futures::StreamExt;
    use futures::future::join;
    use maki_agent::SharedBuf;
    use maki_agent::tools::ToolRegistry;
    use maki_config::PluginsConfig;
    use maki_lua::{EventHandle, Interaction, NO_EDITOR_MSG, NO_UI_ERR};
    use maki_protocol::{
        AskKinds, BackgroundMode, CancelTarget, ClientInfo, ClientKind, Command, ExcludedTools,
        OpenSession, Policy, PromptInput, QuestionMode, SessionApi, SessionId, StartConfig,
        Subscriber, UiAnswer, UiCallId,
    };
    use maki_providers::test_support::isolated_home;
    use maki_storage::StateDir;
    use serde_json::json;
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::sync::mpsc::unbounded_channel;
    use tokio::task::yield_now;
    use tokio::time;

    use super::*;
    use crate::host::{HostParams, HostSettings, LocalHost};
    use crate::testing::{ScriptedProvider, ScriptedStack, Turn, Watch};

    const PLUGIN: &str = "asks";
    const MEMORY: &str = "memory";
    const RUN_MEMORY: &str = "/memory";
    const ALPHA: &str = "alpha.md";
    const BETA: &str = "beta.md";
    const CTRL_D: &str = "<C-d>";
    const ESC: &str = "<Esc>";
    const ENTER: &str = "<CR>";
    const ASK: &str = "/ask";
    const PARKS: &str = "/parks";
    const HANGS: &str = "/hangs";
    const LISTS: &str = "/lists";
    const EDITS: &str = "/edits";
    const PARKED: &str = "parked";
    const ENTERED_AB: &str = "entered ab";
    const CLOSED_UNREAD: &str = "closed after ";
    const ON_SCREEN: &str = "on 100x30";
    const SCREEN: (u16, u16) = (100, 30);
    /// More than the few that go out at once.
    const MANY: usize = 10;
    const REPLY: &str = "done";
    const CLIENT: &str = "ui-tests";
    const HANG_GUARD: Duration = Duration::from_secs(60);
    const HUNG: &str = "the test hung: what it waited for never came";
    const CLOSED_ONCE: &str = "each window closes once";
    const NO_WINDOW: &str = "the plugin has a window open";
    const HELD_UP: &str = "a command waited for the handler of another";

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
    local _, err = maki.session.list()
    maki.ui.flash(err)
  end,
})
maki.api.register_command({ name = "/edits", handler = function() maki.ui.open_editor("a") end })
"#;

    struct Rig {
        host: LocalHost,
        plugins: PluginHost,
        session: SessionId,
        _cwd: TempDir,
        _state: TempDir,
    }

    impl Rig {
        /// Without a wire and a folder of its own, as nothing here may depend on one.
        async fn new(turns: Vec<Turn>, has_plugin_ui: bool) -> Self {
            let (cwd, state) = (TempDir::new().unwrap(), TempDir::new().unwrap());
            let registry = Arc::new(ToolRegistry::new());
            let mut plugins =
                PluginHost::start(Arc::clone(&registry), Interaction::Clients, true).unwrap();
            let memory = PluginsConfig {
                enabled: true,
                names: vec![MEMORY.into()],
                packages: Vec::new(),
                opts: HashMap::new(),
            };
            plugins.load_builtins(&memory).unwrap();
            plugins.load_source(PLUGIN, ASKS).unwrap();
            let stack = ScriptedStack::with_registry(ScriptedProvider::new(turns), registry);
            let storage = StateDir::from_path(state.path().to_path_buf());
            let host = LocalHost::new(HostParams {
                lua: Some(LuaHost::shared(plugins.event_handle())),
                ui: PluginUi::of(&mut plugins),
                settings: HostSettings {
                    has_plugin_ui,
                    rebind_grace: Duration::ZERO,
                    ..HostSettings::default()
                },
                ..HostParams::new(Arc::new(stack), storage)
            });
            let open = OpenSession::New {
                id: None,
                cwd: cwd.path().to_path_buf(),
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
                _cwd: cwd,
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
        let win = Some(win.clone());
        UiInput::Keys { win, keys }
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
        let is_open = |event: &&UiEvent| matches!(event, UiEvent::Open { .. });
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

        let list = rig.open(&mut watch, RUN_MEMORY).await;
        assert_eq!(focused(&watch).unwrap().to.as_ref(), Some(&me));
        let shows = |watch: &Watch, note: &str| {
            focused(watch).is_some_and(|window| text(window).contains(note))
        };
        until(&mut watch, |watch| {
            shows(watch, ALPHA) && shows(watch, BETA)
        })
        .await;

        let filtered = rig.ui(&me, keys(&list, &["b", "e", "t"])).await;
        assert_eq!(filtered, took(3));
        until(&mut watch, |watch| {
            shows(watch, BETA) && !shows(watch, ALPHA)
        })
        .await;

        assert_eq!(rig.ui(&me, keys(&list, &[CTRL_D; 2])).await, took(2));
        until(&mut watch, |watch| {
            shows(watch, ALPHA) && !shows(watch, BETA)
        })
        .await;
        let left = focused(&watch).unwrap().win.clone();
        assert_ne!(left, list);

        assert_eq!(rig.ui(&me, keys(&left, &[ESC])).await, took(1));
        until(&mut watch, |watch| focused(watch).is_none()).await;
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
    #[test_case("/lists a b" ; "with_too_many_arguments")]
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

    /// Nobody answers for the sessions or has an editor yet, so the plugin must not wait, and
    /// who asked hears why nothing happens.
    #[test_case(LISTS, NO_UI_ERR ; "sessions")]
    #[test_case(EDITS, NO_EDITOR_MSG ; "an_editor")]
    #[tokio::test]
    async fn what_no_client_answers_fails_with_a_word(line: &str, told: &str) {
        let rig = Rig::new(Vec::new(), true).await;
        let mut watch = rig.drawing().await;
        let me = watch.id.clone();
        let ran = rig.ui(&me, run(line)).await;
        assert_eq!(ran, Ok(CommandAck::Accepted));
        until(&mut watch, |watch| flashed(watch, &me, told)).await;
    }

    #[tokio::test]
    async fn the_settings_say_whether_plugins_have_a_ui() {
        let rig = Rig::new(Vec::new(), false).await;
        let watch = rig.watch().await;
        assert!(watch.view.commands.iter().all(|command| !command.plugin));
        let refused = rig.ui(&watch.id, run(ASK)).await;
        assert_eq!(refused, Err(unsupported(feature::UI)));
    }

    fn answered() -> UiInput {
        UiInput::Reply {
            call: UiCallId(mint()),
            answer: UiAnswer::Done,
        }
    }

    /// A client that took silence for an answer would wait for the plugin.
    #[test_case(UiInput::Keys { win: None, keys: vec![UiKey::Key(CTRL_D.into())] } ; "a_key_for_no_window")]
    #[test_case(UiInput::Focus { task: None } ; "what_is_on_screen")]
    #[test_case(answered() ; "an_answer")]
    #[tokio::test]
    async fn what_the_host_has_no_use_for_yet_is_refused(input: UiInput) {
        let rig = Rig::new(Vec::new(), true).await;
        let watch = rig.drawing().await;
        let refused = rig.ui(&watch.id, input).await;
        assert_eq!(refused, Err(unsupported(feature::UI)));
    }

    /// One window without a plugin behind it, so the clock and each step are the test's.
    struct Bare {
        windows: Windows,
        log: EventLog,
        buf: Arc<SharedBuf>,
        _commands: UnboundedSender<WinCommand>,
        events: UnboundedReceiver<WinEvent>,
    }

    impl Bare {
        fn new() -> Self {
            let lua = LuaHost::shared(EventHandle::disconnected_for_test());
            let commands = LuaCommandReader::empty();
            let mut windows = Windows::new(lua, commands, MakiId::generate());
            let mut log = EventLog::new(&HostSettings::default(), unbounded_channel().0);
            let (buf, commands, events) = open_bare(&mut windows, &mut log);
            Self {
                windows,
                log,
                buf,
                _commands: commands,
                events,
            }
        }

        fn write(&mut self, text: String) {
            self.buf.set_lines(vec![SnapshotLine::plain(text)]);
            self.hear();
        }

        fn hear(&mut self) {
            while self.windows.heard().now_or_never().is_some() {
                self.windows.hear(&mut self.log);
            }
        }

        fn flash(&mut self, text: String) {
            let flash = UiAction::FlashFor {
                session: None,
                client: None,
                text,
            };
            self.windows.show(flash, &mut self.log);
            self.hear();
        }

        fn shown(&self) -> String {
            text(&self.log.view.ui[0])
        }

        fn input(&mut self, input: UiInput) -> Option<CommandAck> {
            let (by, key) = (SubscriptionId(CLIENT.into()), CommandKey(mint()));
            let acked = self.windows.command(by, key, input, &mut self.log);
            acked.unwrap()
        }

        /// Types a key, and hands out what the plugin would tell as it reads it.
        fn typed(&mut self) -> oneshot::Sender<()> {
            let win = self.log.view.ui[0].win.clone();
            assert_eq!(self.input(keys(&win, &["a"])), None);
            self.handed()
        }

        fn handed(&mut self) -> oneshot::Sender<()> {
            match self.events.try_recv() {
                Ok(WinEvent::Typed { taken, .. }) => taken,
                _ => panic!("{HUNG}"),
            }
        }
    }

    type Ends = (
        Arc<SharedBuf>,
        UnboundedSender<WinCommand>,
        UnboundedReceiver<WinEvent>,
    );

    fn open_bare(windows: &mut Windows, log: &mut EventLog) -> Ends {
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
        windows.show(opened, log);
        (buf, commands, events)
    }

    #[tokio::test(start_paused = true)]
    async fn changes_keep_a_pace_but_the_answer_to_a_key_does_not() {
        let mut bare = Bare::new();
        for nth in 1..=AT_ONCE {
            bare.write(nth.to_string());
        }
        bare.write(ALPHA.into());
        assert_eq!(bare.shown(), AT_ONCE.to_string());

        bare.typed().send(()).unwrap();
        bare.write(BETA.into());
        assert_eq!(bare.shown(), BETA);

        for nth in 0..=AT_ONCE {
            bare.write(nth.to_string());
        }
        bare.write(ALPHA.into());
        assert_ne!(bare.shown(), ALPHA);
        time::advance(PACE).await;
        bare.write(REPLY.into());
        assert_eq!(bare.shown(), REPLY);
    }

    /// One change for each would drop every client that is not as fast.
    #[tokio::test(start_paused = true)]
    async fn the_keys_of_a_long_batch_are_not_told_one_by_one() {
        let mut bare = Bare::new();
        let win = bare.log.view.ui[0].win.clone();
        assert_eq!(bare.input(keys(&win, &["a"; MANY])), None);
        let mut shown = Vec::new();
        for nth in 1..=MANY {
            bare.handed().send(()).unwrap();
            bare.write(nth.to_string());
            shown.push(bare.shown());
            yield_now().await;
        }
        shown.dedup();
        assert_eq!(shown.len(), usize::from(AT_ONCE) + 1, "{shown:?}");
        assert_eq!(shown.last(), Some(&MANY.to_string()));
    }

    #[tokio::test(start_paused = true)]
    async fn flashes_keep_the_pace_and_the_newest_is_told() {
        let mut bare = Bare::new();
        let mut client = bare.log.attach(subscriber(), None, None);
        for nth in 1..=MANY {
            bare.flash(nth.to_string());
            yield_now().await;
        }
        time::advance(PACE).await;
        bare.hear();

        let told = iter::from_fn(|| client.events.next().now_or_never().flatten());
        let flashes: Vec<String> = told
            .filter_map(|told| match told.event {
                SessionEvent::Ui(UiEvent::Flash { text, .. }) => Some(text),
                _ => None,
            })
            .collect();
        let first = (1..=usize::from(AT_ONCE)).map(|nth| nth.to_string());
        let expected: Vec<String> = first.chain([MANY.to_string()]).collect();
        assert_eq!(flashes, expected);
    }

    /// The client gives the key to somebody else, so no plugin may get it as well.
    #[tokio::test]
    async fn a_key_of_a_closed_window_is_taken_back() {
        let mut bare = Bare::new();
        let taken = bare.typed();
        let win = bare.log.view.ui[0].win.clone();
        bare.input(UiInput::Close { win });
        assert_eq!(taken.send(()), Err(()));
        assert!(matches!(bare.events.try_recv(), Ok(WinEvent::Close)));
    }

    #[tokio::test]
    async fn a_window_with_too_much_text_closes() {
        let mut bare = Bare::new();
        bare.write(REPLY.repeat(MAX_BYTES / REPLY.len()));
        assert!(bare.log.view.ui.is_empty());
        assert!(matches!(bare.events.try_recv(), Ok(WinEvent::Close)));
    }

    #[tokio::test]
    async fn one_window_too_many_opens_closed() {
        let mut bare = Bare::new();
        let mut opened: Vec<_> = (0..MAX_WINDOWS)
            .map(|_| open_bare(&mut bare.windows, &mut bare.log))
            .collect();
        assert_eq!(bare.log.view.ui.len(), MAX_WINDOWS);
        let (_, _, events) = opened.last_mut().unwrap();
        assert!(matches!(events.try_recv(), Ok(WinEvent::Close)));
    }
}
