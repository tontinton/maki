//! Floats on both ends of the wire. The host keeps each plugin window by
//! `WinId` and each buffer a window shows by `BufId`, as neovim does, so one
//! buffer can show in several windows. It diffs a buffer into one
//! `BufLines` for every client showing it, and hands client input to the
//! plugin's `recv`. [`FloatIntake`] is the in-process client. It folds each
//! request into what `FloatManager` draws, right as the host makes it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use maki_agent::{BufWatch, SharedBuf, SnapshotLine, UiWaker};
use maki_protocol::{
    BufId, FloatOptions, FloatPatch, SessionId, StyledLine, SubscriptionId, UiEvent, UiRequest,
    WinId,
};
use maki_storage::id::MakiId;
use tokio::runtime::Handle;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use super::buf::{buf_id, next_buf_id};
use super::calls;
use super::wire::{
    Routed, UiTarget, config_patch, float_config, lines_patch, snapshot_line, styled_line,
};
use crate::api::util::command::{FloatConfig, UiAction, WinCommand, WinEvent};
use crate::key::Key;

static NEXT_WIN: AtomicU32 = AtomicU32::new(1);

fn next_win_id() -> WinId {
    WinId(NEXT_WIN.fetch_add(1, Ordering::Relaxed))
}

/// A client's end of plugin floats. It takes the host's requests in the
/// order the host makes them, under the float table's lock, so it never
/// blocks, calls back into the table or touches Lua.
pub(crate) trait FloatClient: Send {
    /// False when the client did not take {routed}: it is gone, or it cannot
    /// show the window {routed} opens.
    fn take(&mut self, routed: Routed) -> bool;

    fn is_attached(&self) -> bool;
}

struct Window {
    buf: BufId,
    session: Option<SessionId>,
    to: UiTarget,
    events: UnboundedSender<WinEvent>,
}

/// A buffer a window shows, and the lines its clients last got.
struct Shown {
    watch: BufWatch,
    sent: Arc<Vec<SnapshotLine>>,
}

#[derive(Default)]
struct FloatState {
    windows: HashMap<WinId, Window>,
    bufs: HashMap<BufId, Shown>,
    client: Option<Box<dyn FloatClient>>,
}

impl FloatState {
    /// Every request goes out here, under the table lock, so each client
    /// gets them in the order the host made them. With one path nothing can
    /// overtake: the lines `send` flushes stay ahead of the cursor set after
    /// them, and a plugin's close reaches the in-process window before the
    /// next key does.
    fn route(&mut self, to: UiTarget, request: UiRequest) -> bool {
        self.client
            .as_mut()
            .is_some_and(|client| client.take(Routed { to, request }))
    }

    fn is_attached(&self) -> bool {
        self.client
            .as_ref()
            .is_some_and(|client| client.is_attached())
    }

    /// Every client with a window on {buf}, once each.
    fn audience(&self, buf: BufId) -> Vec<UiTarget> {
        let mut audience = Vec::new();
        for window in self.windows.values().filter(|window| window.buf == buf) {
            if window.to == UiTarget::Every {
                return vec![UiTarget::Every];
            }
            if !audience.contains(&window.to) {
                audience.push(window.to.clone());
            }
        }
        audience
    }

    /// Sends what changed in {buf} since its clients last heard to every
    /// client showing it, as one `BufLines` however many writes it took.
    fn flush(&mut self, buf: BufId) {
        let Some(shown) = self.bufs.get_mut(&buf) else {
            return;
        };
        let Some(snapshot) = shown.watch.changed() else {
            return;
        };
        let patch = lines_patch(buf, &shown.sent, &snapshot.lines);
        shown.sent = snapshot.lines;
        let Some(request) = patch else {
            return;
        };
        let mut audience = self.audience(buf);
        let Some(last) = audience.pop() else {
            return;
        };
        for to in audience {
            self.route(to, request.clone());
        }
        self.route(last, request);
    }

    fn flush_all(&mut self) {
        let bufs: Vec<BufId> = self.bufs.keys().copied().collect();
        for buf in bufs {
            self.flush(buf);
        }
    }

