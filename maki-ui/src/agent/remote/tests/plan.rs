//! The plan of the host in a tab: its text and the form come from the fold, and what the user
//! answers goes out as a command.

use crossterm::event::{KeyCode, KeyEvent};
use maki_protocol::{
    Command, Mode, OpenSession, PlanAct, PlanFile, PlanOffer, SessionConfig, SessionEvent,
    SessionView,
};
use test_case::test_case;

use super::{LINE, PLAN, PROMPT, REASON, There, config, type_text, view_with};
use crate::app::{Attention, Mode as AppMode, Msg};
use crate::components::keybindings::key::{OPEN_EDITOR, PLAN_TOGGLE};
use crate::components::{Action, key};

const STEP: &str = "Fix the parser";
const NEXT_STEP: &str = "Test the parser";
const FORM: &str = "Plan complete";
const CLEAR: usize = 1;
const IMPLEMENT: usize = 2;

fn offer(text: &str) -> PlanOffer {
    PlanOffer::Open { text: text.into() }
}

fn planned(offer: PlanOffer) -> SessionView {
    let path = Some(PLAN.into());
    SessionView {
        plan_file: Some(PlanFile {
            path: PLAN.into(),
            shown: true,
        }),
        plan_offer: offer,
        ..view_with(SessionConfig {
            mode: Mode::Plan { path },
            ..config()
        })
    }
}

impl There {
    fn hit(&mut self, key: KeyEvent) -> Vec<Action> {
        self.app.update(Msg::Key(key))
    }

    /// Picks the row of the form that is `at`.
    fn pick_row(&mut self, at: usize) {
        for _ in 0..at {
            self.hit(key(KeyCode::Down));
        }
        assert!(self.hit(key(KeyCode::Enter)).is_empty());
    }

    fn acts(&mut self) -> Vec<PlanAct> {
        let posts = self.posts().into_iter();
        posts
            .filter_map(|command| match command {
                Command::Plan { act } => Some(act),
                _ => None,
            })
            .collect()
    }

    fn tell_offer(&mut self, offer: PlanOffer) {
        self.tell(SessionEvent::PlanOffer { offer });
    }

    /// As once a client has the plan carried out.
    fn tell_taken(&mut self) {
        self.announce(config());
        self.app.follow_config();
        let (path, shown) = (None, false);
        self.tell(SessionEvent::PlanFile { path, shown });
    }

    fn asks(&mut self) -> bool {
        self.screen().contains(FORM)
    }
}

/// Whoever comes late is asked as well, and one that was there sees the plan once.
#[test]
fn an_open_offer_shows_the_plan_and_the_form() {
    let mut late = There::open(planned(offer(STEP)));
    let mut there = There::open(planned(PlanOffer::Closed));
    assert!(!there.asks());
    for _ in 0..2 {
        there.tell_offer(offer(STEP));
    }
    for tab in [&mut late, &mut there] {
        assert!(tab.asks());
        assert_eq!(tab.app.attention(), Some(Attention::PlanReady));
        assert_eq!(tab.app.main_chat().message_count(), 1);
        assert!(tab.screen().contains(STEP));
        assert_eq!(tab.acts(), []);
        assert_eq!(tab.files(), 0);
    }
}

#[test]
fn what_the_user_answers_goes_to_the_host() {
    let mut there = There::open(planned(offer(STEP)));
    there.hit(OPEN_EDITOR.to_key_event());
    assert_eq!(there.acts(), [PlanAct::Edit]);
    assert!(there.asks());
    there.hit(key(KeyCode::Esc));
    assert_eq!(there.acts(), [PlanAct::Dismiss]);
    assert!(!there.asks());
    there.tell_offer(PlanOffer::Closed);
    there.hit(PLAN_TOGGLE.to_key_event());
    assert_eq!(there.acts(), [PlanAct::Offer]);
    there.tell_offer(offer(STEP));
    assert!(there.asks());

    // A second Enter does not ask twice.
    there.pick_row(IMPLEMENT);
    there.pick_row(0);
    assert_eq!(there.acts(), [PlanAct::Take]);
}

