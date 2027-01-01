//! The windows of plugins that run on the host, and who gets what is typed around them.

use std::sync::Arc;
use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use maki_agent::float::{Border, Dimension, FloatConfig, Split};
use maki_agent::pick::{PickDid, PickKey, PickList, PickPatch, PickRow, RowId, RowSplice, Then};
use maki_agent::tools::{MAIN_TASK_ID, ToolRegistry};
use maki_agent::{ImageMediaType, ImageSource, SnapshotLine};
use maki_lua::test_support::wait_next;
use maki_lua::{PluginHost, PluginPermissions, PluginReach, SLICE_WARN, UiAction};
use maki_protocol::{
    AskId, Command, CommandInfo, OpenPick, OpenWindow, PendingCall, PermissionAsk, ProjectAnswers,
    SessionEvent, SessionId, SessionView, SubscriptionId, ToolBodyPatch, ToolCallId, UiAnswer,
    UiAsk, UiBinding, UiCallId, UiEvent, UiInput, UiKey, UiLists, WinId,
};
use test_case::test_case;
use tokio::sync::mpsc::unbounded_channel;
use tokio::time::Instant;

use super::{
    ASK, BASH, CALL, HOST, LINE, LinkState, NEXT_PROMPT, PROMPT, REASON, Status, There, ask,
    config, question, running_call, type_text, view_with,
};
use crate::agent::host::{End, HostUpdate, TabHost};
use crate::agent::shared_queue::Asked;
use crate::agent::{NotTaken, Resync};
use crate::app::plugin_calls::{EditedCopy, UNSURE};
use crate::app::{
    App, COMMAND_DEPTH_MSG, HELD_KEYS_ABANDONED, HELD_KEYS_DROPPED, MAX_COMMAND_DEPTH, Msg,
};
use crate::components::command::CommandPalette;
use crate::components::{Action, key};

const LUA_COMMAND_RAN: &str = "lua command with args must reach the plugin";
const LUA_COMMAND_NOT_SENT: &str = "lua command with args must not reach the model";
const PROMPT_NOT_SENT: &str = "the prompt did not reach the model";
const HANDLER_TIMEOUT: Duration = Duration::from_secs(30);
const HANDLER_SILENT: &str = "the handler neither runs a command nor says why it cannot";
const ALIASES: &str = "aliases";
const PING: &str = "/ping";
const RUN_EACH_OTHER: &str = r#"
for name, target in pairs({ ["/ping"] = "/pong", ["/pong"] = "/ping" }) do
  maki.api.register_command({
    name = name,
    handler = function()
      local ok, err = maki.api.run_command(target)
      if not ok then
        maki.ui.flash(err)
      end
    end,
  })
end
"#;
const MEMORY: &str = "memory";
const RUN: &str = "/memory";
const ANY: Option<u32> = None;
const NO_ARGS: Option<u32> = Some(0);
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
        bound: Vec::new(),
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
        bound: window.bound,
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
        win: WinId(WIN.into()),
        keys,
        normal: true,
    }
}

/// Pressed over the box, which has the keyboard.
fn popup_key(key: &str) -> UiInput {
    UiInput::Keys {
        win: WinId(WIN.into()),
        keys: vec![UiKey::Key(key.into())],
        normal: false,
    }
}

fn letters(text: &str) -> Vec<UiKey> {
    text.chars().map(|it| UiKey::Key(it.into())).collect()
}

fn command(max_args: Option<u32>) -> CommandInfo {
    CommandInfo {
        name: MEMORY.into(),
        description: TITLE.into(),
        hint: None,
        max_args,
        plugin: true,
    }
}

