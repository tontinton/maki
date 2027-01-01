//! What a tab on another host shows of the subagents there, and sends them.

use std::mem;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use maki_agent::SnapshotLine;
use maki_protocol::{
    ApiError, Command, Origin, PromptInput, QueueItemId, RejectCode, Seq, Sequenced, SessionEvent,
    SessionId, SessionView, SteerKind, SubagentEnd, SubagentStatus, ToolCall, ToolCallId, Unread,
};
use test_case::test_case;
use tokio::sync::mpsc::unbounded_channel;

use super::{
    BASH, CALL, LINE, PROMPT, Phony, REASON, There, draws, finished_call, running_call, said,
    type_text,
};
use crate::agent::host::{End, HostUpdate, TabHost};
use crate::agent::{Resync, Told};
use crate::app::{App, Msg};
use crate::components::{Action, key};

/// Names its call and its child too.
const FIRST: &str = "scan the docs";
const QUEUE: &str = "╭ Queue ─";
const TAKES_BACK: &str = "to delete";
const DROPPED: &str = "1 queued message(s) dropped";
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
            error: None,
            ended_at: None,
        }),
        plugin: None,
    }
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
    typed_in(There::on(host, running_call()))
}

fn typed_in(mut there: There) -> There {
    there.tell(subagent(FIRST, 0, None));
    let heard = said(&[PROMPT]).remove(0);
    tell_child(&mut there, SessionEvent::MessageCommitted(heard));
    there.app.focus_task(FIRST).unwrap();
    type_text(&mut there.app, LINE);
    assert!(press(&mut there, key(KeyCode::Enter)).is_empty());
    there
}

/// The one message the tab sent, by the name it goes by on the host.
fn sent_to_the_subagent(there: &There) -> Unread {
    let chat = &there.app.chats[1];
    let unread: Vec<&Unread> = chat.unread().collect();
    let [message] = unread[..] else {
        panic!("{unread:?}");
    };
    message.clone()
}

/// It shows ahead of any word of the host, and once however often that tells of it.
#[test_case(There::open ; "of_another_host")]
#[test_case(There::here ; "of_this_process")]
fn a_message_to_a_subagent_shows_until_it_is_read(open: fn(SessionView) -> There) {
    let mut there = typed_in(open(running_call()));
    let sent = Command::SubagentSend {
        child: SessionId(FIRST.into()),
        input: PromptInput {
            text: LINE.into(),
            images: Vec::new(),
        },
    };
    assert!(there.posts().contains(&sent));
    let messages = vec![sent_to_the_subagent(&there)];
    tell_child(&mut there, SessionEvent::Inbox { messages });
    let screen = there.screen();
    for shown in [QUEUE, TAKES_BACK] {
        assert!(screen.contains(shown), "{screen}");
    }
    assert_eq!(screen.matches(LINE).count(), 1, "{screen}");

    let read = SessionEvent::Steered {
        kind: SteerKind::Interrupted,
        text: LINE.into(),
        item: None,
    };
    tell_child(&mut there, read);
    let messages = Vec::new();
    tell_child(&mut there, SessionEvent::Inbox { messages });
    let screen = there.screen();
    assert!(!screen.contains(QUEUE), "{screen}");
    assert!(screen.contains(LINE), "{screen}");
}

/// Another client sent it, or a plugin.
#[test_case(There::open ; "of_another_host")]
#[test_case(There::here ; "of_this_process")]
fn ctrl_q_takes_back_what_waits_for_a_subagent_of_a_host(open: fn(SessionView) -> There) {
    let mut there = open(running_call());
    there.tell(subagent(FIRST, 0, None));
    let ids = [QUEUE, DROPPED].map(|id| QueueItemId(id.into()));
    let messages = ids.iter().zip([LINE, PROMPT]).map(|(id, text)| Unread {
        id: id.clone(),
        text: text.into(),
    });
    let messages = messages.collect();
    tell_child(&mut there, SessionEvent::Inbox { messages });
    there.app.focus_task(FIRST).unwrap();
    there.posts();

    press(&mut there, ctrl('q'));

    let [item, _] = ids;
    assert_eq!(there.posts(), [Command::QueueRemove { item }]);
    let screen = there.screen();
    assert!(!screen.contains(LINE), "{screen}");
    assert!(screen.contains(PROMPT), "{screen}");
}

/// The report of a failed subagent can go on with half an answer, which its chat has.
#[test_case(There::open ; "of_another_host")]
#[test_case(There::here ; "of_this_process")]
fn a_subagent_that_failed_says_why(open: fn(SessionView) -> There) {
    let mut there = open(running_call());
    there.tell(subagent(FIRST, 0, None));
    let mut failed = subagent(FIRST, 0, Some(SubagentStatus::Error));
    if let SessionEvent::Subagent {
        ended: Some(end), ..
    } = &mut failed
    {
        end.summary = Some(format!("{REASON}\n{PROMPT}"));
        end.error = Some(REASON.into());
    }

    there.tell(failed);

    assert_eq!(there.app.chats[1].last_message_text(), REASON);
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
    let mut tab = TabHost::new((there.feed, there.posted), updates);
    tab.settle(End::OfTab).await;
    let Ok(HostUpdate::SubagentAnswered {
        child,
        message,
        refusal,
    }) = heard.try_recv()
    else {
        panic!("{NOT_REFUSED}");
    };
    assert_eq!(app.chats[1].unread().count(), 1);
    app.message_answered(&child, &message, refusal.as_deref());
    assert_eq!(app.chats[1].unread().count(), 0);
    assert!(app.flash_text().unwrap().contains(REASON));
}

/// The link lost it, and nobody wants it any more.
#[test]
fn a_message_taken_back_on_its_way_is_not_missed() {
    let mut there = typed_to_a_subagent(Phony::default());
    let Unread { id, .. } = sent_to_the_subagent(&there);

    press(&mut there, ctrl('q'));

    let item = id.clone();
    assert!(there.posts().contains(&Command::QueueRemove { item }));
    let child = SessionId(FIRST.into());
    there.app.message_answered(&child, &id, Some(REASON));
    assert_eq!(there.flash(), "");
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
#[test_case(|app| app.drop_forgotten(&ToolCallId(CALL.into()), None), 1 ; "its_tab_was_deleted")]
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

/// What the host told in the gap is in its fold. What it has not answered to still waits.
#[test_case(false, true ; "of_no_word")]
#[test_case(true, false ; "of_the_answer")]
fn a_fold_tells_what_waits_after_a_gap(is_answered: bool, waits: bool) {
    let mut there = typed_to_a_subagent(Phony::default());
    let Unread { id, .. } = sent_to_the_subagent(&there);
    let view = there.app.told().clone();
    there.app.resync(Resync {
        view: Box::new(view),
        run: None,
        attached: false,
        missed_end: false,
        rewind_taken: None,
    });
    if is_answered {
        let child = SessionId(FIRST.into());
        there.app.message_answered(&child, &id, None);
    }
    let screen = there.screen();
    assert_eq!(screen.contains(QUEUE), waits, "{screen}");
}
