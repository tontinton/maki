//! The session picker, the files behind an `@` and the todo panel of a tab on another host.

use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use maki_protocol::{
    CommittedMessage, DoneReason, FoundFiles, LiveState, MessageId, OpenSession, RunId, RunOutcome,
    Seq, Sequenced, SessionEvent, SessionId, SessionSummary, SessionTotals, SessionView,
    StartConfig,
};
use maki_providers::{ContentBlock, Message, Role};
use serde_json::json;
use test_case::test_case;

use super::{
    CWD, DRAFT, HOST, LINE, PROMPT, REASON, SESSION, There, config, running_call, said, type_text,
    view_with,
};
use crate::agent::Told;
use crate::app::Msg;
use crate::components::{Action, Reply, key};

const OTHER: &str = "4n1JkqdKt4wRBXkNUyC5Ev";
const OLDER: &str = "5n1JkqdKt4wRBXkNUyC5Ev";
const ESCAPE: char = '\u{1b}';
const TODO_WRITE: &str = "todo_write";
const HIDDEN_COUNT: &str = " 1/2 ";
const MAIN: &str = "src/main.rs";
const NOTES: &str = "docs/notes.md";
const PATIENCE: Duration = Duration::from_secs(5);
const NOT_ASKED: &str = "the tab asks its host";
const NEVER_SHOWN: &str = "the picker never got there";

fn ctrl(letter: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(letter), KeyModifiers::CONTROL)
}

impl There {
    fn press(&mut self, key: KeyEvent) -> Vec<Action> {
        self.app.update(Msg::Key(key))
    }

    fn input(&self) -> &str {
        self.app.input_box.buffer.value()
    }

    /// The search the file picker asked for last, and where the answer goes.
    fn searched(&mut self) -> (String, Reply<FoundFiles>) {
        let _ = self.app.tick();
        match self.app.pending_actions.pop() {
            Some(Action::ListFiles { search, reply }) => {
                assert_eq!(search.cwd, Path::new(CWD));
                (search.query, reply)
            }
            _ => panic!("{NOT_ASKED}"),
        }
    }

    /// The matcher answers on a thread of its own.
    fn until(&mut self, is: impl Fn(&str) -> bool) {
        let gives_up = Instant::now() + PATIENCE;
        loop {
            let _ = self.app.tick();
            let screen = self.screen();
            if is(&screen) {
                return;
            }
            assert!(Instant::now() < gives_up, "{NEVER_SHOWN}: {screen}");
            thread::yield_now();
        }
    }
}

fn summary(id: &str, title: &str, updated_at: u64) -> SessionSummary {
    SessionSummary {
        id: SessionId(id.into()),
        cwd: CWD.into(),
        title: Some(title.into()),
        updated_at: Some(updated_at),
        state: None,
        needs_input: false,
    }
}

fn sessions_asked(mut actions: Vec<Action>) -> Reply<Vec<SessionSummary>> {
    let Some(Action::ListSessions { cwd, reply }) = actions.pop() else {
        panic!("{NOT_ASKED}");
    };
    assert_eq!(cwd, Path::new(CWD));
    reply
}

fn listed(there: &mut There) {
    let asked = there.press(ctrl('p'));
    let told = vec![
        summary(OLDER, "the older one", 1),
        summary(SESSION, "this very one", 2),
        SessionSummary {
            state: Some(LiveState::RequiresAction),
            ..summary(OTHER, "the other one", 3)
        },
    ];
    sessions_asked(asked).send(Ok(told)).unwrap();
    let _ = there.app.tick();
}

#[test_case(|there| there.press(ctrl('p')) ; "by_its_key")]
#[test_case(|there| there.run("/sessions", "") ; "by_its_command")]
fn the_session_picker_opens_as_on_this_machine(opens: fn(&mut There) -> Vec<Action>) {
    let mut there = There::open(view_with(config()));
    let _reply = sessions_asked(opens(&mut there));
    let screen = there.screen();
    assert!(screen.contains("Loading sessions"), "{screen}");
    assert!(there.press(key(KeyCode::Enter)).is_empty());
    assert!(there.app.session_picker.is_open());
}

