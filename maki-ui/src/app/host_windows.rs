//! The windows plugins open in a session: from its fold and its events to the screen, and
//! what the user does in them back to the host as commands.
//!
//! What is typed for a window goes out in batches, one on its way at a time. What the
//! window did not take goes to whatever has the keyboard by then, ahead of what was typed
//! since, see [`Typeahead::put_back`].
//!
//! [`Typeahead::put_back`]: super::typeahead::Typeahead::put_back

use std::mem;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent};
use maki_acp::router::plain_text;
use maki_agent::SnapshotLine;
use maki_lua::{Border, Dimension, FloatConfig, Key, Split, TitlePos, WinEvent};
use maki_protocol::{CommandKey, OpenWindow, SessionView, UiEvent, UiInput, UiKey, WinId};

use super::float_feed::FloatFeed;
use super::queue::MessageQueue;
use super::typeahead::Hold;
use super::{Action, App, HELD_KEYS_ABANDONED, HELD_KEYS_DROPPED};
use crate::agent::NotTaken;
use crate::components::keybindings::key;
use crate::components::lua_float::FloatManager;
use crate::components::question_form::one_line;
use crate::repaint::Dirty;

/// The user notices by then, so he hears what he waits for. Also how long keys wait that
/// were refused on their way.
const WAITS_AFTER: Duration = Duration::from_millis(300);
/// After this long without an answer the user can close a window without its plugin, and
/// what waits for a command goes on without it.
pub(super) const SILENT_AFTER: Duration = Duration::from_secs(3);
const FLASH_GAP: Duration = Duration::from_secs(1);
const OFFLINE_NOTE: &str = "offline, Esc closes";
const SILENT_NOTE: &str = "no answer, Esc closes";
const KEYS_REFUSED: &str = "The host refused what you typed";
const SEPARATOR: &str = " · ";
/// What a border takes from a height or a width.
const BORDER_CELLS: u16 = 2;

/// Keys on their way to a window.
struct Batch {
    command: CommandKey,
    keys: Vec<UiKey>,
    since: Instant,
}

/// What was typed for a window and it did not take yet, oldest first.
#[derive(Default)]
struct Typing {
    on_its_way: Option<Batch>,
    waiting: Vec<UiKey>,
    /// When a batch last came back, as the way to the host was lost.
    refused_at: Option<Instant>,
}

impl Typing {
    fn is_stuck(&self) -> bool {
        let batch = self.on_its_way.as_ref();
        self.refused_at.is_some() || batch.is_some_and(|it| it.since.elapsed() >= SILENT_AFTER)
    }

    fn send(&mut self, win: &WinId, queue: &MessageQueue) {
        let refused_at = self.refused_at;
        let is_early = refused_at.is_some_and(|at| at.elapsed() < WAITS_AFTER);
        if self.waiting.is_empty() || self.on_its_way.is_some() || is_early {
            return;
        }
        let keys = mem::take(&mut self.waiting);
        let input = UiInput::Keys {
            win: Some(win.clone()),
            keys: keys.clone(),
        };
        self.on_its_way = queue.tell_ui(input).map(|command| Batch {
            command,
            keys,
            since: Instant::now(),
        });
    }

    /// The window took the first `count` keys of the batch. Returns whether it left some,
    /// which are the first to go now.
    fn answered(&mut self, count: usize) -> bool {
        let Some(Batch { mut keys, .. }) = self.on_its_way.take() else {
            return false;
        };
        keys.drain(..count.min(keys.len()));
        let has_left = !keys.is_empty();
        self.waiting.splice(0..0, keys);
        has_left
    }
}

struct HostWindow {
    win: WinId,
    float: FloatFeed,
    typing: Typing,
    /// What its border says of the way to its plugin.
    note: Option<&'static str>,
}

/// What the user did in a window.
#[derive(PartialEq)]
enum Heard {
    All,
    /// He typed while the host is out of reach, which goes nowhere.
    Refused,
    Closed,
}

impl HostWindow {
    fn hear(&mut self, queue: &MessageQueue, is_reachable: bool) -> Heard {
        let is_stuck = !is_reachable || self.typing.is_stuck();
        let mut heard = Heard::All;
        while let Some(event) = self.float.next() {
            let typed = match event {
                WinEvent::Resize { width, height } => {
                    let win = self.win.clone();
                    queue.tell_ui(UiInput::Resize { win, width, height });
                    continue;
                }
                WinEvent::Close => return Heard::Closed,
                WinEvent::Key { key } if is_stuck && closes(key) => return Heard::Closed,
                WinEvent::Key { key } => UiKey::Key(key.notation()),
                WinEvent::Paste { text } => UiKey::Paste(text),
                // Only a host makes one.
                WinEvent::Typed { .. } => continue,
            };
            match is_reachable {
                true => self.typing.waiting.push(typed),
                false => heard = Heard::Refused,
            }
        }
        heard
    }
}

