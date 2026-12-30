//! Where the tab leaves its session, and how the next one comes up: `/new`, a load, a
//! reload, a quit and a crash.

use std::mem;
use std::path::PathBuf;
use std::sync::Arc;

use arc_swap::ArcSwapOption;
use maki_agent::channel::try_recv;
use maki_agent::{McpConfigErrors, McpSnapshotReader, RunTracker, SessionMailbox};
use maki_config::{SessionDefaults, UiConfig};
use maki_lua::test_support::{RequestProbe, probed_event_handle};
use maki_lua::{HintReader, InputRulesReader, KeymapReader, LuaCommandReader};
use maki_protocol::SessionId;
use maki_server::AttachingHost;
use maki_server::persist::{GAP, Taken};
use maki_server::testing::sessions::{
    Checked, Held, end_work, ensure, hosts_fall_behind, hosts_go_on, is_working, pick, stop_work,
    work_ignores_stops,
};
use maki_storage::id::MakiId;
use tokio::time::sleep;

use super::Feed;
use super::checks::{is_in_turn, same_draft};
use super::disk::Disk;
use super::script::Script;
use super::stored::{Wanted, check_alone, check_file, check_kept, check_opened};
use super::world::{
    A_TICK, CWD, Fate, Goad, Left, MAX_ROUNDS, Phone, Prompt, Words, World, chat_words,
    message_words,
};
use crate::agent::{AgentDeps, TabSession, TabStart};
use crate::app::App;
use crate::components::{Status, test_model};
use crate::event_loop::SessionTab;
use crate::{AppSession, OpenSession};

const NEW_COMMAND: &str = "/new!";
const INPUT_HISTORY_SIZE: usize = 100;
const STILL_THE_OLD_SESSION: &str = "/new opened no session";
const NEVER_ENDS: &str = "a session the tab left never ends";
const NOT_GIVEN_BACK: &str = "nobody gives the session back";

/// How a process lets go of its sessions.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum End {
    /// Each host gets its time to finish.
    InTime,
    /// No host does a thing until the next process has taken over.
    Hung,
}

/// A tab on `open`, as the event loop brings one up.
pub(super) fn open_tab(
    disk: &Disk,
    host: &Arc<AttachingHost>,
    script: &Script,
    open: OpenSession,
) -> (SessionTab, RequestProbe) {
    let (session, claimed) = open.split();
    let (handle, plugins) = probed_event_handle();
    let mut app = App::new(
        &test_model(),
        session,
        disk.storage.clone(),
        Arc::new(ArcSwapOption::empty()),
        Arc::default(),
        McpSnapshotReader::empty(),
        McpConfigErrors::new(PathBuf::new()),
        LuaCommandReader::empty(),
        KeymapReader::empty(),
        HintReader::empty(),
        InputRulesReader::empty(),
        Arc::clone(&disk.writer),
        UiConfig::default(),
        SessionDefaults::default(),
        INPUT_HISTORY_SIZE,
        host.permissions(),
        Arc::from([]),
        handle.clone(),
    );
    let deps = AgentDeps {
        mcp_config_errors: McpConfigErrors::new(PathBuf::new()),
        host: Arc::clone(host),
        connector: Some(Arc::new(script.clone())),
    };
    let session = TabSession::open(TabStart::of(&app, claimed), handle, deps);
    session.apply_to_app(&mut app);
    if app.has_something_to_restore() {
        app.restore_resumed_session();
    }
    (SessionTab::new(app, session), plugins)
}

impl World {
    /// What the world knows of the session it is about to leave, with `draft` in the box.
    fn about_to_leave(&mut self, draft: String) -> (Left, SessionMailbox, Words) {
        let shown = chat_words(&mut self.tab.app);
        let mailbox = self.tab.session().mailbox().clone();
        let id = mailbox.session_id();
        let is_untouched = !self.is_touched && !self.overheard.is_changed(id);
        let taken_back = self.prompts.iter();
        let taken_back =
            taken_back.filter(|it| it.by_tab && matches!(it.fate, Some(Fate::Removed | Fate::Cut)));
        let left = Left {
            id,
            prompts: self.unsaid_so_far(),
            taken_back: taken_back.map(|prompt| prompt.text.clone()).collect(),
            said: self.said.clone(),
            history: Arc::clone(&self.tab.session().history),
            heard: None,
            plan: self.tab.app.kept().plan,
            wanted: self.wanted.clone(),
            draft,
            rested: self.rested,
            opened: self.opened.clone(),
            is_untouched,
            is_reordered: self.is_reordered,
            sealed: None,
        };
        (left, mailbox, shown)
    }

