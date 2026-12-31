//! The list of `/tasks` in a tab on another host, and what the tab sent a subagent there.

use std::mem;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use maki_agent::SnapshotLine;
use maki_agent::tools::MAIN_TASK_ID;
use maki_protocol::{
    ApiError, Command, CommittedMessage, Origin, PromptInput, RejectCode, Seq, Sequenced,
    SessionEvent, SessionId, SteerKind, SubagentEnd, SubagentStatus, ToolCall, ToolCallId,
    ToolPart, ToolStatus,
};
use test_case::test_case;
use tokio::sync::mpsc::unbounded_channel;

use super::{
    BASH, CALL, LINE, PROMPT, Phony, REASON, There, draws, finished_call, running_call, said,
    type_text,
};
use crate::agent::host::{HostUpdate, TabHost};
use crate::agent::{Resync, Told};
use crate::app::{App, Msg, NOT_HERE_MSG};
use crate::components::{Action, key};

/// Each names its call and its child too.
const FIRST: &str = "scan the docs";
const SECOND: &str = "fix the parser";
const THIRD: &str = "write the tests";
const TITLE: &str = " Tasks ";
const ASKS_FIRST: &str = "Ctrl+S again to stop all of";
const NOT_RUNNING: &str = "not running";
const QUEUE: &str = "╭ Queue ─";
const TAKES_BACK: &str = "to delete";
const DROPPED: &str = "1 queued message(s) dropped";
const NOT_LISTED: &str = "the list shows it";
const NOT_REFUSED: &str = "the tab hears of the refusal";

fn ctrl(letter: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(letter), KeyModifiers::CONTROL)
}

fn press(there: &mut There, key: KeyEvent) -> Vec<Action> {
    there.app.update(Msg::Key(key))
}

fn origin(name: &str) -> Origin {
    Origin {
        parent_tool_call: ToolCallId(name.into()),
        child: SessionId(name.into()),
        depth: 1,
    }
}

fn subagent(name: &str, started_at: u64, ended: Option<SubagentStatus>) -> SessionEvent {
    SessionEvent::Subagent {
        origin: origin(name),
        name: name.into(),
        prompt: None,
        model: None,
        parent_call: None,
        options: None,
        started_at,
        context_tokens: None,
        ended: ended.map(|status| SubagentEnd {
            status,
            summary: None,
            ended_at: None,
        }),
        plugin: None,
    }
}

/// The first of three subagents has finished.
fn three_tasks() -> There {
    let mut view = running_call();
    view.root.transcript = said(&[PROMPT]);
    let mut there = There::open(view);
    for (started_at, name) in (0..).zip([FIRST, SECOND, THIRD]) {
        there.tell(subagent(name, started_at, None));
    }
    there.tell(subagent(FIRST, 0, Some(SubagentStatus::Done)));
    there
}

/// In the order of the plugin. A finished subagent has no other way in, and Esc in the tab
/// of one that runs stops it, so the list leads back too.
#[test_case(|there| press(there, ctrl('x')) ; "by_its_key")]
#[test_case(|there| there.run("/tasks", "") ; "by_its_command")]
fn the_list_of_tasks_leads_to_each_and_back(opens: fn(&mut There) -> Vec<Action>) {
    let mut there = three_tasks();
    assert!(opens(&mut there).is_empty());
    let screen = there.screen();
    let list = &screen[screen.find(TITLE).expect(NOT_LISTED)..];
    let rows = ["Main", "Running", THIRD, SECOND, "Finished", FIRST];
    let rows = rows.map(|row| list.find(row).expect(NOT_LISTED));
    assert!(rows.is_sorted(), "{screen}");
    assert!(list.contains("done"), "{screen}");

    for _ in 0..3 {
        press(&mut there, key(KeyCode::Down));
    }
    assert!(press(&mut there, key(KeyCode::Enter)).is_empty());
    assert_eq!(&*there.app.active_task_id(), FIRST);
    assert!(!there.app.task_picker.is_open());

    press(&mut there, ctrl('x'));
    for _ in 0..3 {
        press(&mut there, key(KeyCode::Up));
    }
    press(&mut there, key(KeyCode::Enter));
    assert_eq!(&*there.app.active_task_id(), MAIN_TASK_ID);

    press(&mut there, ctrl('x'));
    press(&mut there, ctrl('x'));
    assert!(!there.app.task_picker.is_open());
}

/// The cursor goes with the task as it moves to the finished ones.
#[test]
fn a_running_task_stops_from_the_list() {
    let mut there = three_tasks();
    press(&mut there, ctrl('x'));
    press(&mut there, key(KeyCode::Down));
    let actions = press(&mut there, ctrl('s'));
    assert!(matches!(
        &actions[..],
        [Action::CancelSubagent { tool_use_id }] if tool_use_id == THIRD
    ));

    let _ = there.app.tick();
    let screen = there.screen();
    assert!(screen.contains("cancelled"), "{screen}");
    assert!(press(&mut there, ctrl('s')).is_empty());
    let flash = there.flash();
    assert!(flash.contains(NOT_RUNNING), "{flash}");
    assert!(flash.contains(THIRD), "{flash}");
}