    /// Sends {request} about {win} to its client after the lines its buffer
    /// changed since the last send, so a cursor set after new lines lands on
    /// them rather than on the old ones.
    fn send(&mut self, win: WinId, request: UiRequest) -> bool {
        let Some(window) = self.windows.get(&win) else {
            return false;
        };
        let (buf, to) = (window.buf, window.to.clone());
        self.flush(buf);
        self.route(to, request)
    }

    /// Closes {win} for every client. Its plugin's `recv` hears the close it
    /// may be parked on. No lines go first: nothing reads them there.
    fn close(&mut self, win: WinId) {
        let Some(window) = self.windows.remove(&win) else {
            return;
        };
        let _ = window.events.send(WinEvent::Close);
        self.forget_unshown(window.buf);
        self.route(UiTarget::Every, UiRequest::FloatClose { win });
    }

    fn forget_unshown(&mut self, buf: BufId) {
        if !self.windows.values().any(|window| window.buf == buf) {
            self.bufs.remove(&buf);
        }
    }

    /// The client is gone, and every window with it, so a plugin parked in
    /// `recv` gets `nil` as it did when the UI dropped its end of the window.
    fn detach(&mut self) {
        self.windows.clear();
        self.bufs.clear();
        self.client = None;
    }
}

struct FloatTable {
    state: Mutex<FloatState>,
    /// Rung by every buffer a window shows, so one pump serves them all.
    changed: UiWaker,
}

impl FloatTable {
    fn lock(&self) -> MutexGuard<'_, FloatState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Ends the pump, which only holds the table weakly.
impl Drop for FloatTable {
    fn drop(&mut self) {
        self.changed.wake();
    }
}

/// The host end of every plugin window. Lua owns clones (each window handle
/// holds one), so nothing here touches the VM, and the lock is never held
/// across a Lua call.
#[derive(Clone)]
pub(crate) struct Floats(Arc<FloatTable>);

impl Floats {
    /// No client: every window is closed at open.
    pub fn headless() -> Self {
        Self::with(|_| None)
    }

    /// The in-process TUI as the client: windows it opens go to the event
    /// loop on {actions}, and {waker} wakes it for every other change.
    pub fn in_process(actions: UnboundedSender<UiAction>, waker: UiWaker) -> Self {
        let floats = Self::with(|table| {
            let client: Box<dyn FloatClient> =
                Box::new(FloatIntake::new(table, actions.clone(), waker));
            Some(client)
        });
        if let Ok(runtime) = Handle::try_current() {
            let table = Arc::downgrade(&floats.0);
            runtime.spawn(pump(table, floats.0.changed.clone(), actions));
        }
        floats
    }

    fn with(client: impl FnOnce(Weak<FloatTable>) -> Option<Box<dyn FloatClient>>) -> Self {
        Self(Arc::new_cyclic(|table| FloatTable {
            state: Mutex::new(FloatState {
                client: client(table.clone()),
                ..FloatState::default()
            }),
            changed: UiWaker::default(),
        }))
    }

    /// Opens a window on {buf} for {to}, and returns its id and where its
    /// input arrives. Opening a buffer again opens another window on it.
    /// Without a client, or once it is gone, the receiver is closed at once,
    /// so the plugin's `recv` returns `nil`.
    pub fn open(
        &self,
        buf: &Arc<SharedBuf>,
        to: UiTarget,
        session: Option<SessionId>,
        focus: bool,
        options: FloatOptions,
    ) -> (WinId, UnboundedReceiver<WinEvent>) {
        let win = next_win_id();
        let (events, rx) = unbounded_channel();
        let mut state = self.0.lock();
        if !state.is_attached() {
            return (win, rx);
        }
        let id = buf_id(buf);
        state.flush(id);
        let shown = state.bufs.entry(id).or_insert_with(|| {
            buf.wake_on_change(&self.0.changed);
            let sent = buf.read();
            let watch = BufWatch::new(Arc::clone(buf));
            Shown { watch, sent }
        });
        let lines = shown.sent.iter().map(styled_line).collect();
        let request = UiRequest::FloatOpen {
            win,
            buf: id,
            session: session.clone(),
            focus,
            options,
            lines,
        };
        if state.route(to.clone(), request) {
            let window = Window {
                buf: id,
                session,
                to,
                events,
            };
            state.windows.insert(win, window);
        } else {
            state.forget_unshown(id);
        }
        (win, rx)
    }