fn closes(pressed: Key) -> bool {
    let event = KeyEvent::from(pressed);
    event == KeyEvent::from(KeyCode::Esc) || key::QUIT.matches(event)
}

/// Characters that put the text around them in another order than it has.
fn reorders(c: char) -> bool {
    matches!(
        c,
        '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
    )
}

/// What a host says, for one row. It can neither drive the terminal with it nor have it
/// read as something else.
fn clean(text: &str) -> String {
    let mut text = one_line(&plain_text(text));
    text.retain(|c| !reorders(c));
    text
}

fn clean_lines(lines: &[SnapshotLine]) -> Vec<SnapshotLine> {
    let mut lines = lines.to_vec();
    for span in lines.iter_mut().flat_map(|line| &mut line.spans) {
        span.text = clean(&span.text);
    }
    lines
}

/// The config `told` has here. One that takes the keyboard names its host on its border, so
/// it cannot pass for a prompt of maki. The name goes first, where no title can push it off.
fn dressed(told: &OpenWindow, host: Option<&str>, note: Option<&str>) -> FloatConfig {
    let mut config = told.config.clone();
    for (key, does) in &mut config.footer {
        *key = clean(key);
        *does = clean(does);
    }
    let host = host.filter(|_| told.focus);
    if host.is_some() {
        config.title_pos = TitlePos::Left;
        if config.border == Border::None {
            config.border = Border::default();
            for size in [&mut config.width, &mut config.height] {
                if let Dimension::Abs(cells) = size {
                    *cells = cells.saturating_add(BORDER_CELLS);
                }
            }
        }
    }
    let title = clean(&config.title);
    let title = Some(title.trim()).filter(|title| !title.is_empty());
    let parts: Vec<&str> = [host, note, title].into_iter().flatten().collect();
    config.title = match parts.is_empty() {
        true => String::new(),
        false => format!(" {} ", parts.join(SEPARATOR)),
    };
    config
}

fn told<'a>(view: &'a SessionView, win: &WinId) -> Option<&'a OpenWindow> {
    view.ui.iter().find(|told| told.win == *win)
}

#[derive(Default)]
pub(super) struct HostWindows {
    /// As the borders name it.
    host: Option<Arc<str>>,
    windows: Vec<HostWindow>,
    /// The user closed them, and the host has yet to say so.
    closed: Vec<WinId>,
    /// The size of the terminal the host knows.
    screen: Option<(u16, u16)>,
    /// The last command line of a plugin, until the host answers it.
    run: Option<CommandKey>,
    /// The newest that did not show yet.
    flash: Option<String>,
    flashed_at: Option<Instant>,
}

impl HostWindows {
    pub(super) fn name_host(&mut self, host: &Arc<str>) {
        self.host = Some(Arc::clone(host));
    }

    fn open(&mut self, told: &OpenWindow, typing: Typing, floats: &mut FloatManager) {
        // The tab still draws the todo list itself, and a panel here would be a second one.
        // This goes with that native panel, once local tabs are clients of a host too.
        if told.config.split == Split::Panel {
            return;
        }
        // Two under one id, and closing it would leave one behind.
        drop(self.take(&told.win));
        let config = dressed(told, self.host.as_deref(), None);
        let keys = told.keys.iter().filter_map(|key| Key::parse(key).ok());
        // What types stays with the input box.
        let keys = keys
            .filter(|key| !key.is_reserved() && !key.types_text())
            .collect();
        let float = FloatFeed::open(floats, config, clean_lines(&told.lines), keys, told.focus);
        if let Some(line) = told.cursor {
            float.put_cursor(line);
        }
        self.windows.push(HostWindow {
            win: told.win.clone(),
            float,
            typing,
            note: None,
        });
    }

    fn take(&mut self, win: &WinId) -> Option<HostWindow> {
        let at = self.windows.iter().position(|window| window.win == *win)?;
        Some(self.windows.remove(at))
    }

