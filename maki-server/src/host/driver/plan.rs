//! The finished plan, which every client offers its user. The host reads its file once a run in
//! plan mode left nothing to run, and tells the text if it is another one than the user was
//! asked about. The first client that answers settles it for all, see [`PlanAct`].

use std::collections::VecDeque;
use std::fs::{self, File};
use std::future::pending;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use maki_lua::agent_autocmd::HostEvent;
use maki_protocol::{
    ApiError, CommandAck, CommandKey, ConfigChange, DoneReason, Mode, PlanAct, PlanOffer,
    RejectCode, RunOutcome, SessionEvent, SubscriptionId, feature,
};
use tokio::sync::Mutex;
use tokio::task::{self, JoinHandle};

use super::Driver;
use crate::asks::in_time;
use crate::host::asked::{Asker, edit};
use crate::host::paths::on_disk;
use crate::host::{rejected, session_ref, unsupported};

/// Each offer crosses the wire whole.
const MAX_PLAN_BYTES: u64 = 256 * 1024;
const NO_PLAN: &str = "No plan file";
const ANSWERED: &str = "The plan was answered already";

/// The file and what is in it.
type PlanText = (PathBuf, String);

pub(super) struct Plan {
    /// The clients are in this process, and edit the file itself.
    is_here: bool,
    /// They count in the order they were asked for.
    reads: VecDeque<Reading>,
    /// Held by the thread that reads. One that hangs never gives it back, and all sessions
    /// share a few threads, so no later read may take another.
    disk: Arc<Mutex<()>>,
    /// What a run left that went well, while the run of a result goes ahead of the offer. If
    /// that one fails, the plan is offered only if it did not touch it.
    due: Option<PlanText>,
    /// What the user was asked about last.
    offered: Option<PlanText>,
    /// Nobody answered that yet.
    is_open: bool,
}

struct Reading {
    path: PathBuf,
    text: JoinHandle<Option<String>>,
    goal: Goal,
}

/// Why the file is read.
pub(super) enum Goal {
    AfterRun { went_well: bool },
    Offer(CommandKey, SubscriptionId),
    Take(CommandKey, SubscriptionId),
}

impl Goal {
    fn is_after_run(&self) -> bool {
        matches!(self, Self::AfterRun { .. })
    }
}

impl Plan {
    pub(super) fn new(is_here: bool) -> Self {
        Self {
            is_here,
            reads: VecDeque::new(),
            disk: Arc::default(),
            due: None,
            offered: None,
            is_open: false,
        }
    }

    /// The next text that was asked for, and why.
    pub(super) async fn read(&mut self) -> (Goal, PathBuf, Option<String>) {
        let Some(next) = self.reads.front_mut() else {
            return pending().await;
        };
        let text = (&mut next.text).await.ok().flatten();
        match self.reads.pop_front() {
            Some(Reading { path, goal, .. }) => (goal, path, text),
            None => pending().await,
        }
    }
}

fn no_plan() -> ApiError {
    rejected(RejectCode::InvalidValue, NO_PLAN)
}

fn answered() -> ApiError {
    rejected(RejectCode::AlreadyResolved, ANSWERED)
}

/// After an error or a stop the user has that to deal with first, and the plan may be half
/// edited.
pub(super) fn went_well(outcome: &RunOutcome) -> bool {
    matches!(outcome, RunOutcome::Done { reason, .. } if *reason != DoneReason::Cancelled)
}

impl Driver {
    fn plan_path(&self) -> Option<&Path> {
        let plan = self.log.view.plan_file.as_ref();
        plan.map(|plan| plan.path.as_path())
    }

    fn is_planning(&self) -> bool {
        matches!(self.mode(), Mode::Plan { .. })
    }

    /// Whether the user has to answer before the session goes on.
    pub(super) fn awaits_plan_answer(&self) -> bool {
        matches!(self.log.view.plan_offer, PlanOffer::Open { .. }) && self.is_planning()
    }

