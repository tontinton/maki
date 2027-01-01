//! Key handlers run on the Lua thread while the user keeps typing. While a
//! handler runs, the keys after it wait here, and once it is done they take
//! the normal key path as if just typed. So a fast `dd` after a vim plugin's
//! `<Esc>` lands in normal mode, and the letter typed after a snippet key
//! cannot change the text under it before the snippet lands.
//!
//! A slash command of a plugin on the host of the session holds them too, and
//! so do a key that is bound there and a window there that closed with keys on
//! their way to it.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{KeyEvent, MouseEventKind};
use maki_lua::{InputMode, Key, KeybindTicket, PASTE, SLICE_WARN, is_reserved};
use maki_protocol::{CommandKey, UiKey};

use super::Msg;
use super::host_windows::SILENT_AFTER;

/// Nobody saw the chat yet that came back this moment.
const LOOK: Duration = Duration::from_secs(1);

/// Where the keys go. A handler that opens a picker may not return until the
/// user closes it, so when the keyboard moves away from where the held keys
/// were typed, they stop waiting and follow it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct KeyboardFocus {
    pub window: Option<u32>,
    pub input: bool,
    pub prompts: Option<Prompts>,
}

/// The modals and prompts up while any is, like an alert, a permission
/// prompt or a question. They answer on a single key, so held keys typed
/// before one opened must not answer it. Which ones are up tells one that
/// opened while the keys waited from one that was already there, and the
/// count of agent prompts opened so far tells a new prompt from an older one
/// of the same kind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Prompts {
    pub up: u32,
    pub opened: u64,
}

/// Whether the user saw what a key would act on when they pressed it.
#[derive(Clone, Copy, Default)]
pub(super) struct Sight {
    /// The input changed or the keyboard moved while the key waited behind a
    /// handler, so the user never saw what it would send. Such a send is
    /// dropped, and so is such a key where a prompt would take it. So was one typed right as
    /// the chat came back from a `/terminal`.
    pub blind: bool,
    /// The user typed it at a window of the host that closed. An `Esc` or a
    /// `Ctrl+C` was to leave that window, so the chat ignores both.
    pub for_window: bool,
}

/// A key or a paste on its way through the bindings, kept in the hold so
/// `ev.fallback()` can still hand it to the host.
#[derive(Clone)]
pub(super) enum Pressed {
    Key(KeyEvent, Sight),
    Paste(String),
}

impl Pressed {
    /// What a binding for this is set on. A press no notation names has none.
    pub fn key(&self) -> Option<Key> {
        match self {
            Self::Key(event, _) => Key::from_event(*event),
            Self::Paste(_) => Some(PASTE),
        }
    }
}

/// The chat input at one moment: the version of its text, and where the
/// cursor and the selection were.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct InputAt {
    pub version: u64,
    pub cursor: usize,
    pub anchor: Option<usize>,
}

impl InputAt {
    /// Whether a key pressed at this lands somewhere else at {now}.
    fn caret_moved(&self, now: &Self) -> bool {
        self.cursor != now.cursor || self.anchor != now.anchor
    }
}

/// The turn of a message that left the wait. Only [`Typeahead`] hands one
/// out, and whatever can start a key handler or put text in needs one. So
/// input that arrives later, like a middle-click paste read in the
/// background, cannot get ahead of the keys still waiting.
pub(super) struct Turn(());

/// What the keys wait for.
enum HeldBy {
    Handler {
        ticket: u64,
        plugin: Arc<str>,
        key: Key,
    },
    /// The host has yet to answer `command`. That is a slash command, or it
    /// brought `keys` to a window that is gone by now.
    Host {
        command: CommandKey,
        keys: Vec<UiKey>,
    },
    /// The same for a key that a plugin there bound, or took for its popup. It acts on
    /// the box as the user sees it, like a handler here.
    Key { command: CommandKey },
}

