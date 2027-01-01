//! Random orders of what a tab, its host, another client, the model and the
//! background do to the sessions of one process. The tabs, the host and the agents are the
//! real ones. A tab opens by a request, as on any host. Only the model's replies, the work of
//! its calls and the plugin host behind them are scripted, and only [`Step`]s move them.
//!
//! All of it runs on one thread under a paused clock, a task at a time, so a
//! list of steps replays, but for a rare event that comes a turn early or
//! late.
//!
//! A session that works as the user starts or picks another one stays open behind that, and
//! its tab hears on. One that is idle he leaves, and it ends by itself once nobody is on it.
//! A reload ends all and opens each tab again, and what waited stands in its input box.
//!
//! What must hold after each step, whatever the order, for each tab:
//! - The tab's host task lives.
//! - Plugins hear all that the agent of the session says to them, each once, in its order and
//!   under the id of that session. So they hear a turn end before the next one starts. The tab
//!   and its host may be behind that.
//! - A prompt that a plugin sends as a turn ends starts a run, unless something else is at
//!   work, which the tab may have yet to hear the end of, or the tab took a fold.
//! - The tab reads as streaming while it knows of an open run, unless the user
//!   cut that run.
//! - It never reads as idle between the end of a task and the run of its result, nor on
//!   any pass on which it knows of a run or of a result that waits, also right after a
//!   reload. At a form it waits for the user, and no result starts a run under one that
//!   its host heard of.
//! - It reads as working while something it sent is not over, unless the user
//!   cut it or took it out.
//! - No prompt, word of a reply or call shows twice, and none is of another session.
//! - A run the user cut shows nothing more, unless the chat is drawn anew.
//! - A prompt that joins a run was in the queue until then, so its host let it in.
//! - The tab hears the queue drained with no run open and nothing queued, but
//!   for what the user let go of. It hears so once per end of a run, unless it
//!   took a fold, which tells no single end.
//!
//! What must hold once all is settled:
//! - The host has nothing queued or open, and the tab folded all that a client which just came
//!   is told.
//! - The tab is idle, lists and tracks nothing, and has notified of its last end.
//! - Plugins heard a turn for every run but the compactions, and nothing they ask for has
//!   to wait.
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
//! - A result the chat still waits for is in its mailbox, where the next run reads it,
//!   unless an agent whose host hung took it.
//! - The host has the draft and the plan file of the tab, unless another client set
//!   the draft since. The tab leaves that alone, or the two would go on for good.
//! - A session a rewind emptied is off disk, unless a prompt filled it again.
//!
//! The host stores the sessions, and the tab writes nothing. What each must hold comes from
//! what the world saw by itself: what the user did, what the agents said, which it hears
//! ahead of their hosts, and what the model and the work of the calls billed.
//!
//! At each [`Rest`] no result waits to start a run, unless a form is open or a run is.
//!
//! At each [`Rest`] and once all is settled, for the title, the folder, the mode, the level,
//! the yolo and the rules of each session: what its clients are told and what its file has is
//! what the user said last. And for the file of each that has a message, or as long as the disk
//! fails for what its writer still owes it:
//! - Its messages are those the agent has and the clients were told of. Nothing in there or
//!   in its queue is there twice, and the queue is the one the clients see, behind what only
//!   stands in the input box. Only what a plugin dropped is out of the document first, as the
//!   clients see it until its run ends.
//! - A prompt the user sent and nobody took back is in there, queued or in the box, unless a
//!   summary stands for it. So no prompt that ran waits.
//! - Every receipt is answered or owed.
//! - Each model is billed what it spent, once, subagents too.
//! - Every call and task its messages name has what it left. Nothing is there of what a
//!   rewind cut, of a deleted task, or of another session.
//! - No client is told of a task the user deleted, in this process or in an earlier one, and
//!   the tab has none.
//! - The draft and the plan file are those of the tab. The draft can also be that of another
//!   client.
//! - The tab shows its total.
//!
//! The same holds for a session that ended, as the user left it or with its process. Those
//! have what the end cut too: the turn that no event told of is
//! billed, and what the user took back does not wait. Of his plan the
//! host can know more than the tab had heard, like that it is offered. Also:
//! - File and archive have all the session ever was, but for what was taken back and for what a
//!   rewind to nothing took.
//! - A session that was only opened keeps its file byte by byte.
//! - What a process let go of is written by the one that takes it over and by nobody else,
//!   however long an agent of the old one goes on.
//! - A host that hangs costs no message and no task, and nothing the user did by the last
//!   [`Rest`]. What it never heard of since is lost, but for the draft and the prompts of a
//!   session without a message.
//!
//! After a crash the next process finds a document the session once had. Without a cut in the
//! last append it is no older than the gap between two writes, nothing that was flushed by
//! then is gone, and every prompt is there, but for one that a plugin dropped or that a
//! rewind would have sent again. The same goes for the prompts of the sessions behind it.
//!
//! What the user names is stored at once. A task whose transcript no
//! process ever got stays listed in the file, and no tab opens it.

mod beside;
mod checks;
mod desk;
mod disk;
mod overheard;
mod process;
mod script;
mod stored;
mod wire;
mod world;

use std::collections::BTreeSet;
use std::ops::Range;

use maki_agent::SessionMailbox;
use maki_protocol::RunCause;
use maki_server::HostSettings;
use maki_server::testing::sessions::Kind::{Batch, Held, Moved, MovedTask, Quick, Session, Task};
use maki_server::testing::sessions::{Checked, Hunt, Kind, ensure, trace, traced};
use proptest::collection::vec;
use proptest::option;
use proptest::prelude::{Just, Strategy, any, prop_oneof};
use test_case::test_case;
use tokio::runtime::Builder;

use self::Step::{
    Allow, Behind, BlockDisk, Call, Cancel, Cd, Censors, Crash, Deafen, Draft, EndWork, Fail,
    Finish, ForgetTask, Form, Goads, Hear, HearAll, HungReload, Load, New, Overload, Pass,
    PhoneCancelAll, PhoneCancelItem, PhoneCancelRun, PhoneCompact, PhoneDraft, PhonePrompt,
    PhoneRemove, PhoneRewind, PickThinking, Ponders, Reload, Remove, Rename, Rest, Rewind, Run,
    RunAll, Say, ShowPlan, Tap, Type, TypeCompact, TypeInPlanMode, UnblockDisk, Wait, Yolo,
};
pub(super) use self::desk::phone_request;
use self::desk::{DRAFT_KEY, NEVER_WOKEN, PHONE_DRAFT, WOKEN_UNDER_A_HOLD, open_run, words_of};
pub(super) use self::process::{KNOWN_MODEL, new_session, resume};
use self::world::World;
use super::HostUpdate;

/// How many random sequences a run tries, and from which seed, see [`Hunt`].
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
const SOME_TAILS: [u32; 3] = [0, 10, 12];
/// So few events a stream that lags holds, and a log that forgets keeps.
const FEW_LIVE: usize = 2;
const FEW_RETAINED: usize = 3;
/// More turns than a result takes from the end of its work into the chat.
const RACES: u8 = 40;
const NOT_IN_THE_BOX: &str = "what waited stands in the box, and only the result starts a run";
const NOT_DELETED: &str = "the user deletes one task";
const NOT_AS_LEFT: &str = "the next tab lists other tasks than the last one did";
const NOT_TOLD_ONCE: &str = "the model has to read a result once";
const WOKEN_AFTER_ESC: &str = "the run of a result goes on, though the user stopped it";
const NEVER_AHEAD: &str = "the tab knows of a result at some moment before its run";