    fn wants_plan_of(&self, went_well: bool) -> bool {
        self.is_planning() && self.runtime().is_some() && (went_well || self.plan.due.is_some())
    }

    /// Right ahead of the word that the root run ends, so no client takes the session for done
    /// and tells its user, only to ask him about the plan a moment later.
    pub(super) fn announce_plan(&mut self, went_well: bool) {
        let ran = self.open_root_run().map(|run| run.cause.items());
        let ran = ran.unwrap_or_default();
        let is_last = self.log.view.queue.iter().all(|it| ran.contains(&it.id));
        if is_last && self.wants_plan_of(went_well) {
            self.tell_offer(PlanOffer::Reading, None);
        }
    }

    /// The root run ended, and what comes next is on its way. The end of that one reads the
    /// plan then.
    pub(super) fn read_plan_after_run(&mut self, went_well: bool) {
        if !self.is_planning() {
            self.plan.due = None;
        }
        let goes_on = self.hand.dispatched.is_some() || !self.log.view.queue.is_empty();
        let path = self.plan_path().map(Path::to_path_buf);
        match path.filter(|_| !goes_on && self.wants_plan_of(went_well)) {
            Some(path) => {
                self.tell_offer(PlanOffer::Reading, None);
                self.read_plan(path, Goal::AfterRun { went_well });
            }
            None => self.settle_offer(None),
        }
    }

    fn read_plan(&mut self, path: PathBuf, goal: Goal) {
        let file = path.clone();
        let disk = Arc::clone(&self.plan.disk);
        let text = async move {
            let reader = disk.lock_owned().await;
            let text = on_disk(move || {
                let _reader = reader;
                text_of(&file)
            });
            text.await.ok().flatten()
        };
        let text = task::spawn(async { in_time(text).await.flatten() });
        self.plan.reads.push_back(Reading { path, text, goal });
    }

    /// A file the session has no more, as after a client took the plan, has no text.
    pub(super) fn on_plan_read(&mut self, (goal, path, text): (Goal, PathBuf, Option<String>)) {
        let is_kept = self.plan_path() == Some(path.as_path());
        let plan = text.filter(|_| is_kept).map(|text| (path, text));
        let open = self.takes_changes();
        match goal {
            Goal::AfterRun { went_well } => {
                if open.is_ok() {
                    self.plan_after_run(plan, went_well);
                }
            }
            Goal::Offer(key, by) => {
                let acked = open.and_then(|()| {
                    self.offer_plan(plan.ok_or_else(no_plan)?, Some(&by));
                    Ok(CommandAck::Accepted)
                });
                self.acks.done(key, acked);
            }
            Goal::Take(key, by) => {
                let acked = open.and_then(|()| self.hand_plan_over(plan, &by));
                self.acks.done(key, acked);
            }
        }
    }

    /// A run that goes on by now may write the file at the same time, so that text does not
    /// count.
    fn plan_after_run(&mut self, plan: Option<PlanText>, went_well: bool) {
        if !self.root_running() && self.hand.dispatched.is_none() {
            // A result may have come in with the text, and its run goes first.
            self.tell_wakes();
            let is_left = went_well || self.plan.due == plan;
            self.plan.due = plan.filter(|_| is_left);
        }
        self.offer_due_plan();
        self.settle_offer(None);
    }

    /// Offers the plan that is due once nothing goes ahead of it: no run, no prompt that waits
    /// and no rewind. One the user was asked about already is no news.
    pub(super) fn offer_due_plan(&mut self) {
        let Some((path, _)) = &self.plan.due else {
            return;
        };
        let is_ahead = self.log.view.wakes || !self.is_free();
        let is_read = self.plan.reads.iter().any(|it| it.goal.is_after_run());
        let is_kept = self.is_planning() && self.plan_path() == Some(path.as_path());
        if is_ahead || is_read || !is_kept {
            return;
        }
        if let Some(due) = self.plan.due.take()
            && self.plan.offered.as_ref() != Some(&due)
        {
            self.offer_plan(due, None);
        }
    }

