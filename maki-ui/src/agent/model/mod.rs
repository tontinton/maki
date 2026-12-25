//! Random orders of what a tab, its host, another client, the model and the
//! background do to one session. The tab, the host and the agent are the real
//! ones. Only the model's replies, the work of its calls and the plugin host
//! behind them are scripted, and only [`Step`]s move them.
//!
//! All of it runs on one thread under a paused clock, a task at a time, so a
//! list of steps replays, but for a rare event that comes a turn early or
//! late.
//!
//! What must hold after each step, whatever the order:
//! - The tab's host task lives.
//! - Plugins hear a turn end before the next one starts. `/new` ends any.
//! - The tab reads as streaming while it knows of an open run, unless the user
//!   cut that run.
//! - It reads as working while something it sent is not over, unless the user
//!   cut it or took it out.
//! - No prompt, word of a reply or call shows twice, and none is of a session
//!   before.
//! - A run the user cut shows nothing more, unless the chat is drawn anew.
//! - The tab hears the queue drained with no run open and nothing queued, but
//!   for what the user let go of. It hears so once per end of a run, unless it
//!   took a fold, which tells no single end.
//!
//! What must hold once all is settled:
//! - The host has nothing queued or open. Its transcript, the tab's fold and the
//!   session the tab saves are the same.
//! - The tab is idle, lists and tracks nothing, and has notified of its last end.
//! - Plugins heard a turn for every run but the compactions.
//! - A cancel cut only what a client named, what was there as one stopped all
//!   or rewound, and with Esc the run on screen, all the user sent and what the
//!   host was handing to a run. A prompt typed after Esc never goes with it.
//! - What the transcript has shows, in its order, but for what the user cut. A
//!   prompt they cut before it ran stays where it was typed.
//! - What it no longer has is gone after a rewind or a retry. What a compaction
//!   summed up stays on screen, and so does what a cut run had said.
//! - A prompt ran, waits in the input again or was dropped by the one who sent
//!   it, or the user was told. Nobody is told of one that another client dropped
//!   while the tab was behind.
//! - A prompt that ran has its bubble, unless it was cut, removed or dropped, or
//!   a compaction summed it up.
//! - The host has the draft and the plan file of the tab, unless another client set
//!   the draft since. The tab leaves that alone, or the two would go on for good. A
//!   session `/new` left has them as they were by then.
//! - A session a rewind emptied is off disk, unless a prompt filled it again.
//! - `/new` leaves each prompt in the file of its session, as said or as queued.
//!   Gone are those cut, removed or dropped, those a summary stands for, and all
//!   of a session that was empty, which has no file.

mod checks;
mod script;
mod world;

use std::cell::RefCell;
use std::collections::VecDeque;
use std::env;
use std::ops::Range;
use std::str::FromStr;
use std::sync::LazyLock;

use maki_server::HostParams;
use maki_storage::StateDir;
use proptest::collection::vec;
use proptest::prelude::{Just, Strategy, prop_oneof};
use proptest::test_runner::{Config, RngSeed, TestCaseError, TestError, TestRunner};
use test_case::test_case;
use tokio::runtime::Builder;

use self::Step::{
    Call, CallInBackground, Cancel, Draft, EndWork, Fail, Finish, Hear, HearAll, New, Overload,
    Pass, PhoneCancelAll, PhoneCancelItem, PhoneCancelRun, PhoneCompact, PhoneDraft, PhoneMove,
    PhonePrompt, PhoneRemove, PhoneRewind, PhoneSteer, Remove, Rewind, Run, RunAll, Say, Tap, Type,
    TypeCompact, TypeInPlanMode, Wait,
};
use self::checks::Checked;
use self::world::World;
use super::HostUpdate;