    /// Sends {request} about {win} to the client it opened for. False once
    /// the window is gone.
    pub fn send(&self, win: WinId, request: UiRequest) -> bool {
        self.0.lock().send(win, request)
    }

    /// False once closed, or the client is gone.
    pub fn is_open(&self, win: WinId) -> bool {
        let state = self.0.lock();
        state.is_attached() && state.windows.contains_key(&win)
    }

    pub fn close(&self, win: WinId) {
        self.0.lock().close(win);
    }

    /// Closes every window of {session} for every client, as it ends.
    pub fn close_session(&self, session: &SessionId) {
        let mut state = self.0.lock();
        let owned: Vec<WinId> = state
            .windows
            .iter()
            .filter(|(_, window)| window.session.as_ref() == Some(session))
            .map(|(&win, _)| win)
            .collect();
        for win in owned {
            state.close(win);
        }
    }

    fn deliver(&self, win: WinId, event: WinEvent) -> bool {
        self.0
            .lock()
            .windows
            .get(&win)
            .is_some_and(|window| window.events.send(event).is_ok())
    }

    /// The host's intake of a `UiEvent` from {from}, `None` being a client
    /// with no subscription id. A client closing a window closes it for
    /// every other client too.
    pub fn take_event(&self, from: Option<&SubscriptionId>, event: UiEvent) {
        match event {
            UiEvent::Closed { win } => self.close(win),
            UiEvent::Key { win, key } => self.take_key(from, win, key),
            UiEvent::Resize { win, width, height } => {
                self.deliver(win, WinEvent::Resize { width, height });
            }
            UiEvent::Paste { win, text } => {
                self.deliver(win, WinEvent::Paste { text });
            }
            UiEvent::Reply { call, value } => {
                calls::answer(call, from, value);
            }
            UiEvent::Dropped { call } => {
                calls::refuse(call, from);
            }
            // Spent like a key whose binding went away, so the client lets
            // go of the keys it held behind it.
            UiEvent::Keybind { ticket, keymap } => {
                tracing::debug!(
                    ticket,
                    keymap,
                    "keybind dropped: not run for remote clients yet"
                );
                // Tickets are numbered per client, so a release must never
                // reach another one.
                if let Some(from) = from {
                    let done = UiRequest::KeybindDone { ticket };
                    self.0.lock().route(UiTarget::Client(from.clone()), done);
                }
            }
            other @ UiEvent::Unknown(_) => {
                tracing::debug!(event = ?other, "ui event dropped: not taken by this host yet");
            }
        }
    }

    /// A key for a window that has closed goes back to {from}, which handles
    /// it as if no window had been there instead of losing it.
    fn take_key(&self, from: Option<&SubscriptionId>, win: WinId, key: String) {
        let parsed = match Key::parse(&key) {
            Ok(parsed) => parsed,
            Err(error) => {
                tracing::debug!(%win, key, error, "float key dropped: unknown key");
                return;
            }
        };
        if !self.deliver(win, WinEvent::Key { key: parsed }) {
            let returned = UiRequest::KeyReturned { win, key };
            self.0.lock().route(UiTarget::from(from.cloned()), returned);
        }
    }

    /// A host whose one client records what it is sent, in order.
    #[cfg(test)]
    pub(crate) fn recording() -> (Self, UnboundedReceiver<Routed>) {
        let (tx, rx) = unbounded_channel();
        let client: Box<dyn FloatClient> = Box::new(Recorder(tx));
        (Self::with(|_| Some(client)), rx)
    }

    #[cfg(test)]
    fn flush(&self) {
        self.0.lock().flush_all();
    }
}

#[cfg(test)]
struct Recorder(UnboundedSender<Routed>);

#[cfg(test)]
impl FloatClient for Recorder {
    fn take(&mut self, routed: Routed) -> bool {
        self.0.send(routed).is_ok()
    }