/// Names a hold to whoever hears that its wait is over.
#[derive(Clone, Copy)]
pub(super) enum Holder<'a> {
    Ticket(u64),
    Command(&'a CommandKey),
}

pub(super) struct Hold {
    by: HeldBy,
    since: Instant,
    focus: KeyboardFocus,
    /// The mode the key was bound in. A normal mode key does not type, and
    /// its fallback must not either, or a plugin could switch to insert
    /// mode first and read every key the user types.
    mode: InputMode,
    /// Taken by the first `ev.fallback()`, so a second one does nothing.
    pressed: Option<Pressed>,
    /// The input at the press, to tell whether it changed while the keys
    /// waited.
    input: InputAt,
}

impl Hold {
    pub fn new(
        ticket: &KeybindTicket,
        focus: KeyboardFocus,
        mode: InputMode,
        pressed: Pressed,
        input: InputAt,
    ) -> Self {
        Self {
            by: HeldBy::Handler {
                ticket: ticket.id(),
                plugin: Arc::clone(ticket.plugin()),
                key: ticket.key(),
            },
            since: Instant::now(),
            focus,
            mode,
            pressed: Some(pressed),
            input,
        }
    }

    pub fn for_host(
        command: CommandKey,
        keys: Vec<UiKey>,
        focus: KeyboardFocus,
        mode: InputMode,
        input: InputAt,
    ) -> Self {
        Self {
            by: HeldBy::Host { command, keys },
            since: Instant::now(),
            focus,
            mode,
            pressed: None,
            input,
        }
    }

    pub fn for_key(
        command: CommandKey,
        focus: KeyboardFocus,
        mode: InputMode,
        pressed: Pressed,
        input: InputAt,
    ) -> Self {
        Self {
            by: HeldBy::Key { command },
            since: Instant::now(),
            focus,
            mode,
            pressed: Some(pressed),
            input,
        }
    }

    fn is_for_host(&self) -> bool {
        !matches!(self.by, HeldBy::Handler { .. })
    }

    /// Whether a window closed with keys on their way to it.
    fn is_for_window(&self) -> bool {
        matches!(&self.by, HeldBy::Host { keys, .. } if !keys.is_empty())
    }

    fn is_of(&self, holder: Holder<'_>) -> bool {
        match (&self.by, holder) {
            (HeldBy::Handler { ticket, .. }, Holder::Ticket(of)) => *ticket == of,
            (HeldBy::Host { command, .. } | HeldBy::Key { command }, Holder::Command(of)) => {
                command == of
            }
            _ => false,
        }
    }

    /// For the log, so without what was typed.
    fn holder(&self) -> String {
        match &self.by {
            HeldBy::Handler { plugin, key, .. } => format!("{plugin} {}", key.notation()),
            HeldBy::Host { command, .. } | HeldBy::Key { command } => format!("command {command}"),
        }
    }
}

#[derive(Default)]
pub(super) struct Typeahead {
    hold: Option<Hold>,
    queue: VecDeque<(Msg, Sight)>,
    /// When the chat came back from a `/terminal`.
    back_at: Option<Instant>,
}

impl Typeahead {
    /// Of a chat that comes back from a `/terminal`. What was held ahead of that is gone, as it
    /// was for the shell.
    pub fn behind_a_terminal() -> Self {
        Self {
            back_at: Some(Instant::now()),
            ..Self::default()
        }
    }

    pub fn holding(&self) -> bool {
        self.hold.is_some()
    }

    /// Whether the host has yet to say which keys a closed window took.
    pub fn holds_for_window(&self) -> bool {
        self.hold.as_ref().is_some_and(Hold::is_for_window)
    }

    /// Keys only start a handler once the keys before them have gone, and the
    /// keys that skip the wait can never be bound, so only a free
    /// [`Typeahead`] takes a hold.
    pub fn hold(&mut self, hold: Hold) {
        debug_assert!(self.hold.is_none(), "only a free typeahead takes a hold");
        self.hold = Some(hold);
    }