/// How many random sequences a run tries, and from which seed. A run that
/// raises the count without a seed draws a new one.
const CASES_VAR: &str = "MAKI_MODEL_CASES";
const SEED_VAR: &str = "MAKI_MODEL_SEED";
/// Set to print each step and what the tab hears as it goes. A failure prints
/// the last of it anyway.
const TRACE_VAR: &str = "MAKI_MODEL_TRACE";
const CASES: u32 = 150;
const SEED: u64 = 15;
const MAX_STEPS: usize = 40;
const MAX_SHRINKS: u32 = 4_000;
/// What a step picks from, and how many tasks one lets run.
const PICKS: Range<u8> = 0..4;
const TURNS: Range<u8> = 1..12;
/// The tokens a compaction keeps as they are. A message has one or a few.
const TAILS: Range<u32> = 1..24;
const TAIL: u32 = 12;
/// So few events a stream that lags holds, and a log that forgets keeps.
const FEW_LIVE: usize = 2;
const FEW_RETAINED: usize = 3;

const MAX_LINE: usize = 400;
const MAX_LINES: usize = 150;

/// What a client, the model or the clock does next. A number picks from what
/// is there, so a step still means something once others were dropped.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Step {
    /// The user sends a prompt, or steers the run in flight with it.
    Type,
    /// The same in plan mode, so it shares no run with the others.
    TypeInPlanMode,
    TypeCompact,
    Remove(u8),
    /// Esc twice.
    Cancel,
    Rewind(u8),
    New,
    /// The user types a key into the input and leaves it there.
    Draft,
    PhonePrompt,
    PhoneSteer,
    PhoneCompact,
    PhoneDraft,
    PhoneCancelRun,
    PhoneCancelItem(u8),
    PhoneCancelAll,
    PhoneRemove(u8),
    PhoneMove(u8),
    PhoneRewind(u8),
    /// The model streams a word of its reply.
    Say,
    Finish,
    Call,
    CallInBackground,
    Fail,
    Overload,
    /// The work of a call ends, in the background or not.
    EndWork(u8),
    /// The clock runs until nothing waits for it.
    Wait,
    /// So many tasks behind the tab get a turn.
    Run(u8),
    /// Every task behind the tab runs until it waits.
    RunAll,
    /// The tab hears one update of its host, or one event of its agent.
    Hear,
    Tap,
    /// The tab hears all there is, and does what the event loop does after.
    HearAll,
    /// What the event loop does between events.
    Pass,
}

/// How far the tab's stream may fall behind, and what the log keeps for it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Feed {
    Kept,
    /// It drops often, and the log has all the tab missed.
    Drops,
    /// It drops often, and the log has only some of it.
    Forgets,
    /// Every event drops it, and the log keeps none.
    Blind,
}

impl Feed {
    fn params(self, state: StateDir) -> HostParams {
        let mut params = HostParams::attached(state);
        let settings = &mut params.settings;
        let (capacity, retained) = match self {
            Self::Kept => return params,
            Self::Drops => (FEW_LIVE, settings.retained_events),
            Self::Forgets => (FEW_LIVE, FEW_RETAINED),
            Self::Blind => (0, 0),
        };
        settings.feed_capacity = capacity;
        settings.retained_events = retained;
        params
    }
}

/// `nth` of `len` things, whatever `len` is by now.
fn pick(nth: u8, len: usize) -> Option<usize> {
    usize::from(nth).checked_rem(len)
}

thread_local! {
    /// The last of what the run on this thread did and heard.
    static TRACE: RefCell<VecDeque<String>> = const { RefCell::new(VecDeque::new()) };
}

fn trace(mut line: String) {
    static IS_LIVE: LazyLock<bool> = LazyLock::new(|| env::var_os(TRACE_VAR).is_some());
    line.truncate(line.floor_char_boundary(MAX_LINE));
    if *IS_LIVE {
        eprintln!("{line}");
    }
    TRACE.with_borrow_mut(|lines| {
        if lines.len() == MAX_LINES {
            lines.pop_front();
        }
        lines.push_back(line);
    });
}

fn traced() -> String {
    TRACE.with_borrow_mut(|lines| lines.make_contiguous().join("\n"))
}

/// What the tab is told, short of what fills a screen.
fn outline(update: &HostUpdate) -> String {
    match update {
        HostUpdate::Session(told) => format!("{:?} {:?}", told.run, told.event.event),
        HostUpdate::Resync(resync) => format!(
            "resync: run {:?} of {:?}, queued {:?}",
            resync.run,
            resync.view.root.runs.last(),
            resync.view.queue
        ),
        HostUpdate::Drained { run_id } => format!("drained {run_id:?}"),
        HostUpdate::ItemGone { item, note } => format!("gone {item:?} {note:?}"),
        HostUpdate::Rewound { .. } => "rewound".into(),
        HostUpdate::CutElsewhere => "cut elsewhere".into(),
        _ => "other".into(),
    }
}

