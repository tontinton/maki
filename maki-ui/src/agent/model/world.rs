//! The sessions a process has open, each with its tab and another client, and what each step
//! does to them.

use std::collections::{HashSet, VecDeque};
use std::env;
use std::fs;
use std::iter;
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::time::Duration;

use maki_agent::channel::try_recv;
use maki_agent::{AgentEvent, AgentSeed, Envelope, RunTracker, SessionMailbox, SteerKind};
use maki_config::{Effect, PermissionRule, ToolKey};
use maki_lua::BuiltinAction;
use maki_lua::agent_autocmd::host_event_for;
use maki_protocol::{
    CancelTarget, Command, CommittedMessage, ConfigChange, PermissionRule as ToldRule, QueueItemId,
    RuleEffect, RuleLayer, RunCause, ToolCallId,
};
use maki_server::persist::{GAP, rules_to_stored};
use maki_server::testing::sessions::{
    Censor, Checked, ensure, hosts_fall_behind, hosts_go_on, next_name, pick, restart, trace,
    work_as_plugins_do, work_ignores_stops,
};
use maki_storage::paths::canonicalize_clean;
use maki_storage::sessions::StoredMode;
use serde_json::Value;
use tokio::task::{JoinHandle, yield_now};
use tokio::time::{sleep, timeout};

use super::Step::{
    self, Allow, Behind, BlockDisk, Cd, Crash, Deafen, ForgetTask, Goads, Hear, HearAll,
    HungReload, Load, New, Pass, PickThinking, Ponders, Reload, Rename, Rest, ShowPlan, Tap,
    TypeInPlanMode, UnblockDisk, Wait, Yolo,
};
use super::desk::{A_TICK, A_WHILE, Desk, MAX_ROUNDS, NEVER_WOKEN, chat_words, open_run, words_of};
use super::disk::Disk;
use super::overheard::Overheard;
use super::process::{End, Process, new_session, open_tab};
use super::script::Script;
use super::stored::{TITLE, Wanted};
use super::{Feed, TRACE_VAR};
use crate::agent::{DRAFT_GAP, Left};
use crate::app::Mode;
use crate::components::permissions_picker::PermissionsPickerAction;

pub(super) const CWD: &str = "/tmp";
const CD_COMMAND: &str = "/cd";
const RULE: &str = "rule";
const PLAN: &str = "plan-";
const LEVELS: [&str; 3] = ["off", "low", "high"];
const NOT_STARTED: &str = "nothing is at work, and the prompt of a plugin starts no run";
#[cfg(unix)]
const LINK: &str = "link";
const NO_FOLDER: &str = "the test makes the folder it moves to";
const NOT_OPENED: &str = "a host opens its first session";

/// An autocmd by its name and data.
pub(super) type Fired = (String, Value);

/// A plugin that sends a prompt as a turn ends.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Goad {
    Off,
    /// It waits for the end of a turn.
    Armed,
    /// It heard one, and its prompt is on its way.
    Sent,
}

/// A session, its tab, and what the world knows of it by itself. The tab can be behind the
/// one on screen. Once the user left it the session ends, and its file is there to look at.
pub(super) struct Tab {
    pub(super) desk: Desk,
    /// Which of the sessions it is that the process opened. None has the number 0.
    pub(super) nth: usize,
    pub(super) leaving: Option<JoinHandle<Left>>,
    /// Whether plugins heard a turn start and not yet end.
    pub(super) in_turn: bool,
    /// How many turns of the session they heard end.
    pub(super) turns: usize,
    /// What they heard and what the agent said to them, short of what both have.
    pub(super) heard: VecDeque<Fired>,
    pub(super) spoken: VecDeque<Fired>,
    runs: RunTracker,
    pub(super) goad: Goad,
    /// What was in the transcript as the tab was told it.
    pub(super) committed: HashSet<String>,
    /// What it had as it opened, the box included.
    opening: HashSet<String>,
    /// The prompts that waited in its file by then, and the box they stand in since.
    pub(super) held: Vec<String>,
    pub(super) boxed: String,
    /// What the user wanted since the last rest, the last one last.
    pub(super) wanted: Vec<Wanted>,
    /// What stood in the box since then.
    pub(super) drafts: Vec<String>,
    /// Its file as the host opened it.
    pub(super) opened: Option<Vec<u8>>,
    /// Somebody did something to it since, or what it waited for goes on by itself.
    pub(super) is_touched: bool,
    /// How much it had said at the last rest, see [`Overheard::moments`].
    pub(super) rested: (usize, usize),
    /// The user was in plan mode since the tab opened. Its host hears of the file, and
    /// offers the plan, ahead of the tab.
    pub(super) has_planned: bool,
    /// He entered it again before the tab had heard of a file, which asks the host for a fresh
    /// one. So the one the tab hears of then is not the last.
    pub(super) plans_anew: bool,
    /// The other client heard the session to its end.
    pub(super) is_heard: bool,
    /// Its file as the process that had it ended, with `None` for none.
    pub(super) sealed: Option<Option<Vec<u8>>>,
}

