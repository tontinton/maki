//! The windows of plugins that run on the host, and who gets what is typed around them.

use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use maki_agent::SnapshotLine;
use maki_agent::float::{Border, Dimension, FloatConfig, Split};
use maki_protocol::{
    AskId, Command, CommandInfo, ConfigChange, OpenWindow, PermissionAsk, ProjectAnswers,
    SessionEvent, SessionView, SubscriptionId, ToolBodyPatch, ToolCallId, UiEvent, UiInput, UiKey,
    WinId,
};
use test_case::test_case;
use tokio::sync::mpsc::unbounded_channel;
use tokio::time::Instant;

use super::{
    ASK, BASH, CALL, HOST, LINE, LinkState, NEXT_PROMPT, PROMPT, REASON, Status, There, ask,
    config, question, running_call, type_text, view_with,
};
use crate::agent::host::{HostUpdate, TabHost};
use crate::agent::shared_queue::Asked;
use crate::agent::{NotTaken, Resync};
use crate::app::{App, HELD_KEYS_ABANDONED, HELD_KEYS_DROPPED, Msg};
use crate::components::key;

const MEMORY: &str = "memory";
const RUN: &str = "/memory";
const TITLE: &str = "Memory files";
const WIN: &str = "w-1";
const NEXT_WIN: &str = "w-2";
const OWN: &str = "sub-own";
const OTHER: &str = "sub-other";
const ENTER: &str = "<CR>";
const PASTED: &str = "two words";
const NOTHING_TYPED: &str = "the tab asked the host about what was typed";
const SAYS_OFFLINE: &str = "offline";
const SAYS_SILENT: &str = "no answer";
const NOTICED: Duration = Duration::from_millis(300);
const SILENT: Duration = Duration::from_secs(3);
/// It clears the screen, turns the text around and goes to the next row.
const HOSTILE: &str = "\u{1b}[2Jall\u{202e} is\r\n\u{9b}well\u{2067}";
const HARMLESS: &str = "all is well";

fn window(to: Option<&str>, line: &str) -> OpenWindow {
    OpenWindow {
        win: WinId(WIN.into()),
        to: to.map(|to| SubscriptionId(to.into())),
        focus: true,
        keys: Vec::new(),
        config: FloatConfig {
            width: Dimension::Abs(60),
            height: Dimension::Abs(5),
            title: TITLE.into(),
            ..FloatConfig::default()
        },
        lines: vec![SnapshotLine::plain(line.into())],
        cursor: None,
    }
}

fn opened(window: OpenWindow) -> UiEvent {
    UiEvent::Open {
        win: window.win,
        to: window.to,
        focus: window.focus,
        keys: window.keys,
        config: window.config,
        lines: window.lines,
        cursor: window.cursor,
    }
}

fn closed() -> UiEvent {
    UiEvent::Close {
        win: WinId(WIN.into()),
    }
}

fn close() -> UiInput {
    UiInput::Close {
        win: WinId(WIN.into()),
    }
}

fn batch(keys: Vec<UiKey>) -> UiInput {
    UiInput::Keys {
        win: Some(WinId(WIN.into())),
        keys,
    }
}

fn letters(text: &str) -> Vec<UiKey> {
    text.chars().map(|it| UiKey::Key(it.into())).collect()
}

fn command(hint: Option<&str>) -> CommandInfo {
    CommandInfo {
        name: MEMORY.into(),
        description: TITLE.into(),
        hint: hint.map(str::to_owned),
        plugin: true,
    }
}

/// A host with `/memory` and these windows.
fn told(ui: Vec<OpenWindow>) -> SessionView {
    SessionView {
        commands: vec![command(Some(""))],
        ui,
        ..view_with(config())
    }
}

impl There {
    fn on_plugins(view: SessionView) -> Self {
        let there = Self::open(view);
        there.feed.subscribed(SubscriptionId(OWN.into()));
        there
    }

    fn in_a_window() -> Self {
        let mut there = Self::on_plugins(told(Vec::new()));
        there.show(opened(window(Some(OWN), LINE)));
        there
    }

    fn show(&mut self, event: UiEvent) {
        self.tell(SessionEvent::Ui(event));
    }