    /// Keeps {msg} while a handler runs or keys before it still wait.
    pub fn defer(&mut self, msg: Msg) -> Option<(Msg, Sight, Turn)> {
        let is_early = self.back_at.is_some_and(|back| back.elapsed() < LOOK);
        if (self.hold.is_none() && self.queue.is_empty()) || !waits(&msg) {
            let for_window = self.holds_for_window();
            let sight = Sight {
                blind: for_window || is_early,
                for_window,
            };
            return Some((msg, sight, Turn(())));
        }
        let sight = Sight {
            blind: is_early,
            for_window: false,
        };
        self.queue.push_back((msg, sight));
        None
    }

    /// Drops the waiting keys and the fallback of the key they wait for.
    /// Returns whether any typed key was dropped. A fallback alone is not
    /// something the user typed, so it goes without a word.
    pub fn abandon(&mut self) -> bool {
        let pressed = self.hold.as_mut().and_then(|hold| hold.pressed.take());
        if pressed.is_none() && self.queue.is_empty() {
            return false;
        }
        tracing::debug!(
            dropped = self.queue.len(),
            fallback = pressed.is_some(),
            "held keys dropped: the user pressed Ctrl+C"
        );
        let dropped = !self.queue.is_empty();
        self.queue.clear();
        dropped
    }

    /// A handler we stopped waiting for can still finish later, while another
    /// key's handler holds. Its report must not let those keys go early.
    pub fn held_by(&self, holder: Holder<'_>) -> bool {
        self.hold.as_ref().is_some_and(|hold| hold.is_of(holder))
    }

    /// Whether to stop waiting without the handler: it ran past the slow
    /// handler warning, so a hung plugin cannot freeze typing, or the
    /// keyboard moved. Keys on their way to a closed window come back wherever
    /// the keyboard is by then, and the host gets longer to say which.
    pub fn stale(&self, focus: impl FnOnce() -> KeyboardFocus) -> bool {
        self.stale_at(Instant::now(), focus)
    }

    fn stale_at(&self, now: Instant, focus: impl FnOnce() -> KeyboardFocus) -> bool {
        let Some(hold) = &self.hold else {
            return false;
        };
        let patience = if hold.is_for_window() {
            SILENT_AFTER
        } else {
            SLICE_WARN
        };
        let slow = now.saturating_duration_since(hold.since) >= patience;
        if slow {
            tracing::warn!(
                held_by = hold.holder(),
                queued = self.queue.len(),
                "still no word of what holds them, letting the held keys through"
            );
        }
        slow || (!hold.is_for_window() && focus() != hold.focus)
    }

    /// The press behind {holder}, while it still holds the keys after it,
    /// the keyboard is still at {focus} and in {mode}, where the user
    /// pressed it, and the cursor and the selection of {input} are still
    /// where they were. A key
    /// would otherwise land somewhere the user never aimed it. When the text
    /// is no longer at the press's version, whoever wrote it, the key was
    /// pressed on text the user no longer sees, so it sends nothing.
    pub fn take_fallback(
        &mut self,
        holder: Holder<'_>,
        focus: KeyboardFocus,
        mode: InputMode,
        input: &InputAt,
    ) -> Option<Pressed> {
        let hold = self.hold.as_mut().filter(|hold| {
            hold.is_of(holder)
                && hold.focus == focus
                && hold.mode == mode
                && !hold.input.caret_moved(input)
        })?;
        let mut pressed = hold.pressed.take()?;
        if hold.input.version != input.version
            && let Pressed::Key(_, sight) = &mut pressed
        {
            sight.blind = true;
        }
        Some(pressed)
    }

    /// The fallback of {holder} took the input from {before} to {after}. The
    /// user typed the keys behind it expecting that change, so it leaves them
    /// sighted, unless something else had changed the input first.
    pub fn fell_back(&mut self, holder: Holder<'_>, before: &InputAt, after: InputAt) {
        if let Some(hold) = self
            .hold
            .as_mut()
            .filter(|hold| hold.is_of(holder) && hold.input == *before)
        {
            hold.input = after;
        }
    }