/// What a client, the model, the link or the clock does next. A number picks from what
/// is there, so a step still means something once others were dropped. Each of the two models
/// has some that the other has no use for.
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
    /// The user picks another session, one that is open behind this one or one he left.
    Load(u8),
    /// The host ends, and the next one of the process opens each tab again.
    Reload,
    /// The same with hosts that are [`Behind`] until the next process is up, and then go on.
    HungReload,
    /// The process dies and the next one opens what its host wrote, with its last
    /// append cut there if it was not on disk.
    Crash(Option<u16>),
    /// Every rewrite of the session's files fails.
    BlockDisk,
    UnblockDisk,
    /// The user types a key into the input and leaves it there.
    Draft,
    /// Opens a form only the tab knows of, or closes it.
    Form,
    Rename,
    Cd(u8),
    ShowPlan,
    ForgetTask(u8),
    PickThinking(u8),
    /// The user allows a tool for the session, or takes that back.
    Allow(u8),
    Yolo,
    TogglePlan,
    PhonePrompt,
    PhoneCompact,
    PhoneDraft,
    PhoneCancelRun,
    PhoneCancelItem(u8),
    PhoneCancelAll,
    PhoneRemove(u8),
    PhoneRewind(u8),
    PhoneThinking(u8),
    PhonePlan,
    /// The model streams a word of its reply.
    Say,
    Finish,
    Call(Kind),
    Fail,
    Overload,
    /// The work of a call ends, in the background or not.
    EndWork(u8),
    /// The hosts do nothing, as if they waited for a disk, until a step needs them. The tab
    /// and the agents go on.
    Behind,
    /// A plugin drops the next prompt a run takes.
    Censors,
    /// A plugin thinks the next prompt over that a run takes, until the user cuts the run or
    /// a step [needs](Step::needs_an_answer) the answer. Not while a cancel of another
    /// client is on its way.
    Ponders,
    /// A plugin sends a prompt as the next turn ends.
    Goads,
    /// From here on the work of calls ignores each stop, until the process ends.
    Deafen,
    /// The link breaks with all that is on its way, and the next dial gets through.
    Cut,
    /// The same, and no dial does until [`PlugIn`](Self::PlugIn).
    Unplug,
    PlugIn,
    /// The host is out of reach until it let go of the subscription.
    Away,
    /// The host goes with its queue, its acks and the run in flight. The tab has the next one
    /// open the session again.
    Restart,
    /// The same, and another client has the session open before the tab is back.
    PhoneReopens,
    /// Shorter than the way to a far host.
    Tick,
    /// The clock runs until nothing waits for it.
    Wait,
    /// So many tasks behind the tab get a turn.
    Run(u8),
    /// Every task behind the tab runs until it waits.
    RunAll,
    /// The tab on screen hears one update of its host.
    Hear,
    /// The world hears one event of an agent, see [`World::tap`]. No tab does.
    Tap,
    /// The tabs hear all there is, and do what the event loop does after.
    HearAll,
    /// What the event loop does between events.
    Pass,
    /// All of it until nothing moves, and then the sessions are stored as they are.
    Rest,
}

impl Step {
    /// Whether it waits for the host of the session on screen.
    fn needs_a_host(self) -> bool {
        matches!(
            self,
            Load(_)
                | Reload
                | Crash(_)
                | PhonePrompt
                | PhoneCompact
                | PhoneDraft
                | PhoneCancelRun
                | PhoneCancelItem(_)
                | PhoneCancelAll
                | PhoneRemove(_)
                | PhoneRewind(_)
                | Allow(_)
                | Wait
                | Rest
        )
    }

    /// Whether a plugin that [`Ponders`] has to answer first. A prompt whose own run another
    /// client cuts before that is gone, as one of a run that failed is. One that was about to
    /// join a run waits on.
    fn needs_an_answer(self) -> bool {
        matches!(
            self,
            Wait | Rest | PhoneCancelRun | PhoneCancelItem(_) | PhoneCancelAll | PhoneRewind(_)
        )
    }

    /// Whether the user types it. A form has the keys, so he closes that first.
    fn is_typed(self) -> bool {
        matches!(self, TypeCompact | New | Load(_) | Cd(_) | Draft)
    }

    /// Whether it can change the session. All others only let it go on.
    fn is_of_a_client(self) -> bool {
        !matches!(
            self,
            New | Load(_)
                | Form
                | Say
                | Finish
                | Call(_)
                | Fail
                | Overload
                | EndWork(_)
                | Behind
                | Censors
                | Ponders
                | Goads
                | Deafen
                | BlockDisk
                | UnblockDisk
                | Wait
                | Run(_)
                | RunAll
                | Hear
                | Tap
                | HearAll
                | Pass
                | Rest
        )
    }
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
    fn settings(self) -> HostSettings {
        let kept = HostSettings::default();
        let (feed_capacity, retained_events) = match self {
            Self::Kept => return kept,
            Self::Drops => (FEW_LIVE, kept.retained_events),
            Self::Forgets => (FEW_LIVE, FEW_RETAINED),
            Self::Blind => (0, 0),
        };
        HostSettings {
            feed_capacity,
            retained_events,
            ..kept
        }
    }
}

/// What the tab is told, short of what fills a screen.
fn outline(update: &HostUpdate) -> String {
    match update {
        HostUpdate::Session(told) => format!("{:?}", told.event),
        HostUpdate::Resync(resync) => format!(
            "resync: {:?}, queued {:?}",
            resync.view.root.runs.last(),
            resync.view.queue
        ),
        HostUpdate::Drained => "drained".into(),
        HostUpdate::ItemGone { item, note } => format!("gone {item:?} {note:?}"),
        HostUpdate::Rewound => "rewound".into(),
        HostUpdate::CutElsewhere => "cut elsewhere".into(),
        _ => "other".into(),
    }
}

/// Plays `steps` and checks the world after each, and once all is settled.
fn play(feed: Feed, tail: u32, steps: &[Step]) -> Checked {
    play_until(feed, tail, steps, async |mut world| {
        world.settle().await?;
        world.quit_for_good().await
    })
}

fn on_one_thread(played: impl Future<Output = Checked>) -> Checked {
    // Retries wait a random while.
    fastrand::seed(SEED);
    let runtime = Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        // One task per turn of the test, so a step can stop between any two.
        .event_interval(1)
        .build();
    runtime.map_err(|error| error.to_string())?.block_on(played)
}

