//! The windows plugins open in a session: from its fold and its events to the screen, and
//! what the user does in them back to the host as commands. The lists they open are in
//! [`super::plugin_picker`], and what they ask of the tab in [`super::plugin_calls`].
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
use maki_lua::{Border, Dimension, FloatConfig, InputMode, Key, TitlePos};
use maki_protocol::{
    CommandKey, OpenWindow, SessionView, UiCallId, UiEvent, UiInput, UiKey, WinId,
};
#[cfg(test)]
use maki_protocol::{Seq, Sequenced, SessionEvent};

use super::plugin_calls::{EditedCopy, Opening};
use super::queue::MessageQueue;
use super::typeahead::{Hold, Holder, Pressed, Sight};
use super::{Action, App, HELD_KEYS_ABANDONED, HELD_KEYS_DROPPED};
use crate::agent::NotTaken;
#[cfg(test)]
use crate::agent::Told;
use crate::components::keybindings::key;
use crate::components::lua_float::{FloatEvent, FloatManager};
use crate::components::question_form::one_line;
use crate::repaint::Dirty;

/// The user notices by then, so he hears what he waits for. Also how long keys wait that
/// were refused on their way.
const WAITS_AFTER: Duration = Duration::from_millis(300);
/// After this long without an answer the user can close a window without its plugin, and
/// what waits for a command goes on without it.
pub(super) const SILENT_AFTER: Duration = Duration::from_secs(3);
/// Between two notes of another host, which could flood the bar.
const FLASH_GAP: Duration = Duration::from_secs(1);
pub(super) const OFFLINE_NOTE: &str = "offline, Esc closes";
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
            win: win.clone(),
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
    /// In the [`FloatManager`].
    id: u32,
    typing: Typing,
    /// What its border says of the way to its plugin.
    note: Option<&'static str>,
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
pub(crate) fn clean(text: &str) -> String {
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

pub(super) fn clean_hints(hints: &[(String, String)]) -> Vec<(String, String)> {
    let clean = hints.iter().map(|(key, does)| (clean(key), clean(does)));
    clean.collect()
}

/// For a border. The name of the host goes first, where no title can push it off.
pub(super) fn title_of(host: Option<&str>, note: Option<&str>, title: &str) -> String {
    let title = clean(title);
    let title = Some(title.trim()).filter(|title| !title.is_empty());
    let parts: Vec<&str> = [host, note, title].into_iter().flatten().collect();
    match parts.is_empty() {
        true => String::new(),
        false => format!(" {} ", parts.join(SEPARATOR)),
    }
}

/// The config `told` has here. One that takes the keyboard names its host on its border, so
/// it cannot pass for a prompt of maki.
fn dressed(told: &OpenWindow, host: Option<&str>, note: Option<&str>) -> FloatConfig {
    let mut config = told.config.clone();
    config.footer = clean_hints(&config.footer);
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
    config.title = title_of(host, note, &config.title);
    config
}

fn told<'a>(view: &'a SessionView, win: &WinId) -> Option<&'a OpenWindow> {
    view.ui.iter().find(|told| told.win == *win)
}

#[derive(Default)]
pub(super) struct HostWindows {
    /// As the borders name it, `None` for the host in this process.
    pub(super) host: Option<Arc<str>>,
    windows: Vec<HostWindow>,
    /// The user closed them, and the host has yet to say so. Lists too.
    pub(super) closed: Vec<WinId>,
    /// The size of the terminal the host knows.
    screen: Option<(u16, u16)>,
    /// The task it knows to be on screen.
    focus: Option<String>,
    /// The last command line of a plugin, until the host answers it.
    run: Option<CommandKey>,
    /// The calls the tab began, for as long as the host tells of them.
    pub(super) begun: Vec<UiCallId>,
    pub(super) opening: Option<Opening>,
    /// What the user made of a file, until its call is over.
    pub(super) copies: Vec<(UiCallId, EditedCopy)>,
    /// The newest that did not show yet.
    flash: Option<String>,
    flashed_at: Option<Instant>,
}

impl HostWindows {
    pub(super) fn name_host(&mut self, host: &Arc<str>) {
        self.host = Some(Arc::clone(host));
    }

    /// The tab goes to another session, whose host knows nothing of it yet.
    pub(super) fn leave(&mut self, floats: &mut FloatManager) {
        for window in &self.windows {
            floats.close(window.id);
        }
        let _ = floats.take_events();
        *self = Self {
            host: self.host.take(),
            opening: self.opening.take().map(Opening::acked),
            ..Self::default()
        };
    }