/// The batch itself is not listed, as each of its calls is. None of them stops alone.
#[test]
fn the_calls_of_a_moved_batch_are_listed() {
    let mut there = There::open(running_call());
    let id = ToolCallId(CALL.into());
    let mut call = there.app.told().root.calls[&id].call.clone();
    call.moved_at = Some(1);
    call.backgrounded = true;
    let part = |name: &str, status| ToolPart {
        id: name.into(),
        name: name.into(),
        tool: BASH.into(),
        status,
    };
    call.parts = vec![
        part(FIRST, ToolStatus::Done),
        part(SECOND, ToolStatus::Running),
    ];
    there.tell(SessionEvent::ToolCall { call });

    press(&mut there, ctrl('x'));
    press(&mut there, key(KeyCode::Down));
    assert!(press(&mut there, ctrl('s')).is_empty());
    assert!(there.screen().contains(ASKS_FIRST));
    press(&mut there, key(KeyCode::Down));
    assert!(!there.screen().contains(ASKS_FIRST));
    press(&mut there, key(KeyCode::Up));
    assert!(press(&mut there, ctrl('s')).is_empty());
    let actions = press(&mut there, ctrl('s'));
    assert!(matches!(&actions[..], [Action::StopTask(call)] if *call == id));

    let mut there = There::open(there.app.told().clone());
    press(&mut there, ctrl('x'));
    press(&mut there, key(KeyCode::Down));
    press(&mut there, key(KeyCode::Down));
    press(&mut there, key(KeyCode::Enter));
    assert_eq!(&*there.app.active_task_id(), format!("{CALL}/{FIRST}"));
}

fn tell_child(there: &mut There, event: SessionEvent) {
    let event = Sequenced {
        seq: Seq(3),
        origin: Some(origin(FIRST)),
        by: None,
        event,
    };
    there.app.follow(Told { event, run: None }, |_| {});
}

/// The user typed [`LINE`] in the tab of a subagent at work.
fn typed_to_a_subagent(host: Phony) -> There {
    let mut there = There::on(host, running_call());
    there.tell(subagent(FIRST, 0, None));
    let heard = said(&[PROMPT]).remove(0);
    tell_child(&mut there, SessionEvent::MessageCommitted(heard));
    there.app.focus_task(FIRST).unwrap();
    type_text(&mut there.app, LINE);
    assert!(press(&mut there, key(KeyCode::Enter)).is_empty());
    there
}

/// No command takes it back, so the panel offers no key for that.
#[test]
fn a_message_to_a_subagent_shows_until_it_is_read() {
    let mut there = typed_to_a_subagent(Phony::default());
    let sent = Command::SubagentSend {
        child: SessionId(FIRST.into()),
        input: PromptInput {
            text: LINE.into(),
            images: Vec::new(),
        },
    };
    assert!(there.posts().contains(&sent));
    let screen = there.screen();
    assert!(screen.contains(QUEUE), "{screen}");
    assert!(screen.contains(LINE), "{screen}");
    assert!(!screen.contains(TAKES_BACK), "{screen}");
    press(&mut there, ctrl('q'));
    assert_eq!(there.flash(), NOT_HERE_MSG);
    assert!(there.screen().contains(QUEUE));

    let read = SessionEvent::Steered {
        kind: SteerKind::Interrupted,
        text: LINE.into(),
        item: None,
    };
    tell_child(&mut there, read);
    let screen = there.screen();
    assert!(!screen.contains(QUEUE), "{screen}");
    assert!(screen.contains(LINE), "{screen}");
}

#[test]
fn a_subagent_that_ends_says_what_it_never_read() {
    let mut there = typed_to_a_subagent(Phony::default());
    there.tell(subagent(FIRST, 0, Some(SubagentStatus::Done)));
    let screen = there.screen();
    assert!(!screen.contains(QUEUE), "{screen}");
    assert!(screen.contains(DROPPED), "{screen}");
}

#[tokio::test]
async fn a_message_the_host_refused_waits_no_more() {
    let refuses = Some(ApiError::Rejected {
        code: RejectCode::NotRunning,
        message: REASON.into(),
    });
    let there = typed_to_a_subagent(Phony {
        refuses,
        ..Phony::default()
    });
    let mut app = there.app;
    let (updates, mut heard) = unbounded_channel();
    let mut tab = TabHost::remote((there.feed, there.posted), updates);
    tab.settle(false).await;
    let Ok(HostUpdate::SubagentRefused {
        child,
        text,
        reason,
    }) = heard.try_recv()
    else {
        panic!("{NOT_REFUSED}");
    };
    let unread = |app: &App| app.chats.iter().any(|chat| !chat.unread.is_empty());
    assert!(unread(&app));
    app.message_refused(&child, &text, &reason);
    assert!(!unread(&app));
    assert!(app.flash_text().unwrap().contains(REASON));
}