    pub(super) async fn start_new(&mut self) {
        // The command takes the place of what was in the box.
        self.is_touched |= !self.tab.app.kept().draft.text.is_empty();
        let (left, mailbox, shown) = self.about_to_leave(String::new());
        self.type_command(NEW_COMMAND);
        if self.tab.app.state.session.id == left.id {
            self.failed = Some(STILL_THE_OLD_SESSION.into());
            return;
        }
        self.left_behind(left, &mailbox, shown).await;
    }

    /// The session before ends with its work, as the plugin host stops it.
    async fn left_behind(&mut self, left: Left, mailbox: &SessionMailbox, shown: Words) {
        stop_moved(mailbox);
        self.left.push(left);
        self.start_over(shown);
        let host = Arc::clone(&self.phone.host);
        let phone = Phone::attach(&host, self.session_id()).await;
        let before = mem::replace(&mut self.phone, phone);
        if let Some(session) = self.left.last_mut().filter(|_| self.feed == Feed::Kept) {
            session.heard = Some(before);
        }
        hosts_go_on();
    }

    /// What the user sent and nobody took back.
    pub(super) fn unsaid_so_far(&self) -> Vec<String> {
        let sent = self.prompts.iter().filter(|prompt| prompt.is_sent());
        sent.map(|prompt| prompt.text.clone()).collect()
    }

    fn session_id(&self) -> SessionId {
        SessionId(self.tab.app.state.session.id.to_string())
    }

    /// The tab took another session, or its own again, and what was `shown` is of the
    /// one before. What the file of this one has may show all the same, and what waited
    /// in there goes out again.
    fn start_over(&mut self, shown: Words) {
        // Plugins heard the session end, and any turn with it.
        while self.plugins.try_recv_autocmd().is_some() {}
        self.in_turn = false;
        self.turns = 0;
        self.heard.clear();
        self.spoken.clear();
        self.runs = RunTracker::default();
        self.goad = Goad::Off;
        self.stale
            .extend(self.said_in.drain().map(|(word, _)| word));
        self.stale
            .extend(self.prompts.drain(..).map(|prompt| prompt.text));
        self.stale.extend(self.script.words());
        self.stale.extend(shown);
        self.waiting.clear();
        self.committed.clear();
        self.said.clear();
        self.undrained = false;
        self.has_rested = false;
        self.left_wake = false;
        self.is_held = false;
        self.compacted = false;
        self.rewound = false;
        self.phone_drafts = false;
        self.take_story();

        let session = Arc::clone(&self.tab.app.state.session);
        let waiting = &session.meta.queued_messages;
        self.is_reordered = !is_in_turn(waiting);
        let kept: Words = session.messages().iter().flat_map(message_words).collect();
        self.stale
            .retain(|word| !kept.contains(word) && !waiting.contains(word));
        for text in waiting {
            self.prompts.push(Prompt::sent(text.clone(), true));
        }
    }

    /// The world knows of the session on screen what its file says so far.
    pub(super) fn take_story(&mut self) {
        let app = &self.tab.app;
        let session = &app.state.session;
        self.opened = self.disk.file(session.id);
        let file = AppSession::read_only(session.id, &self.disk.storage).ok();
        let held = file.as_ref().map(|file| Held::of(file, &self.disk.storage));
        let mut held = held.and_then(Result::ok).unwrap_or_default();
        if self.is_ahead {
            held.add(session);
        }
        let nth = self.tab.session().restored.spoken.session;
        self.overheard.took(nth, session, held);
        self.wanted = Wanted::of(session);
        let meta = &session.meta;
        // Both start something by themselves.
        self.is_touched = self.is_ahead
            || !meta.queued_messages.is_empty()
            || !meta.pending_background.is_empty();
        self.is_ahead = false;
        self.rested = self.overheard.moments(session.id);
    }

    /// The user picks a session he left. A tab that has one worth keeping opens it in
    /// another, which looks like `/new` first.
    pub(super) async fn load(&mut self, nth: u8) -> Checked {
        let Some(at) = pick(nth, self.left.len()) else {
            return Ok(());
        };
        if !self.tab.app.is_blank() || self.tab.app.status != Status::Idle {
            self.start_new().await;
        }
        let left = self.left.remove(at);
        let id = left.id;
        self.disk.unblock();
        self.until_let_go(id).await?;
        // What it still said comes to nobody by now.
        while self.tap() {}
        self.check_left(left).await?;
        // The clock ran on as the writers worked, and with it the time a client has to
        // bind its dropped stream again.
        self.phone.look().await;
        let Ok(open) = OpenSession::load(id, &self.disk.storage) else {
            return Ok(());
        };
        self.take_over(open).await;
        self.check_restored()
    }

    /// The tab goes on with `open` in place of its session.
    pub(super) async fn take_over(&mut self, open: OpenSession) {
        let draft = self.tab.app.kept().draft.text;
        let (left, mailbox, shown) = self.about_to_leave(draft);
        let claimed = self.tab.app.apply_loaded_session(open, &test_model());
        self.tab.attach(claimed);
        self.left_behind(left, &mailbox, shown).await;
    }