/// The form is up in every client until one of them answers.
#[test_case(|there| there.tell_offer(PlanOffer::Closed) ; "dismissed_it")]
#[test_case(There::tell_taken ; "has_it_carried_out")]
fn the_form_closes_once_another_client(answers: fn(&mut There)) {
    let mut there = There::open(planned(offer(STEP)));
    answers(&mut there);
    assert!(!there.asks());
    assert_eq!(there.acts(), []);
}

/// Its answer to the host was too late, or the file is gone.
#[test_case(There::tell_taken, false ; "another_client_was_first")]
#[test_case(|_| {}, true ; "the_file_is_gone")]
fn a_plan_the_host_keeps_starts_nothing(meanwhile: fn(&mut There), asks: bool) {
    let mut there = There::open(planned(offer(STEP)));
    there.pick_row(IMPLEMENT);
    meanwhile(&mut there);
    there.app.plan_refused(REASON.into());
    assert_eq!(there.flash(), REASON);
    assert_eq!(there.asks(), asks);
    there.app.plan_taken();
    assert!(there.app.take_actions().is_empty());
    assert_eq!(there.prompts(), []);
}

/// The user edited the file since he was shown it, so the text he goes by is drawn too.
#[test_case(None, 1 ; "as_it_was_shown")]
#[test_case(Some(NEXT_STEP), 2 ; "edited_since")]
fn the_plan_is_carried_out_in_the_chat(edited: Option<&str>, plans: usize) {
    let mut there = There::open(planned(offer(STEP)));
    there.pick_row(IMPLEMENT);
    if let Some(edited) = edited {
        there.tell_offer(offer(edited));
    }
    there.tell_taken();
    there.app.plan_taken();
    assert!(there.app.take_actions().is_empty());
    let [prompt] = &there.prompts()[..] else {
        panic!("one prompt starts it");
    };
    assert!(prompt.text.contains(PLAN));
    assert_eq!(there.app.state.mode(), AppMode::Build);
    assert!(!there.asks());
    // And the prompt.
    assert_eq!(there.app.main_chat().message_count(), plans + 1);
}

/// It goes ahead of what the user types while the host opens the next session.
#[test_case(There::tell_taken ; "once_the_mode_is_told")]
#[test_case(|_| {} ; "ahead_of_the_mode")]
fn a_cleared_session_starts_with_the_plan(told: fn(&mut There)) {
    let mut there = There::open(planned(offer(STEP)));
    there.pick_row(CLEAR);
    told(&mut there);
    there.app.plan_taken();
    let actions = there.app.take_actions();
    let [Action::OpenElsewhere { request, .. }] = &actions[..] else {
        panic!("the host opens a session");
    };
    let OpenSession::New { config: asked, .. } = request.as_ref() else {
        panic!("a blank one");
    };
    assert_eq!(asked.mode, Some(Mode::Build));
    there.app.awaits_next();
    type_text(&mut there.app, LINE);

    let mut next = There::open(view_with(config()));
    assert!(next.app.go_on_with(None, there.app.take_typed()).is_empty());
    assert!(matches!(&next.prompts()[..], [prompt] if prompt.text.contains(PLAN)));
    assert!(next.screen().contains(STEP));
    assert_eq!(next.app.input_box.buffer.value(), LINE);
}

/// The host let go of the plan already, so the prompt for it must not be lost.
#[test]
fn a_session_that_does_not_open_leaves_the_prompt_in_the_box() {
    let mut there = There::open(planned(offer(STEP)));
    there.pick_row(CLEAR);
    there.tell_taken();
    there.app.plan_taken();
    assert_eq!(there.app.take_actions().len(), 1);
    there.app.input_box.set_input(PROMPT);
    there.app.awaits_next();
    there.app.no_next(REASON.into());
    let left = there.app.input_box.buffer.value();
    assert!(left.starts_with(PROMPT) && left.contains(PLAN), "{left}");
}
