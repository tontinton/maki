//! The files of the picker and of the popup at the caret, the quota, and how the providers are in a tab on another host.

use std::thread;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use maki_protocol::{
    Command, FileSearch, FoundFiles, LinkState, ModelInfo, ModelList, ModelProvider, Offer, Offers,
    ProviderQuota, ProviderState, QuotaLimit, QuotaState, SessionEvent, SessionTotals, SessionView,
    SpentOn,
};
use test_case::test_case;

use super::{
    DRAFT, KNOWN_MODEL, LINE, PROMPT, REASON, There, ago, config, list_of, model_named, type_text,
    view_with,
};
use crate::app::Msg;
use crate::app::host_lists::NOTHING_TO_PICK_MSG;
use crate::app::mention::STILL_LOOKS;
use crate::components::{Action, Overlay, Reply, key};

const ESCAPE: char = '\u{1b}';
const MAIN: &str = "src/main.rs";
const NOTES: &str = "docs/notes.md";
const PATIENCE: Duration = Duration::from_secs(5);
/// The provider of the session's model.
const GATEWAY: &str = "hosts-plugin";
const GATEWAY_NAME: &str = "Work Gateway";
const SLOW: &str = "slow-gateway";
const HELPER: &str = "helper-1";
const HELPER_SPEC: &str = "hosts-plugin/helper-1";
const HERE: &str = "Anthropic";
const NO_KEY: &str = "no key";
const OFFLINE: &str = "offline";
const LOADING: &str = "loading models...";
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

    fn lose_the_link(&self) {
        self.link.send_replace(LinkState::Down {
            since: ago(Duration::ZERO),
            why: None,
        });
    }

    /// The search the file picker asked for last, and where the answer goes. It waits a moment
    /// ahead of the same one again.
    fn searched(&mut self) -> (String, Reply<FoundFiles>) {
        let (search, reply) = self.asked();
        (search.query, reply)
    }

    fn asked(&mut self) -> (FileSearch, Reply<FoundFiles>) {
        let gives_up = Instant::now() + PATIENCE;
        loop {
            let _ = self.app.tick();
            if let Some(Action::ListFiles { search, reply }) = self.app.actions.pop() {
                assert_eq!(search.cwd, self.app.state.cwd);
                return (search, reply);
            }
            assert!(Instant::now() < gives_up, "{NOT_ASKED}");
            thread::yield_now();
        }
    }

    /// What the host knows goes up as the answer to the word at the caret.
    fn offers(&mut self, found: Result<FoundFiles, String>) {
        let (search, reply) = self.asked();
        assert!(search.mention.is_some());
        reply.send(found).unwrap();
        let _ = self.app.tick();
        self.screen();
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
        offers: None,
    })
}

/// For the popup at the caret, in which plugins offer `rows`.
fn completed(paths: &[&str], rows: Vec<Offer>) -> Result<FoundFiles, String> {
    Ok(FoundFiles {
        offers: Some(Offers {
            max_items: 3,
            rows,
            complete: true,
        }),
        ..found(paths)?
    })
}

fn offer(text: &str, above_files: bool) -> Offer {
    Offer {
        text: text.into(),
        label: None,
        above_files,
        stale: false,
    }
}

const FOOTER: &str = "↑/↓ move Enter insert Esc close";
const ISSUE: &str = "#12";
const LABEL: &str = "crash on start";
const SCANNING: &str = "scanning…";
const NO_MATCHES: &str = "no matches";

#[test_case(There::open ; "on_another_host")]
#[test_case(There::here ; "in_this_process")]
fn a_mention_becomes_a_path_of_the_host(open: fn(SessionView) -> There) {
    let mut there = open(view_with(config()));
    type_text(&mut there.app, "read @");
    assert_eq!(there.input(), "read @");
    assert!(!there.screen().contains(FOOTER));
    there.offers(completed(&[NOTES, MAIN], Vec::new()));
    let screen = there.screen();
    assert!(
        screen.contains(FOOTER) && screen.contains(NOTES),
        "{screen}"
    );

    type_text(&mut there.app, "main");
    assert_eq!(there.input(), "read @main");
    there.until(|screen| screen.contains(MAIN) && !screen.contains(NOTES));
    // The question for the files.
    let _ = there.app.take_actions();
    assert!(there.press(key(KeyCode::Enter)).is_empty());
    assert_eq!(there.input(), format!("read {MAIN} "));
    assert_eq!(there.prompts(), []);
    assert!(!there.screen().contains(FOOTER));
}