/// Plays `steps` and checks the world after each, and once all is settled.
fn play(feed: Feed, tail: u32, steps: &[Step]) -> Checked {
    TRACE.take();
    // Retries wait a random while.
    fastrand::seed(SEED);
    let runtime = Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        // One task per turn of the test, so a step can stop between any two.
        .event_interval(1)
        .build()
        .map_err(|error| error.to_string())?;
    runtime.block_on(async {
        let mut world = World::new(feed, tail).await;
        for (at, step) in steps.iter().enumerate() {
            trace(format!("{step:?}"));
            world.take(*step).await;
            world.note_sent();
            world
                .check()
                .map_err(|why| format!("after step {at}, {step:?}: {why}"))?;
        }
        world.settle().await
    })
}

fn any_step() -> impl Strategy<Value = Step> {
    prop_oneof![
        8 => Just(Type),
        2 => Just(TypeInPlanMode),
        2 => Just(TypeCompact),
        1 => PICKS.prop_map(Remove),
        4 => Just(Cancel),
        2 => PICKS.prop_map(Rewind),
        1 => Just(New),
        2 => Just(Draft),
        1 => Just(PhoneDraft),
        3 => Just(PhonePrompt),
        2 => Just(PhoneSteer),
        1 => Just(PhoneCompact),
        1 => Just(PhoneCancelRun),
        1 => PICKS.prop_map(PhoneCancelItem),
        1 => Just(PhoneCancelAll),
        1 => PICKS.prop_map(PhoneRemove),
        1 => PICKS.prop_map(PhoneMove),
        1 => PICKS.prop_map(PhoneRewind),
        5 => Just(Say),
        8 => Just(Finish),
        3 => Just(Call),
        2 => Just(CallInBackground),
        1 => Just(Fail),
        1 => Just(Overload),
        4 => PICKS.prop_map(EndWork),
        1 => Just(Wait),
        8 => TURNS.prop_map(Run),
        8 => Just(RunAll),
        8 => Just(Hear),
        4 => Just(Tap),
        8 => Just(HearAll),
        3 => Just(Pass),
    ]
}

fn any_feed() -> impl Strategy<Value = Feed> {
    prop_oneof![
        5 => Just(Feed::Kept),
        2 => Just(Feed::Drops),
        2 => Just(Feed::Forgets),
        1 => Just(Feed::Blind),
    ]
}

/// None at all is the default.
fn any_tail() -> impl Strategy<Value = u32> {
    prop_oneof![Just(0), TAILS]
}

fn number_from<T: FromStr>(var: &str) -> Option<T> {
    env::var(var).ok()?.parse().ok()
}

#[test]
fn a_tab_stays_in_step_in_any_order() {
    let cases = number_from(CASES_VAR);
    let drawn = cases.map_or(SEED, |_: u32| fastrand::u64(..));
    let seed = number_from(SEED_VAR).unwrap_or(drawn);
    let mut runner = TestRunner::new(Config {
        cases: cases.unwrap_or(CASES),
        max_shrink_iters: MAX_SHRINKS,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(seed),
        ..Config::default()
    });
    let steps = vec(any_step(), 1..=MAX_STEPS);
    // The steps may not replay elsewhere, so it is the trace of the failure
    // itself.
    let failed = RefCell::default();
    let outcome = runner.run(&(any_feed(), any_tail(), steps), |(feed, tail, steps)| {
        play(feed, tail, &steps).map_err(|why| {
            failed.replace(traced());
            TestCaseError::fail(why)
        })
    });
    match outcome {
        Ok(()) => {}
        Err(TestError::Fail(why, (feed, tail, steps))) => {
            let trace = failed.into_inner();
            panic!(
                "{why}\nseed {seed}, replays with a tail of {tail} as\nFeed::{feed:?}, &{steps:?}\n{trace}"
            )
        }
        Err(TestError::Abort(why)) => panic!("{why}"),
    }
}