    fn is_attached(&self) -> bool {
        !self.0.is_closed()
    }
}

/// Sends each buffer's new lines once it rang. When the client goes, every
/// window goes with it.
async fn pump(table: Weak<FloatTable>, changed: UiWaker, ui: UnboundedSender<UiAction>) {
    loop {
        let gone = tokio::select! {
            () = changed.woken() => false,
            () = ui.closed() => true,
        };
        let Some(table) = table.upgrade() else {
            return;
        };
        let mut state = table.lock();
        if gone {
            state.detach();
            return;
        }
        state.flush_all();
    }
}

/// Where a client sends a window's input: the host, named by the window's
/// `WinId`. In process that is a call on the host's float table, as fast as
/// a key into a channel.
pub struct WinEventTx {
    buf: BufId,
    deliver: Box<dyn Fn(WinEvent) + Send + Sync>,
}

impl WinEventTx {
    pub fn channel(buf: BufId, tx: UnboundedSender<WinEvent>) -> Self {
        Self {
            buf,
            deliver: Box::new(move |event| {
                let _ = tx.send(event);
            }),
        }
    }

    fn host(win: WinId, buf: BufId, table: Weak<FloatTable>) -> Self {
        Self {
            buf,
            deliver: Box::new(move |event| {
                if let Some(table) = table.upgrade() {
                    Floats(table).take_event(None, ui_event(win, event));
                }
            }),
        }
    }

    /// The buffer the window shows, which its buffer keymaps are scoped to.
    pub fn buf(&self) -> BufId {
        self.buf
    }

    pub fn send(&self, event: WinEvent) {
        (self.deliver)(event);
    }
}

impl From<UnboundedSender<WinEvent>> for WinEventTx {
    fn from(tx: UnboundedSender<WinEvent>) -> Self {
        Self::channel(next_buf_id(), tx)
    }
}

fn ui_event(win: WinId, event: WinEvent) -> UiEvent {
    match event {
        WinEvent::Key { key } => UiEvent::Key {
            win,
            key: key.notation(),
        },
        WinEvent::Resize { width, height } => UiEvent::Resize { win, width, height },
        WinEvent::Paste { text } => UiEvent::Paste { win, text },
        WinEvent::Close => UiEvent::Closed { win },
    }
}

/// A window [`FloatIntake`] hands the event loop to open.
pub struct OpenedFloat {
    /// `None` opens it in the focused tab.
    pub session: Option<MakiId>,
    pub buf: Arc<SharedBuf>,
    pub config: FloatConfig,
    pub focus: bool,
    pub events: WinEventTx,
    pub commands: UnboundedReceiver<WinCommand>,
}

struct ClientWindow {
    buf: BufId,
    commands: UnboundedSender<WinCommand>,
}

/// The in-process client. It folds each request into the buffers and
/// command channels `FloatManager` draws from as the host makes it, so a
/// plugin's close reaches its window before the next key is dispatched,
/// the way it did when a plugin held its window's channel. A key that races
/// a close anyway comes back as `KeyReturned` and is dropped, as before.
/// It goes once maki-ui folds `UiRequest` itself (WP16 commit 2).
pub(crate) struct FloatIntake {
    table: Weak<FloatTable>,
    actions: UnboundedSender<UiAction>,
    waker: UiWaker,
    windows: HashMap<WinId, ClientWindow>,
    /// The client's copy of each buffer a window shows, shared by all of
    /// them.
    bufs: HashMap<BufId, Arc<SharedBuf>>,
}

impl FloatIntake {
    fn new(table: Weak<FloatTable>, actions: UnboundedSender<UiAction>, waker: UiWaker) -> Self {
        Self {
            table,
            actions,
            waker,
            windows: HashMap::new(),
            bufs: HashMap::new(),
        }
    }