    /// The user waits for as long as the work does that ignores its stop.
    async fn until_let_go(&mut self, id: MakiId) -> Checked {
        if let Some(left) = self.tab.session().leaving(id) {
            if self.is_deaf {
                while end_work(0) {}
            }
            self.until(|_| left.is_cancelled()).await?;
        }
        Ok(())
    }

    /// Until a host wrote what its session ended with. The writers run on the real clock,
    /// so each round waits for them too.
    async fn until(&mut self, ended: impl Fn(&Self) -> bool) -> Checked {
        for _ in 0..MAX_ROUNDS {
            if ended(self) {
                return Ok(());
            }
            // A run waits for what plugins answer it.
            self.hear_plugins()?;
            sleep(A_TICK).await;
            self.disk.writer.flush().await;
        }
        Err(NEVER_ENDS.into())
    }

    /// Lets go of every session the way the event loop does as it shuts down, and returns
    /// the one on screen.
    async fn shut_down(&mut self, end: End) -> Result<Taken, String> {
        if end == End::Hung {
            hosts_fall_behind();
        }
        self.tab.session().queue.sync_hold(true);
        self.tab.app.silence_plugins();
        self.tab.app.leave();
        self.tab.session().cancel_all();
        stop_moved(self.tab.session().mailbox());
        if end == End::Hung {
            sleep(A_TICK).await;
        } else {
            let left: Vec<_> = self.left.iter().map(|left| left.id).collect();
            let left = left.into_iter();
            let left: Vec<_> = left
                .filter_map(|id| self.tab.session().leaving(id))
                .collect();
            let ended = self.until(|world| {
                world.tab.session().is_finished() && left.iter().all(|left| left.is_cancelled())
            });
            // The clock is paused, and leaps to any deadline while the disk is at work. So the
            // rounds stand for the time the event loop waits.
            ensure(ended.await.is_ok() || self.is_deaf && is_working(), || {
                NEVER_ENDS.into()
            })?;
        }
        let taken = self.tab.app.saved.take().ok_or(NOT_GIVEN_BACK)?;
        self.phone.host.seal_sessions();
        // The tab is gone before it heard what is left.
        while let Ok((session, envelope)) = try_recv(&mut self.tab.session_mut().restored.spoken.rx)
        {
            self.overhear(session, &envelope);
        }
        Ok(taken)
    }

    /// What the process lets go of is all the world knows, in memory and on disk.
    async fn quit(&mut self, end: End) -> Result<(Taken, Words), String> {
        let draft = self.tab.app.kept().draft.text;
        let (mut left, _, shown) = self.about_to_leave(draft);
        let taken = self.shut_down(end).await?;
        if !left.is_untouched {
            self.check_end(&left, &taken.session, end)
                .map_err(|why| format!("as the process ends: {why}"))?;
        }
        self.disk.writer.flush().await;
        if self.disk.is_well() {
            self.check_on_disk(&taken.session)?;
        }
        if !self.left.is_empty() {
            // What was left is looked at below, so it must have reached the disk.
            self.disk.unblock();
        }
        for mut left in mem::take(&mut self.left) {
            left.heard = left.heard.filter(|_| end == End::InTime);
            self.check_end_on_disk(&mut left, end).await?;
            // The next process can load it, while what still runs here goes on.
            left.sealed = Some(self.disk.file(left.id));
            self.left.push(left);
        }
        left.heard = None;
        Ok((taken, shown))
    }

    /// The process starts over with what the last one hands it: each session from
    /// memory, and the answers no run read yet.
    pub(super) async fn reload(&mut self, end: End) -> Checked {
        let draft = self.tab.app.kept().draft;
        let (taken, shown) = self.quit(end).await?;
        if end == End::Hung {
            self.was_hung = true;
            // It cut and dropped things the host never heard of.
            self.overheard.is_back(&taken.session);
        }
        self.is_ahead = !taken.is_on_disk;
        self.stand_up(OpenSession::from(taken), shown).await;
        same_draft(&draft, &self.tab.app.kept().draft)
    }

    /// The process ends for good, once all is settled.
    pub(super) async fn quit_for_good(&mut self) -> Checked {
        self.quit(End::InTime).await?;
        for left in mem::take(&mut self.left) {
            self.check_sealed(&left)?;
        }
        Ok(())
    }