/// The same with a check of its own in place of the last ones.
fn play_until(
    feed: Feed,
    tail: u32,
    steps: &[Step],
    end: impl AsyncFnOnce(World) -> Checked,
) -> Checked {
    on_one_thread(async {
        let mut world = World::new(feed, tail).await;
        for (at, step) in steps.iter().enumerate() {
            trace(format!("{step:?}"));
            let taken = world.take(*step).await.and_then(|()| {
                world.note_sent();
                world.check()
            });
            taken.map_err(|why| format!("after step {at}, {step:?}: {why}"))?;
        }
        end(world).await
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
        3 => Just(New),
        4 => PICKS.prop_map(Load),
        1 => Just(Reload),
        1 => Just(HungReload),
        1 => option::of(any::<u16>()).prop_map(Crash),
        1 => Just(BlockDisk),
        1 => Just(UnblockDisk),
        2 => Just(Draft),
        2 => Just(Form),
        1 => Just(Rename),
        1 => PICKS.prop_map(Cd),
        1 => Just(ShowPlan),
        2 => PICKS.prop_map(ForgetTask),
        1 => PICKS.prop_map(PickThinking),
        2 => PICKS.prop_map(Allow),
        1 => Just(Yolo),
        1 => Just(PhoneDraft),
        5 => Just(PhonePrompt),
        1 => Just(PhoneCompact),
        1 => Just(PhoneCancelRun),
        1 => PICKS.prop_map(PhoneCancelItem),
        1 => Just(PhoneCancelAll),
        1 => PICKS.prop_map(PhoneRemove),
        1 => PICKS.prop_map(PhoneRewind),
        5 => Just(Say),
        8 => Just(Finish),
        8 => Kind::any().prop_map(Call),
        1 => Just(Censors),
        1 => Just(Ponders),
        2 => Just(Goads),
        2 => Just(Behind),
        1 => Just(Deafen),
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
        4 => Just(Rest),
    ]
}

fn replay(feed: Feed, steps: &[Step]) {
    for tail in SOME_TAILS {
        if let Err(why) = play(feed, tail, steps) {
            panic!("with a tail of {tail}: {why}\n{}", traced());
        }
    }
}

/// What a user does who lets his agent work, so its calls leave something to store.
fn quiet_step() -> impl Strategy<Value = Step> {
    prop_oneof![
        3 => Just(Type),
        6 => Just(Rest),
        8 => Kind::any().prop_map(Call),
        3 => PICKS.prop_map(EndWork),
        3 => Just(Finish),
        3 => PICKS.prop_map(ForgetTask),
        1 => Just(TypeCompact),
        1 => PICKS.prop_map(Rewind),
        1 => Just(Form),
        1 => Just(Reload),
    ]
}

fn any_steps() -> impl Strategy<Value = Vec<Step>> {
    let mostly_quiet = prop_oneof![2 => quiet_step(), 1 => any_step()];
    prop_oneof![
        vec(any_step(), 1..=MAX_STEPS),
        vec(mostly_quiet, 1..=MAX_STEPS),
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

#[test]
fn a_tab_stays_in_step_in_any_order() {
    let hunt = Hunt {
        cases_var: CASES_VAR,
        seed_var: SEED_VAR,
        cases: CASES,
        seed: SEED,
        max_shrinks: MAX_SHRINKS,
    };
    hunt.run(
        &(any_feed(), any_tail(), any_steps()),
        |(feed, tail, steps)| play(*feed, *tail, steps),
        |(feed, tail, steps)| format!("a tail of {tail}\nFeed::{feed:?}, &{steps:?}"),
    );
}

/// What the test above found, shrunk.
#[test_case(Feed::Kept, &[Type, Wait, Tap, Cancel] ; "plugins_hear_the_end_of_a_turn_esc_cut")]
#[test_case(Feed::Kept, &[Type, Type, Wait, PhoneCancelRun] ; "a_cancel_of_a_run_spares_what_waits_behind_it")]
#[test_case(Feed::Kept, &[PhonePrompt, Wait, Type] ; "a_prompt_typed_behind_an_unheard_run_shows_below_it")]
#[test_case(Feed::Kept, &[Type, Type, Type, PhoneCancelAll, Type] ; "the_user_hears_that_a_client_dropped_a_prompt")]
#[test_case(Feed::Kept, &[PhonePrompt, Wait, New] ; "a_new_session_hears_no_unheard_run_of_the_old")]
#[test_case(Feed::Kept, &[PhonePrompt, Run(4), HearAll, RunAll, Finish, Type, RunAll, New] ; "a_prompt_behind_the_run_of_another_client_shows")]
#[test_case(Feed::Kept, &[Type, HearAll, New, PhonePrompt] ; "a_client_can_prompt_a_new_session_first")]
#[test_case(Feed::Kept, &[Type, Wait, TypeInPlanMode, TypeCompact, Type, Wait, HearAll, Fail] ; "a_failed_run_drops_nothing_queued")]
#[test_case(Feed::Kept, &[Type, Cancel, PhoneCancelAll, Type, Wait] ; "a_prompt_esc_cut_is_not_taken_for_another_clients")]
#[test_case(Feed::Kept, &[PhonePrompt, Wait, Type, Cancel] ; "esc_spares_a_run_the_user_never_saw")]
#[test_case(Feed::Kept, &[Type, Wait, Wait, Finish, Run(3), Cancel, Type] ; "a_prompt_typed_behind_esc_joins_no_run_it_cut")]
#[test_case(Feed::Kept, &[Type, RunAll, Finish, RunAll, HearAll, Type, RunAll, Finish, Run(3), Rewind(0), Type] ; "a_prompt_typed_behind_a_rewind_joins_no_run_it_cut")]
#[test_case(Feed::Kept, &[Type, Cancel, PhonePrompt, Type, PhoneCancelAll] ; "a_prompt_dropped_in_a_cut_run_leaves_the_tab_idle")]
#[test_case(Feed::Kept, &[Type, Wait, Wait, PhonePrompt, HearAll, Cancel, RunAll, Type, Rewind(0)] ; "a_prompt_on_screen_goes_with_the_rewind")]
#[test_case(Feed::Kept, &[PhoneCompact, Type, RunAll, Type, Wait, HearAll, PhoneRewind(0), PhoneRewind(0), RunAll, Run(2), Rewind(0)] ; "a_refused_rewind_runs_no_prompt_twice")]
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
#[test_case(Feed::Blind, &[Type, Wait, Wait, Call(Held)] ; "a_resync_draws_a_pending_call_once")]
#[test_case(Feed::Blind, &[Type, Wait, Wait, PhoneRewind(0), HearAll] ; "a_session_emptied_in_a_gap_leaves_disk")]
#[test_case(Feed::Blind, &[TypeCompact, Run(8), PhoneRemove(0), PhonePrompt] ; "a_resync_into_a_run_tells_no_drain")]
#[test_case(Feed::Blind, &[Type, Cancel, Wait, Wait, Type, PhoneCancelRun, Type, New] ; "a_session_left_unheard_keeps_its_queue")]
#[test_case(Feed::Forgets, &[PhonePrompt, Wait, HearAll, Type, PhoneCancelRun, Type, Say, Type, Cancel] ; "a_resync_brings_no_cut_run_back")]
#[test_case(Feed::Forgets, &[PhonePrompt, Wait, Wait, PhoneRewind(0), Call(Moved)] ; "a_call_that_ended_and_was_cut_unheard_is_over")]
#[test_case(Feed::Forgets, &[Type, TypeInPlanMode, TypeCompact, Wait, Wait, Remove(0), Pass, Fail, Rewind(0)] ; "a_resync_ahead_of_a_prompt_settles_no_rewind")]
#[test_case(Feed::Forgets, &[PhonePrompt, RunAll, Wait, HearAll, Rewind(0), RunAll, Type, Wait, Wait, Type, PhoneRewind(0), PhoneRewind(0), HearAll, RunAll, Rewind(0)] ; "a_rewind_is_not_settled_by_the_one_before")]
#[test_case(Feed::Forgets, &[Type, Wait, Wait, Call(Held), Cancel, Run(1), Run(10), PhonePrompt] ; "a_prompt_handed_over_in_a_gap_gets_its_bubble")]
#[test_case(Feed::Forgets, &[PhoneCancelAll, Type, TypeInPlanMode, HearAll, Run(3), TypeInPlanMode, HearAll, PhonePrompt, Run(5), Remove(1)] ; "a_prompt_dropped_unheard_and_removed_is_let_go")]
#[test_case(Feed::Forgets, &[PhonePrompt, TypeCompact, Run(9), TypeInPlanMode, Type, Run(7), PhoneCancelRun, HearAll, Type, Wait, Cancel] ; "esc_spares_a_prompt_given_up_for_lost")]
#[test_case(Feed::Forgets, &[Type, Wait, RunAll, PhonePrompt, PhoneRemove(0), Cancel, HearAll, Say, Run(8), PhoneRewind(0), Run(7), Rewind(0)] ; "a_cut_behind_a_settled_rewind_shows")]
#[test_case(Feed::Kept, &[Type, Form, Type, Rest, Call(MovedTask), Rest, Rewind(0), EndWork(0), Rest] ; "a_form_outlives_a_rewind_and_holds_the_wake")]
#[test_case(Feed::Kept, &[PhonePrompt, Reload, Behind, Type, Run(3), RunAll, Finish, Run(7)] ; "a_prompt_a_run_took_before_the_host_heard_of_the_run")]
#[test_case(Feed::Kept, &[PhonePrompt, Run(7), Run(8), Finish, PhonePrompt, HearAll, Ponders, Run(4), Cancel, Run(10)] ; "esc_as_a_plugin_thinks_over_another_clients_prompt")]
#[test_case(Feed::Kept, &[Type, PhoneRemove(0), HearAll, Wait] ; "a_prompt_the_agent_has_is_not_removed")]
#[test_case(Feed::Kept, &[PhonePrompt, PhoneCancelAll, HearAll, Wait] ; "a_prompt_the_agent_has_is_cut")]
#[test_case(Feed::Kept, &[Type, Type, HearAll, Wait] ; "a_prompt_behind_one_the_agent_has")]
fn a_tab_stays_in_step(feed: Feed, steps: &[Step]) {
    replay(feed, steps);
}

/// The same for what the host stores. Each was a bug once, or a moment in which the tab and
/// its host know different things.
#[test_case(Feed::Kept, &[Type, Rest, Call(Task), Rest, Rewind(0), PhoneCompact] ; "a_rewind_keeps_the_spend_of_a_subagent")]
#[test_case(Feed::Kept, &[TypeInPlanMode, Type, Wait, Reload] ; "a_tab_says_that_its_plan_file_is_gone")]
#[test_case(Feed::Blind, &[Type, Run(3), New, Load(0)] ; "a_session_left_as_a_run_took_a_prompt_runs_it_once")]
#[test_case(Feed::Kept, &[Type, Cancel, Rest, PickThinking(0)] ; "a_pick_of_the_level_in_use_is_stored")]
#[test_case(Feed::Kept, &[Type, Rest, Call(Moved), Rest, Finish, Rest, EndWork(0), Rest] ; "a_wake_is_no_prompt_to_send_again")]
#[test_case(Feed::Kept, &[PhonePrompt, Wait, TypeInPlanMode, Type, New, Load(0), New, Load(1), Type, New] ; "a_session_loaded_twice_keeps_what_was_typed_last")]
#[test_case(Feed::Forgets, &[Type, Wait, Wait, Call(MovedTask), HearAll, Run(2), Rewind(0), Run(6), EndWork(0)] ; "the_result_of_a_call_cut_unheard_is_let_go")]
#[test_case(Feed::Forgets, &[Type, TypeCompact, Rest, Call(Moved), PhoneCancelRun, Rest, Finish, EndWork(0), Rest, Rewind(0)] ; "a_rewind_to_nothing_past_a_summary")]
#[test_case(Feed::Kept, &[Type, Reload] ; "a_reload_keeps_a_prompt_no_run_took")]
#[test_case(Feed::Kept, &[Draft, Reload] ; "a_reload_keeps_the_draft_of_a_blank_tab")]
#[test_case(Feed::Forgets, &[PhonePrompt, Wait, Wait, PhoneRewind(0), Call(Moved)] ; "a_call_that_came_and_went_within_a_frame")]
#[test_case(Feed::Kept, &[Type, Wait, Wait, PhoneRewind(0), Type, PhoneRemove(0), RunAll] ; "a_title_that_came_and_went_within_a_frame")]
#[test_case(Feed::Kept, &[Type, Rest, Call(Moved), PhoneRewind(0), Rest] ; "a_receipt_another_client_cut")]
#[test_case(Feed::Kept, &[Type, Rest, Rename, Call(MovedTask), RunAll, Crash(Some(1589)), PhoneRewind(0), Rest] ; "a_receipt_of_the_last_process_another_client_cut")]
#[test_case(Feed::Drops, &[PhonePrompt, Rest, Finish, PhonePrompt, Rest, Call(MovedTask), PhoneRewind(1)] ; "a_cut_task_that_ends_later")]
#[test_case(Feed::Kept, &[PhonePrompt, Rest, PhoneRewind(0), PhonePrompt, RunAll, Wait, Call(Task)] ; "a_task_not_drawn_as_the_transcript_lost_turns")]
#[test_case(Feed::Kept, &[Type, Rest, Rewind(0), Type, Wait, Wait, Call(Quick)] ; "a_call_that_ended_ahead_of_the_word_of_a_rewind")]
#[test_case(Feed::Kept, &[Type, Rest, Rewind(0), RunAll, Type, Wait, New, Load(0)] ; "a_session_left_before_the_word_of_its_rewind")]
#[test_case(Feed::Kept, &[PhonePrompt, Rest, Call(Task), TypeCompact] ; "a_task_done_before_a_compaction")]
#[test_case(Feed::Kept, &[Type, Wait, Wait, Call(Session), TypeCompact] ; "a_session_beside_the_chat_done_before_a_compaction")]
#[test_case(Feed::Kept, &[PhonePrompt, Rest, PhoneCompact, Call(Moved), Rest, Fail, Rest, Finish, EndWork(0)] ; "a_call_that_ends_just_before_a_compaction")]
#[test_case(Feed::Kept, &[Type, RunAll, Wait, Call(Quick), PhoneCancelRun, TypeCompact, RunAll, Wait, Finish] ; "a_call_that_came_and_was_summed_up_within_a_frame")]
#[test_case(Feed::Kept, &[Type, Rest, Call(MovedTask), Wait, Cancel] ; "a_task_that_spent_before_the_tab_drew_it")]
#[test_case(Feed::Kept, &[Type, Rest, Call(MovedTask), Run(10), HearAll, Cancel] ; "a_task_the_tab_named_after_its_tool")]
#[test_case(Feed::Kept, &[PhonePrompt, Rest, Call(Batch), Run(10), HearAll, Cancel] ; "a_nested_task_not_drawn_as_esc_cut_its_run")]
#[test_case(Feed::Kept, &[HearAll, PhonePrompt, Wait, Hear, Wait, Call(Task), Hear, Hear, Wait, Cancel, Say] ; "a_task_of_another_clients_run_that_esc_cut")]
#[test_case(Feed::Kept, &[Type, RunAll, Wait, Call(Task), Rest, Cancel, ForgetTask(0)] ; "a_task_deleted_as_it_still_stops")]
#[test_case(Feed::Kept, &[PhonePrompt, PhoneCompact, Rest, Call(Task), Rest, Cancel, Type] ; "a_task_esc_cut_whose_call_a_compaction_keeps")]
#[test_case(Feed::Kept, &[Type, Rest, Type, Rewind(0), RunAll, Wait, Call(Batch), Rest, ForgetTask(0)] ; "a_deleted_task_only_an_archive_has")]
#[test_case(Feed::Kept, &[TypeInPlanMode, Rest, Finish, PhoneRewind(0), Run(6), HearAll] ; "a_reply_that_lands_as_a_rewind_is_on_its_way")]
#[test_case(Feed::Kept, &[TypeInPlanMode, Rest, PhoneRewind(0), Type, RunAll, Wait, PhoneRewind(0)] ; "two_rewinds_on_their_way")]
#[test_case(Feed::Kept, &[Type, Rest, Call(Task), Run(3), PhoneCancelRun, Run(5), Run(9), HearAll, New, Type] ; "a_task_not_drawn_as_the_tab_left")]
#[test_case(Feed::Kept, &[Type, Type, Type, Rest, PhonePrompt, Call(Task), Crash(None), Wait, Wait, PhoneRewind(1)] ; "a_rewind_behind_a_task_a_crash_cut_off")]
#[test_case(Feed::Kept, &[Type, Rest, Call(Batch), TypeCompact, Type, Rest, Type, Type, PhoneCancelRun, Rest, Finish, Rest, EndWork(0), Call(Quick), Type, Rest, Rewind(0)] ; "a_moved_call_a_summary_and_a_rewind_took")]
#[test_case(Feed::Kept, &[Type, PhoneCancelAll, Wait, Type, RunAll, Wait, Call(Task), Wait, Cancel] ; "a_task_of_an_unheard_run_that_esc_cut")]
#[test_case(Feed::Drops, &[Type, Crash(None), TypeInPlanMode, TypeCompact, Run(3), PhoneCancelRun, HearAll, Wait, New] ; "a_mode_whose_ack_overtook_its_news")]
#[test_case(Feed::Blind, &[Type, Rest, Call(Session), Run(7), EndWork(0), Type] ; "a_session_beside_the_chat_first_seen_in_a_fold")]
#[test_case(Feed::Forgets, &[Type, Wait, Wait, Call(Task), Rest] ; "a_fold_lacks_the_last_spend_of_a_task")]
#[test_case(Feed::Kept, &[Type, RunAll, Cancel, Run(1), Reload] ; "a_turn_the_reload_cuts_is_billed")]
#[test_case(Feed::Kept, &[Type, Rest, Finish, Run(6), HearAll, Reload] ; "a_reload_ahead_of_the_bill")]
#[test_case(Feed::Kept, &[Type, Cancel, Rest, Type, Type, Run(1), Rewind(0), New] ; "a_session_left_with_two_prompts_in_a_rewind")]
#[test_case(Feed::Blind, &[Type, Run(3), Reload] ; "a_reload_as_a_run_took_a_prompt")]
#[test_case(Feed::Kept, &[TypeCompact, RunAll, Type, Run(7), Remove(0), Reload] ; "a_reload_as_a_run_took_a_prompt_the_user_removed")]
#[test_case(Feed::Drops, &[PhoneDraft, PhoneCancelAll, Type, Type, Run(5), New, Type] ; "a_session_left_before_a_client_dropped_its_prompt")]
#[test_case(Feed::Forgets, &[Type, Rest, Type, Call(Quick), PhonePrompt, PhoneCancelAll, PhoneRewind(0), Reload] ; "a_reload_before_a_client_cut_what_waited")]
#[test_case(Feed::Blind, &[New, Rest, Type, Type, PhoneCancelItem(0), Rest, Cancel, New] ; "a_prompt_a_client_dropped_unheard_and_esc_cut")]
#[test_case(Feed::Kept, &[Type, Rest, Call(Session), Rest, EndWork(0), PhoneRewind(0), Type, RunAll] ; "a_session_beside_the_chat_done_before_a_rewind")]
#[test_case(Feed::Kept, &[Type, Rest, Call(Session), Rest, Crash(None), Rewind(0), Type, RunAll] ; "a_session_beside_the_chat_of_the_last_process_and_a_rewind_to_nothing")]
#[test_case(Feed::Kept, &[Type, Rest, Call(Moved), Rest, Cancel, EndWork(0), Wait, HearAll, New] ; "an_answer_a_run_took_as_the_tab_left")]
#[test_case(Feed::Kept, &[Type, Rest, Call(Moved), Rest, EndWork(0), Rest, Cancel, HearAll, PhoneRewind(0)] ; "a_queued_wake_whose_call_a_rewind_cut")]
#[test_case(Feed::Drops, &[PhonePrompt, Wait, Wait, Call(Moved), RunAll, EndWork(0), PhoneRewind(0), Pass] ; "a_wake_claimed_as_another_client_rewinds")]
#[test_case(Feed::Kept, &[Type, Rest, Call(Moved), Rest, Finish, Rest, Type, Rest, EndWork(0), Rest, Cancel, HearAll, Rewind(1)] ; "a_queued_wake_a_rewind_took_whose_call_stays")]
#[test_case(Feed::Kept, &[Type, Rest, Call(Moved), Rest, EndWork(0), Rest, Cancel, HearAll, Cancel] ; "a_queued_wake_esc_cut")]
#[test_case(Feed::Kept, &[PhonePrompt, Rest, New, Say, Load(0), New] ; "a_session_only_looked_at_as_it_works")]
#[test_case(Feed::Kept, &[PhonePrompt, Rest, Finish, Rest, New, Rest, Load(0), Rest, New] ; "a_session_only_loaded_keeps_its_file")]
#[test_case(Feed::Kept, &[Type, Rest, New, Type, Rest, Reload, Rest, Load(0), Rest, Type, Rest, Finish] ; "two_tabs_over_a_reload")]
#[test_case(Feed::Kept, &[Type, Draft, Reload, Draft, Reload] ; "a_prompt_and_a_draft_no_file_has")]
#[test_case(Feed::Kept, &[PhonePrompt, PhoneDraft, Rest, Crash(None), New] ; "a_command_typed_over_the_stored_draft")]
#[test_case(Feed::Kept, &[Type, Wait, TypeInPlanMode, Crash(None), New] ; "a_new_plan_file_is_no_reason_to_write")]
#[test_case(Feed::Kept, &[PhonePrompt, Wait, RunAll, ShowPlan, BlockDisk, Say, Reload, Run(11), ShowPlan, New] ; "a_plan_shown_again_is_no_reason_to_write")]
#[test_case(Feed::Kept, &[PhonePrompt, Rest, Call(Task), Crash(None)] ; "a_task_a_crash_cut_off")]
#[test_case(Feed::Kept, &[PhonePrompt, Rest, Call(Task), Type, Crash(None), Crash(None)] ; "a_crash_before_a_restored_prompt_ran")]
#[test_case(Feed::Kept, &[PhonePrompt, Wait, Wait, Call(Held), Crash(None), Crash(None)] ; "a_crash_right_after_a_crash")]
#[test_case(Feed::Kept, &[Type, Rest, Call(Held), Crash(None), ForgetTask(0), New] ; "a_repaired_session_nothing_came_of")]
#[test_case(Feed::Kept, &[Type, Rest, Call(Held), Crash(None), PhoneCompact] ; "a_compaction_right_after_a_crash")]
#[test_case(Feed::Kept, &[BlockDisk, PhonePrompt, Rest, New, UnblockDisk, Reload] ; "a_session_left_as_the_disk_failed")]
#[test_case(Feed::Kept, &[ShowPlan, HearAll, RunAll, Reload] ; "a_plan_offered_as_the_tab_reloads")]
#[test_case(Feed::Kept, &[Type, Rest, ShowPlan, HearAll, RunAll, New] ; "a_plan_offered_as_the_tab_leaves")]
#[test_case(Feed::Kept, &[ShowPlan, RunAll, Type, HearAll, Reload] ; "a_plan_offered_ahead_of_the_next_word_of_the_tab")]
#[test_case(Feed::Blind, &[TypeInPlanMode, HearAll, Reload] ; "a_plan_file_a_reload_did_not_hear_of")]
#[test_case(Feed::Blind, &[ShowPlan, Hear, RunAll, Hear, PhonePrompt, PhoneCancelRun, New] ; "a_plan_offered_in_a_gap_as_the_tab_leaves")]
#[test_case(Feed::Kept, &[Type, Rest, Call(Moved), Rest, Call(Batch), Rest, ForgetTask(0), Reload, ForgetTask(2)] ; "a_batch_of_the_last_process_deleted")]
fn a_session_is_stored_as_it_was(feed: Feed, steps: &[Step]) {
    replay(feed, steps);
}

/// The transcript says of a moved call for good that it moved, so each open would list it.
#[test_case(Moved, 0, &[Reload] ; "after_a_reload")]
#[test_case(MovedTask, 0, &[Reload] ; "a_subagent_after_a_reload")]
#[test_case(Batch, 0, &[Reload] ; "a_batch_after_a_reload")]
#[test_case(Batch, 1, &[Reload] ; "the_first_of_a_batch_after_a_reload")]
#[test_case(Batch, 2, &[Reload] ; "the_second_of_a_batch_after_a_reload")]
#[test_case(Moved, 0, &[Reload, Rest, Reload] ; "after_two_reloads")]
#[test_case(Moved, 0, &[Crash(None)] ; "in_the_next_process")]
#[test_case(Moved, 0, &[New, Load(0)] ; "after_a_load")]
fn a_deleted_task_stays_away(kind: Kind, nth: u8, opens: &[Step]) {
    let ran = [Type, Rest, Call(kind), Rest, Finish, Rest];
    let ended = [EndWork(0), Rest, EndWork(0), Rest, Finish, Rest];
    let listed = |world: &World| {
        let tasks = world.tab.desk.app.task_states();
        tasks
            .map(|task| task.id.to_string())
            .collect::<BTreeSet<_>>()
    };
    for feed in [Feed::Kept, Feed::Drops, Feed::Forgets, Feed::Blind] {
        let steps = [ran, ended].concat();
        let checked = play_until(feed, SOME_TAILS[0], &steps, async |mut world| {
            let before = listed(&world);
            for step in [ForgetTask(nth), Rest] {
                world.take(step).await?;
            }
            let left = listed(&world);
            ensure(left.len() + 1 == before.len(), || {
                format!("{NOT_DELETED}: {left:?} of {before:?}")
            })?;
            for step in opens.iter().chain(&[Rest]) {
                world.take(*step).await?;
                world.note_sent();
            }
            let now = listed(&world);
            ensure(now == left, || {
                format!("{NOT_AS_LEFT}: {now:?}, not {left:?}")
            })?;
            world.settle().await?;
            world.quit_for_good().await
        });
        assert_eq!(checked, Ok(()), "{feed:?}: {}", traced());
    }
}

/// The hosts of a process do nothing any more, or a tool ignores its stop. The next process
/// has all of it, and what goes on in the last one is in no file.
#[test_case(Feed::Kept, &[Type, Rest, Type, Draft, Rename, HungReload, Rest, Finish, Rest] ; "a_reload_as_the_host_hangs")]
#[test_case(Feed::Kept, &[Type, Rest, Finish, Rest, TypeInPlanMode, PickThinking(2), Allow(0), Cd(1), HungReload] ; "settings_a_hanging_host_never_heard_of")]
#[test_case(Feed::Kept, &[Rename, Rename, HungReload] ; "two_names_a_hanging_host_never_heard_of")]
#[test_case(Feed::Kept, &[PickThinking(3), HearAll, PickThinking(1), HungReload] ; "two_levels_a_hanging_host_never_heard_of")]
#[test_case(Feed::Kept, &[Type, Type, New, TypeInPlanMode, Type, Run(1), HungReload] ; "two_modes_a_hanging_host_never_heard_of")]
#[test_case(Feed::Kept, &[Type, Rest, Call(Task), Rest, Cancel, ForgetTask(0), HungReload] ; "a_task_deleted_as_the_host_hangs")]
#[test_case(Feed::Kept, &[Type, Rest, Type, Rewind(0), HungReload, Rest] ; "a_rewind_a_hanging_host_never_heard_of")]
#[test_case(Feed::Kept, &[Type, Rest, Call(Held), Rest, Type, New, Type, Rest, HungReload, Rest, Load(0)] ; "a_session_left_as_the_host_hangs")]
#[test_case(Feed::Kept, &[ShowPlan, Type, HungReload] ; "a_first_plan_a_hanging_host_never_heard_of")]
#[test_case(Feed::Kept, &[Type, Rest, Finish, Rest, TypeInPlanMode, RunAll, HungReload] ; "a_mode_a_hanging_host_never_heard_of")]
#[test_case(Feed::Kept, &[Type, Rest, Finish, Rest, Behind, ShowPlan, HungReload] ; "a_plan_a_hanging_host_never_heard_of")]
#[test_case(Feed::Kept, &[Type, Rest, Call(Held), Rest, Deafen, New, Type, Rest, Call(MovedTask), Rest, Finish, Rest, New, RunAll, EndWork(1), Rest] ; "a_late_word_of_a_session_beside_one_that_never_stops")]
#[test_case(Feed::Kept, &[Type, Rest, Call(Held), Rest, Deafen, Type, Reload, EndWork(0), Rest, Finish, Rest] ; "a_reload_as_a_tool_ignores_the_stop")]
#[test_case(Feed::Kept, &[Type, Rest, Call(MovedTask), Rest, Finish, Rest, Deafen, Reload, EndWork(0), Rest] ; "a_reload_as_a_moved_task_ignores_the_stop")]
#[test_case(Feed::Kept, &[Type, Rest, Call(Held), Rest, Deafen, New, Type, Rest, Finish, Reload, EndWork(0), Load(0)] ; "a_reload_behind_a_session_that_never_stops")]
#[test_case(Feed::Drops, &[Type, Rest, Deafen, Call(Held), PhoneRewind(0), Rest] ; "a_rewind_waits_for_a_tool_that_ignores_the_stop")]
#[test_case(Feed::Kept, &[Type, Deafen, Rest, Call(Task), Rest, Cancel, ForgetTask(0), Rest] ; "a_deleted_task_that_ignores_the_stop")]
#[test_case(Feed::Kept, &[Type, Rest, Call(Task), Rest, Deafen, New, Load(0)] ; "a_load_waits_for_a_tool_that_ignores_the_stop")]
#[test_case(Feed::Kept, &[Censors, Type, PhonePrompt, Reload, Remove(0), RunAll, Allow(0), Run(1), HungReload] ; "a_prompt_taken_back_as_the_host_hangs")]
#[test_case(Feed::Kept, &[Type, Rest, Type, Rest, Finish, Run(2), Rewind(0), RunAll, Reload] ; "a_reload_ahead_of_the_word_that_a_rewind_took_a_prompt")]
#[test_case(Feed::Kept, &[Type, Rest, Type, Rest, Finish, Run(2), Rewind(0), RunAll, Type, Reload] ; "a_reload_behind_one_typed_since_that_rewind")]
#[test_case(Feed::Kept, &[PhonePrompt, Rest, Call(MovedTask), Run(2), HungReload, Type, Wait, ForgetTask(0), HungReload] ; "a_task_of_the_last_process_deleted_as_the_host_hangs")]
#[test_case(Feed::Kept, &[HungReload, Type, Wait, Wait, Call(Moved), Rewind(0)] ; "a_call_of_the_next_session_moves_as_the_last_one_ends")]
#[test_case(Feed::Kept, &[BlockDisk, Type, Rest, Finish, Rest, Type, Rest, Finish, Rest, Rewind(0), Rest, Reload, UnblockDisk, Rest] ; "a_rewind_as_the_disk_fails")]
#[test_case(Feed::Kept, &[BlockDisk, Type, Rest, Finish, Rest, Type, Rest, Finish, Rest, Reload, Rewind(0), Rest, Reload, UnblockDisk, Rest] ; "a_rewind_of_the_next_process_as_the_disk_fails")]
fn what_hangs_costs_nothing(feed: Feed, steps: &[Step]) {
    replay(feed, steps);
}

/// Plugins are ahead of the tab and its host, whose requests wait for both.
#[test_case(&[Type, Rest, Goads, Finish, RunAll, Pass, Rest] ; "a_prompt_as_a_turn_ends")]
#[test_case(&[Type, Rest, Goads, Behind, Finish, RunAll, Pass, HearAll, Rest] ; "a_prompt_as_the_host_hangs")]
#[test_case(&[Type, Rest, Goads, Cancel, RunAll, Pass, Rest] ; "a_prompt_as_esc_cut_a_turn")]
#[test_case(&[Type, Rest, Call(Held), Rest, Goads, Rewind(0), RunAll, Pass, Rest] ; "a_prompt_as_a_rewind_cut_a_turn")]
#[test_case(&[Type, Rest, Goads, TypeInPlanMode, Finish, RunAll, Pass, Rest] ; "a_prompt_behind_one_the_user_typed")]
#[test_case(&[Goads, TypeInPlanMode, Cancel, TypeCompact, Remove(0)] ; "a_prompt_behind_a_compaction_the_user_removed")]
#[test_case(&[Type, Rest, Call(Held), Rest, Cancel] ; "a_call_esc_cut")]
#[test_case(&[Type, Rest, Call(MovedTask), Rest, Cancel, ForgetTask(0), EndWork(0), Rest] ; "a_task_the_user_deleted")]
#[test_case(&[Type, Rest, Call(Moved), Rest, Say, New, RunAll, EndWork(0), Type, Rest] ; "a_session_left_at_work")]
#[test_case(&[Type, Rest, Say, New, Load(0), Type, Rest] ; "a_session_left_and_loaded")]
#[test_case(&[Type, Rest, Behind, Finish, RunAll, New, RunAll, Type, Rest] ; "a_session_left_as_its_host_hangs")]
#[test_case(&[Type, Rest, Say, HungReload, RunAll, Type, Rest] ; "a_reload_as_the_host_hangs")]
fn plugins_hear_the_session_on_screen(steps: &[Step]) {
    for feed in [Feed::Kept, Feed::Drops, Feed::Forgets, Feed::Blind] {
        replay(feed, steps);
    }
}

/// The tab leaves a session and is back in it at once.
#[test_case(&[Type, Rest, Call(Moved), Type, New, Load(0)] ; "at_work")]
#[test_case(&[Type, New, Load(0), Type, New, Load(0)] ; "before_its_run")]
#[test_case(&[Type, Rest, Finish, New, Type, Rest, New, Load(0), Load(0), Load(0)] ; "two_loads_in_a_row")]
#[test_case(&[PhonePrompt, New, RunAll, Load(0)] ; "at_work_the_tab_had_not_heard_of")]
fn a_session_left_and_loaded_goes_on(steps: &[Step]) {
    for feed in [Feed::Kept, Feed::Drops, Feed::Forgets, Feed::Blind] {
        replay(feed, steps);
    }
}

/// A plugin dropped the prompt as a run took it, so it is in no transcript, and no process
/// sends it again.
#[test_case(&[Censors, Type, Rest, New, Load(0)] ; "the_prompt_of_the_run")]
#[test_case(&[Type, Rest, Say, Censors, Type, Finish, New, Load(0)] ; "one_steered_in_as_the_run_ends")]
#[test_case(&[Type, Rest, Censors, Type, Call(Quick), RunAll, New, Load(0)] ; "one_steered_in_between_two_turns")]
#[test_case(&[Type, Rest, Censors, Type, Type, Call(Quick), RunAll, Crash(None)] ; "one_of_two_before_a_crash")]
#[test_case(&[Type, Rest, Censors, Type, Rewind(0), Type, Rest] ; "one_of_two_whose_run_goes_on")]
#[test_case(&[Type, Rest, Censors, Type, Call(MovedTask), Rest] ; "one_steered_in_whose_run_goes_on")]
#[test_case(&[Type, Rest, Censors, Type, Finish, Run(6), Reload] ; "one_as_the_process_ends")]
#[test_case(&[Type, Type, Rest, Finish, Wait, Censors, Call(Quick), Rewind(0)] ; "one_that_goes_out_again_behind_a_rewind")]
#[test_case(&[Censors, Type, Type, Wait, RunAll, New, Crash(None)] ; "one_of_two_in_a_session_left_before_a_crash")]
#[test_case(&[New, Type, RunAll, Censors, Type, RunAll, New, Crash(None)] ; "one_in_a_second_session_left_before_a_crash")]
#[test_case(&[Censors, PhonePrompt, Type, Wait, Wait, New, Crash(None)] ; "one_beside_another_clients_in_a_session_left_before_a_crash")]
#[test_case(&[Type, Type, Rest, Finish, Censors, Wait, New, Crash(None)] ; "a_steered_one_in_a_session_left_before_a_crash")]
#[test_case(&[Censors, Type, Type, TypeInPlanMode, Wait, Wait, New, Crash(None)] ; "one_ahead_of_one_that_waits_in_a_session_left_before_a_crash")]
fn a_prompt_a_plugin_dropped_stays_gone(steps: &[Step]) {
    for feed in [Feed::Kept, Feed::Drops, Feed::Forgets, Feed::Blind] {
        replay(feed, steps);
    }
}

/// A plugin still thinks the prompt over as the session ends, so it never ran.
#[test_case(&[Ponders, Type, RunAll, New, RunAll, Load(0)] ; "the_first_one")]
#[test_case(&[Type, Rest, Say, Ponders, Type, Finish, RunAll, New, RunAll, Load(0)] ; "one_steered_in")]
#[test_case(&[Type, Rest, Behind, Say, RunAll, Ponders, Type, Finish, RunAll, PhoneDraft, RunAll, New, RunAll, Load(0)] ; "one_sent_as_its_host_was_behind")]
#[test_case(&[Type, Rest, Say, Ponders, Type, RunAll, Behind, Say, RunAll, Finish, RunAll, PhoneDraft, RunAll, New, RunAll, Load(0)] ; "one_a_run_took_as_its_host_was_behind")]
#[test_case(&[Type, Rest, Behind, Say, RunAll, Ponders, Type, Finish, RunAll, Reload] ; "one_sent_as_the_process_ends")]
#[test_case(&[Type, Rest, Say, Ponders, Type, RunAll, Behind, Say, RunAll, Finish, RunAll, Reload] ; "one_a_run_took_as_the_process_ends")]
fn a_prompt_a_plugin_thinks_over_waits(steps: &[Step]) {
    for feed in [Feed::Kept, Feed::Drops, Feed::Forgets, Feed::Blind] {
        replay(feed, steps);
    }
}

/// The user changes something and is gone before his host took it up.
#[test_case(&[Type, Cancel, Wait, Type, Type, Behind, New] ; "a_prompt_queued_and_one_refused")]
#[test_case(&[Type, Rest, TypeInPlanMode, RunAll, Behind, New, Load(0)] ; "the_mode_behind_the_end")]
#[test_case(&[Type, Rest, Finish, Rest, Behind, Rename, ShowPlan, New, Load(0)] ; "the_plan_behind_the_end")]
#[test_case(&[Type, Rest, Behind, Type, Type, New, Load(0)] ; "prompts_behind_the_end")]
#[test_case(&[Type, Rest, TypeInPlanMode, New, Load(0)] ; "the_mode_and_the_plan")]
#[test_case(&[Type, Rest, Finish, Rest, Allow(0), Wait, Allow(0), Crash(None)] ; "a_rule_he_took_back")]
#[test_case(&[Type, Rest, Allow(0), New, Allow(1), Type, Load(0)] ; "a_rule_he_gave")]
#[test_case(&[Type, Rest, PickThinking(1), Rename, Draft, Cd(2), New, Load(0)] ; "all_he_can_name")]
#[test_case(&[Type, Rest, Draft, Reload, Draft, Reload] ; "a_draft_between_two_reloads")]
#[test_case(&[Yolo, Type, Rest, Finish, Rest, Reload, New, Yolo, Load(0)] ; "a_yolo_of_one_session")]
fn what_the_user_said_last_is_stored(steps: &[Step]) {
    for feed in [Feed::Kept, Feed::Drops, Feed::Forgets, Feed::Blind] {
        replay(feed, steps);
    }
}

/// The stored draft must be back in the input by the first pass over a session, or the
/// host stores an empty one over it.
#[test_case(&[Type, Rest, Finish, Rest, Draft, Reload] ; "a_reload")]
#[test_case(&[Draft, Reload] ; "a_reload_without_a_message")]
#[test_case(&[Type, Rest, Finish, Rest, Draft, Rest, Crash(None)] ; "the_next_process")]
#[test_case(&[Type, Rest, Finish, Rest, PhoneDraft, Rest, New, Load(0)] ; "a_load")]
fn a_tab_opens_with_the_stored_draft_in_the_input(steps: &[Step]) {
    let checked = play_until(Feed::Kept, SOME_TAILS[0], steps, async |mut world| {
        // `/new` takes the place of what the user himself had in the box.
        let draft = match steps.contains(&PhoneDraft) {
            true => PHONE_DRAFT.to_owned(),
            false => DRAFT_KEY.to_string(),
        };
        world.take(Rest).await?;
        let phone = &world.tab.desk.phone;
        let mut drafts = phone.drafts().await;
        drafts.push(phone.fold().await.draft);
        ensure(drafts.iter().all(|it| *it == draft), || {
            format!("the host was told the drafts {drafts:?}")
        })
    });
    assert_eq!(checked, Ok(()), "{}", traced());
}

/// The result waits for him and not for his next prompt.
#[test]
fn a_form_of_the_user_holds_the_wake() {
    let ran = [Type, Rest, Call(Moved), Rest, Finish, Rest];
    let steps = [&ran[..], &[Form, Rest, EndWork(0), Rest]].concat();
    let checked = play_until(Feed::Kept, SOME_TAILS[0], &steps, async |mut world| {
        let causes = world.causes().await;
        ensure(causes.len() == 1, || {
            format!("{WOKEN_UNDER_A_HOLD}: {causes:?}")
        })?;
        for step in [Form, Rest] {
            world.take(step).await?;
        }
        let causes = world.causes().await;
        ensure(causes.len() == 2 && causes[1] == RunCause::Wake, || {
            format!("{NEVER_WOKEN}: {causes:?}")
        })?;
        world.settle().await?;
        world.quit_for_good().await
    });
    assert_eq!(checked, Ok(()), "{}", traced());
}

/// The reload cuts a run that has yet to read the result, with a prompt behind it. The result
/// starts a run, and the prompt waits in the input for the user.
#[test]
fn a_reload_wakes_the_session_with_its_queue_in_the_box() {
    let steps = [
        Type,
        Rest,
        Call(Moved),
        Rest,
        EndWork(0),
        RunAll,
        Type,
        Reload,
        Rest,
        Finish,
        Rest,
    ];
    for feed in [Feed::Kept, Feed::Drops, Feed::Forgets, Feed::Blind] {
        let checked = play_until(feed, SOME_TAILS[0], &steps, async |mut world| {
            let causes = world.causes().await;
            let boxed = &world.tab.boxed;
            let is_held = matches!(causes[..], [RunCause::Wake]) && words_of(boxed).count() == 1;
            ensure(is_held, || {
                format!("{NOT_IN_THE_BOX}: {causes:?} ran, and the box has {boxed:?}")
            })?;
            let told = world.results_told().await;
            ensure(told == 1, || format!("{NOT_TOLD_ONCE}, not {told} times"))?;
            world.settle().await?;
            world.quit_for_good().await
        });
        assert_eq!(checked, Ok(()), "{}", traced());
    }
}

/// The user hits Esc at any moment at which the tab knows of the result and not of its run.
#[test]
fn esc_stops_the_run_a_result_is_about_to_start() {
    let ran = [Type, Rest, Call(Moved), Rest, Finish, Rest, EndWork(0)];
    let mut was_ahead = false;
    for turns in 0..RACES {
        let steps = [&ran[..], &[Run(turns), HearAll]].concat();
        let checked = play_until(Feed::Kept, SOME_TAILS[0], &steps, async |mut world| {
            let is_ahead = world.tab.desk.app.told().wakes;
            was_ahead |= is_ahead;
            for step in [Cancel, Rest] {
                world.take(step).await?;
            }
            let is_open = open_run(world.tab.desk.app.told()).is_some();
            ensure(!(is_ahead && is_open), || WOKEN_AFTER_ESC.into())?;
            world.settle().await?;
            world.quit_for_good().await
        });
        assert_eq!(checked, Ok(()), "after {turns} turns: {}", traced());
    }
    assert!(was_ahead, "{NEVER_AHEAD}");
}

/// The host takes the wake, tells of it, starts its run and lands the result, and the user
/// reloads anywhere in between. No prompt follows that could bring the result along.
#[test]
fn a_reload_loses_no_result_on_its_way() {
    let ran = [Type, Rest, Call(Moved), Rest, Finish, Rest, EndWork(0)];
    for turns in 0..RACES {
        for hears in [Pass, HearAll] {
            let steps = [&ran[..], &[Run(turns), hears]].concat();
            let checked = play_until(Feed::Kept, SOME_TAILS[0], &steps, async |mut world| {
                let mailbox = SessionMailbox::open(world.tab.desk.id);
                if mailbox.is_ok_and(|mailbox| mailbox.outstanding() > 0) {
                    // The reload would stop the work itself.
                    return Ok(());
                }
                for step in [Reload, Rest] {
                    world.take(step).await?;
                }
                let told = world.results_told().await;
                ensure(told == 1, || format!("{NOT_TOLD_ONCE}, not {told} times"))?;
                world.settle().await?;
                world.quit_for_good().await
            });
            assert_eq!(checked, Ok(()), "after {turns} turns: {}", traced());
        }
    }
}