    fn open(
        &mut self,
        win: WinId,
        buf: BufId,
        session: Option<SessionId>,
        focus: bool,
        options: FloatOptions,
        lines: Vec<StyledLine>,
    ) -> bool {
        let session = match session
            .map(|session| session.0.parse::<MakiId>())
            .transpose()
        {
            Ok(session) => session,
            Err(error) => {
                tracing::debug!(
                    %win,
                    %error,
                    "float for a session id this client cannot read, refused"
                );
                return false;
            }
        };
        let copy = Arc::clone(self.bufs.entry(buf).or_insert_with(|| {
            let copy = Arc::new(SharedBuf::new());
            copy.wake_on_change(&self.waker);
            copy
        }));
        copy.set_lines(lines.into_iter().map(snapshot_line).collect());
        let (commands_tx, commands) = unbounded_channel();
        let opened = Box::new(OpenedFloat {
            session,
            buf: copy,
            config: float_config(options),
            focus,
            events: WinEventTx::host(win, buf, self.table.clone()),
            commands,
        });
        if self.actions.send(UiAction::OpenFloat(opened)).is_err() {
            self.forget_unshown(buf);
            return false;
        }
        let window = ClientWindow {
            buf,
            commands: commands_tx,
        };
        self.windows.insert(win, window);
        true
    }

    fn set_lines(&self, buf: BufId, start: u32, end: u32, lines: Vec<StyledLine>) {
        let Some(copy) = self.bufs.get(&buf) else {
            return;
        };
        let mut all = Vec::clone(&copy.read());
        let end = (end as usize).min(all.len());
        let start = (start as usize).min(end);
        all.splice(start..end, lines.into_iter().map(snapshot_line));
        copy.set_lines(all);
    }

    fn command(&self, win: WinId, command: WinCommand) {
        if let Some(window) = self.windows.get(&win) {
            let _ = window.commands.send(command);
            self.waker.wake();
        }
    }

    fn close(&mut self, win: WinId) {
        let Some(window) = self.windows.remove(&win) else {
            return;
        };
        let _ = window.commands.send(WinCommand::Close);
        self.waker.wake();
        self.forget_unshown(window.buf);
    }

    fn forget_unshown(&mut self, buf: BufId) {
        if !self.windows.values().any(|window| window.buf == buf) {
            self.bufs.remove(&buf);
        }
    }
}

impl FloatClient for FloatIntake {
    fn take(&mut self, routed: Routed) -> bool {
        if !self.is_attached() {
            return false;
        }
        match routed.request {
            UiRequest::FloatOpen {
                win,
                buf,
                session,
                focus,
                options,
                lines,
            } => return self.open(win, buf, session, focus, options, lines),
            UiRequest::BufLines {
                buf,
                start,
                end,
                lines,
            } => self.set_lines(buf, start, end, lines),
            UiRequest::FloatPatch { win, mut patch } => {
                if let Some(visible) = patch.visible.take() {
                    self.command(win, WinCommand::SetVisible(visible));
                }
                if patch != FloatPatch::default() {
                    self.command(win, WinCommand::SetConfig(config_patch(patch)));
                }
            }
            UiRequest::FloatCursor { win, row } => {
                self.command(win, WinCommand::SetCursor(row as usize));
            }
            UiRequest::FloatClose { win } => self.close(win),
            other => {
                tracing::debug!(request = ?other, "ui request dropped by the in-process float client");
            }
        }
        true
    }

    fn is_attached(&self) -> bool {
        !self.actions.is_closed()
    }
}

#[cfg(test)]
mod tests {
    use std::iter;

    use test_case::test_case;
    use tokio::sync::mpsc::error::TryRecvError;

    use super::*;
    use crate::api::ui::wire::float_options;

    const CLIENT: &str = "s-1";
    const SESSION: &str = "session-a";
    const OTHER_SESSION: &str = "session-b";
    const FIRST: &str = "first";
    const SECOND: &str = "second";
    const KEY: &str = "<C-n>";
    const CURSOR_ROW: u32 = 1;
    const TICKET: u64 = 9;
    const KEYMAP: u64 = 4;

    fn routed(rx: &mut UnboundedReceiver<Routed>) -> Routed {
        rx.try_recv().expect("expected a ui request")
    }