/// The row that was on top for less of the word is not what he typed, and he never saw the one
/// that takes its place.
#[test]
fn an_enter_right_behind_a_letter_shows_another_row_before_it_takes_it() {
    let mut there = There::open(view_with(config()));
    type_text(&mut there.app, "@");
    there.offers(completed(&[NOTES, MAIN], Vec::new()));
    type_text(&mut there.app, "main");
    for _ in 0..2 {
        there.press(key(KeyCode::Enter));
        assert_eq!(there.input(), "@main");
    }
    assert!(there.screen().contains(MAIN));
    there.press(key(KeyCode::Enter));
    assert_eq!(there.input(), format!("{MAIN} "));
}

#[test_case(&[], "main", MAIN ; "the_one_on_top")]
#[test_case(&[KeyCode::Down], "notes", NOTES ; "the_one_he_moved_to")]
fn an_enter_right_behind_a_letter_takes_a_row_that_stays(
    moves: &[KeyCode],
    typed: &str,
    taken: &str,
) {
    let mut there = There::open(view_with(config()));
    type_text(&mut there.app, "@");
    there.offers(completed(&[MAIN, NOTES], Vec::new()));
    for code in moves {
        there.press(key(*code));
    }
    type_text(&mut there.app, typed);
    there.press(key(KeyCode::Enter));
    assert_eq!(there.input(), format!("{taken} "));
}

/// The one that picks a row may be pressed twice by mistake, and the prompt has yet to show it.
#[test]
fn an_enter_ahead_of_the_frame_behind_a_pick_sends_nothing() {
    let mut there = There::open(view_with(config()));
    type_text(&mut there.app, "@");
    there.offers(completed(&[MAIN], Vec::new()));
    for _ in 0..2 {
        there.press(key(KeyCode::Enter));
        assert_eq!(there.input(), format!("{MAIN} "));
    }
    assert_eq!(there.prompts(), []);
    there.screen();
    there.press(key(KeyCode::Enter));
    assert_eq!(there.input(), "");
}

/// As an Esc that stops the run does, or a rewind by another client.
#[test]
fn a_popup_whose_window_is_gone_takes_no_keys() {
    let mut there = There::open(view_with(config()));
    type_text(&mut there.app, "@ma");
    there.offers(completed(&[MAIN], Vec::new()));
    there.app.close_all_overlays();
    there.press(key(KeyCode::Enter));
    assert_eq!(there.input(), "");

    type_text(&mut there.app, "@m");
    there.offers(completed(&[MAIN], Vec::new()));
    there.app.close_all_overlays();
    let _ = there.app.tick();
    assert!(!there.screen().contains(FOOTER));
    type_text(&mut there.app, "a");
    there.offers(completed(&[MAIN], Vec::new()));
    assert!(there.screen().contains(FOOTER));
}

#[test]
fn a_mention_in_the_text_leaves_what_is_around_it() {
    let mut there = There::open(view_with(config()));
    type_text(&mut there.app, "see @no here");
    let _ = there.app.tick();
    for _ in " here".chars() {
        there.press(key(KeyCode::Left));
    }
    let _ = there.app.tick();
    assert!(there.app.actions.is_empty(), "the caret opens nothing");
    type_text(&mut there.app, "t");
    there.offers(completed(&[NOTES], Vec::new()));
    there.press(key(KeyCode::Enter));
    assert_eq!(there.input(), format!("see {NOTES}  here"));
}

#[test]
fn plugins_offer_rows_on_both_sides_of_the_files() {
    let mut there = There::open(view_with(config()));
    type_text(&mut there.app, "@");
    let low = Offer {
        label: Some(LABEL.into()),
        ..offer("@low", false)
    };
    let rows = vec![offer("@high", true), low];
    there.offers(completed(&[MAIN], rows.clone()));
    let screen = there.screen();
    let at = |text: &str| screen.find(text).expect(text);
    assert!(at("@high") < at(MAIN) && at(MAIN) < at("@low"), "{screen}");
    assert!(screen.contains(&format!("@low  {LABEL}")), "{screen}");

    // The last row, by way of the first.
    there.press(key(KeyCode::Up));
    there.press(key(KeyCode::Enter));
    assert_eq!(there.input(), "@low ");

    type_text(&mut there.app, "@");
    there.offers(completed(&[MAIN, NOTES], rows));
    let screen = there.screen();
    assert!(!screen.contains(LABEL), "three rows at most: {screen}");
}

#[test]
fn a_row_for_less_of_the_word_waits_for_its_source() {
    let mut there = There::open(view_with(config()));
    type_text(&mut there.app, "#1");
    there.offers(completed(&[], vec![offer(ISSUE, false)]));
    type_text(&mut there.app, "3");
    there.press(key(KeyCode::Enter));
    assert_eq!(there.input(), "#13");
    assert!(there.screen().contains(ISSUE));
    assert_eq!(there.flash(), STILL_LOOKS);

    there.offers(completed(&[], vec![offer("#13", false)]));
    there.press(key(KeyCode::Enter));
    assert_eq!(there.input(), "#13 ");
}