#[test]
fn a_picked_session_is_asked_of_the_host() {
    let mut there = There::open(view_with(config()));
    listed(&mut there);
    let screen = there.screen();
    let at = |title: &str| screen.find(title).expect(title);
    assert!(at("this very one") < at("the other one"), "{screen}");
    assert!(at("the other one") < at("the older one"), "{screen}");
    assert!(screen.contains("needs input"), "{screen}");

    there.press(key(KeyCode::Down));
    let actions = there.press(key(KeyCode::Enter));
    let [
        Action::OpenElsewhere {
            request,
            draft: None,
        },
    ] = &actions[..]
    else {
        panic!("{NOT_ASKED}");
    };
    let OpenSession::Resume {
        id,
        cwd: None,
        config,
        ..
    } = request.as_ref()
    else {
        panic!("the one that was picked");
    };
    assert_eq!((id.0.as_str(), config), (OTHER, &StartConfig::default()));
}

#[test]
fn the_picker_starts_a_new_session_and_stays_in_this_one() {
    let mut there = There::open(view_with(config()));
    listed(&mut there);
    assert!(there.press(key(KeyCode::Enter)).is_empty());
    assert!(!there.app.session_picker.is_open());

    listed(&mut there);
    let actions = there.press(ctrl('n'));
    let [Action::OpenElsewhere { request, .. }] = &actions[..] else {
        panic!("{NOT_ASKED}");
    };
    assert!(matches!(request.as_ref(), OpenSession::New { .. }));
}

#[test]
fn a_host_that_lists_nothing_says_why() {
    let mut there = There::open(view_with(config()));
    let reply = sessions_asked(there.press(ctrl('p')));
    reply.send(Err(REASON.into())).unwrap();
    let _ = there.app.tick();
    assert!(!there.app.session_picker.is_open());
    assert_eq!(there.flash(), REASON);

    let reply = sessions_asked(there.press(ctrl('p')));
    there.press(key(KeyCode::Esc));
    let _ = there.app.tick();
    assert!(reply.is_closed(), "nobody waits for it any more");
}

/// What was in the box before belongs to the session it was typed for, whether the host
/// opens the other one or the user takes it back.
#[test]
fn a_draft_stays_with_its_session() {
    let mut there = There::open(view_with(config()));
    there.app.input_box.set_input(DRAFT);
    there.app.awaits_next();
    type_text(&mut there.app, LINE);
    there.press(ctrl('c'));
    assert_eq!(there.input(), format!("{DRAFT}\n{LINE}"));

    there.app.input_box.set_input(DRAFT);
    there.app.awaits_next();
    type_text(&mut there.app, LINE);
    there.press(key(KeyCode::Enter));
    let mut next = There::open(SessionView {
        draft: PROMPT.into(),
        ..view_with(config())
    });
    let sent = next.app.go_on_with(None, there.app.take_typed());
    assert!(sent.is_empty(), "the old draft of the next one goes along");
    assert_eq!(next.input(), format!("{PROMPT}\n{LINE}"));
    assert_eq!(there.input(), DRAFT);
}

fn found(paths: &[&str]) -> Result<FoundFiles, String> {
    Ok(FoundFiles {
        paths: paths.iter().map(|path| (*path).to_owned()).collect(),
        complete: true,
    })
}

#[test]
fn a_mention_becomes_a_path_of_the_host() {
    let mut there = There::open(view_with(config()));
    type_text(&mut there.app, "read @");
    let (query, reply) = there.searched();
    assert_eq!(query, "");
    reply.send(found(&[NOTES, MAIN])).unwrap();
    there.until(|screen| screen.contains(NOTES));

    type_text(&mut there.app, "main");
    let (query, reply) = there.searched();
    assert_eq!(query, "main");
    reply.send(found(&[MAIN])).unwrap();
    there.until(|screen| screen.contains(MAIN) && !screen.contains(NOTES));
    there.press(key(KeyCode::Enter));
    assert_eq!(there.input(), format!("read {MAIN} "));
    assert_eq!(there.files(), 0);
}

#[test_case("me@", "me@" ; "inside_a_word")]
#[test_case("@ali now", "@ali now" ; "up_to_a_space")]
fn an_at_that_names_no_file_stays_as_typed(typed: &str, left: &str) {
    let mut there = There::open(view_with(config()));
    type_text(&mut there.app, typed);
    assert!(!there.app.file_picker.is_open());
    assert_eq!(there.input(), left);
}

#[test]
fn a_mention_left_with_esc_keeps_what_was_typed() {
    let mut there = There::open(view_with(config()));
    type_text(&mut there.app, "@ali");
    there.press(key(KeyCode::Esc));
    assert!(!there.app.file_picker.is_open());
    assert_eq!(there.input(), "@ali");
}