    fn requests(rx: &mut UnboundedReceiver<Routed>) -> Vec<UiRequest> {
        iter::from_fn(|| rx.try_recv().ok())
            .map(|routed| routed.request)
            .collect()
    }

    fn line(text: &str) -> SnapshotLine {
        SnapshotLine::plain(text.into())
    }

    fn shown(lines: &[&str]) -> Arc<SharedBuf> {
        let buf = Arc::new(SharedBuf::new());
        buf.set_lines(lines.iter().copied().map(line).collect());
        buf
    }

    fn texts(buf: &SharedBuf) -> Vec<String> {
        buf.read()
            .iter()
            .map(|line| line.spans[0].text.clone())
            .collect()
    }

    fn open_in(
        floats: &Floats,
        buf: &Arc<SharedBuf>,
        to: UiTarget,
        session: Option<&str>,
    ) -> (WinId, UnboundedReceiver<WinEvent>) {
        let options = float_options(&FloatConfig::default());
        let session = session.map(|id| SessionId(id.into()));
        floats.open(buf, to, session, true, options)
    }

    fn open(
        floats: &Floats,
        buf: &Arc<SharedBuf>,
        to: UiTarget,
    ) -> (WinId, UnboundedReceiver<WinEvent>) {
        open_in(floats, buf, to, None)
    }

    #[test]
    fn a_float_opens_for_the_client_that_caused_it_and_streams_only_new_lines() {
        let (floats, mut ui) = Floats::recording();
        let to = UiTarget::Client(SubscriptionId(CLIENT.into()));
        let buf = shown(&[FIRST]);
        open(&floats, &buf, to.clone());

        let opened = routed(&mut ui);
        assert_eq!(opened.to, to);
        assert!(matches!(opened.request, UiRequest::FloatOpen { lines, .. } if lines.len() == 1));

        buf.append(line(SECOND));
        floats.flush();

        let appended = routed(&mut ui);
        assert_eq!(appended.to, to);
        let UiRequest::BufLines {
            buf: id,
            start: 1,
            end: 1,
            lines,
        } = appended.request
        else {
            panic!("an append sends the new line alone");
        };
        assert_eq!(id, buf_id(&buf));
        assert_eq!(lines.len(), 1);
    }

    #[test]
    fn client_input_reaches_the_plugin_by_win_id() {
        let (floats, _ui) = Floats::recording();
        let (win, mut events) = open(&floats, &shown(&[]), UiTarget::Every);

        floats.take_event(
            None,
            UiEvent::Key {
                win,
                key: KEY.into(),
            },
        );

        assert!(matches!(events.try_recv(), Ok(WinEvent::Key { key }) if key.notation() == KEY));
    }

    #[test]
    fn a_client_closing_a_float_closes_it_everywhere() {
        let (floats, mut ui) = Floats::recording();
        let (win, mut events) = open(&floats, &shown(&[]), UiTarget::Every);
        routed(&mut ui);

        floats.take_event(None, UiEvent::Closed { win });

        assert!(matches!(events.try_recv(), Ok(WinEvent::Close)));
        let closed = routed(&mut ui);
        assert_eq!(closed.to, UiTarget::Every);
        assert_eq!(closed.request, UiRequest::FloatClose { win });
        assert!(!floats.is_open(win));
    }

    /// As in neovim, a buffer opened twice shows in two windows, and its
    /// lines change in both with one patch.
    #[test]
    fn one_buffer_shows_in_two_windows() {
        let (floats, mut ui) = Floats::recording();
        let buf = shown(&[FIRST]);
        let (first, mut first_events) = open(&floats, &buf, UiTarget::Every);
        let (second, _second_events) = open(&floats, &buf, UiTarget::Every);
        assert_ne!(first, second);
        let opened: Vec<_> = requests(&mut ui)
            .into_iter()
            .filter_map(|request| match request {
                UiRequest::FloatOpen { buf, .. } => Some(buf),
                _ => None,
            })
            .collect();
        assert_eq!(opened, [buf_id(&buf); 2]);

        buf.append(line(SECOND));
        floats.flush();
        let patches = requests(&mut ui);
        assert!(
            matches!(&patches[..], [UiRequest::BufLines { .. }]),
            "one patch reaches every window of the buffer: {patches:?}"
        );

        floats.close(first);
        assert!(matches!(first_events.try_recv(), Ok(WinEvent::Close)));
        assert!(floats.is_open(second), "the other window stays");
    }