    /// Sends what the user did since the last look. `true` if he typed in vain.
    fn sync(&mut self, view: &SessionView, queue: &MessageQueue, is_reachable: bool) -> bool {
        let host = self.host.as_deref();
        let closed = &mut self.closed;
        let mut is_refused = false;
        self.windows.retain_mut(|window| {
            let heard = window.hear(queue, is_reachable);
            if heard == Heard::Closed {
                let win = window.win.clone();
                closed.push(win.clone());
                queue.tell_ui(UiInput::Close { win });
                return false;
            }
            is_refused |= heard == Heard::Refused;
            let note = if is_reachable {
                window.typing.send(&window.win, queue);
                window.typing.is_stuck().then_some(SILENT_NOTE)
            } else {
                Some(OFFLINE_NOTE)
            };
            if mem::replace(&mut window.note, note) != note
                && let Some(told) = told(view, &window.win)
            {
                window.float.configure(dressed(told, host, note));
            }
            true
        });
        is_refused
    }

    fn due_flash(&mut self) -> Option<String> {
        let is_due = self.flashed_at.is_none_or(|at| at.elapsed() >= FLASH_GAP);
        let flash = self.flash.take_if(|_| is_due)?;
        self.flashed_at = Some(Instant::now());
        Some(flash)
    }
}

impl App {
    /// `event` is in the fold already.
    pub(super) fn follow_ui(&mut self, event: &UiEvent) {
        match event {
            UiEvent::Open { win, to, .. } => {
                if self.queue.is_for_tab(to.as_ref())
                    && let Some(told) = told(&self.view, win)
                {
                    let floats = &mut self.float_mgr;
                    self.host_windows.open(told, Typing::default(), floats);
                }
            }
            UiEvent::Change {
                win,
                config,
                body,
                cursor,
            } => {
                let HostWindows { host, windows, .. } = &self.host_windows;
                let window = windows.iter().find(|window| window.win == *win);
                let Some((window, told)) = window.zip(told(&self.view, win)) else {
                    return;
                };
                if config.is_some() {
                    let config = dressed(told, host.as_deref(), window.note);
                    window.float.configure(config);
                }
                if body.is_some() {
                    window.float.show(clean_lines(&told.lines));
                }
                if let Some(line) = cursor {
                    window.float.put_cursor(*line);
                }
            }
            UiEvent::Close { win } => {
                self.host_windows.closed.retain(|closed| closed != win);
                if let Some(window) = self.host_windows.take(win) {
                    self.let_go(window);
                }
            }
            UiEvent::Flash { to, text } => {
                if self.queue.is_for_tab(to.as_ref()) {
                    self.host_windows.flash = Some(clean(text));
                }
            }
            // Not drawn, asked or bound here yet, and the host sends none of it.
            UiEvent::Pick { .. }
            | UiEvent::PickChange { .. }
            | UiEvent::Call { .. }
            | UiEvent::CallOver { .. }
            | UiEvent::Lists(_) => {}
        }
    }

    /// The fold came anew, or the session is over. A window that is still there goes on
    /// with what was typed for it.
    pub(super) fn remake_host_windows(&mut self) {
        if self.host_windows.windows.is_empty() && self.view.ui.is_empty() {
            return;
        }
        let queue = &self.queue;
        let before = mem::take(&mut self.host_windows.windows).into_iter();
        let mut before: Vec<(WinId, Typing)> = before
            .map(|mut window| {
                let _ = window.hear(queue, true);
                (window.win, window.typing)
            })
            .collect();
        let _ = self.float_mgr.drain_commands();
        let HostWindows { closed, .. } = &mut self.host_windows;
        closed.retain(|win| told(&self.view, win).is_some());
        for told in &self.view.ui {
            let is_closed = self.host_windows.closed.contains(&told.win);
            if is_closed || !self.queue.is_for_tab(told.to.as_ref()) {
                continue;
            }
            let known = before.iter().position(|(win, _)| *win == told.win);
            let typing = known.map(|at| before.remove(at).1).unwrap_or_default();
            self.host_windows.open(told, typing, &mut self.float_mgr);
        }
        for (_, typing) in before {
            self.return_typing(typing);
        }
    }

    /// The host has `window` no more.
    fn let_go(&mut self, mut window: HostWindow) {
        let _ = window.hear(&self.queue, true);
        let typing = mem::take(&mut window.typing);
        drop(window);
        // Or it would go on taking keys until the next tick.
        let _ = self.float_mgr.drain_commands();
        self.return_typing(typing);
    }

    /// What is typed from now on waits until the host said what the window took.
    fn return_typing(&mut self, typing: Typing) {
        if let Some(Batch { command, keys, .. }) = typing.on_its_way {
            self.hold_for_host(command, keys);
        }
        self.put_back(typing.waiting);
        let actions = self.replay_typeahead();
        self.pending_actions.extend(actions);
    }