#[test]
fn a_host_that_still_reads_its_folder_is_asked_again() {
    let mut there = There::open(view_with(config()));
    there.press(ctrl('s'));
    let (_, reply) = there.searched();
    let half = FoundFiles {
        paths: vec![NOTES.into()],
        complete: false,
    };
    reply.send(Ok(half)).unwrap();
    let (query, reply) = there.searched();
    assert_eq!(query, "");
    reply.send(Err(REASON.into())).unwrap();
    let _ = there.app.tick();
    assert!(!there.app.file_picker.is_open());
    assert_eq!(there.flash(), REASON);
}

/// ratatui drops them from every cell, so this holds for as long as all goes through it.
#[test]
fn no_escape_of_the_host_reaches_the_terminal() {
    let evil = format!("a{ESCAPE}]0;owned\u{7}b");
    let mut there = There::open(view_with(config()));
    let reply = sessions_asked(there.press(ctrl('p')));
    reply.send(Ok(vec![summary(OTHER, &evil, 1)])).unwrap();
    let _ = there.app.tick();
    assert!(!there.screen().contains(ESCAPE));
    there.press(key(KeyCode::Esc));

    there.press(ctrl('s'));
    let (_, reply) = there.searched();
    reply.send(found(&[&evil])).unwrap();
    there.until(|screen| screen.contains("owned"));
    assert!(!there.screen().contains(ESCAPE));
    there.press(key(KeyCode::Enter));
    assert!(!there.input().contains(ESCAPE));

    let mut there = There::open(at_work(vec![written(&evil)]));
    let _ = there.app.tick();
    let screen = there.screen();
    assert!(screen.contains("owned"), "{screen}");
    assert!(!screen.contains(ESCAPE));
}

/// A call that writes one todo that is done and `open`, which is not.
fn written(open: &str) -> CommittedMessage {
    let input = json!({ "todos": [
        { "content": PROMPT, "status": "completed" },
        { "content": open, "status": "in_progress" },
    ] });
    CommittedMessage {
        id: MessageId(TODO_WRITE.into()),
        message: Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: TODO_WRITE.into(),
                name: TODO_WRITE.into(),
                input,
                thought_signature: None,
                input_error: None,
            }],
            ..Message::default()
        },
    }
}

fn at_work(transcript: Vec<CommittedMessage>) -> SessionView {
    let mut view = running_call();
    view.root.transcript = transcript;
    view
}

fn told(event: SessionEvent) -> Told {
    let event = Sequenced {
        seq: Seq(2),
        origin: None,
        by: None,
        event,
    };
    Told { event, run: None }
}

#[test]
fn the_todos_of_a_turn_show_until_it_ends() {
    let mut there = There::open(at_work(Vec::new()));
    let shown = |there: &mut There, text: &str| {
        let _ = there.app.tick();
        there.screen().contains(text)
    };
    assert!(!shown(&mut there, " Todos "));

    let call = SessionEvent::MessageCommitted(written(HOST));
    there.app.follow(told(call), |_| {});
    assert!(shown(&mut there, " Todos "));
    assert!(shown(&mut there, &format!("[✓] {PROMPT}")));
    assert!(shown(&mut there, &format!("[•] {HOST}")));

    there.press(ctrl('t'));
    assert!(!shown(&mut there, " Todos "));
    assert!(shown(&mut there, HIDDEN_COUNT));
    there.press(ctrl('t'));
    assert!(shown(&mut there, " Todos "));

    let ended = SessionEvent::RunEnded {
        run: RunId("r-1".into()),
        outcome: RunOutcome::Done {
            reason: DoneReason::EndTurn,
            num_turns: 1,
        },
        spent: SessionTotals::default(),
    };
    there.app.follow(told(ended), |_| {});
    assert!(!shown(&mut there, " Todos "));
}

#[test_case(true, false => true ; "of_the_turn_that_runs")]
#[test_case(true, true => false ; "of_the_turn_before")]
#[test_case(false, false => false ; "of_a_turn_that_ended")]
fn a_session_opens_with_its_todos(runs: bool, prompts_again: bool) -> bool {
    let mut transcript = vec![written(HOST)];
    if prompts_again {
        transcript.extend(said(&[PROMPT]));
    }
    let mut view = at_work(transcript);
    if !runs {
        view.root.runs.clear();
    }
    let mut there = There::open(view);
    let _ = there.app.tick();
    there.screen().contains(" Todos ")
}