    /// The echo of a close names the window it closed, so a window opened
    /// on the same buffer after it lives on.
    #[test]
    fn an_old_windows_close_never_closes_a_newer_one() {
        let (floats, _ui) = Floats::recording();
        let buf = shown(&[]);
        let (old, _old_events) = open(&floats, &buf, UiTarget::Every);
        floats.close(old);
        let (new, mut new_events) = open(&floats, &buf, UiTarget::Every);

        floats.take_event(None, UiEvent::Closed { win: old });

        assert!(floats.is_open(new));
        assert!(matches!(new_events.try_recv(), Err(TryRecvError::Empty)));
    }

    #[derive(Clone, Copy, Debug)]
    enum Follow {
        Cursor,
        Patch,
    }

    /// `set_lines` then `set_cursor` must not land the cursor against the
    /// old lines, so lines changed before a window request go out first.
    #[test_case(Follow::Cursor ; "cursor")]
    #[test_case(Follow::Patch ; "patch")]
    fn lines_set_before_a_window_request_go_out_first(follow: Follow) {
        let (floats, mut ui) = Floats::recording();
        let buf = shown(&[FIRST]);
        let (win, _events) = open(&floats, &buf, UiTarget::Every);
        routed(&mut ui);

        buf.set_lines(vec![line(FIRST), line(SECOND)]);
        let request = match follow {
            Follow::Cursor => UiRequest::FloatCursor {
                win,
                row: CURSOR_ROW,
            },
            Follow::Patch => UiRequest::FloatPatch {
                win,
                patch: FloatPatch::default(),
            },
        };
        assert!(floats.send(win, request.clone()));

        let sent = requests(&mut ui);
        assert!(
            matches!(&sent[..], [UiRequest::BufLines { .. }, last] if *last == request),
            "lines first, then the window request: {sent:?}"
        );
    }

    fn in_process() -> (Floats, UnboundedReceiver<UiAction>) {
        let (actions, rx) = unbounded_channel();
        (Floats::in_process(actions, UiWaker::default()), rx)
    }

    fn opened_float(rx: &mut UnboundedReceiver<UiAction>) -> OpenedFloat {
        match rx.try_recv() {
            Ok(UiAction::OpenFloat(opened)) => *opened,
            _ => panic!("expected a float to open"),
        }
    }

    /// The in-process client's copy of the buffer holds the new lines by the
    /// time the cursor that follows them reaches the window.
    #[test]
    fn in_process_lines_land_before_the_cursor_that_follows_them() {
        let (floats, mut actions) = in_process();
        let buf = shown(&[FIRST]);
        let (win, _events) = open(&floats, &buf, UiTarget::Every);
        let mut opened = opened_float(&mut actions);

        buf.set_lines(vec![line(FIRST), line(SECOND)]);
        floats.send(
            win,
            UiRequest::FloatCursor {
                win,
                row: CURSOR_ROW,
            },
        );

        assert_eq!(texts(&opened.buf), [FIRST, SECOND]);
        assert!(matches!(
            opened.commands.try_recv(),
            Ok(WinCommand::SetCursor(row)) if row == CURSOR_ROW as usize
        ));
    }

    /// In process a close reaches the window's channel as the plugin makes
    /// it, so the next key never lands on a window on its way out.
    #[test]
    fn in_process_a_close_reaches_the_window_at_once() {
        let (floats, mut actions) = in_process();
        let (win, _events) = open(&floats, &shown(&[]), UiTarget::Every);
        let mut opened = opened_float(&mut actions);

        floats.close(win);

        assert!(matches!(opened.commands.try_recv(), Ok(WinCommand::Close)));
    }