    fn offer_plan(&mut self, plan: PlanText, by: Option<&SubscriptionId>) {
        let told = self.log.view.plan_file.as_ref();
        if !told.is_some_and(|plan| plan.shown) {
            self.recorder.client_set();
            let shown = SessionEvent::PlanFile {
                path: Some(plan.0.clone()),
                shown: true,
            };
            self.log.publish(None, by.cloned(), shown);
        }
        if self.plan.offered.as_ref() != Some(&plan)
            && let Some(ui) = &self.ui
        {
            let path = &plan.0.to_string_lossy();
            ui.fire(HostEvent::PlanReady { path });
        }
        self.plan.offered = Some(plan);
        self.plan.is_open = true;
        self.settle_offer(by);
    }

    /// The first client that asks for it gets the plan. The user may have edited the file since
    /// it was offered, so the text goes out ahead if it is another one by now.
    fn hand_plan_over(
        &mut self,
        plan: Option<PlanText>,
        by: &SubscriptionId,
    ) -> Result<CommandAck, ApiError> {
        if !self.plan.is_open {
            return Err(answered());
        }
        self.plan.offered = Some(plan.ok_or_else(no_plan)?);
        self.settle_offer(Some(by));
        let change = ConfigChange::Mode { mode: Mode::Build };
        self.configure(change, None, None, by)?;
        self.plan.is_open = false;
        let (path, shown) = (None, false);
        self.set(SessionEvent::PlanFile { path, shown }, by)
    }

    /// The chat goes back behind the plan, or may do so.
    pub(super) fn withdraw_plan(&mut self) {
        self.plan.due = None;
        self.plan.is_open = false;
        self.plan.reads.retain(|it| !it.goal.is_after_run());
        self.settle_offer(None);
    }

    /// `false` for what needs no look at the file, or if there is none to look at.
    pub(super) fn reads_plan_for(
        &mut self,
        act: &PlanAct,
        key: &CommandKey,
        by: &SubscriptionId,
    ) -> bool {
        let goal = match act {
            PlanAct::Offer => Goal::Offer(key.clone(), by.clone()),
            PlanAct::Take => Goal::Take(key.clone(), by.clone()),
            PlanAct::Dismiss | PlanAct::Edit => return false,
        };
        let Some(path) = self.plan_path().map(Path::to_path_buf) else {
            return false;
        };
        self.read_plan(path, goal);
        true
    }

    /// All that [`Self::reads_plan_for`] leaves.
    pub(super) fn act_on_plan(
        &mut self,
        act: &PlanAct,
        by: &SubscriptionId,
    ) -> Result<CommandAck, ApiError> {
        match act {
            PlanAct::Offer => Err(no_plan()),
            PlanAct::Take => Err(answered()),
            PlanAct::Edit => self.edit_plan(by),
            PlanAct::Dismiss => {
                self.takes_changes()?;
                self.plan.is_open = false;
                // A read under way has the last word.
                if self.log.view.plan_offer != PlanOffer::Reading {
                    self.settle_offer(Some(by));
                }
                Ok(CommandAck::Accepted)
            }
        }
    }

    /// The way a plugin has a file edited.
    fn edit_plan(&self, by: &SubscriptionId) -> Result<CommandAck, ApiError> {
        let path = self.plan_path().ok_or_else(no_plan)?.to_path_buf();
        if self.ui.is_none() {
            return Err(unsupported(feature::UI));
        }
        let asker = Asker {
            session: Some(session_ref(&self.session)?.id()),
            client: Some(Arc::from(by.0.as_str())),
        };
        let requests = self.registration.requests.clone();
        tokio::spawn(edit(asker, requests, self.plan.is_here, path));
        Ok(CommandAck::Accepted)
    }