impl Tab {
    pub(super) fn new(mut desk: Desk, nth: usize, wanted: Wanted, opened: Option<Vec<u8>>) -> Self {
        let boxed = desk.app.draft().text;
        let opening = chat_words(&mut desk.app).into_iter();
        Self {
            opening: opening.chain(words_of(&boxed)).collect(),
            nth,
            leaving: None,
            in_turn: false,
            turns: 0,
            heard: VecDeque::new(),
            spoken: VecDeque::new(),
            runs: RunTracker::default(),
            goad: Goad::Off,
            committed: HashSet::new(),
            held: Vec::new(),
            drafts: vec![boxed.clone()],
            boxed,
            wanted: vec![wanted],
            opened,
            is_touched: false,
            rested: (1, 1),
            has_planned: false,
            plans_anew: false,
            is_heard: false,
            sealed: None,
            desk,
        }
    }

    /// What stood in the box of the tab before stands there again, without a file to say so.
    pub(super) fn with_box(mut self, text: String) -> Self {
        self.opening.extend(words_of(&text));
        self.drafts = vec![text];
        self
    }

    pub(super) fn wanted(&self) -> &Wanted {
        &self.wanted[self.wanted.len() - 1]
    }

    /// The user changes his mind about one thing.
    pub(super) fn want(&mut self, change: impl FnOnce(&mut Wanted)) {
        let mut wanted = self.wanted().clone();
        change(&mut wanted);
        self.wanted.push(wanted);
    }

    /// Whether the user can go back to it without opening it.
    pub(super) fn is_open(&self) -> bool {
        self.desk.tab.is_some()
    }

    /// Whether `word` of the chat belongs to the session.
    pub(super) fn is_own(&self, word: &str, script: &Script) -> bool {
        self.opening.contains(word)
            || self.desk.prompts.iter().any(|prompt| prompt.text == word)
            || script.is_of(self.desk.id, word)
    }

    /// Whether that started a run.
    pub(super) fn type_prompt(&mut self) -> bool {
        self.is_touched = true;
        self.desk.type_prompt()
    }

    /// What plugins must hear for `envelope`, and what it says of a compaction.
    fn note_spoken(&mut self, envelope: &Envelope) {
        match &envelope.event {
            AgentEvent::CompactionDone { summary, .. } => {
                self.desk.compacted = true;
                self.desk.summaries.extend(words_of(summary));
            }
            AgentEvent::AutoCompacting { .. } => self.desk.compacted = true,
            _ => {}
        }
        let origin = self.runs.observe(envelope);
        let task = envelope.subagent.as_ref();
        let task = task.map(|info| info.parent_tool_use_id.as_str());
        if let Some(event) = host_event_for(&envelope.event, task, origin) {
            let data = event.payload(Some(&self.desk.id));
            self.spoken.push_back((event.name().to_owned(), data));
        }
    }

    /// What the event loop does after it drained its channels. It takes what a plugin asked
    /// for then, and the tab may be behind the end of the turn that the plugin heard.
    pub(super) fn pass(&mut self) {
        if !self.is_open() {
            return;
        }
        self.desk.act_on_what_is_due();
        if self.goad == Goad::Sent {
            self.goad = Goad::Off;
            let is_at_work = open_run(self.desk.app.told()).is_some() || !self.desk.is_at_rest();
            // After a gap the tab may have yet to hear that nothing runs any more.
            if !self.type_prompt() && !is_at_work && !self.desk.resynced {
                self.desk.fail(NOT_STARTED.into());
            }
        }
        self.desk.pass();
        self.note_draft();
    }