    /// {input} is the chat input now. When its text, its cursor or its
    /// selection changed while the keys waited, whoever changed them, or the
    /// keyboard moved, they were typed blind to the change, see
    /// [`Sight::blind`]. So were those behind a [`HeldBy::Host`], as the user
    /// aimed them at a window.
    ///
    /// The keys follow the keyboard to {focus}, a window or a picker the
    /// handler opened included, except while a modal or a prompt is up that
    /// was not where they were typed: the user never saw it, so a held `y`
    /// would approve a call nobody read. Those keys are dropped, and this
    /// says whether there were any.
    pub fn release(&mut self, input: &InputAt, focus: KeyboardFocus) -> bool {
        let Some(hold) = self.hold.take() else {
            return false;
        };
        if focus.prompts.is_some() && focus.prompts != hold.focus.prompts {
            let dropped = self.queue.len();
            self.queue.clear();
            tracing::warn!(
                held_by = hold.holder(),
                dropped,
                "held keys dropped: a modal or a prompt opened while they waited"
            );
            return dropped > 0;
        }
        let is_aimed_elsewhere = matches!(hold.by, HeldBy::Host { .. });
        if is_aimed_elsewhere || hold.input != *input || hold.focus != focus {
            for (_, sight) in &mut self.queue {
                sight.blind = true;
                sight.for_window |= hold.is_for_window();
            }
        }
        false
    }

    /// Puts {keys} ahead of all that waits, typed at a window that did not take
    /// them. They follow the keyboard to the window at {focus}. Without one they
    /// were not meant for a prompt that is up, and this says whether that dropped
    /// any. Those that cannot wait were pressed to leave that window.
    pub fn put_back(&mut self, keys: Vec<UiKey>, focus: &KeyboardFocus) -> bool {
        let pressed = keys.into_iter().filter_map(|key| match key {
            UiKey::Key(key) => Some(Msg::Key(Key::parse(&key).ok()?.into())),
            UiKey::Paste(text) => Some(Msg::Paste(text)),
        });
        let pressed: Vec<Msg> = pressed.filter(waits).collect();
        if focus.prompts.is_some() && focus.window.is_none() {
            return !pressed.is_empty();
        }
        for msg in pressed.into_iter().rev() {
            let sight = Sight {
                blind: true,
                for_window: true,
            };
            self.queue.push_front((msg, sight));
        }
        false
    }

    /// The host answered {command}. Returns the keys it brought to a window, if
    /// the wait is for that answer.
    pub fn answered(&self, command: &CommandKey) -> Option<Vec<UiKey>> {
        let hold = self.hold.as_ref()?;
        let hold = hold.is_of(Holder::Command(command)).then_some(hold)?;
        match &hold.by {
            HeldBy::Host { keys, .. } => Some(keys.clone()),
            _ => Some(Vec::new()),
        }
    }

    /// Since when the keys wait for the host.
    pub fn waits_for_host(&self) -> Option<Duration> {
        let hold = self.hold.as_ref().filter(|hold| hold.is_for_host())?;
        Some(hold.since.elapsed())
    }

    /// Takes over another tab's hold and queue, so its keys still wait for
    /// the same handler, now at {focus} on the input there, {input}. The press
    /// stays behind: a fallback would land in a tab the user never pressed it
    /// in. Keys a hold carried over were typed blind to the new tab. A hold for
    /// the host stays too, as its answer comes to the tab that asked.
    pub fn adopt(&mut self, from: Self, focus: KeyboardFocus, input: InputAt) {
        debug_assert!(
            self.hold.as_ref().is_none_or(Hold::is_for_host),
            "only the focused tab waits for a handler"
        );
        let blind = from.hold.is_some();
        let for_window = from.holds_for_window();
        self.queue
            .extend(from.queue.into_iter().map(|(msg, mut sight)| {
                sight.blind |= blind;
                sight.for_window |= for_window;
                (msg, sight)
            }));
        if let Some(hold) = from.hold.filter(|hold| !hold.is_for_host()) {
            self.hold = Some(Hold {
                focus,
                pressed: None,
                input,
                ..hold
            });
        }
    }