    fn put_back(&mut self, keys: Vec<UiKey>) {
        let focus = self.keyboard_focus();
        if self.typeahead.put_back(keys, &focus) {
            self.flash(HELD_KEYS_DROPPED.to_owned());
        }
    }

    fn hold_for_host(&mut self, command: CommandKey, keys: Vec<UiKey>) {
        if !self.typeahead.holding() {
            let hold = Hold::for_host(command, keys, self.keyboard_focus(), self.input_at());
            self.typeahead.hold(hold);
        } else if !keys.is_empty() {
            self.flash(HELD_KEYS_ABANDONED.to_owned());
        }
    }

    /// The host answered `command`, after all it told that came of it. `took` is how many
    /// keys the window took, or why it got none.
    pub(crate) fn host_answered(&mut self, command: &CommandKey, took: Result<u32, NotTaken>) {
        let is_link_lost = took.as_ref().is_err_and(|error| error.is_link_lost);
        let count = match &took {
            Ok(count) => *count as usize,
            Err(_) if is_link_lost => 0,
            // It would refuse them again, so none is left to send.
            Err(_) => usize::MAX,
        };
        let mut windows = self.host_windows.windows.iter_mut();
        let window = windows.find(|window| {
            let batch = window.typing.on_its_way.as_ref();
            batch.is_some_and(|batch| batch.command == *command)
        });
        if let Some(window) = window {
            let has_left = window.typing.answered(count);
            window.typing.refused_at = is_link_lost.then(Instant::now);
            // Only a window that is gone leaves some.
            if has_left && took.is_ok() {
                let win = window.win.clone();
                if let Some(window) = self.host_windows.take(&win) {
                    self.let_go(window);
                }
            }
        } else if let Some(mut keys) = self.typeahead.answered(command) {
            keys.drain(..count.min(keys.len()));
            self.put_back(keys);
            let actions = self.release_typeahead();
            self.pending_actions.extend(actions);
        }
        let run = self.host_windows.run.take_if(|run| run == command);
        match took {
            Err(error) if run.is_some() => self.flash(clean(&error.why)),
            Err(error) if !is_link_lost => {
                self.flash(format!("{KEYS_REFUSED}: {}", clean(&error.why)));
            }
            _ => {}
        }
    }

    pub(super) fn tick_host_windows(&mut self) -> Dirty {
        let offline = self.out_of_reach();
        let is_refused = self
            .host_windows
            .sync(&self.view, &self.queue, offline.is_none());
        let refusal = offline.filter(|_| is_refused).map(str::to_owned);
        let flash = refusal.or_else(|| self.host_windows.due_flash());
        let is_told = flash.is_some();
        if let Some(flash) = flash {
            self.flash(flash);
        }
        Dirty::from(is_told || self.waits_for_host().is_some()) | self.float_mgr.drain_commands()
    }

    /// For how long the host owes an answer to what the user typed, once he notices. After
    /// [`SILENT_AFTER`] it is the plugin that takes long, which its window says.
    pub(super) fn waits_for_host(&self) -> Option<Duration> {
        let windows = self.host_windows.windows.iter();
        let batches = windows.filter_map(|window| window.typing.on_its_way.as_ref());
        let waits = batches.map(|batch| batch.since.elapsed());
        let waits = waits.chain(self.typeahead.waits_for_host());
        waits
            .filter(|wait| (WAITS_AFTER..SILENT_AFTER).contains(wait))
            .max()
    }

    /// The terminal has this many cells. The host opens no window before it knows.
    pub(crate) fn tell_screen(&mut self, cols: u16, rows: u16) {
        let screen = Some((cols, rows));
        if mem::replace(&mut self.host_windows.screen, screen) != screen {
            self.queue.tell_ui(UiInput::Screen { cols, rows });
        }
    }

    /// What is typed next is for the window the command may open, so it waits for that.
    pub(super) fn run_on_host(&mut self, line: String) -> Vec<Action> {
        if let Some(why) = self.out_of_reach() {
            self.flash(why.into());
        } else if let Some(command) = self.queue.tell_ui(UiInput::Run { line }) {
            self.host_windows.run = Some(command.clone());
            self.hold_for_host(command, Vec::new());
        }
        vec![]
    }
}

#[cfg(test)]
impl App {
    /// As if the host had given no answer for `time` by now.
    pub(crate) fn host_is_silent_for(&mut self, time: Duration) {
        for window in &mut self.host_windows.windows {
            if let Some(batch) = &mut window.typing.on_its_way {
                batch.since = batch.since.checked_sub(time).unwrap();
            }
        }
        self.typeahead.age(time);
    }
}