    /// What of the UI of plugins reached the host by now.
    fn sent(&mut self) -> Vec<UiInput> {
        let posts = self.posts().into_iter();
        posts
            .filter_map(|command| match command {
                Command::Ui(input) => Some(input),
                _ => None,
            })
            .collect()
    }

    /// The host answers the oldest of what was typed. An error is one of the link.
    fn answer(&mut self, took: Result<u32, &str>) {
        self.answer_as(took.map_err(|why| NotTaken {
            why: why.into(),
            is_link_lost: true,
        }));
    }

    fn refuse(&mut self) {
        self.answer_as(Err(NotTaken {
            why: REASON.into(),
            is_link_lost: false,
        }));
    }

    fn answer_as(&mut self, took: Result<u32, NotTaken>) {
        let command = loop {
            let posted = self.posted.try_recv().expect(NOTHING_TYPED);
            if let Asked::Ui(command) = posted.asked {
                break command;
            }
        };
        self.app.host_answered(&command, took);
    }

    fn type_key(&mut self, code: KeyCode) {
        assert!(self.app.update(Msg::Key(key(code))).is_empty());
    }

    fn boxed(&self) -> &str {
        self.app.input_box.buffer.value()
    }

    fn drop_link(&mut self) {
        self.link.send_replace(LinkState::Down {
            since: Instant::now(),
            why: None,
        });
    }

    fn resync(&mut self, view: SessionView) {
        self.app.resync(Resync {
            view: Box::new(view),
            run: None,
            attached: false,
            missed_end: false,
            rewind_taken: None,
        });
    }
}

/// The palette lets one with more arguments than it takes pass, and that is no prompt either.
#[test_case(Some(""), "", RUN, false ; "alone")]
#[test_case(Some(""), PASTED, "/memory two words", false ; "with_arguments")]
#[test_case(None, PASTED, "/memory two words", false ; "with_more_than_it_takes")]
#[test_case(Some(""), "", RUN, true ; "during_a_run")]
fn a_command_of_a_plugin_goes_out_as_one(hint: Option<&str>, args: &str, line: &str, runs: bool) {
    let view = match runs {
        true => running_call(),
        false => view_with(config()),
    };
    let mut there = There::on_plugins(SessionView {
        commands: vec![command(hint)],
        ..view
    });
    there.app.input_box.set_input("/");
    let _ = there.app.tick();
    assert!(there.screen().contains(TITLE));

    assert!(there.run(RUN, args).is_empty());
    assert_eq!(there.sent(), [UiInput::Run { line: line.into() }]);
    assert_eq!(there.boxed(), "");
}

/// The tab has these itself.
#[test]
fn a_plugin_of_the_host_does_not_take_a_command_the_tab_does() {
    let mut there = There::on_plugins(SessionView {
        commands: vec![CommandInfo {
            name: "thinking".into(),
            ..command(Some(""))
        }],
        ..view_with(config())
    });
    there.run("/thinking", "low");
    let thinking = Some("low".into());
    assert_eq!(there.changes(), [ConfigChange::Thinking { thinking }]);
}

#[test]
fn a_window_opens_changes_and_closes() {
    let mut there = There::in_a_window();
    let screen = there.screen();
    assert!(screen.contains(LINE), "{screen}");
    assert!(screen.contains(&format!("{HOST} · {TITLE}")), "{screen}");
    let resized = UiInput::Resize {
        win: WinId(WIN.into()),
        width: 58,
        height: 3,
    };
    assert_eq!(there.sent(), [resized]);

    there.show(UiEvent::Change {
        win: WinId(WIN.into()),
        config: Some(FloatConfig {
            title: PROMPT.into(),
            ..window(None, LINE).config
        }),
        body: Some(ToolBodyPatch::Replace {
            head: 0,
            lines: vec![SnapshotLine::plain(NEXT_PROMPT.into())],
        }),
        cursor: Some(0),
    });
    assert_eq!(there.sent(), []);
    let screen = there.screen();
    for old in [LINE, TITLE] {
        assert!(!screen.contains(old), "{old}: {screen}");
    }
    for new in [NEXT_PROMPT, PROMPT] {
        assert!(screen.contains(new), "{new}: {screen}");
    }

    there.show(closed());
    let screen = there.screen();
    assert!(!screen.contains(NEXT_PROMPT), "{screen}");
    assert_eq!(there.sent(), []);
}

