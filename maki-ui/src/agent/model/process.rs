//! Where the tab leaves its session, and how the next one comes up: `/new`, a load, a
//! reload and a crash.

use std::collections::HashSet;
use std::mem;
use std::path::PathBuf;
use std::sync::Arc;

use arc_swap::ArcSwapOption;
use maki_agent::channel::try_recv;
use maki_agent::{McpConfigErrors, McpSnapshotReader, SessionMailbox, SharedMessages};
use maki_config::{SessionDefaults, UiConfig};
use maki_lua::test_support::{RequestProbe, probed_event_handle};
use maki_lua::{HintReader, InputRulesReader, KeymapReader, LuaCommandReader};
use maki_protocol::{PlanFile, SessionId};
use maki_server::AttachingHost;
use maki_server::persist::GAP;
use maki_server::testing::sessions::{Checked, ensure, is_working, pick, stop_work};
use maki_storage::id::MakiId;
use tokio::time::sleep;

use super::Feed;
use super::checks::{check_kept, same_draft};
use super::disk::Disk;
use super::overheard::ids_of;
use super::script::Script;
use super::shadow::{check_recorded, check_runs_once, compare};
use super::world::{
    A_TICK, CWD, Fate, Left, MAX_ROUNDS, Phone, Prompt, Words, World, chat_words, message_words,
    open_run,
};
use crate::agent::{AgentDeps, TabSession, TabStart, resumed};
use crate::app::App;
use crate::components::{Status, test_model};
use crate::event_loop::SessionTab;
use crate::{AppSession, OpenSession};

const NEW_COMMAND: &str = "/new!";
const INPUT_HISTORY_SIZE: usize = 100;
const STILL_THE_OLD_SESSION: &str = "/new opened no session";
const NEVER_ENDS: &str = "a session the tab left never ends";

/// The session the tab is about to leave.
struct Before {
    mailbox: SessionMailbox,
    history: SharedMessages,
    plan: Option<PlanFile>,
    shown: Words,
}