/// A chat nobody looks at costs the host nothing.
#[test]
fn the_rows_of_a_subagent_are_asked_for_once_they_are_seen() {
    let mut view = finished_call();
    let child = SessionId(FIRST.into());
    let thread = mem::take(&mut view.root);
    view.children.insert(child.clone(), thread);
    view.apply(&Sequenced {
        seq: Seq(1),
        origin: None,
        by: None,
        event: subagent(FIRST, 0, None),
    });
    let mut there = There::open(view);
    there.screen();
    assert!(there.posts().is_empty(), "nobody sees them yet");

    there.app.focus_task(FIRST).unwrap();
    there.screen();
    assert_eq!(there.posts(), [draws(None, Some(child))]);
}

/// A session that was opened again, whose call moved to the background and ended before.
fn moved_before() -> There {
    let mut view = finished_call();
    for state in view.root.calls.values_mut() {
        state.call.moved_at = Some(1);
        state.call.ended_at = Some(2);
    }
    There::open(view)
}

/// The call as told again, with the header its plugin has for it.
fn headed(there: &There, child: Option<&SessionId>) -> ToolCall {
    let view = there.app.told();
    let thread = child.map_or(&view.root, |child| &view.children[child]);
    ToolCall {
        summary: Some(LINE.into()),
        header: Some(SnapshotLine::plain(LINE.into())),
        ..thread.calls[&ToolCallId(CALL.into())].call.clone()
    }
}

/// The plugin says so long after the call ended. The row still shows the receipt.
#[test_case(|_| {}, 2 ; "nobody_looks_at_its_tab")]
#[test_case(|app| app.focus_task(CALL).unwrap(), 2 ; "its_tab_is_in_front")]
#[test_case(|app| app.remove_task(CALL).unwrap(), 1 ; "its_tab_was_deleted")]
fn a_moved_call_goes_by_the_header_of_its_plugin(before: fn(&mut App), chats: usize) {
    let mut there = moved_before();
    before(&mut there.app);
    there.screen();

    let call = headed(&there, None);
    there.tell(SessionEvent::ToolCall { call });

    let screen = there.screen();
    assert!(screen.contains(&format!("{BASH}> {LINE}")), "{screen}");
    let names: Vec<&str> = there.app.chats[1..].iter().map(|it| &*it.name).collect();
    assert_eq!(names, vec![LINE; chats - 1]);
    for chat in &there.app.chats {
        let row = chat.tool_message(CALL).unwrap();
        assert_eq!(row.text, format!("{LINE}\n{PROMPT}"));
    }
}

/// Its rows are drawn once somebody looks, however long it is off every turn.
#[test]
fn a_call_of_a_subagent_that_is_over_gets_its_header() {
    let mut view = running_call();
    let child = SessionId(FIRST.into());
    view.children.insert(child.clone(), finished_call().root);
    view.apply(&Sequenced {
        seq: Seq(1),
        origin: None,
        by: None,
        event: subagent(FIRST, 0, Some(SubagentStatus::Done)),
    });
    let mut there = There::open(view);
    press(&mut there, key(KeyCode::Esc));
    press(&mut there, key(KeyCode::Esc));
    there.app.focus_task(FIRST).unwrap();

    let call = headed(&there, Some(&child));
    tell_child(&mut there, SessionEvent::ToolCall { call });

    let screen = there.screen();
    assert!(screen.contains(&format!("{BASH}> {LINE}")), "{screen}");
}

/// The tab heard of no read, so the transcript has to tell.
#[test_case(|_| {}, true ; "of_none")]
#[test_case(|told| told.extend(said(&[PROMPT, LINE]).pop()), false ; "of_the_message")]
#[test_case(|told| told.clear(), false ; "of_a_compaction")]
fn a_transcript_tells_after_a_gap(gap: fn(&mut Vec<CommittedMessage>), waits: bool) {
    let mut there = typed_to_a_subagent(Phony::default());
    let mut view = there.app.told().clone();
    let thread = view.children.entry(SessionId(FIRST.into())).or_default();
    gap(&mut thread.transcript);
    there.app.resync(Resync {
        view: Box::new(view),
        run: None,
        attached: false,
        missed_end: false,
        rewind_taken: None,
    });
    let screen = there.screen();
    assert_eq!(screen.contains(QUEUE), waits, "{screen}");
}