    fn open(&mut self, told: &OpenWindow, typing: Typing, floats: &mut FloatManager) {
        // Two under one id, and closing it would leave one behind.
        if let Some(window) = self.take(&told.win) {
            floats.close(window.id);
        }
        let config = dressed(told, self.host.as_deref(), None);
        let keys = told.keys.iter().filter_map(|key| Key::parse(key).ok());
        // What types stays with the input box.
        let keys = keys
            .filter(|key| !key.is_reserved() && !key.types_text())
            .collect();
        let id = floats.open(config, clean_lines(&told.lines), keys, told.focus);
        if let Some(line) = told.cursor {
            floats.put_cursor(id, line as usize);
        }
        self.windows.push(HostWindow {
            win: told.win.clone(),
            id,
            typing,
            note: None,
        });
    }

    fn take(&mut self, win: &WinId) -> Option<HostWindow> {
        let at = self.windows.iter().position(|window| window.win == *win)?;
        Some(self.windows.remove(at))
    }

    /// Takes in what the user did in the windows. `true` if he typed in vain.
    fn hear(&mut self, floats: &mut FloatManager, queue: &MessageQueue, can_type: bool) -> bool {
        let mut is_refused = false;
        for (id, event) in floats.take_events() {
            let Some(at) = self.windows.iter().position(|window| window.id == id) else {
                continue;
            };
            let window = &mut self.windows[at];
            let is_stuck = !can_type || window.typing.is_stuck();
            let typed = match event {
                FloatEvent::Resize { width, height } => {
                    let win = window.win.clone();
                    queue.tell_ui(UiInput::Resize { win, width, height });
                    continue;
                }
                FloatEvent::Key(key) if !(is_stuck && closes(key)) => UiKey::Key(key.notation()),
                FloatEvent::Paste(text) => UiKey::Paste(text),
                FloatEvent::Close | FloatEvent::Key(_) => {
                    let HostWindow { win, id, .. } = self.windows.remove(at);
                    floats.close(id);
                    self.closed.push(win.clone());
                    queue.tell_ui(UiInput::Close { win });
                    continue;
                }
            };
            match can_type {
                true => window.typing.waiting.push(typed),
                false => is_refused = true,
            }
        }
        is_refused
    }

    /// Sends what waits for the windows, and says on their borders what holds it up.
    fn send(
        &mut self,
        view: &SessionView,
        floats: &mut FloatManager,
        queue: &MessageQueue,
        is_reachable: bool,
    ) {
        for window in &mut self.windows {
            let note = if is_reachable {
                window.typing.send(&window.win, queue);
                window.typing.is_stuck().then_some(SILENT_NOTE)
            } else {
                Some(OFFLINE_NOTE)
            };
            if mem::replace(&mut window.note, note) != note
                && let Some(told) = told(view, &window.win)
            {
                floats.configure(window.id, dressed(told, self.host.as_deref(), note));
            }
        }
    }

    /// The batch on its way to the window `id`.
    fn on_its_way(&self, id: u32) -> Option<&CommandKey> {
        let window = self.windows.iter().find(|window| window.id == id)?;
        Some(&window.typing.on_its_way.as_ref()?.command)
    }