/// What the test above found, shrunk.
#[test_case(Feed::Kept, &[Type, Wait, Tap, Cancel] ; "plugins_hear_the_end_of_a_turn_esc_cut")]
#[test_case(Feed::Kept, &[Type, Type, Wait, PhoneCancelRun] ; "a_cancel_spares_what_is_queued_under_the_same_run_id")]
#[test_case(Feed::Kept, &[PhonePrompt, Wait, Type] ; "a_prompt_typed_behind_an_unheard_run_shows_below_it")]
#[test_case(Feed::Kept, &[Type, Cancel, Type, Wait, PhoneMove(0), Type] ; "prompts_moved_within_a_run_show_in_its_order")]
#[test_case(Feed::Kept, &[Type, Type, Type, PhoneCancelAll, Type] ; "the_user_hears_that_a_client_dropped_a_prompt")]
#[test_case(Feed::Kept, &[PhonePrompt, Wait, New] ; "a_new_session_hears_no_unheard_run_of_the_old")]
#[test_case(Feed::Kept, &[PhonePrompt, Run(4), HearAll, RunAll, Finish, Type, RunAll, New] ; "run_ids_never_go_down")]
#[test_case(Feed::Kept, &[Type, HearAll, New, PhonePrompt] ; "a_client_can_prompt_a_new_session_first")]
#[test_case(Feed::Kept, &[Type, Wait, TypeInPlanMode, TypeCompact, Type, Wait, HearAll, Fail] ; "a_failed_run_drops_nothing_queued")]
#[test_case(Feed::Kept, &[Type, Cancel, PhoneCancelAll, Type, Wait] ; "a_prompt_esc_cut_is_not_taken_for_another_clients")]
#[test_case(Feed::Kept, &[PhonePrompt, Wait, Type, Cancel] ; "esc_spares_a_run_the_user_never_saw")]
#[test_case(Feed::Kept, &[Type, Wait, Wait, Finish, Run(3), Cancel, Type] ; "a_prompt_typed_behind_esc_joins_no_run_it_cut")]
#[test_case(Feed::Kept, &[Type, RunAll, Finish, RunAll, HearAll, Type, RunAll, Finish, Run(3), Rewind(0), Type] ; "a_prompt_typed_behind_a_rewind_joins_no_run_it_cut")]
#[test_case(Feed::Kept, &[Type, Cancel, PhonePrompt, Type, PhoneCancelAll] ; "a_prompt_dropped_in_a_cut_run_leaves_the_tab_idle")]
#[test_case(Feed::Kept, &[Type, Wait, Wait, PhonePrompt, HearAll, Cancel, RunAll, Type, Rewind(0)] ; "a_prompt_on_screen_goes_with_the_rewind")]
#[test_case(Feed::Kept, &[PhoneCompact, Type, RunAll, Type, Wait, HearAll, PhoneRewind(0), PhoneRewind(0), RunAll, Run(2), Rewind(0)] ; "a_refused_rewind_runs_no_prompt_twice")]
#[test_case(Feed::Kept, &[Type, Wait, Wait, PhoneRewind(0), TypeInPlanMode, RunAll, TypeInPlanMode, HearAll, Wait, PhoneMove(0), Type] ; "a_run_moved_ahead_hides_none_behind_it")]
#[test_case(Feed::Kept, &[Type, Type, Type, Remove(1)] ; "the_panel_removes_the_prompt_it_shows")]
#[test_case(Feed::Kept, &[PhoneCompact, Wait, Type, Wait, Cancel] ; "the_drain_of_a_cut_run_ends_the_turn_before")]
#[test_case(Feed::Kept, &[Type, Wait, Wait, Overload, RunAll, HearAll, New] ; "a_new_session_shows_no_retry")]
#[test_case(Feed::Kept, &[Type, RunAll, PhoneCancelRun, Type, RunAll, New] ; "a_session_left_keeps_its_last_prompt")]
#[test_case(Feed::Kept, &[Type, PhoneCancelAll, RunAll, Wait, Type, Run(2), Type, New] ; "a_session_left_keeps_its_queue")]
#[test_case(Feed::Kept, &[Type, RunAll, Finish, RunAll, HearAll, PhoneRewind(0), RunAll, HearAll] ; "a_session_a_client_emptied_leaves_disk")]
#[test_case(Feed::Kept, &[Type, Wait, Wait, HearAll, PhoneRewind(0), Wait, Rewind(0)] ; "a_session_emptied_ahead_of_a_rewind_leaves_disk")]
#[test_case(Feed::Kept, &[Type, Wait, Wait, HearAll, Rewind(0), RunAll, New] ; "a_session_left_as_it_was_emptied_leaves_disk")]
#[test_case(Feed::Kept, &[Type, PhoneCancelAll, Run(7), Run(5), HearAll, Type, Wait, Rewind(0), Type, RunAll, New] ; "a_session_left_in_a_rewind_keeps_what_waited")]
#[test_case(Feed::Kept, &[Type, Cancel, Type, Wait, Type, RunAll, TypeInPlanMode, Pass, Type, PhonePrompt, Wait, Finish, RunAll, Rewind(0), HearAll, Cancel, Say] ; "esc_lets_go_of_what_waits_behind_a_rewind")]
#[test_case(Feed::Blind, &[Type, Wait, Wait, Call] ; "a_resync_draws_a_pending_call_once")]
#[test_case(Feed::Blind, &[Type, Wait, Wait, PhoneRewind(0), HearAll] ; "a_session_emptied_in_a_gap_leaves_disk")]
#[test_case(Feed::Blind, &[TypeCompact, Run(8), PhoneRemove(0), PhonePrompt] ; "a_resync_into_a_run_tells_no_drain")]
#[test_case(Feed::Blind, &[Type, Cancel, Wait, Wait, Type, PhoneCancelRun, Type, New] ; "a_session_left_unheard_keeps_its_queue")]
#[test_case(Feed::Forgets, &[PhonePrompt, Wait, HearAll, Type, PhoneCancelRun, Type, Say, Type, Cancel] ; "a_resync_brings_no_cut_run_back")]
#[test_case(Feed::Forgets, &[PhonePrompt, Wait, Wait, PhoneRewind(0), CallInBackground] ; "a_call_that_ended_and_was_cut_unheard_is_over")]
#[test_case(Feed::Forgets, &[Type, TypeInPlanMode, TypeCompact, Wait, Wait, Remove(0), Pass, Fail, Rewind(0)] ; "a_resync_ahead_of_a_prompt_settles_no_rewind")]
#[test_case(Feed::Forgets, &[PhonePrompt, RunAll, Wait, HearAll, Rewind(0), RunAll, Type, Wait, Wait, Type, PhoneRewind(0), PhoneRewind(0), HearAll, RunAll, Rewind(0)] ; "a_rewind_is_not_settled_by_the_one_before")]
#[test_case(Feed::Forgets, &[Type, Wait, Wait, Call, Cancel, Run(1), Run(10), PhonePrompt] ; "a_prompt_handed_over_in_a_gap_gets_its_bubble")]
#[test_case(Feed::Forgets, &[PhoneCancelAll, Type, TypeInPlanMode, HearAll, Run(3), TypeInPlanMode, HearAll, PhonePrompt, Run(5), Remove(1)] ; "a_prompt_dropped_unheard_and_removed_is_let_go")]
#[test_case(Feed::Forgets, &[PhonePrompt, TypeCompact, Run(9), TypeInPlanMode, Type, Run(7), PhoneCancelRun, HearAll, Type, Wait, Cancel] ; "esc_spares_a_prompt_given_up_for_lost")]
#[test_case(Feed::Forgets, &[Type, Wait, RunAll, PhonePrompt, PhoneRemove(0), Cancel, HearAll, Say, Run(8), PhoneRewind(0), Run(7), Rewind(0)] ; "a_cut_behind_a_settled_rewind_shows")]
fn a_tab_stays_in_step(feed: Feed, steps: &[Step]) {
    for tail in [0, TAIL] {
        if let Err(why) = play(feed, tail, steps) {
            panic!("with a tail of {tail}: {why}\n{}", traced());
        }
    }
}