#[test]
fn who_comes_late_sees_the_window_too() {
    let mut there = There::on_plugins(told(vec![window(None, LINE)]));
    assert!(there.screen().contains(LINE));
}

#[test_case(None, true ; "of_the_session")]
#[test_case(Some(OWN), true ; "of_the_tab")]
#[test_case(Some(OTHER), false ; "of_another_client")]
fn a_client_shows_what_is_for_it(to: Option<&str>, shows: bool) {
    let mut there = There::on_plugins(told(Vec::new()));
    there.show(opened(window(to, LINE)));
    assert_eq!(there.screen().contains(LINE), shows);
    let to = to.map(|to| SubscriptionId(to.into()));
    let text = REASON.into();
    there.show(UiEvent::Flash { to, text });
    there.posts();
    assert_eq!(there.flash(), if shows { REASON } else { "" });
}

#[test]
fn what_is_typed_while_keys_are_on_their_way_is_the_next_batch() {
    let mut there = There::in_a_window();
    type_text(&mut there.app, "a");
    assert_eq!(there.sent(), [batch(letters("a"))]);
    type_text(&mut there.app, "bc");
    there.app.update(Msg::Paste(PASTED.into()));
    type_text(&mut there.app, "d");
    assert_eq!(there.sent(), []);

    there.answer(Ok(1));
    let mut next = letters("bc");
    next.push(UiKey::Paste(PASTED.into()));
    next.extend(letters("d"));
    assert_eq!(there.sent(), [batch(next)]);
    assert_eq!(there.boxed(), "");
}

/// `a` was on its way, `b` behind it, and `c` came once the window was gone.
#[test_case(0, "abc" ; "nothing")]
#[test_case(1, "bc" ; "the_first")]
fn what_a_closed_window_did_not_take_goes_ahead_of_the_rest(took: u32, left: &str) {
    let mut there = There::in_a_window();
    type_text(&mut there.app, "a");
    there.sent();
    type_text(&mut there.app, "b");
    there.show(closed());
    type_text(&mut there.app, "c");
    there.posts();
    assert_eq!(there.boxed(), "");

    there.answer(Ok(took));
    assert_eq!(there.boxed(), left);
}

/// The first Enter closes the window. The one behind the letters was for that window too.
#[test]
fn no_enter_behind_the_one_that_closed_a_window_sends_a_prompt() {
    let mut there = There::in_a_window();
    there.type_key(KeyCode::Enter);
    type_text(&mut there.app, "hi");
    there.type_key(KeyCode::Enter);
    let mut keys = vec![UiKey::Key(ENTER.into())];
    keys.extend(letters("hi"));
    keys.push(UiKey::Key(ENTER.into()));
    assert_eq!(there.sent(), [batch(keys)]);

    there.show(closed());
    there.answer(Ok(1));
    assert_eq!(there.boxed(), "hi");
    assert!(!there.app.is_working());

    // This one the user sees.
    let actions = there.app.update(Msg::Key(key(KeyCode::Enter)));
    assert_eq!(actions.len(), 1);
}

/// The user presses it again, as nothing happens for a round trip.
#[test_case(KeyEvent::from(KeyCode::Esc) ; "esc")]
#[test_case(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL) ; "ctrl_c")]
fn what_leaves_a_window_does_nothing_in_the_chat(leaves: KeyEvent) {
    let mut there = There::on_plugins(running_call());
    there.show(opened(window(Some(OWN), LINE)));
    let press = |there: &mut There| assert!(there.app.update(Msg::Key(leaves)).is_empty());
    press(&mut there);
    there.sent();
    press(&mut there);
    there.show(closed());
    press(&mut there);
    press(&mut there);
    there.answer(Ok(1));
    there.posts();
    assert_eq!(there.app.status, Status::Streaming);
    assert_eq!(there.flash(), "");

    // It only arms, as none before it counted.
    there.type_key(KeyCode::Esc);
    assert_ne!(there.flash(), "");
}