/// Its source is slow, and he sees the row he wants.
#[test_case("#1", "2" ; "by_its_text")]
#[test_case("#cra", "SH" ; "by_its_label")]
fn a_row_that_still_matches_waits_for_no_source(first: &str, then: &str) {
    let mut there = There::open(view_with(config()));
    type_text(&mut there.app, first);
    let row = Offer {
        label: Some(LABEL.into()),
        ..offer(ISSUE, false)
    };
    there.offers(completed(&[], vec![row]));
    type_text(&mut there.app, then);
    there.press(key(KeyCode::Enter));
    assert_eq!(there.input(), format!("{ISSUE} "));
}

#[test]
fn a_word_that_completes_nothing_is_asked_about_once() {
    let mut there = There::open(view_with(config()));
    type_text(&mut there.app, "(");
    there.offers(found(&[]));
    type_text(&mut there.app, "so");
    let _ = there.app.tick();
    assert!(there.app.actions.is_empty());
    assert!(!there.screen().contains(FOOTER));
}

#[test_case("me@", "me@" ; "inside_a_word")]
#[test_case("@ali now", "@ali now" ; "up_to_a_space")]
#[test_case("!cat @a", "!cat @a" ; "in_a_shell_line")]
fn an_at_that_names_no_file_stays_as_typed(typed: &str, left: &str) {
    let mut there = There::open(view_with(config()));
    type_text(&mut there.app, typed);
    let _ = there.app.tick();
    assert!(there.app.actions.is_empty());
    assert_eq!(there.input(), left);
}

#[test]
fn esc_leaves_a_mention_as_typed_until_more_is() {
    let mut there = There::open(view_with(config()));
    type_text(&mut there.app, "@ma");
    there.offers(completed(&[MAIN], Vec::new()));
    there.press(key(KeyCode::Esc));
    assert!(!there.screen().contains(FOOTER));
    there.press(key(KeyCode::Left));
    let _ = there.app.tick();
    assert!(there.app.actions.is_empty());
    assert_eq!(there.input(), "@ma");

    type_text(&mut there.app, "x");
    there.offers(completed(&[MAIN], Vec::new()));
    assert!(there.screen().contains(FOOTER));
}

#[test]
fn enter_waits_for_a_host_that_still_looks_and_sends_what_matches_nothing() {
    let mut there = There::open(view_with(config()));
    type_text(&mut there.app, "@x");
    let none = completed(&[], Vec::new()).unwrap();
    there.offers(Ok(FoundFiles {
        complete: false,
        ..none.clone()
    }));
    assert!(there.screen().contains(SCANNING));
    there.press(key(KeyCode::Enter));
    assert!(there.screen().contains(SCANNING));

    there.offers(Ok(none));
    assert!(there.screen().contains(NO_MATCHES));
    assert!(there.press(key(KeyCode::Enter)).is_empty());
    assert!(!there.screen().contains(FOOTER));
    assert_eq!(there.input(), "@x");
    there.press(key(KeyCode::Enter));
    assert_eq!(there.input(), "");
}

#[test]
fn a_window_over_the_box_takes_the_popup_away() {
    let mut there = There::open(view_with(config()));
    type_text(&mut there.app, "@");
    there.offers(completed(&[MAIN], Vec::new()));
    there.press(ctrl('s'));
    assert!(there.app.file_picker.is_open());
    assert!(!there.screen().contains(FOOTER));
}

#[test_case(There::open ; "on_another_host")]
#[test_case(There::here ; "in_this_process")]
fn a_host_that_still_reads_its_folder_is_asked_again(open: fn(SessionView) -> There) {
    let mut there = open(view_with(config()));
    there.press(ctrl('s'));
    let (_, reply) = there.searched();
    let half = FoundFiles {
        paths: vec![NOTES.into()],
        complete: false,
        offers: None,
    };
    reply.send(Ok(half)).unwrap();
    let (query, reply) = there.searched();
    assert_eq!(query, "");
    reply.send(Err(REASON.into())).unwrap();
    let _ = there.app.tick();
    assert!(!there.app.file_picker.is_open());
    assert_eq!(there.flash(), REASON);
}

