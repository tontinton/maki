//! What waits behind a run, of the tab and of the other clients on its session.

use crossterm::event::KeyCode;
use maki_protocol::{
    AttachedClient, CancelTarget, Command, Mode, PromptInput, QueueItem, QueueItemId, QueuedWork,
    RunCause, RunId, SessionEvent, SubscriptionId,
};

use super::{LINE, NEXT_PROMPT, PROMPT, There, config, view_with};
use crate::agent::host::{A_PLUGIN, ANOTHER_CLIENT};
use crate::agent::tui_subscriber;
use crate::app::Msg;
use crate::components::keybindings::key::POP_QUEUE;
use crate::components::{Action, key};

const PHONE: &str = "phone";
const PHONE_AS_TOLD: &str = "pho\u{1b}ne";
const HOSTILE: &str = "\u{1b}[2Jrun\tit\r\nall\u{9b}1m";
const SENT_ON_PHONE: &str = " - sent on phone";
const COMPACT: &str = "/compact";
const TAKEN: &str = "item-taken";
const WAITS: &str = "item-waits";
const LAST: &str = "item-last";

fn queued(id: &str, text: &str) -> QueueItem {
    QueueItem {
        id: QueueItemId(id.into()),
        by: Some(SubscriptionId(PHONE.into())),
        work: QueuedWork::Prompt {
            input: PromptInput {
                text: text.into(),
                images: Vec::new(),
            },
            mode: Mode::Build,
            workflow: false,
            command: None,
        },
        steer: false,
    }
}

fn row(text: &str, client: Option<&str>) -> (String, Option<String>) {
    (text.to_owned(), client.map(str::to_owned))
}

impl There {
    /// On a session a phone is on too.
    fn beside_a_phone() -> Self {
        let mut there = Self::open(view_with(config()));
        let mut subscriber = tui_subscriber();
        subscriber.client.name = PHONE_AS_TOLD.into();
        let subscription = SubscriptionId(PHONE.into());
        there.tell(SessionEvent::Clients {
            clients: vec![AttachedClient {
                subscription,
                subscriber,
            }],
        });
        there
    }

    fn queues(&mut self, items: Vec<QueueItem>) {
        self.tell(SessionEvent::Queue { items });
    }

    fn runs_the_taken(&mut self) {
        self.tell(SessionEvent::RunStarted {
            run: RunId(TAKEN.into()),
            cause: RunCause::Prompt {
                items: vec![QueueItemId(TAKEN.into())],
            },
        });
    }

    /// What each row says, and which other client sent it.
    fn panel(&self) -> Vec<(String, Option<String>)> {
        let rows = self.app.queue.panel_entries(self.app.told()).into_iter();
        rows.map(|row| (row.text.into_owned(), row.client))
            .collect()
    }
}

/// The host has the order, and what it does not list yet comes last. What the open run took
/// shows in the chat, though the host lists it until its message is told.
#[test]
fn the_panel_has_what_waits_of_every_client_in_the_order_it_runs() {
    let mut there = There::beside_a_phone();
    for extra in [None, Some(LINE.to_owned())] {
        there.app.queue_compact(extra);
    }
    let own = QueueItem {
        id: there.queue.items()[0].clone(),
        ..queued(TAKEN, PROMPT)
    };
    let of_one_who_left = QueueItem {
        by: Some(SubscriptionId(LAST.into())),
        work: QueuedWork::Compact { instructions: None },
        ..queued(LAST, PROMPT)
    };
    there.queues(vec![
        queued(TAKEN, PROMPT),
        queued(WAITS, NEXT_PROMPT),
        own,
        of_one_who_left,
    ]);
    there.runs_the_taken();

    let expected = [
        row(NEXT_PROMPT, Some(PHONE)),
        row(COMPACT, None),
        row(COMPACT, Some(ANOTHER_CLIENT)),
        row(&format!("{COMPACT} {LINE}"), None),
    ];
    assert_eq!(there.panel(), expected);
    assert!(there.app.queue.text_messages().is_empty());
}

/// The row goes at once, as one of his own does.
#[test]
fn the_user_takes_back_what_another_client_queued() {
    let mut there = There::beside_a_phone();
    there.queues(vec![queued(WAITS, HOSTILE)]);
    there.posts();
    assert!(!there.panel()[0].0.contains(char::is_control));
    let screen = there.screen();
    assert!(screen.contains(SENT_ON_PHONE), "{screen}");

    there.app.update(Msg::Key(POP_QUEUE.to_key_event()));

    assert!(there.panel().is_empty());
    let item = QueueItemId(WAITS.into());
    assert_eq!(there.posts(), [Command::QueueRemove { item }]);
}

/// Else the run it cuts would only make room for it.
#[test]
fn esc_stops_what_a_plugin_has_waiting_and_nothing_of_another_client() {
    let mut there = There::beside_a_phone();
    let of_a_plugin = QueueItem {
        by: Some(SubscriptionId::plugins()),
        ..queued(LAST, LINE)
    };
    there.queues(vec![
        queued(TAKEN, PROMPT),
        queued(WAITS, NEXT_PROMPT),
        of_a_plugin,
    ]);
    there.runs_the_taken();
    there.feed.run_started(
        RunId(TAKEN.into()),
        RunCause::Prompt {
            items: vec![QueueItemId(TAKEN.into())],
        },
    );
    let phones = row(NEXT_PROMPT, Some(PHONE));
    assert_eq!(there.panel(), [phones.clone(), row(LINE, Some(A_PLUGIN))]);
    there.posts();

    there.app.update(Msg::Key(key(KeyCode::Esc)));
    let actions = there.app.update(Msg::Key(key(KeyCode::Esc)));
    let [Action::CancelAgent { run_id }] = actions[..] else {
        panic!("{} actions", actions.len());
    };
    there.queue.cancel_through(run_id);

    let run = RunId(TAKEN.into());
    let item = QueueItemId(LAST.into());
    let targets = [CancelTarget::Item { item }, CancelTarget::Run { run }];
    let stops = targets.map(|target| Command::Cancel { target });
    let posts = there.posts().into_iter();
    let posts = posts.filter(|post| matches!(post, Command::Cancel { .. }));
    assert_eq!(posts.collect::<Vec<_>>(), stops);
    assert_eq!(there.panel(), [phones]);
}

/// Enter removes what the user looks at, also when a run just took the row above.
#[test]
fn the_focus_stays_on_its_row_as_those_above_go() {
    let mut there = There::beside_a_phone();
    there.queues(vec![
        queued(TAKEN, PROMPT),
        queued(WAITS, NEXT_PROMPT),
        queued(LAST, LINE),
    ]);
    there.app.queue.set_focus_at(1, &there.app.view);
    there.runs_the_taken();
    there.posts();

    there.app.update(Msg::Key(key(KeyCode::Enter)));

    let item = QueueItemId(WAITS.into());
    assert_eq!(there.posts(), [Command::QueueRemove { item }]);
    assert_eq!(there.panel(), [row(LINE, Some(PHONE))]);
    assert_eq!(there.app.queue.focus(there.app.told()), Some(0));
}