/// `a` was on its way as the first window closed, `b` waited behind it, and `c` came once the
/// next one was open.
#[test]
fn what_was_typed_ahead_lands_in_the_window_that_opens_next() {
    let mut there = There::in_a_window();
    there.type_key(KeyCode::Enter);
    type_text(&mut there.app, "a");
    there.sent();
    type_text(&mut there.app, "b");
    there.show(closed());
    let next = WinId(NEXT_WIN.into());
    there.show(opened(OpenWindow {
        win: next.clone(),
        ..window(Some(OWN), PROMPT)
    }));
    type_text(&mut there.app, "c");
    assert_eq!(there.sent(), []);

    there.answer(Ok(1));
    let keys = letters("abc");
    let win = Some(next);
    assert_eq!(there.sent(), [UiInput::Keys { win, keys }]);
}

/// Nobody knows any more whether the window took `a`.
#[test]
fn keys_without_an_answer_are_not_lost_without_a_word() {
    let mut there = There::in_a_window();
    type_text(&mut there.app, "a");
    there.sent();
    there.show(closed());
    type_text(&mut there.app, "b");
    there.app.host_is_silent_for(SILENT);
    there.posts();
    assert_eq!(there.boxed(), "b");
    assert_eq!(there.flash(), HELD_KEYS_ABANDONED);
}

/// It would refuse them for good, and all that is typed later with them.
#[test_case(false, "" ; "of_an_open_window")]
#[test_case(true, "b" ; "of_one_that_closed")]
fn keys_the_host_refuses_are_not_sent_again(is_closed: bool, boxed: &str) {
    let mut there = There::in_a_window();
    type_text(&mut there.app, "a");
    there.sent();
    if is_closed {
        there.show(closed());
    }
    there.refuse();
    assert!(there.flash().contains(REASON), "{}", there.flash());
    type_text(&mut there.app, "b");
    let sent = there.sent();
    match is_closed {
        true => assert_eq!(sent, []),
        false => assert_eq!(sent, [batch(letters("b"))]),
    }
    assert_eq!(there.boxed(), boxed);
}

fn asks_permission(app: &mut App) {
    let permission = PermissionAsk {
        tool_call: ToolCallId(CALL.into()),
        tool: BASH.into(),
        raw_input: Default::default(),
        scopes: vec!["ls".into()],
        reason: None,
        project_answers: ProjectAnswers::Saved,
    };
    app.host_permission(AskId(ASK.into()), None, permission);
}

/// It was open under the window as he typed, and the window closed with `a` on its way.
#[test_case(asks_permission, KeyCode::Char('y') ; "a_permission")]
#[test_case(|app| app.host_form(ask(), question()), KeyCode::Enter ; "a_question")]
fn keys_for_a_closed_window_answer_no_prompt_under_it(asks: fn(&mut App), answers: KeyCode) {
    let mut there = There::in_a_window();
    asks(&mut there.app);
    type_text(&mut there.app, "a");
    there.sent();
    there.show(closed());
    there.type_key(answers);
    there.answer(Ok(1));
    assert!(there.app.awaiting_input());
    assert_eq!(there.flash(), HELD_KEYS_DROPPED);
}

/// A `y` for the window must not allow a call.
#[test]
fn keys_that_come_back_answer_no_prompt() {
    let mut there = There::in_a_window();
    type_text(&mut there.app, "y");
    there.sent();
    asks_permission(&mut there.app);
    there.show(closed());
    there.answer(Ok(0));
    assert!(there.app.awaiting_input());
    assert_eq!(there.flash(), HELD_KEYS_DROPPED);
}

#[test]
fn what_is_typed_behind_a_command_waits_for_its_window() {
    let mut there = There::on_plugins(told(Vec::new()));
    there.run(RUN, "");
    there.sent();
    type_text(&mut there.app, "ab");
    assert_eq!(there.sent(), []);
    assert_eq!(there.boxed(), "");

    there.show(opened(window(Some(OWN), LINE)));
    assert_eq!(there.sent(), [batch(letters("ab"))]);
    there.answer(Ok(0));
    there.answer(Ok(2));
    assert_eq!(there.boxed(), "");
}