    /// Each prompt tells the host what is in the box.
    fn note_draft(&mut self) {
        let draft = self.desk.app.draft().text;
        if self.drafts.last() != Some(&draft) {
            self.drafts.push(draft);
        }
    }

    /// The user changes the mode, which a host that hangs may be the last thing to hear of.
    fn set_mode(&mut self, mode: Mode) {
        let is_blind = self.desk.app.plan_path().is_none();
        self.plans_anew |= mode == Mode::Plan && self.has_planned && is_blind;
        self.has_planned |= mode == Mode::Plan;
        self.desk.app.set_mode(mode);
        let stored = match mode {
            Mode::Build => StoredMode::Build,
            Mode::Plan => StoredMode::Plan,
        };
        self.want(|wanted| wanted.mode = stored);
    }

    /// The user has a plan in the file offered, and goes back to build mode. The host names
    /// the file, and no agent writes one before. One that hangs names none.
    async fn show_plan(&mut self) {
        self.set_mode(Mode::Plan);
        let named = timeout(A_TICK * 2, async {
            sleep(A_TICK).await;
            self.desk.phone.look().await.plan_file.clone()
        });
        if let Ok(Some(plan)) = named.await {
            let _ = fs::write(plan.path, format!("{PLAN}{}", next_name()));
        }
        self.desk.app.run_builtin(BuiltinAction::PlanToggle);
        self.set_mode(Mode::Build);
    }

    /// The user allows a tool for the session, as the answer to an ask does, or takes that
    /// back in the picker and sees it go.
    async fn toggle_rule(&mut self, nth: u8) {
        // Its agent has yet to come up.
        let Some(seed) = AgentSeed::live(self.desk.id) else {
            return;
        };
        let rights = &seed.permissions;
        let rule = PermissionRule {
            tool: ToolKey::native(&format!("{RULE}{nth}")),
            scope: None,
            effect: Effect::Allow,
        };
        if rights.session_rules_snapshot().contains(&rule) {
            let told = ToldRule {
                layer: RuleLayer::Session,
                tool: rule.tool.to_string(),
                scope: None,
                effect: RuleEffect::Allow,
            };
            let app = &mut self.desk.app;
            app.handle_permissions_action(PermissionsPickerAction::Delete(told));
            for _ in 0..MAX_ROUNDS {
                if !rights.session_rules_snapshot().contains(&rule) {
                    break;
                }
                yield_now().await;
            }
        } else {
            rights.add_session_rule(rule);
            // The answer reaches the host as a command.
            self.desk.phone.send(Command::Cancel {
                target: CancelTarget::Item {
                    item: QueueItemId(RULE.into()),
                },
            });
        }
        let rules = rules_to_stored(&rights.session_rules_snapshot());
        self.want(|wanted| wanted.rules = rules);
    }
}

pub(super) struct World {
    pub(super) feed: Feed,
    pub(super) tail: u32,
    pub(super) disk: Disk,
    /// Those of the processes that crashed, whose writers may still run.
    pub(super) graves: Vec<Disk>,
    pub(super) process: Process,
    pub(super) overheard: Overheard,
    /// The one on screen.
    pub(super) tab: Tab,
    /// Those behind it, and those the user left, oldest first.
    pub(super) others: Vec<Tab>,
    /// The work of its calls ignores every stop.
    pub(super) is_deaf: bool,
    /// An agent of a process before had a host that hung, and went on.
    pub(super) was_hung: bool,
}

impl World {
    pub(super) async fn new(feed: Feed, tail: u32) -> Self {
        restart(TRACE_VAR);
        work_as_plugins_do();
        env::set_current_dir(CWD).expect(NO_FOLDER);
        let disk = Disk::new();
        let (script, censor) = (Script::default(), Censor::default());
        let mut process = Process::new(&disk, (feed, tail), script, censor);
        let mut overheard = Overheard::default();
        let tab = open_tab(
            (&mut process, &disk, &mut overheard),
            new_session(None, CWD.into()),
            Wanted::new(CWD),
        );
        let tab = tab.await.expect(NOT_OPENED);
        Self {
            feed,
            tail,
            disk,
            graves: Vec::new(),
            process,
            overheard,
            tab,
            others: Vec::new(),
            is_deaf: false,
            was_hung: false,
        }
    }