    fn settle_offer(&mut self, by: Option<&SubscriptionId>) {
        let is_open = self.plan.is_open;
        let offered = self.plan.offered.as_ref().filter(|_| is_open);
        let offered = offered.filter(|(path, _)| self.plan_path() == Some(path.as_path()));
        let offer = match offered {
            Some((_, text)) => PlanOffer::Open { text: text.clone() },
            None => PlanOffer::Closed,
        };
        self.tell_offer(offer, by);
    }

    fn tell_offer(&mut self, offer: PlanOffer, by: Option<&SubscriptionId>) {
        if self.log.view.plan_offer != offer {
            let told = SessionEvent::PlanOffer { offer };
            self.log.publish(None, by.cloned(), told);
        }
    }
}

/// `None` for one that is gone, no text or too large.
fn text_of(path: &Path) -> Option<String> {
    // The open of a pipe would wait for its writer.
    if !fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    let mut file = File::open(path).ok()?.take(MAX_PLAN_BYTES + 1);
    let read = file.read_to_end(&mut bytes).ok()?;
    let fits = u64::try_from(read).is_ok_and(|read| read <= MAX_PLAN_BYTES);
    String::from_utf8(bytes).ok().filter(|_| fits)
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::Sender;
    use std::time::Duration;

    use futures::FutureExt;
    use futures::future::join;
    use maki_agent::SessionMailbox;
    use maki_protocol::{
        AskKinds, BackgroundMode, CancelTarget, ClientInfo, ClientKind, Command, Cursor,
        CursorSide, ExcludedTools, OpenSession, PlanFile, Policy, PromptInput, QuestionMode,
        Sequenced, SessionApi, SessionId, StartConfig, Subscriber,
    };
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::task::yield_now;
    use tokio::time::{advance, sleep};

    use super::*;
    use crate::asks::DISK_LIMIT;
    use crate::asks::tests::{hang_the_disk, with_one_disk_thread};
    use crate::host::paths::lookups_under_way;
    use crate::host::{HostSettings, LocalHost, mint};
    use crate::testing::sessions::{hosts_fall_behind, hosts_go_on};
    use crate::testing::{Turn, Watch, scripted_host};

    const CLIENT: &str = "plan-tests";
    const REPLY: &str = "done";
    const STALLED: &str = "still thinking";
    const REFUSED: &str = "no credits";
    const RESULT: &str = "the build finished";
    const PLAN: &str = "# Plan\n\n1. Fix it.\n";
    const CHANGED: &str = "# Plan\n\n1. Fix it.\n2. Test it.\n";
    const NOT_TEXT: &[u8] = &[0xff, 0xfe, b'\n'];
    const FITS: usize = MAX_PLAN_BYTES as usize;
    const PILED_UP: &str = "each read took one more thread from the lookups of all sessions";
    const TOO_EARLY: &str = "the plan was offered ahead of a run that may write it";
    const UNANNOUNCED: &str = "the session read as done ahead of the offer";
    /// The paused clock stands still while a file is read, so past this every read is over
    /// and heard.
    const A_WHILE: Duration = Duration::from_millis(1);

    type Acked = Result<CommandAck, ApiError>;

    struct Rig {
        host: Arc<LocalHost>,
        session: SessionId,
        watch: Watch,
        plan: PathBuf,
        _cwd: TempDir,
        _state: TempDir,
    }

    fn policy() -> Policy {
        Policy {
            background: BackgroundMode::Wake,
            questions: QuestionMode::Excluded,
            tools: ExcludedTools::default(),
        }
    }

    impl Rig {
        /// In plan mode, with a plan in the file.
        async fn new(turns: Vec<Turn>) -> Self {
            let (host, state) = scripted_host(turns, HostSettings::default());
            let cwd = TempDir::new().unwrap();
            let open = OpenSession::New {
                id: None,
                cwd: cwd.path().to_path_buf(),
                policy: policy(),
                config: StartConfig {
                    mode: Some(Mode::Plan { path: None }),
                    ..StartConfig::default()
                },
                mcp_servers: Vec::new(),
            };
            let session = host.open(open).await.unwrap().id;
            let watch = watch(&host, &session).await;
            let plan = watch.view.plan_file.clone().unwrap().path;
            fs::write(&plan, PLAN).unwrap();
            Self {
                host,
                session,
                watch,
                plan,
                _cwd: cwd,
                _state: state,
            }
        }

        async fn replying(times: usize) -> Self {
            Self::new((0..times).map(|_| Turn::Text(REPLY)).collect()).await
        }

        async fn send_as(&self, by: &SubscriptionId, command: Command) -> Acked {
            self.host.send(by, CommandKey(mint()), command).await
        }

        async fn send(&self, command: Command) {
            self.send_as(&self.watch.id, command).await.unwrap();
        }

        async fn act(&self, act: PlanAct) -> Acked {
            self.send_as(&self.watch.id, Command::Plan { act }).await
        }

        async fn prompt(&self) {
            self.send(prompt()).await;
        }

        async fn run(&mut self) {
            self.prompt().await;
            self.watch.run_ended().await;
        }

        /// The thread that is to read the plan of a run hangs from before the driver hears of
        /// its end. The prompt and the run need the disk themselves, so they come first.
        async fn run_and_hang(&mut self) -> Sender<()> {
            sleep(A_WHILE).await;
            hosts_fall_behind();
            self.prompt().await;
            sleep(A_WHILE).await;
            let hung = hang_the_disk().await;
            hosts_go_on();
            self.watch.run_ended().await;
            hung
        }

        /// A background result comes in.
        fn notify(&self) {
            let id = session_ref(&self.session).unwrap().id();
            SessionMailbox::notify(id, RESULT.into(), None, true).unwrap();
        }

        /// What was told of the offer since the last look, once nothing more comes.
        async fn told(&mut self) -> Vec<PlanOffer> {
            let from = self.watch.seen.len();
            sleep(A_WHILE).await;
            self.watch.ready();
            let events = self.watch.seen[from..].iter();
            events.filter_map(offer_in).collect()
        }

        fn has(&self, mode: &Mode, shown: Option<bool>) {
            let view = &self.watch.view;
            assert_eq!(&view.config.as_ref().unwrap().mode, mode);
            let plan = shown.map(|shown| PlanFile {
                path: self.plan.clone(),
                shown,
            });
            assert_eq!(view.plan_file, plan);
        }

        fn planning(&self) -> Mode {
            Mode::Plan {
                path: Some(self.plan.clone()),
            }
        }
    }

    async fn watch(host: &LocalHost, session: &SessionId) -> Watch {
        let subscriber = Subscriber {
            asks: AskKinds::default(),
            client: ClientInfo {
                name: CLIENT.into(),
                version: CLIENT.into(),
                kind: ClientKind::Tui,
            },
        };
        Watch::attach(host, session, subscriber).await
    }

    fn prompt() -> Command {
        Command::Prompt {
            input: PromptInput {
                text: REPLY.into(),
                images: Vec::new(),
            },
        }
    }

    fn offer_in(told: &Sequenced) -> Option<PlanOffer> {
        match &told.event {
            SessionEvent::PlanOffer { offer } => Some(offer.clone()),
            _ => None,
        }
    }

    fn open(text: &str) -> PlanOffer {
        PlanOffer::Open { text: text.into() }
    }

    fn streams(told: &Sequenced) -> Option<()> {
        matches!(told.event, SessionEvent::MessageChunk { .. }).then_some(())
    }

    /// A client that comes later is asked as well.
    #[tokio::test(start_paused = true)]
    async fn a_run_offers_the_plan_once_and_again_when_it_changed() {
        let mut rig = Rig::replying(3).await;
        rig.run().await;
        assert_eq!(
            rig.watch.view.plan_offer,
            PlanOffer::Reading,
            "{UNANNOUNCED}"
        );
        assert_eq!(rig.told().await, [open(PLAN)]);
        rig.has(&rig.planning(), Some(true));
        assert_eq!(rig.act(PlanAct::Dismiss).await, Ok(CommandAck::Accepted));
        assert_eq!(rig.told().await, [PlanOffer::Closed]);

        rig.run().await;
        assert_eq!(rig.told().await, [PlanOffer::Closed]);

        fs::write(&rig.plan, CHANGED).unwrap();
        rig.run().await;
        assert_eq!(rig.told().await, [open(CHANGED)]);
        let late = watch(&rig.host, &rig.session).await;
        assert_eq!(late.view.plan_offer, open(CHANGED));
    }

    #[tokio::test(start_paused = true)]
    async fn an_offer_nobody_answered_outlives_a_run_that_leaves_the_plan() {
        let mut rig = Rig::replying(2).await;
        rig.run().await;
        rig.told().await;
        rig.run().await;
        assert_eq!(rig.told().await, [open(PLAN)]);
    }

    /// The user has the error to deal with first, and the plan may be half edited. He can
    /// still ask for it.
    #[test_case(Turn::Refuse(REFUSED) ; "that_failed")]
    #[test_case(Turn::Stall(STALLED) ; "that_was_stopped")]
    #[tokio::test(start_paused = true)]
    async fn a_run_offers_no_plan(turn: Turn) {
        let is_stopped = matches!(turn, Turn::Stall(_));
        let mut rig = Rig::new(vec![turn]).await;
        rig.prompt().await;
        if is_stopped {
            rig.watch.find(streams).await;
            let target = CancelTarget::All;
            rig.send(Command::Cancel { target }).await;
        }
        rig.watch.run_ended().await;
        assert_eq!(rig.told().await, []);
        rig.has(&rig.planning(), Some(false));

        assert_eq!(rig.act(PlanAct::Offer).await, Ok(CommandAck::Accepted));
        assert_eq!(rig.told().await, [open(PLAN)]);
        rig.has(&rig.planning(), Some(true));
    }

    #[tokio::test(start_paused = true)]
    async fn a_run_in_build_mode_offers_nothing() {
        let mut rig = Rig::replying(1).await;
        let change = ConfigChange::Mode { mode: Mode::Build };
        rig.send(Command::Config { change }).await;
        rig.run().await;
        assert_eq!(rig.told().await, []);
        rig.has(&Mode::Build, Some(false));
    }

    /// Of two clients, so they share no run.
    #[tokio::test(start_paused = true)]
    async fn the_plan_waits_until_nothing_is_queued() {
        let mut rig = Rig::replying(2).await;
        let other = watch(&rig.host, &rig.session).await;
        let sent = join(
            rig.send_as(&rig.watch.id, prompt()),
            rig.send_as(&other.id, prompt()),
        );
        let (first, second) = sent.await;
        assert!(first.is_ok() && second.is_ok());
        for _ in 0..2 {
            rig.watch.run_ended().await;
        }
        rig.told().await;
        let seen = &rig.watch.seen;
        let is_end = |told: &Sequenced| matches!(told.event, SessionEvent::RunEnded { .. });
        let is_offer = |told: &Sequenced| offer_in(told) == Some(open(PLAN));
        let last_end = seen.iter().rposition(is_end);
        assert!(seen.iter().position(is_offer) > last_end, "{TOO_EARLY}");
        let offers = seen.iter().filter_map(offer_in);
        assert_eq!(offers.filter(|offer| *offer == open(PLAN)).count(), 1);
    }

    #[test_case(None ; "gone")]
    #[test_case(Some(NOT_TEXT.to_vec()) ; "not_utf_8")]
    #[test_case(Some(vec![b'a'; FITS + 1]) ; "too_large")]
    #[tokio::test(start_paused = true)]
    async fn a_file_with_no_text_to_show_is_not_offered(now: Option<Vec<u8>>) {
        let mut rig = Rig::replying(1).await;
        match now {
            Some(bytes) => fs::write(&rig.plan, bytes).unwrap(),
            None => fs::remove_file(&rig.plan).unwrap(),
        }
        rig.run().await;
        assert_eq!(rig.told().await, [PlanOffer::Closed]);
        assert_eq!(rig.act(PlanAct::Offer).await, Err(no_plan()));
        rig.has(&rig.planning(), Some(false));
    }

    #[tokio::test(start_paused = true)]
    async fn the_largest_plan_is_told_whole() {
        let mut rig = Rig::replying(1).await;
        let largest = "a".repeat(FITS);
        fs::write(&rig.plan, &largest).unwrap();
        rig.run().await;
        assert_eq!(rig.told().await, [open(&largest)]);
    }

    /// Or both would have it carried out. The first one shows what the user left in the file.
    #[test_case(None, &[] ; "as_it_was_offered")]
    #[test_case(Some(CHANGED), &[CHANGED] ; "edited_since")]
    #[tokio::test(start_paused = true)]
    async fn the_first_client_gets_the_plan(edited: Option<&str>, told: &[&str]) {
        let mut rig = Rig::replying(1).await;
        rig.run().await;
        rig.told().await;
        if let Some(edited) = edited {
            fs::write(&rig.plan, edited).unwrap();
        }
        let other = watch(&rig.host, &rig.session).await;
        let take = |by| {
            let act = PlanAct::Take;
            rig.send_as(by, Command::Plan { act })
        };
        let (first, second) = join(take(&rig.watch.id), take(&other.id)).await;
        assert_eq!((first, second), (Ok(CommandAck::Accepted), Err(answered())));
        let told: Vec<_> = told.iter().map(|text| open(text)).collect();
        assert_eq!(rig.told().await, told);
        assert_eq!(rig.watch.view.plan_offer, PlanOffer::Closed);
        rig.has(&Mode::Build, None);
        assert_eq!(rig.act(PlanAct::Take).await, Err(answered()));
    }

    #[tokio::test(start_paused = true)]
    async fn a_plan_that_vanished_is_not_handed_over() {
        let mut rig = Rig::replying(1).await;
        rig.run().await;
        rig.told().await;
        fs::remove_file(&rig.plan).unwrap();
        assert_eq!(rig.act(PlanAct::Take).await, Err(no_plan()));
        assert_eq!(rig.told().await, []);
        assert_eq!(rig.watch.view.plan_offer, open(PLAN));
        rig.has(&rig.planning(), Some(true));
    }

    /// The file stays as it is on the disk, whatever the user goes back to.
    #[tokio::test(start_paused = true)]
    async fn a_rewind_takes_the_offer_back_and_leaves_the_file() {
        let mut rig = Rig::replying(2).await;
        rig.run().await;
        rig.told().await;
        let to = Cursor {
            message: rig.watch.view.root.transcript[0].id.clone(),
            side: CursorSide::Before,
        };
        rig.send(Command::Rewind { to }).await;
        assert_eq!(rig.told().await, [PlanOffer::Closed]);
        assert!(rig.watch.view.root.transcript.is_empty());

        rig.run().await;
        assert_eq!(rig.told().await, [PlanOffer::Closed]);
        rig.has(&rig.planning(), Some(true));
    }

    #[tokio::test(start_paused = true)]
    async fn a_stored_session_offers_its_plan_once_it_is_asked_for() {
        let mut rig = Rig::replying(1).await;
        rig.run().await;
        rig.told().await;
        rig.host.close(rig.session.clone()).await.unwrap();
        let resume = OpenSession::Resume {
            id: rig.session.clone(),
            cwd: None,
            policy: policy(),
            config: StartConfig::default(),
            mcp_servers: Vec::new(),
        };
        rig.host.open(resume).await.unwrap();
        rig.watch = watch(&rig.host, &rig.session).await;
        assert_eq!(rig.watch.view.plan_offer, PlanOffer::Closed);
        rig.has(&rig.planning(), Some(true));

        assert_eq!(rig.act(PlanAct::Offer).await, Ok(CommandAck::Accepted));
        assert_eq!(rig.told().await, [open(PLAN)]);
    }

    /// The result comes in while the file is read. Its run goes first, as it may write the
    /// plan once more, and nobody knows whether one that failed was done with that.
    #[test_case(PLAN, PlanOffer::Open { text: PLAN.into() } ; "left_the_plan")]
    #[test_case(CHANGED, PlanOffer::Closed ; "touched_the_plan")]
    fn a_plan_is_due_until_the_run_of_a_result_failed(left: &str, offer: PlanOffer) {
        with_one_disk_thread(async {
            let turns = vec![Turn::Text(REPLY), Turn::Refuse(REFUSED)];
            let mut rig = Rig::new(turns).await;
            rig.send(Command::HoldWakes { on: true }).await;
            let hung = rig.run_and_hang().await;
            rig.notify();
            yield_now().await;
            drop(hung);
            assert_eq!(rig.told().await, [PlanOffer::Closed], "{TOO_EARLY}");
            assert!(rig.watch.view.wakes);

            fs::write(&rig.plan, left).unwrap();
            rig.send(Command::HoldWakes { on: false }).await;
            rig.watch.run_ended().await;
            rig.told().await;
            assert_eq!(rig.watch.view.plan_offer, offer);
        });
    }

    /// The driver finds both at once, and takes the text first.
    #[test]
    fn a_result_that_comes_along_with_the_text_goes_first() {
        with_one_disk_thread(async {
            let mut rig = Rig::replying(1).await;
            let hung = rig.run_and_hang().await;
            // The driver is through with the run by the first answer, and takes one step more.
            rig.send(Command::HoldWakes { on: true }).await;
            hosts_fall_behind();
            rig.send(Command::HoldWakes { on: true }).await;
            drop(hung);
            sleep(A_WHILE).await;
            rig.notify();
            hosts_go_on();
            assert_eq!(rig.told().await, [PlanOffer::Closed], "{TOO_EARLY}");
            assert!(rig.watch.view.wakes);
        });
    }

    /// Its run may write the plan once more, so what was read ahead of it does not count.
    #[test]
    fn a_prompt_that_comes_while_the_plan_is_read_goes_first() {
        with_one_disk_thread(async {
            let turns = vec![Turn::Text(REPLY), Turn::Stall(STALLED)];
            let mut rig = Rig::new(turns).await;
            let hung = rig.run_and_hang().await;
            rig.prompt().await;
            drop(hung);
            assert_eq!(rig.told().await, [PlanOffer::Closed], "{TOO_EARLY}");
        });
    }

    /// The driver takes commands meanwhile. All reads share one of the few threads that every
    /// path a client names is looked up on, in all sessions.
    #[test]
    fn a_disk_that_never_answers_holds_up_nothing() {
        with_one_disk_thread(async {
            let rig = Rig::new(Vec::new()).await;
            let _hung = hang_the_disk().await;
            let mut asked = Box::pin(join(rig.act(PlanAct::Offer), rig.act(PlanAct::Offer)));
            assert!(asked.as_mut().now_or_never().is_none());
            let title = REPLY.into();
            rig.send(Command::SetTitle { title }).await;
            yield_now().await;
            assert_eq!(lookups_under_way(), 1, "{PILED_UP}");
            advance(DISK_LIMIT).await;
            assert_eq!(asked.await, (Err(no_plan()), Err(no_plan())));
        });
    }
}