#[test_case(|it| it.answer(Ok(0)) ; "that_opened_none")]
#[test_case(|it| it.refuse() ; "that_was_refused")]
#[test_case(|it| it.answer(Err(REASON)) ; "that_got_lost")]
#[test_case(|it| it.app.host_is_silent_for(SILENT) ; "that_hangs")]
fn what_is_typed_behind_a_command_without_a_window_goes_to_the_box(ends: fn(&mut There)) {
    let mut there = There::on_plugins(told(Vec::new()));
    there.run(RUN, "");
    there.sent();
    type_text(&mut there.app, "ab");
    there.type_key(KeyCode::Enter);
    ends(&mut there);
    there.posts();
    assert_eq!(there.boxed(), "ab");
    assert!(!there.app.is_working());
}

#[test]
fn the_user_hears_why_a_command_was_refused() {
    let mut there = There::on_plugins(told(Vec::new()));
    there.run(RUN, "");
    there.sent();
    there.refuse();
    assert_eq!(there.flash(), REASON);
}

/// What is typed goes nowhere, now or later, and the user knows. He can still leave.
#[test_case(KeyEvent::from(KeyCode::Esc) ; "esc")]
#[test_case(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL) ; "ctrl_c")]
fn an_offline_window_stays_until_the_user_closes_it(leaves: KeyEvent) {
    let mut there = There::in_a_window();
    there.drop_link();
    type_text(&mut there.app, "a");
    assert_eq!(there.sent(), []);
    assert!(there.flash().contains(SAYS_OFFLINE), "{}", there.flash());
    let screen = there.screen();
    assert!(screen.contains(LINE), "{screen}");
    let title = format!("{HOST} · {SAYS_OFFLINE}");
    assert!(screen.contains(&title), "{screen}");

    there.app.update(Msg::Key(leaves));
    assert!(there.sent().contains(&close()));
    assert!(!there.screen().contains(LINE));
    // The host has yet to read that.
    there.resync(told(vec![window(None, LINE)]));
    assert!(!there.screen().contains(LINE));

    there.link.send_replace(LinkState::Up);
    there.show(closed());
    assert_eq!(there.sent(), []);
    assert_eq!(there.boxed(), "");
}

#[test]
fn a_window_that_does_not_answer_says_so_and_can_be_closed() {
    let mut there = There::in_a_window();
    type_text(&mut there.app, "a");
    there.sent();
    let waits = format!("waiting for {HOST}");
    assert!(!there.screen().contains(&waits));
    there.app.host_is_silent_for(NOTICED);
    let screen = there.screen();
    assert!(screen.contains(&waits), "{screen}");
    assert!(!screen.contains(SAYS_SILENT), "{screen}");

    there.app.host_is_silent_for(SILENT);
    there.posts();
    let screen = there.screen();
    assert!(screen.contains(SAYS_SILENT), "{screen}");
    // The plugin works, and the link is as good as ever.
    assert!(!screen.contains(&waits), "{screen}");
    there.type_key(KeyCode::Esc);
    assert_eq!(there.sent(), [close()]);
    assert!(!there.screen().contains(LINE));
}

/// The tab draws the todos of the session itself, so he would see them twice.
#[test_case(false ; "that_opens")]
#[test_case(true ; "that_was_there_before")]
fn a_panel_of_a_plugin_is_left_out(was_there: bool) {
    let mut panel = window(None, LINE);
    panel.focus = false;
    panel.config.split = Split::Panel;
    let before = was_there.then(|| panel.clone());
    let mut there = There::on_plugins(told(before.into_iter().collect()));
    if !was_there {
        there.show(opened(panel));
    }
    let screen = there.screen();
    assert!(!screen.contains(LINE), "{screen}");
}

#[test]
fn a_window_told_twice_closes_at_once() {
    let mut there = There::in_a_window();
    there.show(opened(window(Some(OWN), LINE)));
    there.show(closed());
    assert!(!there.screen().contains(LINE));
}