#[test_case(There::open ; "on_another_host")]
#[test_case(There::here ; "in_this_process")]
fn a_folder_without_files_opens_no_list(open: fn(SessionView) -> There) {
    let mut there = open(view_with(config()));
    there.press(ctrl('s'));
    let (_, reply) = there.searched();
    reply.send(found(&[])).unwrap();
    let _ = there.app.tick();
    assert!(!there.app.file_picker.is_open());
    assert_eq!(there.flash(), NOTHING_TO_PICK_MSG);
}

/// Taken for the answer to what was typed since, it would keep a worse match on top.
#[test]
fn an_answer_to_an_older_query_is_dropped() {
    let mut there = There::here(view_with(config()));
    there.press(ctrl('s'));
    let (_, reply) = there.searched();
    type_text(&mut there.app, "main");
    reply.send(found(&[NOTES])).unwrap();
    let (query, reply) = there.searched();
    assert_eq!(query, "main");
    assert!(!there.screen().contains(NOTES));

    reply.send(found(&[MAIN])).unwrap();
    there.until(|screen| screen.contains(MAIN));
    there.press(key(KeyCode::Enter));
    assert_eq!(there.input(), MAIN);
}

/// ratatui drops them from every cell, so this holds for as long as all goes through it.
#[test]
fn no_escape_of_the_host_reaches_the_terminal() {
    let evil = format!("a{ESCAPE}]0;owned\u{7}b");
    let mut there = There::open(view_with(config()));
    there.press(ctrl('s'));
    let (_, reply) = there.searched();
    reply.send(found(&[&evil])).unwrap();
    there.until(|screen| screen.contains("owned"));
    assert!(!there.screen().contains(ESCAPE));
    there.press(key(KeyCode::Enter));
    assert!(!there.input().contains(ESCAPE));
}

/// A name can have a line break in it, which a row cannot show.
#[test_case(true ; "of_the_popup")]
#[test_case(false ; "of_the_window")]
fn a_path_goes_in_as_its_row_shows_it(is_popup: bool) {
    let evil = format!("{MAIN}\nand\tmore{ESCAPE}[2J");
    let clean = format!("{MAIN} and  more");
    let mut there = There::open(view_with(config()));
    match is_popup {
        true => {
            type_text(&mut there.app, "@");
            there.offers(completed(&[&evil], Vec::new()));
        }
        false => {
            there.press(ctrl('s'));
            let (_, reply) = there.searched();
            reply.send(found(&[&evil])).unwrap();
        }
    }
    there.until(|screen| screen.contains(&clean));
    there.press(key(KeyCode::Enter));
    assert_eq!(there.input().trim_end(), clean);
}

fn quota_of(provider: &str, name: Option<&str>, state: QuotaState) -> ProviderQuota {
    ProviderQuota {
        provider: provider.into(),
        provider_name: name.map(str::to_owned),
        state,
    }
}

/// The plan is on the login of the host, and a provider that does not answer hides no other.
#[test]
fn the_host_is_asked_for_its_quota() {
    let mut there = There::open(view_with(config()));
    assert!(there.run("/usage", "").is_empty());
    assert_eq!(there.posts(), [Command::ReadQuota]);

    let limit = QuotaLimit {
        label: PROMPT.into(),
        percentage: Some(40),
        reset_at: None,
        detail: None,
    };
    let state = QuotaState::Ready {
        plan: None,
        limits: vec![limit],
        models_today: Vec::new(),
    };
    there.tell(SessionEvent::Quota {
        providers: vec![
            quota_of(GATEWAY, Some(GATEWAY_NAME), state),
            quota_of(SLOW, None, QuotaState::Loading),
        ],
    });
    assert_eq!(there.posts(), []);
    let screen = there.screen();
    let heading = format!("{GATEWAY_NAME} (active)");
    for shown in [heading.as_str(), PROMPT, "40% used", SLOW, "loading"] {
        assert!(screen.contains(shown), "{shown}: {screen}");
    }

    assert!(there.press(ctrl('r')).is_empty());
    assert_eq!(there.posts(), [Command::ReadQuota]);
}

/// A turn of a subagent counts at once, wherever the host is.
#[test_case(There::open ; "of_another_host")]
#[test_case(There::here ; "of_this_process")]
fn usage_lists_each_model_of_a_remote_session(open: fn(SessionView) -> There) {
    let spent_on = |model: &str, cost: f64| SpentOn {
        model: model.into(),
        spent: SessionTotals {
            cost: Some(cost),
            list_cost: Some(cost),
            ..SessionTotals::default()
        },
    };
    let mut there = open(view_with(config()));
    there.tell(SessionEvent::Spend {
        models: vec![spent_on(KNOWN_MODEL, 1.0), spent_on(HELPER_SPEC, 0.25)],
    });
    assert_eq!(there.app.main_chat().cost, Some(1.25));

    there.run("/usage", "");

    let screen = there.screen();
    let (_, known) = KNOWN_MODEL.split_once('/').unwrap();
    for shown in ["$1.250", known, "1.000", GATEWAY, HELPER, "0.250"] {
        assert!(screen.contains(shown), "{shown}: {screen}");
    }
}