    #[test]
    fn a_key_for_a_closed_window_goes_back_to_its_client() {
        let (floats, mut ui) = Floats::recording();
        let (win, _events) = open(&floats, &shown(&[]), UiTarget::Every);
        floats.close(win);
        requests(&mut ui);
        let client = SubscriptionId(CLIENT.into());

        floats.take_event(
            Some(&client),
            UiEvent::Key {
                win,
                key: KEY.into(),
            },
        );

        let returned = routed(&mut ui);
        assert_eq!(returned.to, UiTarget::Client(client));
        assert_eq!(
            returned.request,
            UiRequest::KeyReturned {
                win,
                key: KEY.into()
            }
        );
    }

    /// The host runs no remote keybinds yet, so it spends the key at once
    /// rather than leave the client holding the keys typed after it.
    #[test]
    fn a_keybind_is_released_to_its_client() {
        let (floats, mut ui) = Floats::recording();
        let client = SubscriptionId(CLIENT.into());

        floats.take_event(
            Some(&client),
            UiEvent::Keybind {
                ticket: TICKET,
                keymap: KEYMAP,
            },
        );

        let released = routed(&mut ui);
        assert_eq!(released.to, UiTarget::Client(client));
        assert_eq!(released.request, UiRequest::KeybindDone { ticket: TICKET });
    }

    #[derive(Clone, Copy, Debug)]
    enum Client {
        None,
        Gone,
    }

    /// A window opened with nobody to show it reads closed at once, so the
    /// plugin's `recv` returns `nil` rather than waiting for good.
    #[test_case(Client::None ; "headless")]
    #[test_case(Client::Gone ; "client_gone")]
    fn a_float_nobody_can_show_is_closed_at_open(client: Client) {
        let floats = match client {
            Client::None => Floats::headless(),
            Client::Gone => in_process().0,
        };
        let (win, mut events) = open(&floats, &shown(&[]), UiTarget::Every);
        assert!(!floats.is_open(win));
        assert!(matches!(events.try_recv(), Err(TryRecvError::Disconnected)));
    }

    #[test]
    fn a_session_end_closes_its_floats_everywhere() {
        let (floats, mut ui) = Floats::recording();
        let buf = shown(&[]);
        let (ending, mut ending_events) = open_in(&floats, &buf, UiTarget::Every, Some(SESSION));
        let (other, _other_events) = open_in(&floats, &buf, UiTarget::Every, Some(OTHER_SESSION));
        requests(&mut ui);

        floats.close_session(&SessionId(SESSION.into()));

        assert!(matches!(ending_events.try_recv(), Ok(WinEvent::Close)));
        assert_eq!(requests(&mut ui), [UiRequest::FloatClose { win: ending }]);
        assert!(floats.is_open(other));
    }

    #[test]
    fn the_in_process_client_folds_a_float_into_its_buffer() {
        let (actions, mut rx) = unbounded_channel();
        let mut intake = FloatIntake::new(Weak::new(), actions, UiWaker::default());
        let (win, buf) = (next_win_id(), next_buf_id());
        let styled = |text: &str| styled_line(&line(text));
        let mut take = |request| {
            let routed = Routed {
                to: UiTarget::Every,
                request,
            };
            assert!(intake.take(routed));
        };
        take(UiRequest::FloatOpen {
            win,
            buf,
            session: None,
            focus: true,
            options: float_options(&FloatConfig::default()),
            lines: vec![styled(FIRST)],
        });
        let mut opened = opened_float(&mut rx);

        take(UiRequest::BufLines {
            buf,
            start: 1,
            end: 1,
            lines: vec![styled(SECOND)],
        });
        take(UiRequest::FloatPatch {
            win,
            patch: FloatPatch {
                visible: Some(false),
                ..FloatPatch::default()
            },
        });
        take(UiRequest::FloatClose { win });

        assert_eq!(texts(&opened.buf), [FIRST, SECOND]);
        assert!(matches!(
            opened.commands.try_recv(),
            Ok(WinCommand::SetVisible(false))
        ));
        assert!(matches!(opened.commands.try_recv(), Ok(WinCommand::Close)));
        assert_eq!(opened.events.buf(), buf);
    }
}