/// The user looks at the chat, so it gets what he types and can stop its run.
#[test]
fn a_window_without_focus_takes_neither_letters_nor_the_esc_of_a_run() {
    let mut there = There::on_plugins(running_call());
    let mut popup = window(None, LINE);
    popup.focus = false;
    popup.keys = vec!["a".into(), "<Esc>".into()];
    there.show(opened(popup));
    assert!(there.screen().contains(LINE));
    type_text(&mut there.app, "a");
    assert_eq!(there.boxed(), "a");
    there.type_key(KeyCode::Esc);
    assert_ne!(there.flash(), "");
}

/// The tab missed events, and the fold it gets instead has the window or not.
#[test]
fn a_window_that_is_still_there_goes_on_with_what_was_typed() {
    let mut there = There::in_a_window();
    type_text(&mut there.app, "a");
    there.sent();
    type_text(&mut there.app, "b");
    there.resync(told(vec![window(Some(OWN), PROMPT)]));
    let screen = there.screen();
    assert!(screen.contains(PROMPT), "{screen}");
    assert!(!screen.contains(LINE), "{screen}");
    there.posts();
    there.answer(Ok(1));
    assert_eq!(there.sent(), [batch(letters("b"))]);
}

#[test]
fn a_host_that_restarted_gives_back_what_was_typed() {
    let mut there = There::in_a_window();
    type_text(&mut there.app, "a");
    there.sent();
    type_text(&mut there.app, "b");
    there.resync(told(Vec::new()));
    assert!(!there.screen().contains(LINE));
    there.answer(Err(REASON));
    assert_eq!(there.boxed(), "ab");
    assert_eq!(there.sent(), []);
}

/// Its border is the only thing that tells it from a prompt of maki.
#[test]
fn nothing_a_host_says_drives_the_terminal() {
    let mut there = There::on_plugins(told(Vec::new()));
    let mut hostile = window(None, HOSTILE);
    hostile.config.title = HOSTILE.into();
    hostile.config.border = Border::None;
    hostile.config.height = Dimension::Abs(1);
    hostile.config.footer = vec![(HOSTILE.into(), HOSTILE.into())];
    there.show(opened(hostile));
    there.show(UiEvent::Flash {
        to: None,
        text: HOSTILE.into(),
    });
    there.posts();
    assert_eq!(there.flash(), HARMLESS);
    let screen = there.screen();
    let drives = ['\u{202e}', '\u{2067}', '\u{1b}'];
    assert!(!screen.contains(drives), "{screen}");
    assert!(screen.contains(&format!("{HOST} · {HARMLESS}")), "{screen}");
    // Title, body, twice in the footer and the flash.
    assert_eq!(screen.matches(HARMLESS).count(), 5, "{screen}");
}

#[test]
fn flashes_come_one_at_a_time() {
    let mut there = There::on_plugins(told(Vec::new()));
    for text in [PROMPT, NEXT_PROMPT] {
        let text = text.into();
        there.show(UiEvent::Flash { to: None, text });
        there.posts();
        assert_eq!(there.flash(), PROMPT);
    }
}

#[test]
fn the_host_hears_the_size_of_the_terminal_once() {
    let mut there = There::on_plugins(told(Vec::new()));
    for (cols, rows) in [(80, 24), (100, 30)] {
        for _ in 0..2 {
            there.app.tell_screen(cols, rows);
        }
        assert_eq!(there.sent(), [UiInput::Screen { cols, rows }]);
    }
}

#[tokio::test]
async fn the_answer_of_the_host_comes_back_to_the_tab() {
    let mut there = There::on_plugins(told(Vec::new()));
    there.run(RUN, "");
    type_text(&mut there.app, "ab");
    let (updates, mut heard) = unbounded_channel();
    let mut tab = TabHost::remote((there.feed, there.posted), updates);
    tab.settle(false).await;
    let Ok(HostUpdate::UiAnswered { command, took }) = heard.try_recv() else {
        panic!("{NOTHING_TYPED}");
    };
    assert_eq!(took, Ok(0));
    there.app.host_answered(&command, took);
    assert_eq!(there.app.input_box.buffer.value(), "ab");
}