    /// The file is the document `had`, or as it was opened if nothing was worth a write.
    pub(super) fn check_on_disk(&self, had: &AppSession) -> Checked {
        let is_as_opened = self.opened.is_some() && self.opened == self.disk.file(had.id);
        ensure(
            is_as_opened || self.opened.is_none() || !self.is_untouched(),
            || "the file of a session changed that was only opened".into(),
        )?;
        let stored = match AppSession::read_only(had.id, &self.disk.storage) {
            Ok(stored) => stored,
            Err(error) => {
                return ensure(had.messages().is_empty(), || format!("no file: {error}"));
            }
        };
        match is_as_opened {
            true => check_opened(&stored, had),
            false => check_file(&stored, had),
        }
        .map_err(|why| format!("on disk, {why}"))
    }

    fn is_untouched(&self) -> bool {
        !self.is_touched && !self.overheard.is_changed(self.tab.app.state.session.id)
    }

    /// The power goes, and the next process opens what the host had written. All
    /// that came longer ago than its gap is in there, unless `cut` takes some of the last
    /// append back.
    pub(super) async fn crash(&mut self, cut: Option<u16>) -> Checked {
        while self.tap() {}
        let (left, mailbox, shown) = self.about_to_leave(String::new());
        let id = left.id;
        let due = self.overheard.moments(id);
        let held = self.overheard.held(id);
        // One a run took goes out again once the tab hears of its rewind.
        let sent = self.prompts.iter();
        let sent = sent.filter(|it| it.is_sent() && !it.awaits_cut && !it.was_dropped);
        let sent: Vec<_> = sent.map(|prompt| prompt.text.clone()).collect();
        let censored = self.censor.dropped();
        let is_due = cut.is_none() && self.disk.is_well();
        if is_due {
            sleep(GAP + A_TICK).await;
            self.disk.writer.flush().await;
        }
        let file = self.disk.file(id);
        let disk = self
            .disk
            .crashed(id, cut, self.opened.as_deref().unwrap_or_default());
        // The tab may have left a session before it heard of a drop there. One that comes
        // later than this is no reason for a prompt to be missing on that disk.
        while self.tap() {}
        let refused = self.censor.dropped();
        self.disk.unblock();
        // Nobody hears the rest.
        self.tab.session().cancel_all();
        stop_moved(&mailbox);
        stop_work();
        for left in self.left.iter().map(|left| left.id).collect::<Vec<_>>() {
            self.until_let_go(left).await?;
        }
        self.until(|world| world.tab.session().is_finished())
            .await?;
        while self.tap() {}
        for left in mem::take(&mut self.left).iter().filter(|_| is_due) {
            let Ok(stored) = AppSession::read_only(left.id, &disk.storage) else {
                continue;
            };
            check_alone(&stored)
                .and_then(|()| check_kept(&stored, &left.prompts, &refused, &left.said))
                .map_err(|why| format!("in a session left before the crash: {why}"))?;
        }
        let least = if is_due { due } else { (1, 1) };
        let was_empty = self.overheard.was_empty(id, least.0);
        // What only the open repaired is no reason to write.
        let is_as_opened = least == (1, 1) && self.opened.is_some() && self.opened == file;
        let open = match OpenSession::load(id, &disk.storage) {
            Ok(open) => {
                let stored = &open.session;
                check_alone(stored)?;
                if !is_as_opened {
                    self.overheard.check_was(stored, least)?;
                }
                if is_due {
                    let mut queued = stored.meta.queued_messages.iter();
                    let back = queued.find(|text| censored.contains(*text));
                    ensure(back.is_none(), || {
                        format!("{back:?} was dropped, and waits")
                    })?;
                    check_kept(stored, &sent, &refused, &left.said)?;
                    left.wanted.check_named(stored)?;
                }
                if is_due && !was_empty {
                    let on_disk = Held::of(stored, &disk.storage)?;
                    on_disk.check(&held)?;
                }
                open
            }
            Err(error) => {
                ensure(error.is_not_found() && (was_empty || !is_due), || {
                    format!("the file does not load: {error}")
                })?;
                OpenSession::fresh(&test_model().spec(), CWD, &disk.storage)
            }
        };
        self.overheard.is_back(&open.session);
        self.graves.push(mem::replace(&mut self.disk, disk));
        self.stand_up(open, shown).await;
        self.check_restored()
    }

    /// A new process, with a host and a tab of its own.
    async fn stand_up(&mut self, open: OpenSession, shown: Words) {
        let host = self.disk.host(self.feed, self.tail);
        self.script = self.script.of_the_next_process();
        self.is_deaf = false;
        work_ignores_stops(false);
        (self.tab, self.plugins) = open_tab(&self.disk, &host, &self.script, open);
        self.phone = Phone::attach(&host, self.session_id()).await;
        hosts_go_on();
        self.overheard.start_over();
        self.start_over(shown);
    }
}

/// The plugin host stops what moved to the background as the session of `mailbox` ends.
fn stop_moved(mailbox: &SessionMailbox) {
    for call in mailbox.outstanding_receipts() {
        mailbox.cancel_call(&call);
    }
}