/// Or it would keep a user who quits waiting for the link.
#[test]
fn a_host_out_of_reach_is_not_asked_for_its_quota() {
    let mut there = There::open(view_with(config()));
    there.lose_the_link();
    assert!(there.run("/usage", "").is_empty());
    assert_eq!(there.posts(), []);
    assert!(there.flash().contains("offline"), "{}", there.flash());
    let screen = there.screen();
    assert!(screen.contains("Session total"), "{screen}");
}

/// The list from before is as good as any, so nobody has to be told.
#[test]
fn a_host_out_of_reach_is_not_asked_for_its_models() {
    let mut there = There::open(SessionView {
        models: list_of(vec![model_named(KNOWN_MODEL)]),
        ..view_with(config())
    });
    there.lose_the_link();
    there.run("/model", "");
    assert_eq!(there.posts(), []);
    assert_eq!(there.flash(), "");
    let screen = there.screen();
    assert!(screen.contains("anthropic"), "{screen}");
}

fn provider_of(provider: &str, name: Option<&str>, state: ProviderState) -> ModelProvider {
    ModelProvider {
        provider: provider.into(),
        provider_name: name.map(str::to_owned),
        state,
    }
}

/// Each tab has the host ask again as the picker opens, and shows what that says.
#[test_case(There::open ; "of_another_host")]
#[test_case(There::here ; "of_this_process")]
fn a_provider_without_a_key_says_so_on_a_remote_tab(open: fn(SessionView) -> There) {
    let mut there = open(view_with(config()));
    there.run("/model", "");
    assert_eq!(there.posts(), [Command::ReadModels]);

    let keyless = provider_of(GATEWAY, Some(GATEWAY_NAME), ProviderState::NoKey);
    let mut list = ModelList {
        providers: vec![keyless],
        is_loading: true,
        ..ModelList::default()
    };
    there.tell(SessionEvent::Models(list.clone()));
    let _ = there.app.tick();
    let screen = there.screen();
    for shown in [GATEWAY_NAME, NO_KEY, LOADING] {
        assert!(screen.contains(shown), "{shown}: {screen}");
    }
    assert_eq!(there.flash(), "");

    let reason = REASON.into();
    let offline = provider_of(SLOW, None, ProviderState::Offline { reason });
    list.providers.push(offline);
    list.is_loading = false;
    there.tell(SessionEvent::Models(list));
    assert_eq!(there.flash(), REASON);
    let _ = there.app.tick();
    let screen = there.screen();
    for shown in [NO_KEY, SLOW, OFFLINE] {
        assert!(screen.contains(shown), "{shown}: {screen}");
    }
    assert!(!screen.contains(LOADING), "{screen}");
}

/// The line break shows as a space, so it is not only ratatui that cleans it.
#[test]
fn what_the_host_says_of_a_quota_is_one_clean_line() {
    let evil = |text: &str| format!("{text}{ESCAPE}\nwords");
    let mut there = There::open(view_with(config()));
    there.run("/usage", "");
    let message = evil("failed");
    let failed = QuotaState::Failed { message };
    there.tell(SessionEvent::Quota {
        providers: vec![quota_of(GATEWAY, Some(&evil("named")), failed)],
    });
    let _ = there.app.tick();
    let screen = there.screen();
    for shown in ["named words", "failed words"] {
        assert!(screen.contains(shown), "{shown}: {screen}");
    }
}

/// Whatever this machine calls it. The name may also change while the picker is open.
#[test]
fn a_provider_goes_by_the_name_its_host_has() {
    let models = |name: Option<&str>| {
        list_of(vec![ModelInfo {
            provider_name: name.map(str::to_owned),
            ..model_named(KNOWN_MODEL)
        }])
    };
    let mut there = There::open(SessionView {
        models: models(None),
        ..view_with(config())
    });
    there.run("/model", "");
    assert_eq!(there.posts(), [Command::ReadModels]);
    let screen = there.screen();
    assert!(screen.contains("anthropic"), "{screen}");
    assert!(!screen.contains(HERE), "{screen}");

    there.tell(SessionEvent::Models(models(Some(GATEWAY_NAME))));
    assert_eq!(there.posts(), []);
    let screen = there.screen();
    assert!(screen.contains(GATEWAY_NAME), "{screen}");
}