    pub(super) fn tabs(&self) -> impl Iterator<Item = &Tab> {
        iter::once(&self.tab).chain(&self.others)
    }

    pub(super) fn tabs_mut(&mut self) -> impl Iterator<Item = &mut Tab> {
        iter::once(&mut self.tab).chain(&mut self.others)
    }

    pub(super) async fn take(&mut self, step: Step) -> Checked {
        let tab = &mut self.tab;
        tab.is_touched |= step.is_of_a_client();
        tab.desk.is_held &= tab.desk.app.awaiting_input();
        if step.is_typed() {
            tab.desk.app.close_all_overlays();
        }
        if step.needs_a_host() {
            hosts_go_on();
        }
        if step.needs_an_answer() {
            self.process.censor.decide();
        }
        match step {
            TypeInPlanMode => {
                tab.set_mode(Mode::Plan);
                tab.type_prompt();
                tab.set_mode(Mode::Build);
            }
            // In boxes, as the stack of a test holds the largest of them in each step.
            New => Box::pin(self.start_new()).await?,
            Load(nth) => Box::pin(self.load(nth)).await?,
            Reload => Box::pin(self.reload(End::InTime)).await?,
            HungReload => Box::pin(self.reload(End::Hung)).await?,
            Crash(cut) => Box::pin(self.crash(cut)).await?,
            BlockDisk => self.disk.block(tab.desk.id),
            UnblockDisk => self.disk.unblock(),
            Rename => {
                let title = format!("{TITLE}{}", next_name());
                tab.want(|wanted| wanted.title = Some(title.clone()));
                tab.desk.queue.stop(Command::SetTitle { title });
            }
            Allow(nth) => tab.toggle_rule(nth).await,
            Yolo => {
                let on = !tab.wanted().yolo;
                tab.want(|wanted| wanted.yolo = on);
                tab.desk.app.change(ConfigChange::Yolo { on });
            }
            Behind => hosts_fall_behind(),
            Ponders if tab.desk.phone.is_cutting() => {}
            Ponders => self.process.censor.slow_down(),
            Goads if tab.goad == Goad::Off => tab.goad = Goad::Armed,
            Goads => {}
            Deafen => {
                self.is_deaf = true;
                work_ignores_stops(true);
            }
            Cd(nth) => {
                let named = self.disk.state.path().join(format!("folder-{nth}"));
                fs::create_dir_all(&named).expect(NO_FOLDER);
                // All keep the folder itself, whatever link it is named by.
                let folder = canonicalize_clean(&named);
                #[cfg(unix)]
                let named = {
                    let link = named.with_extension(LINK);
                    let _ = symlink(&folder, &link);
                    link
                };
                let command = format!("{CD_COMMAND} {}", named.display());
                tab.desk.type_command(&command);
                tab.want(|wanted| wanted.cwd = folder.to_string_lossy().into_owned());
            }
            ShowPlan => tab.show_plan().await,
            ForgetTask(nth) => {
                let app = &tab.desk.app;
                let told = app.told();
                let calls = app
                    .task_states()
                    .map(|task| ToolCallId(task.id.to_string()));
                // The host refuses one that still runs.
                let calls: Vec<_> = calls.filter(|call| !told.runs_task(call, None)).collect();
                if let Some(at) = pick(nth, calls.len()) {
                    let call = calls[at].clone();
                    self.overheard.deleted(tab.desk.id, &call.0);
                    let forget = Command::TaskForget { call, part: None };
                    tab.desk.phone.send(forget);
                }
            }
            PickThinking(nth) => {
                let level = LEVELS[usize::from(nth) % LEVELS.len()];
                let picked = tab.desk.app.pick_thinking(level)?;
                tab.want(|wanted| wanted.level = Some(picked.into()));
            }
            Wait => {
                sleep(A_WHILE).await;
                // A client binds its dropped stream again within the grace.
                for tab in self.tabs_mut().filter(|tab| tab.is_open()) {
                    tab.desk.phone.look().await;
                }
            }
            Hear => {
                tab.desk.hear();
            }
            Tap => {
                self.tap();
            }
            HearAll => {
                while self.tap() || self.hear() {}
                self.pass();
            }
            Pass => self.pass(),
            Rest => Box::pin(self.rest()).await?,
            _ => {
                let before = tab.desk.rewinds;
                tab.desk.take(step).await?;
                for _ in before..tab.desk.rewinds {
                    self.overheard.rewind_asked(tab.desk.id);
                }
            }
        }
        self.tab.note_draft();
        Ok(())
    }