/// A host with `/memory` and these windows.
fn told(ui: Vec<OpenWindow>) -> SessionView {
    SessionView {
        commands: vec![command(ANY)],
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

    fn on_plugins_here(view: SessionView) -> Self {
        let there = Self::here(view);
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

#[test_case("", RUN, false ; "alone")]
#[test_case(PASTED, "/memory two words", false ; "with_arguments")]
#[test_case("", RUN, true ; "during_a_run")]
fn a_command_of_a_plugin_goes_out_as_one(args: &str, line: &str, runs: bool) {
    let view = match runs {
        true => running_call(),
        false => view_with(config()),
    };
    let mut there = There::on_plugins(SessionView {
        commands: vec![command(ANY)],
        ..view
    });
    there.app.input_box.set_input("/");
    let _ = there.app.tick();
    assert!(there.screen().contains(TITLE));

    assert!(there.run(RUN, args).is_empty());
    assert_eq!(there.sent(), [UiInput::Run { line: line.into() }]);
    assert_eq!(there.boxed(), "");
}

/// The user writes to the model, and begins with a word that is a command too.
#[test_case(There::on_plugins ; "on_another_host")]
#[test_case(There::on_plugins_here ; "in_this_process")]
fn a_prompt_with_more_words_than_the_command_takes_goes_to_the_model(
    open: fn(SessionView) -> There,
) {
    let mut there = open(SessionView {
        commands: vec![command(NO_ARGS)],
        ..view_with(config())
    });
    let image = ImageSource::new(ImageMediaType::Png, Arc::from(LINE));
    there.app.input_box.attach_image(image);

    let line = "/memory is confusing, fix it";
    type_text(&mut there.app, line);
    let actions = there.app.update(Msg::Key(key(KeyCode::Enter)));

    let [Action::SendMessage(sent)] = &actions[..] else {
        panic!("{PROMPT_NOT_SENT}");
    };
    assert_eq!((sent.text.as_str(), sent.images.len()), (line, 1));
    assert_eq!(there.sent(), []);
}

/// `/thinking` takes one level.
#[test_case(There::on_plugins, "high", true ; "a_level_on_another_host")]
#[test_case(There::on_plugins, "hard about it", false ; "a_sentence_on_another_host")]
#[test_case(There::on_plugins_here, "high", true ; "a_level_in_this_process")]
#[test_case(There::on_plugins_here, "hard about it", false ; "a_sentence_in_this_process")]
fn a_line_with_more_words_than_the_command_takes_is_a_prompt(
    open: fn(SessionView) -> There,
    args: &str,
    is_command: bool,
) {
    let thinking = CommandInfo {
        name: "thinking".into(),
        ..command(Some(1))
    };
    let mut there = open(SessionView {
        commands: vec![thinking],
        ..view_with(config())
    });
    let line = format!("/thinking {args}");
    let actions = there.run("/thinking", args);

    if is_command {
        assert!(actions.is_empty(), "{LUA_COMMAND_NOT_SENT}");
        assert_eq!(there.sent(), [UiInput::Run { line }], "{LUA_COMMAND_RAN}");
        return;
    }
    let [Action::SendMessage(sent)] = &actions[..] else {
        panic!("{PROMPT_NOT_SENT}");
    };
    assert_eq!(sent.text, line);
    assert_eq!(there.sent(), []);
}

#[test]
fn typed_lua_command_with_args_executes() {
    let mut there = There::on_plugins_here(told(Vec::new()));
    let line = "/memory my notes";
    type_text(&mut there.app, line);
    let actions = there.app.update(Msg::Key(key(KeyCode::Enter)));

    assert!(actions.is_empty(), "{LUA_COMMAND_NOT_SENT}");
    let ran = [UiInput::Run { line: line.into() }];
    assert_eq!(there.sent(), ran, "{LUA_COMMAND_RAN}");
}

/// Each runs the other for ever, were it not for the depth. The host would take each hop for
/// one the user typed, so none goes that way, and the last still knows whom it runs for.
#[test]
fn commands_that_run_each_other_stop_at_the_cap() {
    let mut host = PluginHost::new(Arc::new(ToolRegistry::new())).unwrap();
    host.load_source(ALIASES, RUN_EACH_OTHER).unwrap();
    let mut asked = host.take_ui_action_rx().unwrap();
    let mut there = There::on_plugins_here(told(Vec::new()));
    there.app.command_palette = CommandPalette::new(host.command_reader());
    there.app.lua_event_handle = host.event_handle();
    let trusted = PluginReach::new(PluginPermissions::trusted());
    there.app.run_cmdline(PING, 1, &trusted).unwrap();

    let mut hops = 1;
    let (session, client, why) = loop {
        match wait_next(&mut asked, HANDLER_TIMEOUT).expect(HANDLER_SILENT) {
            UiAction::RunCommand {
                cmdline,
                depth,
                caller,
                reply_tx,
            } => {
                hops += 1;
                assert_eq!(depth, hops);
                let ran = there.app.run_cmdline(&cmdline, depth, &caller);
                let _ = reply_tx.send(ran.map(|actions| assert!(actions.is_empty())));
            }
            UiAction::FlashFor {
                session,
                client,
                text,
            } => break (session, client, text),
            _ => {}
        }
    };
    assert_eq!((hops, &*why), (MAX_COMMAND_DEPTH + 1, COMMAND_DEPTH_MSG));
    assert_eq!(session, Some(there.app.state.session.id));
    assert_eq!(client.as_deref(), Some(OWN));
    assert_eq!(there.sent(), []);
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
        bound: None,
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
    let normal = true;
    assert_eq!(
        there.sent(),
        [UiInput::Keys {
            win: next,
            keys,
            normal
        }]
    );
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

/// It may still open its window, but the user has seen none. So what he types from then on he
/// means for the chat.
#[test]
fn a_slow_command_holds_what_is_typed_for_a_second() {
    let mut there = There::on_plugins(told(Vec::new()));
    there.run(RUN, "");
    there.sent();
    type_text(&mut there.app, "ab");
    there.app.host_is_silent_for(SLICE_WARN);
    there.posts();
    assert_eq!(there.boxed(), "ab");
    let actions = there.app.update(Msg::Key(key(KeyCode::Enter)));
    assert!(matches!(&actions[..], [Action::SendMessage(_)]));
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
    // The first frame loads the theme, which can take longer than the user waits.
    there.screen();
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
    // The window is gone for the key behind it, though the host heard of neither yet.
    type_text(&mut there.app, "b");
    assert_eq!(there.boxed(), "b");
    assert_eq!(there.sent(), [close()]);
    assert!(!there.screen().contains(LINE));
}

#[test_case(There::on_plugins ; "of_another_host")]
#[test_case(There::on_plugins_here ; "of_this_process")]
fn a_panel_of_a_plugin_is_drawn(on: On) {
    let mut panel = window(None, LINE);
    panel.focus = false;
    panel.config.split = Split::Panel;
    let mut there = on(told(Vec::new()));
    there.show(opened(panel));
    let screen = there.screen();
    assert!(screen.contains(LINE), "{screen}");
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
fn the_host_hears_what_the_user_sees_once() {
    let mut there = There::on_plugins(told(Vec::new()));
    let focus = |task: Option<&str>| UiInput::Focus {
        task: task.map(str::to_owned),
    };
    let mut hears = |sight: (u16, u16, bool), expected: &[UiInput]| {
        for expected in [expected, &[]] {
            let (cols, rows, is_in_front) = sight;
            there.app.tell_sight(cols, rows, is_in_front);
            assert_eq!(there.sent(), expected);
        }
    };
    let screen = |cols, rows| UiInput::Screen { cols, rows };
    hears((80, 24, false), &[screen(80, 24)]);
    hears((80, 24, true), &[focus(Some(MAIN_TASK_ID))]);
    hears((100, 30, true), &[screen(100, 30)]);
    hears((100, 30, false), &[focus(None)]);
}

#[tokio::test]
async fn the_answer_of_the_host_comes_back_to_the_tab() {
    let mut there = There::on_plugins(told(Vec::new()));
    there.run(RUN, "");
    type_text(&mut there.app, "ab");
    let (updates, mut heard) = unbounded_channel();
    let mut tab = TabHost::new((there.feed, there.posted), updates);
    tab.settle(End::OfTab).await;
    let Ok(HostUpdate::UiAnswered { command, took }) = heard.try_recv() else {
        panic!("{NOTHING_TYPED}");
    };
    assert_eq!(took, Ok(0));
    there.app.host_answered(&command, took);
    assert_eq!(there.app.input_box.buffer.value(), "ab");
}

type On = fn(SessionView) -> There;

const LIST: &str = "l-1";
const FIRST: &str = "alpha";
const SECOND: &str = "beta";
const THIRD: &str = "gamma";
const RENAME: &str = "<C-r>";
const NOTICE: &str = "Loading sessions";
const CTRL_G: KeyEvent = KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL);
const CTRL_H: KeyEvent = KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL);
const CTRL_R: KeyEvent = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL);
const CTRL_C: KeyEvent = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
const ON_HOST: &str = "/srv/project/notes.md";

fn id(key: &str) -> RowId {
    RowId {
        key: key.into(),
        nth: 0,
    }
}

/// Its label is its key.
fn row(key: &str) -> PickRow {
    PickRow {
        id: id(key),
        label: key.into(),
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

fn list() -> PickList {
    PickList {
        title: TITLE.into(),
        keys: vec![PickKey {
            key: RENAME.into(),
            then: Then::Stay,
            confirm: None,
            prompt: Some("Rename: ".into()),
        }],
        rows: [FIRST, SECOND, THIRD].map(row).into(),
        ..PickList::default()
    }
}

fn picks(list: PickList) -> UiEvent {
    UiEvent::Pick {
        win: WinId(LIST.into()),
        to: Some(SubscriptionId(OWN.into())),
        list,
    }
}

fn did(key: &str, row: Option<&str>, query: &str, text: Option<&str>) -> UiInput {
    pick(PickDid::Key {
        key: key.into(),
        row: row.map(id),
        query: query.into(),
        text: text.map(str::to_owned),
    })
}

fn pick(did: PickDid) -> UiInput {
    UiInput::Pick {
        win: WinId(LIST.into()),
        did,
    }
}

impl There {
    fn in_a_list(on: On, list: PickList) -> Self {
        let mut there = on(told(Vec::new()));
        there.show(picks(list));
        there
    }

    fn type_key(&mut self, key: impl Into<KeyEvent>) {
        assert!(self.app.update(Msg::Key(key.into())).is_empty());
    }
}

/// Only Enter crosses, and what is typed behind it waits for what comes of that.
#[test_case(There::on_plugins ; "of_another_host")]
#[test_case(There::on_plugins_here ; "of_this_process")]
fn a_list_filters_here_and_tells_what_was_picked(on: On) {
    let mut there = There::in_a_list(on, list());
    let screen = there.screen();
    assert!(screen.contains(TITLE) && screen.contains(FIRST), "{screen}");
    type_text(&mut there.app, "a");
    there.type_key(KeyCode::Down);
    assert_eq!(there.sent(), []);
    assert_eq!(there.boxed(), "");

    there.type_key(KeyCode::Enter);
    assert_eq!(there.sent(), [did(ENTER, Some(SECOND), "a", None)]);
    assert!(!there.screen().contains(TITLE));
    type_text(&mut there.app, "hi");
    assert_eq!(there.boxed(), "");
    there.show(UiEvent::Close {
        win: WinId(LIST.into()),
    });
    there.answer(Ok(0));
    assert_eq!(there.boxed(), "hi");
    assert_eq!(there.sent(), []);
}

#[test_case(KeyEvent::from(KeyCode::Esc) ; "esc")]
#[test_case(CTRL_C ; "ctrl_c")]
fn who_leaves_a_list_is_back_in_the_box_at_once(leaves: KeyEvent) {
    let mut there = There::in_a_list(There::on_plugins, list());
    there.type_key(leaves);
    let win = WinId(LIST.into());
    assert_eq!(there.sent(), [UiInput::Close { win }]);
    type_text(&mut there.app, "a");
    assert_eq!(there.boxed(), "a");

    // The host has yet to read that.
    let mut view = told(Vec::new());
    view.picks.push(OpenPick {
        win: WinId(LIST.into()),
        to: None,
        list: list(),
    });
    there.resync(view);
    assert!(!there.screen().contains(TITLE));
}

#[test]
fn a_new_name_goes_out_and_the_list_stays() {
    let mut there = There::in_a_list(There::on_plugins, list());
    there.type_key(CTRL_R);
    type_text(&mut there.app, "s");
    there.type_key(KeyCode::Enter);
    let renamed = format!("{FIRST}s");
    assert_eq!(there.sent(), [did(RENAME, Some(FIRST), "", Some(&renamed))]);
    assert!(there.screen().contains(TITLE));
}

/// The cursor stays on its row, wherever the plugin or a new fold puts that.
#[test]
fn a_list_that_changes_keeps_what_the_user_did() {
    let start = PickList {
        notice: NOTICE.into(),
        rows: Vec::new(),
        ..list()
    };
    let mut there = There::in_a_list(There::on_plugins, start);
    let screen = there.screen();
    assert!(screen.contains(NOTICE), "{screen}");
    assert!(!screen.contains("No matches"), "{screen}");

    let change = |patch| UiEvent::PickChange {
        win: WinId(LIST.into()),
        patch,
    };
    there.show(change(PickPatch {
        notice: Some(String::new()),
        title: Some(PROMPT.into()),
        cursor: Some(id(SECOND)),
        rows: Some(RowSplice {
            start: 0,
            end: 0,
            rows: [FIRST, SECOND].map(row).into(),
        }),
        ..PickPatch::default()
    }));
    let screen = there.screen();
    assert!(screen.contains(PROMPT), "{screen}");
    assert!(!screen.contains(NOTICE), "{screen}");
    type_text(&mut there.app, "beta");
    there.show(change(PickPatch {
        cursor: Some(id(FIRST)),
        ..PickPatch::default()
    }));
    let mut view = told(Vec::new());
    view.picks.push(OpenPick {
        win: WinId(LIST.into()),
        to: None,
        list: PickList {
            rows: [THIRD, FIRST, "beta two", SECOND].map(row).into(),
            ..list()
        },
    });
    there.resync(view);
    there.type_key(KeyCode::Enter);
    assert_eq!(there.sent(), [did(ENTER, Some(SECOND), "beta", None)]);
}

#[test]
fn a_list_goes_with_its_host() {
    let mut there = There::in_a_list(There::on_plugins, list());
    there.resync(told(Vec::new()));
    assert!(!there.screen().contains(FIRST));
    assert!(there.flash().contains("closed"), "{}", there.flash());
    assert_eq!(there.sent(), []);
}

/// The next one goes out once the host has the last, and says where the cursor is by then.
#[test]
fn a_plugin_hears_where_the_cursor_rests() {
    let list = PickList {
        says_moves: true,
        ..list()
    };
    let mut there = There::in_a_list(There::on_plugins, list);
    assert_eq!(there.sent(), []);
    let moved = |key| pick(PickDid::Moved { row: id(key) });
    there.type_key(KeyCode::Down);
    assert_eq!(there.sent(), [moved(SECOND)]);
    there.type_key(KeyCode::Down);
    there.type_key(KeyCode::Down);
    assert_eq!(there.sent(), []);
    there.answer(Ok(0));
    assert_eq!(there.sent(), [moved(FIRST)]);
}

#[test]
fn a_list_out_of_reach_filters_and_keeps_what_acts() {
    let mut there = There::in_a_list(There::on_plugins, list());
    there.drop_link();
    type_text(&mut there.app, "beta");
    there.type_key(KeyCode::Enter);
    assert!(there.flash().contains(SAYS_OFFLINE), "{}", there.flash());
    assert_eq!(there.sent(), []);
    let screen = there.screen();
    let title = format!("{HOST} · {SAYS_OFFLINE}");
    assert!(screen.contains(&title), "{screen}");
    assert!(!screen.contains(FIRST), "{screen}");
}

/// As over a window: the letters are for the list, and `Ctrl+C` lets the call go.
#[test]
fn a_list_has_the_keys_of_a_prompt_but_ctrl_c() {
    let mut there = There::in_a_list(There::on_plugins, list());
    asks_permission(&mut there.app);
    there.type_key(KeyEvent::from(KeyCode::Char('y')));
    assert!(there.app.awaiting_input());
    let actions = there.app.update(Msg::Key(CTRL_C));
    assert!(matches!(&actions[..], [Action::AnswerAsk { .. }]));
    assert!(there.screen().contains(TITLE));
}

fn bound(key: &str, normal: bool) -> UiEvent {
    UiEvent::Lists(UiLists {
        keys: vec![UiBinding {
            key: key.into(),
            normal,
            desc: LINE.into(),
        }],
        ..UiLists::default()
    })
}

fn bound_key(key: &str) -> UiInput {
    UiInput::Press {
        key: key.into(),
        normal: false,
    }
}

/// The answer says whether the plugin took it. If not it does what it does without one.
#[test_case(There::on_plugins, 1 ; "of_another_host_taken")]
#[test_case(There::on_plugins, 0 ; "of_another_host_passed_on")]
#[test_case(There::on_plugins_here, 1 ; "of_this_process_taken")]
#[test_case(There::on_plugins_here, 0 ; "of_this_process_passed_on")]
fn a_bound_key_goes_to_the_host_and_holds_what_follows(on: On, took: u32) {
    let mut there = on(told(Vec::new()));
    there.show(bound("<C-h>", false));
    there.type_key(CTRL_H);
    assert_eq!(there.sent(), [bound_key("<C-h>")]);
    type_text(&mut there.app, "a");
    assert_eq!(there.boxed(), "");

    there.answer(Ok(took));
    assert_eq!(there.app.help_modal.is_open(), took == 0);
    let boxed = if took == 0 { "" } else { "a" };
    assert_eq!(there.boxed(), boxed, "no letter goes to a modal nobody saw");
}

#[test_case(bound("<C-g>", true), CTRL_G ; "of_another_mode")]
#[test_case(bound("a", false), KeyEvent::from(KeyCode::Char('a')) ; "that_types")]
#[test_case(bound("<C-c>", false), CTRL_C ; "to_leave")]
fn a_key_the_box_needs_never_goes_to_the_host(lists: UiEvent, key: KeyEvent) {
    let mut there = There::on_plugins(told(Vec::new()));
    there.show(lists);
    there.app.update(Msg::Key(key));
    assert_eq!(there.sent(), []);
}

/// What the plugin does with the key may change the text the letter goes into.
#[test]
fn a_letter_behind_the_key_of_a_popup_waits_for_it() {
    let mut there = There::on_plugins_here(told(Vec::new()));
    let mut popup = window(Some(OWN), LINE);
    popup.focus = false;
    popup.keys = vec!["<Tab>".into()];
    there.show(opened(popup));
    there.screen();
    there.sent();
    there.type_key(KeyCode::Tab);
    assert_eq!(there.sent(), [popup_key("<Tab>")]);
    type_text(&mut there.app, "a");
    assert_eq!(there.boxed(), "");
    there.answer(Ok(1));
    assert_eq!(there.boxed(), "a");
}

fn a_binding(key: &str, normal: bool) -> UiBinding {
    UiBinding {
        key: key.into(),
        normal,
        desc: LINE.into(),
    }
}

/// As the popup of `@`: the plugin binds its keys once it is open.
fn binds(keys: &[(&str, bool)]) -> UiEvent {
    let keys = keys.iter().map(|(key, normal)| a_binding(key, *normal));
    UiEvent::Change {
        win: WinId(WIN.into()),
        bound: Some(keys.collect()),
        config: None,
        body: None,
        cursor: None,
    }
}

impl There {
    /// On a draft, with a popup that binds `keys`.
    fn below_a_popup(on: On, keys: &[(&str, bool)]) -> Self {
        let mut there = on(told(Vec::new()));
        let mut popup = window(Some(OWN), LINE);
        popup.focus = false;
        there.show(opened(popup));
        there.show(binds(keys));
        type_text(&mut there.app, PROMPT);
        there.screen();
        there.sent();
        there
    }
}

/// Its handler may pass the key on, and then it does what it does without a popup.
#[test_case(There::on_plugins, 1, false ; "of_another_host_taken")]
#[test_case(There::on_plugins, 0, true ; "of_another_host_passed_on")]
#[test_case(There::on_plugins_here, 1, false ; "of_this_process_taken")]
#[test_case(There::on_plugins_here, 0, true ; "of_this_process_passed_on")]
fn a_popup_takes_the_keys_bound_for_its_text(on: On, took: u32, sends: bool) {
    let mut there = There::below_a_popup(on, &[(ENTER, false)]);
    there.type_key(KeyCode::Enter);
    assert_eq!(there.sent(), [popup_key(ENTER)]);
    assert_eq!(there.boxed(), PROMPT);

    there.answer(Ok(took));
    let actions = std::mem::take(&mut there.app.pending_actions);
    let has_sent = matches!(&actions[..], [Action::SendMessage(_)]);
    assert_eq!((has_sent, actions.len()), (sends, usize::from(sends)));
    assert!(there.screen().contains(LINE), "the popup stays");
}

#[test]
fn a_key_bound_for_normal_mode_types_in_the_box() {
    let mut there = There::below_a_popup(There::on_plugins_here, &[(ENTER, true)]);
    let actions = there.app.update(Msg::Key(key(KeyCode::Enter)));
    assert!(matches!(&actions[..], [Action::SendMessage(_)]));
}

/// The one of this process has the word of the user for it.
#[test_case(There::on_plugins, false ; "of_another_host")]
#[test_case(There::on_plugins_here, true ; "of_this_process")]
fn only_a_popup_of_this_process_reads_what_types(on: On, reads: bool) {
    let mut there = There::below_a_popup(on, &[("a", false), ("<Paste>", false)]);
    type_text(&mut there.app, "a");
    let letter = popup_key("a");
    assert_eq!(there.sent(), if reads { vec![letter] } else { Vec::new() });
    if reads {
        there.answer(Ok(1));
    }
    there.app.update(Msg::Paste(PASTED.into()));
    assert_eq!(there.sent().len(), usize::from(reads));
    let typed = if reads { "" } else { "atwo words" };
    assert_eq!(there.boxed(), format!("{PROMPT}{typed}"));
}

/// The popup closes with its first Esc, and the next one is for the chat, as ever.
#[test]
fn a_key_that_closes_a_popup_leaves_the_next_one_to_the_chat() {
    let mut there = There::below_a_popup(There::on_plugins_here, &[("<Esc>", false)]);
    there.type_key(KeyCode::Esc);
    there.sent();
    there.type_key(KeyCode::Enter);
    there.show(closed());
    there.answer(Ok(1));
    let actions = std::mem::take(&mut there.app.pending_actions);
    assert!(matches!(&actions[..], [Action::SendMessage(_)]));
}

/// What is typed behind it can be for whatever its handler opens.
#[test]
fn a_bound_key_of_a_window_is_the_last_on_its_way() {
    let mut there = There::in_a_window();
    there.show(binds(&[(ENTER, true)]));
    type_text(&mut there.app, "x");
    there.sent();
    there.type_key(KeyCode::Enter);
    type_text(&mut there.app, "a");
    there.answer(Ok(1));
    assert_eq!(there.sent(), [batch(vec![UiKey::Key(ENTER.into())])]);
    let next = OpenWindow {
        win: WinId(NEXT_WIN.into()),
        ..window(Some(OWN), PROMPT)
    };
    there.show(opened(next));
    there.answer(Ok(1));
    let sent = there.sent();
    assert!(
        matches!(&sent[..], [UiInput::Keys { win, keys, .. }] if win.0 == NEXT_WIN && *keys == letters("a")),
        "{sent:?}"
    );
}

/// As one of a handler in this process does.
#[test]
fn a_handler_that_hangs_holds_the_keys_of_its_window_for_a_second() {
    let mut there = There::in_a_window();
    there.show(binds(&[(ENTER, true)]));
    there.type_key(KeyCode::Enter);
    there.sent();
    type_text(&mut there.app, "a");
    assert_eq!(there.sent(), []);
    there.app.host_is_silent_for(SLICE_WARN);
    assert_eq!(there.sent(), [batch(letters("a"))]);
}

/// Of a session in the background, which the user does not see.
#[test_case(None, 1 ; "for_whoever_looks")]
#[test_case(Some(OWN), 0 ; "for_this_client")]
fn a_flash_for_nobody_in_particular_goes_where_the_user_looks(to: Option<&str>, elsewhere: usize) {
    let mut there = There::on_plugins(told(Vec::new()));
    there.app.tell_sight(80, 24, false);
    there.show(UiEvent::Flash {
        to: to.map(|to| SubscriptionId(to.into())),
        text: REASON.into(),
    });
    let actions = &there.app.pending_actions;
    let flashes = |action: &&Action| matches!(action, Action::Flash(text) if text == REASON);
    assert_eq!(actions.iter().filter(flashes).count(), elsewhere);
    assert_eq!(there.flash().is_empty(), elsewhere == 1);
}

#[test_case(There::on_plugins ; "of_another_host")]
#[test_case(There::on_plugins_here ; "of_this_process")]
fn hints_and_segments_of_plugins_are_drawn(on: On) {
    let mut there = on(told(Vec::new()));
    let part = |text: &str| vec![(text.to_owned(), "dim".to_owned())];
    there.show(UiEvent::Lists(UiLists {
        hints: part(FIRST),
        segments: part(HOSTILE),
        ..UiLists::default()
    }));
    let screen = there.screen();
    assert!(screen.contains(FIRST), "{screen}");
    assert!(screen.contains(HARMLESS), "{screen}");
}

fn asks(ask: UiAsk) -> UiEvent {
    UiEvent::Call {
        call: UiCallId(CALL.into()),
        to: SubscriptionId(OWN.into()),
        ask,
    }
}

fn replies(answer: UiAnswer) -> UiInput {
    UiInput::Reply {
        call: UiCallId(CALL.into()),
        answer,
    }
}

fn over(failed: Option<&str>) -> UiEvent {
    UiEvent::CallOver {
        call: UiCallId(CALL.into()),
        failed: failed.map(str::to_owned),
    }
}

#[test]
fn a_plugin_shows_a_task_or_hears_why_not() {
    let mut there = There::on_plugins(told(Vec::new()));
    let task = MAIN_TASK_ID.to_owned();
    there.show(asks(UiAsk::ShowTask { task }));
    assert_eq!(there.sent(), [replies(UiAnswer::Done)]);
    there.show(over(None));

    let task = NEXT_WIN.to_owned();
    there.show(asks(UiAsk::ShowTask { task }));
    let sent = there.sent();
    assert!(matches!(
        &sent[..],
        [UiInput::Reply { answer: UiAnswer::Refused { why }, .. }] if why.contains(NEXT_WIN)
    ));
}

/// A new fold tells of it again while it is on its way.
#[test_case(There::on_plugins ; "of_another_host")]
#[test_case(There::on_plugins_here ; "of_this_process")]
fn a_plugin_sends_the_user_to_a_session_once(on: On) {
    let mut there = on(told(Vec::new()));
    let session = SessionId(NEXT_WIN.into());
    let focus = true;
    let ask = UiAsk::OpenSession { session, focus };
    there.show(asks(ask.clone()));
    let actions = std::mem::take(&mut there.app.pending_actions);
    assert!(matches!(
        &actions[..],
        [Action::OpenSession { session, focus: true, .. }] if session.0 == NEXT_WIN
    ));
    let mut view = told(Vec::new());
    view.config = there.app.told().config.clone();
    view.ui_calls.push(PendingCall {
        call: UiCallId(CALL.into()),
        to: SubscriptionId(OWN.into()),
        ask,
    });
    there.resync(view);
    assert!(there.app.pending_actions.is_empty());
}

/// Or any host could have a file of this machine edited, and guess at what is in it.
#[test_case(There::on_plugins, true ; "of_another_host")]
#[test_case(There::on_plugins_here, false ; "of_this_process")]
fn only_the_host_in_this_process_names_a_file_here(on: On, is_refused: bool) {
    let mut there = on(told(Vec::new()));
    let path = ON_HOST.into();
    there.show(asks(UiAsk::Edit { path, text: None }));
    let actions = std::mem::take(&mut there.app.pending_actions);
    let sent = there.sent();
    if is_refused {
        assert!(actions.is_empty());
        assert!(matches!(
            &sent[..],
            [UiInput::Reply {
                answer: UiAnswer::Refused { .. },
                ..
            }]
        ));
    } else {
        assert!(matches!(&actions[..], [Action::EditForPlugin { .. }]));
        assert_eq!(sent, []);
    }
}

/// The copy is the only place that has the text until then.
#[test_case(|there| there.show(over(None)), None ; "written")]
#[test_case(|there| there.show(over(Some(REASON))), Some(REASON) ; "not_written")]
#[test_case(|there| there.resync(told(Vec::new())), Some(UNSURE) ; "a_new_fold_without_the_call")]
fn an_edited_file_stays_here_until_its_host_has_it(end: fn(&mut There), says: Option<&str>) {
    let mut there = There::on_plugins(told(Vec::new()));
    let copy = EditedCopy::of(ON_HOST.as_ref(), LINE.into()).unwrap();
    let kept = copy.path().to_owned();
    assert!(kept.ends_with("notes.md"));
    std::fs::write(&kept, PROMPT).unwrap();

    there.app.edited_copy(UiCallId(CALL.into()), 0, copy);
    let text = Some(PROMPT.into());
    assert_eq!(there.sent(), [replies(UiAnswer::Edited { code: 0, text })]);
    assert!(kept.exists());
    end(&mut there);
    assert_eq!(kept.exists(), says.is_some());
    if let Some(says) = says {
        let note = there.app.main_chat().last_message_text().to_owned();
        assert!(note.contains(says), "{note}");
        assert!(note.contains(kept.to_str().unwrap()), "{note}");
        std::fs::remove_dir_all(kept.parent().unwrap()).unwrap();
    }
}

#[test]
fn a_file_left_as_it_was_leaves_no_copy() {
    let mut there = There::on_plugins(told(Vec::new()));
    let copy = EditedCopy::of(ON_HOST.as_ref(), LINE.into()).unwrap();
    let kept = copy.path().to_owned();
    there.app.edited_copy(UiCallId(CALL.into()), 0, copy);
    let text = None;
    assert_eq!(there.sent(), [replies(UiAnswer::Edited { code: 0, text })]);
    assert!(!kept.exists());
}