    /// The next message to replay. Stops as soon as a replayed key starts a
    /// handler of its own, and the rest wait for that one.
    pub fn next(&mut self) -> Option<(Msg, Sight, Turn)> {
        if self.hold.is_some() {
            return None;
        }
        let (msg, sight) = self.queue.pop_front()?;
        Some((msg, sight, Turn(())))
    }
}

/// Clicks place the cursor and drags select, so they are ordered with the
/// keys. A button release goes with its press. Scrolls and agent events do
/// not depend on the keys before them. Leaving and suspending cannot wait on
/// a plugin, and no plugin can bind those keys. Every other key waits, `Esc`
/// included, since a popup or a picker ahead of it may take it.
fn waits(msg: &Msg) -> bool {
    match msg {
        Msg::Key(key) => !is_reserved(*key),
        Msg::Paste(_) => true,
        Msg::Mouse(mouse) => matches!(
            mouse.kind,
            MouseEventKind::Down(_) | MouseEventKind::Up(_) | MouseEventKind::Drag(_)
        ),
        Msg::Scroll { .. } => false,
        #[cfg(test)]
        Msg::Agent(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_case::test_case;

    const TYPING: KeyboardFocus = KeyboardFocus {
        window: None,
        input: true,
        prompts: None,
    };

    fn held_since(since: Instant) -> Typeahead {
        Typeahead {
            hold: Some(Hold {
                by: HeldBy::Handler {
                    ticket: 1,
                    plugin: Arc::from("plug"),
                    key: Key::parse("<Tab>").unwrap(),
                },
                since,
                focus: TYPING,
                mode: InputMode::Insert,
                pressed: None,
                input: InputAt {
                    version: 0,
                    cursor: 0,
                    anchor: None,
                },
            }),
            ..Typeahead::default()
        }
    }

    /// A key behind the `exit` of a shell can still be meant for that, also if a plugin holds it
    /// up first.
    #[test_case(Typeahead::default, Duration::ZERO => false ; "in_the_chat")]
    #[test_case(Typeahead::behind_a_terminal, Duration::ZERO => true ; "as_the_chat_comes_back")]
    #[test_case(Typeahead::behind_a_terminal, LOOK => false ; "once_he_saw_it")]
    fn a_key_typed_behind_a_terminal_is_blind(chat: fn() -> Typeahead, later: Duration) -> bool {
        let mut chat = chat();
        chat.back_at = chat.back_at.and_then(|back| back.checked_sub(later));
        let key = || Msg::Key(Key::parse("y").unwrap().into());
        let (_, sight, _) = chat.defer(key()).unwrap();

        chat.hold = held_since(Instant::now()).hold;
        assert!(chat.defer(key()).is_none());
        chat.hold = None;
        let (_, held, _) = chat.next().unwrap();

        assert_eq!(held.blind, sight.blind);
        sight.blind
    }

    #[test_case(Duration::ZERO => false ; "a_handler_at_work_keeps_holding")]
    #[test_case(SLICE_WARN     => true  ; "a_slow_handler_lets_go")]
    fn a_hold_goes_stale(age: Duration) -> bool {
        let since = Instant::now();
        held_since(since).stale_at(since + age, || TYPING)
    }

    impl Typeahead {
        /// What the keys wait for the host to answer.
        pub fn command(&self) -> Option<CommandKey> {
            match &self.hold.as_ref()?.by {
                HeldBy::Host { command, .. } | HeldBy::Key { command } => Some(command.clone()),
                HeldBy::Handler { .. } => None,
            }
        }

        pub fn age(&mut self, time: Duration) {
            if let Some(hold) = &mut self.hold {
                hold.since = hold.since.checked_sub(time).unwrap();
            }
        }
    }
}