/// A tab on `open`, as the event loop brings one up.
pub(super) fn open_tab(
    disk: &Disk,
    host: &Arc<AttachingHost>,
    script: &Script,
    open: OpenSession,
) -> (SessionTab, RequestProbe) {
    let (handle, plugins) = probed_event_handle();
    let mut app = App::new(
        &test_model(),
        open,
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
    let history = app.state.session.messages().to_vec();
    let session = TabSession::open(TabStart::of(&app), resumed(&app, history), handle, deps);
    session.stream.keep_deltas_from_the_tab();
    session.apply_to_app(&mut app);
    if app.has_something_to_restore() {
        app.restore_resumed_session();
    }
    (SessionTab::new(app, session), plugins)
}

impl World {
    fn about_to_leave(&mut self) -> Before {
        let taken_back = self.prompts.iter().filter(|prompt| {
            prompt.by_tab && matches!(prompt.fate, Some(Fate::Removed | Fate::Cut | Fate::Rewound))
        });
        self.taken_back
            .extend(taken_back.map(|prompt| prompt.text.clone()));
        let SessionTab { app, session, .. } = &self.tab;
        let mailbox = session.mailbox().clone();
        let is_at_rest = !app.is_working()
            && open_run(app.told()).is_none()
            && session.agent_rx.is_empty()
            && session.host_rx.is_empty()
            && !is_working();
        self.overheard.leaves(app.told());
        if !is_at_rest {
            self.overheard.left_at_work(mailbox.session_id());
        }
        Before {
            mailbox,
            history: Arc::clone(&session.history),
            plan: app.kept().plan,
            shown: chat_words(&mut self.tab.app),
        }
    }

    pub(super) async fn start_new(&mut self) {
        let before = self.about_to_leave();
        self.type_command(NEW_COMMAND);
        if self.tab.app.state.session.id == before.mailbox.session_id() {
            self.failed = Some(STILL_THE_OLD_SESSION.into());
            return;
        }
        self.left_behind(before).await;
    }

    /// The session before ends with its work, as the plugin host stops it.
    async fn left_behind(&mut self, before: Before) {
        let Before {
            mailbox,
            history,
            plan,
            shown,
        } = before;
        for call in mailbox.outstanding_receipts() {
            mailbox.cancel_call(&call);
        }
        let (prompts, kept_queued) = (self.unsaid_so_far(), self.kept_queued());
        let untouched = self.untouched(mailbox.session_id());
        self.left.push(Left {
            id: mailbox.session_id(),
            prompts,
            said: mem::take(&mut self.said),
            history,
            heard: None,
            kept_queued,
            untouched,
        });
        self.start_over(shown);
        let host = Arc::clone(&self.phone.host);
        let phone = Phone::attach(&host, self.session_id()).await;
        let left = mem::replace(&mut self.phone, phone);
        if let Some(session) = self.left.last_mut().filter(|_| self.feed == Feed::Kept) {
            session.heard = Some((left, plan));
        }
    }

    /// What the user sent and nobody took back.
    fn unsaid_so_far(&self) -> Vec<String> {
        let sent = self.prompts.iter();
        let kept = sent.filter(|it| it.by_tab && it.fate.is_none() && !it.told);
        kept.map(|it| it.text.clone()).collect()
    }

    /// See [`Accepted::kept_queued`].
    fn kept_queued(&self) -> HashSet<String> {
        let sent = self.prompts.iter();
        let kept =
            sent.filter(|it| it.awaits_cut || it.was_dropped || it.fate == Some(Fate::Rewound));
        kept.map(|prompt| prompt.text.clone()).collect()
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
        self.stale
            .extend(self.said_in.drain().map(|(word, _)| word));
        self.stale
            .extend(self.prompts.drain(..).map(|prompt| prompt.text));
        self.stale.extend(self.script.words());
        self.stale.extend(shown);
        self.waiting.clear();
        self.handed.clear();
        self.committed.clear();
        self.said.clear();
        self.undrained = false;
        self.compacted = false;
        self.rewound = false;

        let app = &self.tab.app;
        let session = Arc::clone(&app.state.session);
        let shadow = &self.disk.shadow;
        let host = shadow.session(session.id);
        let stored = AppSession::read_only(session.id, shadow.storage()).ok();
        let (host, stored) = (host.as_deref(), stored.as_ref());
        self.overheard.took(app.runs_from, &session, host, stored);
        self.opened = self.disk.recorded(session.id);
        let waiting = &session.meta.queued_messages;
        let kept: Words = session.messages().iter().flat_map(message_words).collect();
        self.stale
            .retain(|word| !kept.contains(word) && !waiting.contains(word));
        for text in waiting {
            self.prompts.push(Prompt::sent(text.clone(), true));
        }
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
        self.disk.shadow.let_go(id);
        self.take_over(open).await;
        Ok(())
    }

    /// The tab goes on with `open` in place of its session.
    pub(super) async fn take_over(&mut self, open: OpenSession) {
        let before = self.about_to_leave();
        let history = self.tab.app.apply_loaded_session(open, &test_model());
        self.tab.attach(history);
        self.left_behind(before).await;
    }

    async fn until_let_go(&mut self, id: MakiId) -> Checked {
        if let Some(left) = self.tab.session.leaving(id) {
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
            self.disk.flush().await;
        }
        Err(NEVER_ENDS.into())
    }

    /// The process of the tab ends, with all it left before and what plugins run.
    async fn stop(&mut self) -> Checked {
        self.tab.app.sync_host_now();
        self.tab.session.cancel_all();
        self.tab.app.checkpoint_now();
        let mailbox = self.tab.session.mailbox().clone();
        for call in mailbox.outstanding_receipts() {
            mailbox.cancel_call(&call);
        }
        for left in self.left.iter().map(|left| left.id).collect::<Vec<_>>() {
            self.until_let_go(left).await?;
        }
        self.until(|world| world.tab.session.is_finished()).await?;
        stop_work();
        sleep(A_TICK).await;
        Ok(())
    }

    /// The process starts over with what the last one hands it: each session from
    /// memory, and the answers no run read yet.
    pub(super) async fn reload(&mut self) -> Checked {
        let before = self.about_to_leave();
        self.stop().await?;
        self.miss_the_rest();
        if !self.left.is_empty() {
            // What was left is looked at below, so it must have reached the disk.
            self.disk.unblock();
        }
        for left in mem::take(&mut self.left) {
            self.check_left(left).await?;
        }
        let app = &self.tab.app;
        let settled = self.tab.session.facts().take_settled();
        let settled = settled.filter(|settled| settled.id == app.state.session.id);
        let session = settled.unwrap_or_else(|| Arc::clone(&app.state.session));
        let host = self.recorded(session.id)?;
        compare(
            &session,
            &host,
            &self.accepted_left(session.id, self.kept_queued()),
        )?;
        self.check_host(&host)?;
        check_runs_once(&session)?;
        check_kept(&session, &self.unsaid_so_far(), &self.said)?;
        let draft = app.kept().draft;
        let open = OpenSession {
            session: AppSession::clone(&session),
            claim: app.state.claim.clone(),
        };
        self.disk.flush().await;
        self.stand_up(open, before.shown).await;
        same_draft(&draft, &self.tab.app.kept().draft)
    }

    /// The power goes, and the next process opens what the recorder had written. All
    /// that came longer ago than its gap is in there, unless `cut` takes some of the last
    /// append back.
    pub(super) async fn crash(&mut self, cut: Option<u16>) -> Checked {
        while self.tap() {}
        let due = self.told_transcripts().len() - 1;
        let before = self.about_to_leave();
        let id = before.mailbox.session_id();
        let is_due = cut.is_none() && self.disk.is_well();
        if is_due {
            sleep(GAP + A_TICK).await;
            self.disk.flush().await;
        }
        // One a run took is the tab's to send again, see [`Accepted::kept_queued`].
        let kept_queued = self.kept_queued();
        let mut sent = self.unsaid_so_far();
        sent.retain(|text| !kept_queued.contains(text));
        let recorded = self.disk.recorded(id);
        let disk = self
            .disk
            .crashed(id, cut, self.opened.as_deref().unwrap_or_default());
        self.disk.unblock();
        self.stop().await?;
        while self.tap() {}
        let least = if is_due { due } else { 0 };
        // What only the open repaired is no reason to write.
        let is_as_opened = least == 0 && self.opened.is_some() && self.opened == recorded;
        let had = &self.overheard.transcripts(id)[least..];
        let open = match OpenSession::load(id, &disk.storage) {
            Ok(open) => {
                let ids = ids_of(open.session.messages());
                ensure(is_as_opened || had.contains(&ids), || {
                    format!("the file has {ids:?}, and since then the session had {had:?}")
                })?;
                check_recorded(&open.session)?;
                if is_due {
                    check_kept(&open.session, &sent, &self.said)?;
                }
                open
            }
            Err(error) => {
                let was_empty = had.iter().any(Vec::is_empty);
                ensure(error.is_not_found() && (was_empty || !is_due), || {
                    format!("the file does not load: {error}")
                })?;
                OpenSession::fresh(&test_model().spec(), CWD, &disk.storage)
            }
        };
        self.left.clear();
        self.graves.push(mem::replace(&mut self.disk, disk));
        self.stand_up(open, before.shown).await;
        Ok(())
    }

    /// A new process, with a host and a tab of its own.
    async fn stand_up(&mut self, open: OpenSession, shown: Words) {
        let host = self.disk.host(self.feed, self.tail);
        (self.tab, self.plugins) = open_tab(&self.disk, &host, &self.script, open);
        self.phone = Phone::attach(&host, self.session_id()).await;
        self.overheard.start_over();
        self.start_over(shown);
    }

    /// The tab is gone before it heard what is left.
    fn miss_the_rest(&mut self) {
        while let Ok(envelope) = try_recv(&mut self.tab.session.agent_rx) {
            let is_of_tab = envelope.run_id >= self.tab.app.runs_from;
            self.overheard
                .note(&envelope, &self.tab.app, is_of_tab, true);
            if is_of_tab {
                self.overheard.left_at_work(self.tab.app.state.session.id);
            }
        }
    }
}