    /// Runs on until nothing is left to do but what a step moves, and until the disk has it.
    async fn rest(&mut self) -> Checked {
        let mut rested = 0;
        while rested < 2 {
            rested = match self.catch_up(DRAFT_GAP).await? {
                true => 0,
                false => rested + 1,
            };
        }
        self.catch_up(GAP + GAP).await?;
        self.disk.flush().await;
        for tab in self.tabs().filter(|tab| tab.is_open()) {
            // A cut that waits for work which ignores its stop holds the wake too.
            let app = &tab.desk.app;
            let is_put_off = app.awaiting_input() || self.is_deaf || open_run(app.told()).is_some();
            let mailbox = SessionMailbox::open(tab.desk.id);
            let is_due = mailbox.is_ok_and(|mailbox| mailbox.is_due());
            ensure(!is_due || is_put_off, || NEVER_WOKEN.into())?;
            self.check_stored(tab)?;
        }
        self.overheard.has_rested();
        let overheard = &self.overheard;
        let others = self.others.iter_mut();
        for tab in iter::once(&mut self.tab).chain(others) {
            if tab.is_open() {
                tab.desk.is_held = tab.desk.app.awaiting_input();
                tab.rested = overheard.moments(tab.desk.id);
                tab.drafts = vec![tab.desk.app.draft().text];
                tab.wanted = vec![tab.wanted().clone()];
                for prompt in &mut tab.desk.prompts {
                    prompt.has_rested = true;
                }
            }
        }
        Ok(())
    }

    /// Why each run of the session on screen started.
    pub(super) async fn causes(&self) -> Vec<RunCause> {
        let runs = self.tab.desk.phone.fold().await.root.runs.into_iter();
        runs.map(|run| run.cause).collect()
    }

    /// How many results of background work its transcript has.
    pub(super) async fn results_told(&self) -> usize {
        let transcript = self.tab.desk.phone.fold().await.root.transcript;
        let settles = |told: &&CommittedMessage| told.message.settles().is_some();
        transcript.iter().filter(settles).count()
    }

    /// Lets all behind the tabs run for `time`, and the tabs hear what comes of it.
    /// `false` if that was nothing.
    pub(super) async fn catch_up(&mut self, time: Duration) -> Result<bool, String> {
        sleep(time).await;
        let mut moved = false;
        while self.tap() || self.hear() {
            moved = true;
            self.note_sent();
            self.check()?;
        }
        self.pass();
        self.note_sent();
        self.check()?;
        Ok(moved)
    }

    /// The world hears one event of an agent, which its tab knows nothing of. `false` once
    /// there is no more.
    pub(super) fn tap(&mut self) -> bool {
        let Ok((nth, id, envelope)) = try_recv(&mut self.process.said) else {
            return false;
        };
        trace(format!(
            "  tapped of run {}: {:?}",
            envelope.run_id, envelope.event
        ));
        self.overheard.note((nth, id), &envelope);
        if let AgentEvent::Steered { kind, text, .. } = &envelope.event
            && *kind == SteerKind::MessageDropped
        {
            self.process.censor.is_heeded(text);
        }
        if let Some(tab) = self.tabs_mut().find(|tab| tab.nth == nth) {
            tab.note_spoken(&envelope);
        }
        true
    }

    /// Each tab hears one update of its host. `false` once none has any more.
    fn hear(&mut self) -> bool {
        let mut heard = false;
        for tab in self.tabs_mut() {
            heard |= tab.desk.hear();
        }
        heard
    }

    fn pass(&mut self) {
        self.tabs_mut().for_each(Tab::pass);
    }

    pub(super) fn note_sent(&mut self) {
        let open = self.tabs_mut().filter(|tab| tab.is_open());
        open.for_each(|tab| tab.desk.note_sent());
    }
}