    fn due_flash(&mut self) -> Option<String> {
        let is_due = |at: Instant| self.host.is_none() || at.elapsed() >= FLASH_GAP;
        let is_due = self.flashed_at.is_none_or(is_due);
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
                let floats = &mut self.float_mgr;
                if config.is_some() {
                    let config = dressed(told, host.as_deref(), window.note);
                    floats.configure(window.id, config);
                }
                if body.is_some() {
                    floats.show(window.id, clean_lines(&told.lines));
                }
                if let Some(line) = cursor {
                    floats.put_cursor(window.id, *line as usize);
                }
            }
            UiEvent::Close { win } => {
                self.hear_windows();
                self.host_windows.closed.retain(|closed| closed != win);
                self.plugin_picker.end(win);
                if let Some(window) = self.host_windows.take(win) {
                    self.let_go(window);
                }
            }
            UiEvent::Flash { to, text } => {
                if self.queue.is_for_tab(to.as_ref()) {
                    self.host_windows.flash = Some(clean(text));
                    self.show_due_flash();
                }
            }
            UiEvent::Pick { win, to, .. } => {
                if self.queue.is_for_tab(to.as_ref()) {
                    self.show_pick(win);
                }
            }
            UiEvent::PickChange { win, patch } => self.change_pick(win, patch),
            UiEvent::Call { call, to, ask } => {
                if self.queue.is_for_tab(Some(to)) {
                    self.begin_call(call, ask);
                }
            }
            UiEvent::CallOver { call, failed } => self.call_over(call, failed.as_deref()),
            // Read from the fold, by each frame and each key.
            UiEvent::Lists(_) => {}
        }
    }

    fn show_due_flash(&mut self) -> bool {
        let flash = self.host_windows.due_flash();
        let is_due = flash.is_some();
        if let Some(flash) = flash {
            self.flash(flash);
        }
        is_due
    }

    /// The fold came anew, or the session is over. A window that is still there goes on
    /// with what was typed for it.
    pub(super) fn remake_host_windows(&mut self) {
        self.remake_pick();
        self.remake_calls();
        if self.host_windows.windows.is_empty() && self.view.ui.is_empty() {
            return;
        }
        self.hear_windows();
        let mut before = mem::take(&mut self.host_windows.windows);
        for window in &before {
            self.float_mgr.close(window.id);
        }
        let _ = self.float_mgr.take_events();
        for told in &self.view.ui {
            let is_closed = self.host_windows.closed.contains(&told.win);
            if is_closed || !self.queue.is_for_tab(told.to.as_ref()) {
                continue;
            }
            let known = before.iter().position(|window| window.win == told.win);
            let typing = known.map(|at| before.remove(at).typing).unwrap_or_default();
            self.host_windows.open(told, typing, &mut self.float_mgr);
        }
        for window in before {
            self.return_typing(window.typing);
        }
    }

    /// The host has `window` no more.
    fn let_go(&mut self, HostWindow { id, typing, .. }: HostWindow) {
        self.float_mgr.close(id);
        self.return_typing(typing);
    }

    /// Ahead of a window that goes, or its last keys would go with it.
    fn hear_windows(&mut self) {
        let _ = self
            .host_windows
            .hear(&mut self.float_mgr, &self.queue, true);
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

    pub(super) fn hold_for_host(&mut self, command: CommandKey, keys: Vec<UiKey>) {
        if !self.typeahead.holding() {
            let mode = self.sync_input_mode();
            let hold = Hold::for_host(command, keys, self.keyboard_focus(), mode, self.input_at());
            self.typeahead.hold(hold);
        } else if !self.typeahead.carries(&command, &keys) && !keys.is_empty() {
            self.flash(HELD_KEYS_ABANDONED.to_owned());
        }
    }

    /// Sends `key` to the plugin of the host that bound it everywhere, if one did. What is
    /// typed behind it waits until the handler ended, as for a handler in this process.
    pub(super) fn send_bound_key(&mut self, key: KeyEvent, sight: Sight) -> bool {
        let Some(bound) = Key::from_event(key).filter(|bound| self.is_bound_there(*bound)) else {
            return false;
        };
        if let Some(why) = self.out_of_reach() {
            self.flash(why.into());
            return true;
        }
        let input = UiInput::Press {
            key: bound.notation(),
            normal: self.is_normal_mode(),
        };
        let Some(command) = self.queue.tell_ui(input) else {
            return false;
        };
        self.hold_for_key(command, Some(Pressed::Key(key, sight)));
        true
    }

    /// What is typed does not go into the box.
    fn is_normal_mode(&self) -> bool {
        self.sync_input_mode() != InputMode::Insert
    }

    /// Letters are never bound, whatever a host says.
    pub(super) fn is_bound_there(&self, key: Key) -> bool {
        let is_normal = self.is_normal_mode();
        let mut told = self.view.ui_lists.keys.iter();
        !key.types_text()
            && !key.is_reserved()
            && told.any(|told| told.normal == is_normal && Key::parse(&told.key) == Ok(key))
    }

    /// Gives `key` to a window that takes it without the focus. The box is still where the
    /// user types, so what he types next waits for what the plugin does there.
    pub(super) fn send_claimed_key(&mut self, key: Key) -> bool {
        let Some(id) = self.float_mgr.take_claimed(key) else {
            return false;
        };
        let _ = self.tell_plugins();
        if let Some(command) = self.host_windows.on_its_way(id).cloned() {
            self.hold_for_key(command, None);
        }
        true
    }

    /// `pressed` is what the key does if the plugin passes it on.
    fn hold_for_key(&mut self, command: CommandKey, pressed: Option<Pressed>) {
        if self.typeahead.holding() {
            return;
        }
        let mode = self.sync_input_mode();
        let hold = Hold::for_key(
            command,
            self.keyboard_focus(),
            mode,
            pressed,
            self.input_at(),
        );
        self.typeahead.hold(hold);
    }

    /// The host answered `command`, after all it told that came of it. `took` is how many
    /// keys the window took, or why it got none.
    pub(crate) fn host_answered(&mut self, command: &CommandKey, took: Result<u32, NotTaken>) {
        let is_link_lost = took.as_ref().is_err_and(|error| error.is_link_lost);
        self.plugin_picker.answered(command);
        // Nobody binds the key any more, or its handler passed it on.
        if took == Ok(0) {
            let actions = self.fall_back(Holder::Command(command));
            self.pending_actions.extend(actions);
        }
        let count = match &took {
            Ok(count) => *count as usize,
            Err(_) if is_link_lost => 0,
            // It would refuse them again, so none is left to send.
            Err(_) => usize::MAX,
        };
        self.hear_windows();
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
        }
        if let Some(mut keys) = self.typeahead.answered(command) {
            keys.drain(..count.min(keys.len()));
            self.put_back(keys);
            match self.host_windows.opening.take() {
                // It is for the session on its way.
                Some(opening) => self.host_windows.opening = Some(opening.acked()),
                None => {
                    let actions = self.release_typeahead();
                    self.pending_actions.extend(actions);
                }
            }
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
        let is_told = self.tell_plugins() | self.show_due_flash();
        Dirty::from(is_told || self.waits_for_host().is_some())
    }

    /// Sends what the user did in the windows and the list of plugins since the last look.
    /// `true` if he hears that it goes nowhere.
    pub(crate) fn tell_plugins(&mut self) -> bool {
        let is_reachable = self.out_of_reach().is_none();
        self.tell_pick(is_reachable);
        let is_refused = self.take_typed_in_windows();
        let windows = &mut self.host_windows;
        windows.send(&self.view, &mut self.float_mgr, &self.queue, is_reachable);
        is_refused
    }

    /// Takes in what was typed in the windows and sends none of it yet, so keys that come
    /// together go out together. A window the user closed is gone for the next key.
    pub(super) fn take_typed_in_windows(&mut self) -> bool {
        let offline = self.out_of_reach();
        let windows = &mut self.host_windows;
        let is_refused = windows.hear(&mut self.float_mgr, &self.queue, offline.is_none());
        let refusal = offline.filter(|_| is_refused);
        if let Some(why) = refusal {
            self.flash(why.to_owned());
        }
        refusal.is_some()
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

    /// The terminal has this many cells, and the tab has it or stands behind another. The
    /// host opens no window before it knows the first, and plugins ask it for the second.
    pub(crate) fn tell_sight(&mut self, cols: u16, rows: u16, is_in_front: bool) {
        if self.attached_queue().is_none() {
            return;
        }
        let screen = Some((cols, rows));
        if mem::replace(&mut self.host_windows.screen, screen) != screen {
            self.queue.tell_ui(UiInput::Screen { cols, rows });
        }
        self.looks_at(is_in_front.then(|| self.active_task_id().to_string()));
    }

    /// Which task is on screen, or none ahead of an answer that leaves the session.
    pub(crate) fn looks_at(&mut self, task: Option<String>) {
        if self.host_windows.focus != task {
            self.host_windows.focus.clone_from(&task);
            self.queue.tell_ui(UiInput::Focus { task });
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
    pub(crate) fn tell_ui(&mut self, event: UiEvent) {
        let event = Sequenced {
            seq: Seq(0),
            origin: None,
            by: None,
            event: SessionEvent::Ui(event),
        };
        self.follow(Told { event, run: None }, |_| {});
    }

    /// The plugin reads what is on its way to its window.
    pub(super) fn reads_window(&mut self, win: &WinId) -> Vec<UiKey> {
        let _ = self.tell_plugins();
        let mut windows = self.host_windows.windows.iter();
        let window = windows.find(|window| window.win == *win);
        let Some(batch) = window.and_then(|window| window.typing.on_its_way.as_ref()) else {
            return Vec::new();
        };
        let (command, keys) = (batch.command.clone(), batch.keys.clone());
        self.host_answered(&command, Ok(u32::try_from(keys.len()).unwrap()));
        keys
    }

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
