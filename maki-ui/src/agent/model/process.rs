//! The host of a process, and how sessions come and go on it: `/new`, a pick, a reload, a
//! quit and a crash.

use std::collections::VecDeque;
use std::mem;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use futures::future::join_all;
use maki_agent::{Envelope, SessionEndReason, SessionMailbox};
use maki_lua::EventHandle;
use maki_lua::test_support::{RequestProbe, probed_event_handle};
use maki_protocol::{
    ApiError, ListFilter, OpenSession, SameProcess, SessionApi, SessionId, StartConfig,
};
use maki_server::persist::GAP;
use maki_server::testing::sessions::{
    Censor, Checked, Held, end_work, ensure, hosts_fall_behind, hosts_go_on, pick, stop_work,
    work_ignores_stops,
};
use maki_server::{HostParams, HostSettings, LocalHost, LuaHost, SHUTDOWN_LIMIT};
use maki_storage::id::MakiId;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio::time::sleep;

use super::Feed;
use super::desk::{A_TICK, Desk, MAX_ROUNDS, Phone};
use super::disk::Disk;
use super::overheard::Overheard;
use super::script::{Script, stack};
use super::stored::{Wanted, boxed, check_alone, check_kept};
use super::world::{CWD, Fired, Tab, World};
use crate::agent::{Left, RemoteTab};
use crate::app::App;
use crate::app::session::policy;
use crate::app::tests::own_client;
use crate::event_loop::SessionStatus;
use crate::{AppSession, TabLeft};

/// A host opens a session only on a model it can look up.
pub(in crate::agent) const KNOWN_MODEL: &str = "anthropic/claude-sonnet-4-20250514";
const NEW_COMMAND: &str = "/new";
/// As long as a UI that goes waits for a host that hangs.
const HANGS: Duration = Duration::from_secs(3);
/// The pace at which the model and the work of its calls end a session nobody is on. Shorter
/// than the grace in which another client binds its stream again.
const A_ROUND: Duration = Duration::from_secs(1);
const ASKED_FOR_NONE: &str = "/new asked the host for no session";
const NEVER_ENDS: &str = "a session nobody is on never ends";
const NOT_TOLD: &str = "a session did not hear all its tab had to say as the user left it";
const HELD_UP: &str = "a session held up the end of its process";
const OTHER_BOX: &str = "the input has";
const OF_NO_TAB: &str = "what a UI leaves is of one of its tabs";
const NEVER_WRITTEN: &str = "the process ends, and no disk has these sessions";

/// What a UI and its host leave behind.
struct Gone {
    /// What opens the tabs again.
    left: Vec<TabLeft>,
    /// What the user hears of what never got to the host.
    unsent: Vec<String>,
    /// They hold the results no run read yet.
    mailboxes: Vec<SessionMailbox>,
}

/// How a process lets go of its sessions.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum End {
    /// Each host gets its time to finish.
    InTime,
    /// No host does a thing until the next process has taken over.
    Hung,
}

/// What ends with a process: its host, its model and its plugins.
pub(super) struct Process {
    pub(super) host: Arc<LocalHost>,
    pub(super) script: Script,
    pub(super) censor: Censor,
    handle: EventHandle,
    plugins: RequestProbe,
    /// What plugins heard, until the world looks at it.
    pub(super) fired: VecDeque<Fired>,
    /// What the agents say ahead of their host, each with the number of its session.
    pub(super) said: UnboundedReceiver<(usize, MakiId, Envelope)>,
    opened: Arc<AtomicUsize>,
}

impl Process {
    pub(super) fn new(
        disk: &Disk,
        (feed, tail): (Feed, u32),
        script: Script,
        censor: Censor,
    ) -> Self {
        let (handle, plugins) = probed_event_handle();
        let (tell, said) = unbounded_channel();
        let opened = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&opened);
        let lua = LuaHost::shared(handle.clone()).overheard(move |id| {
            let nth = count.fetch_add(1, Ordering::Relaxed) + 1;
            let tell = tell.clone();
            Arc::new(move |envelope: &Envelope| {
                let _ = tell.send((nth, id, envelope.clone()));
            })
        });
        let stack = stack(&script, &censor).keeping(tail);
        let host = LocalHost::new(HostParams {
            is_tui: true,
            lua: Some(lua),
            writer: Some(Arc::clone(&disk.writer)),
            settings: HostSettings {
                ends_left: true,
                earlier_bytes: None,
                custom_commands: false,
                ..feed.settings()
            },
            ..HostParams::new(Arc::new(stack), disk.storage.clone())
        });
        Self {
            host: Arc::new(host),
            script,
            censor,
            handle,
            plugins,
            fired: VecDeque::new(),
            said,
            opened,
        }
    }

    pub(super) fn listen(&mut self) {
        while let Some(fired) = self.plugins.try_recv_autocmd() {
            self.fired.push_back(fired);
        }
    }

    /// What `asked` comes to. A session that opens or ends waits for what plugins answer.
    async fn served<T>(&mut self, asked: impl Future<Output = T>) -> T {
        let mut asked = pin!(asked);
        loop {
            tokio::select! {
                biased;
                done = &mut asked => return done,
                () = sleep(A_TICK) => self.listen(),
            }
        }
    }

    /// As the event loop opens what a tab asks for, and another client beside it.
    async fn open(
        &mut self,
        request: OpenSession,
        disk: &Disk,
    ) -> Result<(Box<App>, RemoteTab, Phone), ApiError> {
        let host = Arc::clone(&self.host);
        let opens = async move {
            let info = host.open(request).await?;
            let (api, way) = (Arc::clone(&host) as Arc<dyn SessionApi>, SameProcess);
            let (id, cwd) = (info.id.clone(), info.cwd.clone());
            let (tab, view) = RemoteTab::open(api, Arc::new(way), id, cwd).await?;
            let phone = Phone::attach(&host, info.id).await;
            Ok::<_, ApiError>((info.cwd, tab, view, phone))
        };
        let (cwd, tab, view, phone) = self.served(opens).await?;
        let (storage, writer) = (disk.storage.clone(), Arc::clone(&disk.writer));
        let client = own_client(storage, writer, self.handle.clone());
        let app = Box::new(tab.app(&cwd, view, client));
        tab.queue.read_permission_rules();
        Ok((app, tab, phone))
    }

    async fn has_open(&self, id: MakiId) -> Result<bool, String> {
        let live = ListFilter {
            live_only: true,
            ..ListFilter::default()
        };
        let live = self.host.list(live).await;
        let id = id.to_string();
        let live = live.map_err(|error| error.to_string())?;
        Ok(live.iter().any(|open| open.id.0 == id))
    }
}

/// The plugin host stops what moved to the background as its session ends.
fn stop_moved(session: MakiId) {
    if let Ok(mailbox) = SessionMailbox::open(session) {
        for call in mailbox.outstanding_receipts() {
            mailbox.cancel_call(&call);
        }
    }
}

pub(in crate::agent) fn new_session(id: Option<MakiId>, cwd: PathBuf) -> OpenSession {
    OpenSession::New {
        id: id.map(|id| SessionId(id.to_string())),
        cwd,
        policy: policy(),
        config: StartConfig {
            model: Some(KNOWN_MODEL.into()),
            ..StartConfig::default()
        },
        mcp_servers: Vec::new(),
    }
}

pub(in crate::agent) fn resume(id: MakiId) -> OpenSession {
    OpenSession::Resume {
        id: SessionId(id.to_string()),
        cwd: None,
        policy: policy(),
        config: StartConfig::default(),
        mcp_servers: Vec::new(),
    }
}

/// A tab on the session that `request` opens, in which its user `wanted` all that. The world
/// knows of it what its file says so far.
pub(super) async fn open_tab(
    (process, disk, overheard): (&mut Process, &Disk, &mut Overheard),
    request: OpenSession,
    wanted: Wanted,
) -> Result<Tab, String> {
    let stored = match &request {
        OpenSession::Resume { id, .. } => id.0.parse().ok(),
        _ => None,
    };
    let had = stored.and_then(|id| disk.document(id));
    let opened = stored.and_then(|id| disk.file(id));
    let is_ahead = stored.is_some_and(|id| disk.writer.owes(id));
    let held = stored.map_or_else(Held::default, |id| disk.held(id));

    let opens = process.open(request, disk).await;
    let (app, tab, phone) = opens.map_err(|error| error.to_string())?;
    let nth = process.opened.load(Ordering::Relaxed);
    let (id, had) = (tab.session(), had.as_deref());
    overheard.took((nth, id), app.told(), had, held);
    let desk = Desk::new((app, tab), phone, (&process.script, &process.censor), false);
    let mut tab = Tab::new(desk, nth, wanted, opened);
    if let Some(had) = had {
        tab.held.clone_from(&had.meta.queued_messages);
        // What waits for a result starts by itself.
        tab.is_touched = is_ahead
            || !had.meta.queued_messages.is_empty()
            || !had.meta.pending_background.is_empty();
        let expected = boxed(&had.meta, had.meta.queued_messages.len());
        let text = &tab.boxed;
        ensure(*text == expected, || {
            format!("{OTHER_BOX} {text:?}, and the session kept {expected:?}")
        })?;
        tab.check_restored(had)?;
    }
    Ok(tab)
}

impl Tab {
    /// As the event loop lets go of a session, which then ends once it has no work. The other
    /// client goes too, or the host would keep the session for that one.
    fn leave(&mut self) {
        let app = &mut self.desk.app;
        app.stay();
        app.leave();
        let (tab, goes) = (self.desk.take_tab(), self.desk.phone.leave());
        self.leaving = Some(tokio::spawn(async move {
            let left = tab.leave().await;
            goes.await;
            left
        }));
    }

    /// What he wanted of it goes along with `/new` and with a tab that has no message. A yolo
    /// does only once the tab heard the rules, as one of them could be a deny.
    fn handed_on(&self) -> Wanted {
        let has_rules = self.desk.app.told().permission_rules.is_some();
        let wanted = self.wanted().without_a_file();
        Wanted {
            yolo: wanted.yolo && has_rules,
            ..wanted
        }
    }

    /// What the user sent and nobody took back.
    pub(super) fn unsaid(&self) -> Vec<String> {
        let sent = self.desk.prompts.iter().filter(|prompt| prompt.is_sent());
        sent.map(|prompt| prompt.text.clone()).collect()
    }

    /// Of those, what no crash may take once the host had its time. One a run took goes out
    /// again only as the tab hears of its rewind.
    fn sent_for_good(&self) -> Vec<String> {
        let sent = self.desk.prompts.iter();
        let sent = sent.filter(|it| it.is_sent() && !it.awaits_cut && !it.was_dropped);
        sent.map(|prompt| prompt.text.clone()).collect()
    }
}

impl World {
    async fn open(&mut self, request: OpenSession, wanted: Wanted) -> Result<Tab, String> {
        let on = (&mut self.process, &self.disk, &mut self.overheard);
        let mut tab = Box::pin(open_tab(on, request, wanted)).await?;
        tab.desk.has_ghosts = self.was_hung;
        Ok(tab)
    }

    fn is_idle(&self) -> bool {
        SessionStatus::of(&self.tab.desk.app) == SessionStatus::Idle
    }

    /// The tab on screen makes way for `next`. It goes, or stays behind.
    fn go_to(&mut self, next: Tab, leaves: bool) {
        let mut before = mem::replace(&mut self.tab, next);
        if leaves {
            before.leave();
        }
        self.others.push(before);
    }

    /// As with the event loop, a session that works stays open behind the next one.
    pub(super) async fn start_new(&mut self) -> Checked {
        let desk = &mut self.tab.desk;
        // The command takes the place of what was in the box.
        self.tab.is_touched |= !desk.app.kept().draft.text.is_empty();
        desk.type_command(NEW_COMMAND);
        let request = desk.asked.take().ok_or(ASKED_FOR_NONE)?;
        let wanted = self.tab.handed_on();
        let next = self.open(*request, wanted).await?;
        let is_idle = self.is_idle();
        self.go_to(next, is_idle);
        hosts_go_on();
        Ok(())
    }

    /// The user picks another session. It is open behind this one, or he left it, and then it
    /// opens from its file. Only a blank tab makes way for it.
    pub(super) async fn load(&mut self, nth: u8) -> Checked {
        let Some(at) = pick(nth, self.others.len()) else {
            return Ok(());
        };
        let mut next = self.others.remove(at);
        if !next.is_open() {
            let id = next.desk.id;
            self.disk.unblock();
            self.until_ended(id).await?;
            // What it still said comes to nobody by now.
            while self.tap() {}
            self.hear_plugins()?;
            if let Some(leaving) = next.leaving.take().filter(|_| next.sealed.is_none()) {
                let left = leaving.await.map_err(|error| error.to_string())?;
                ensure(left.is_told, || format!("{NOT_TOLD}: {:?}", left.notes))?;
            }
            self.check_ended(&next, End::InTime)
                .map_err(|why| format!("in a session left: {why}"))?;
            let Some(had) = self.disk.document(id) else {
                return Ok(());
            };
            next = self.open(resume(id), Wanted::of(&had)).await?;
        }
        let is_blank = self.tab.desk.app.is_blank() && self.is_idle();
        self.go_to(next, is_blank);
        Ok(())
    }

    /// A session nobody is on ends by itself once it has no work. Its run and its calls end
    /// as all else does, which a step moves.
    pub(super) async fn until_ended(&mut self, id: MakiId) -> Checked {
        for _ in 0..MAX_ROUNDS {
            if !self.process.has_open(id).await? {
                self.disk.flush().await;
                return Ok(());
            }
            sleep(A_ROUND).await;
            self.hear_plugins()?;
            let _ = self.process.script.end(None) || end_work(0);
        }
        Err(NEVER_ENDS.into())
    }

    /// As the event loop ends: each tab says what it still has to say and lets go, and then
    /// the host ends every session.
    async fn shut_down(&mut self, end: End, plugins: SessionEndReason) -> Result<Gone, String> {
        if end == End::Hung {
            hosts_fall_behind();
        }
        let (mut left, mut tabs) = (Vec::new(), Vec::new());
        for tab in self.tabs_mut().filter(|tab| tab.is_open()) {
            let desk = &mut tab.desk;
            let tab = desk.take_tab();
            tab.host_ends();
            tab.queue.sync_hold(true);
            desk.app.stay();
            left.push(desk.app.tab_left());
            desk.app.leave();
            tabs.push(tab.leave());
        }
        let gone = join_all(tabs).await.into_iter();
        let unsent = gone.flat_map(|Left { notes, .. }| notes).collect();
        let live = self.tabs().filter(|tab| tab.sealed.is_none());
        live.for_each(|tab| stop_moved(tab.desk.id));
        let host = Arc::clone(&self.process.host);
        let mut ended = match end {
            End::InTime => {
                let ends = async move { host.shutdown(plugins, SHUTDOWN_LIMIT).await };
                self.process.served(ends).await
            }
            End::Hung => host.shutdown(plugins, HANGS).await,
        };
        ensure(ended.all_ended || end == End::Hung, || HELD_UP.into())?;
        self.hear_plugins()?;
        while self.tap() {}
        for tab in &mut left {
            tab.keep_draft(&mut ended.drafts);
        }
        Ok(Gone {
            left,
            unsent,
            mailboxes: ended.mailboxes,
        })
    }

    /// What the process lets go of is all the world knows.
    async fn quit(&mut self, end: End, plugins: SessionEndReason) -> Result<Gone, String> {
        let gone = self.shut_down(end, plugins).await?;
        self.disk.flush().await;
        // What the tabs say as they go.
        for prompt in self.tabs_mut().flat_map(|tab| &mut tab.desk.prompts) {
            let is_named = |note: &String| note.ends_with(&format!(": {}", prompt.text));
            prompt.told |= gone.unsent.iter().any(is_named);
        }
        let hears_all = end == End::InTime && self.feed == Feed::Kept;
        for tab in self.tabs_mut().filter(|tab| tab.sealed.is_none()) {
            // The other client of one that the user left is gone.
            tab.is_heard = hears_all && tab.leaving.is_none();
            if tab.is_heard {
                tab.desk.phone.look().await;
            }
        }
        for tab in self.tabs() {
            self.check_ended(tab, end)
                .map_err(|why| format!("as the process ends: {why}"))?;
        }
        Ok(gone)
    }

    /// The process starts over with what the last one hands it: what opens each tab again, the
    /// writer, and the answers no run read yet.
    pub(super) async fn reload(&mut self, end: End) -> Checked {
        let Gone {
            left,
            unsent,
            mailboxes,
        } = self.quit(end, SessionEndReason::Reload).await?;
        if end == End::Hung {
            self.was_hung = true;
            // Some of them it cut and dropped, and their hosts never heard of it.
            let stored = self.tabs();
            let stored = stored.filter_map(|tab| self.disk.document(tab.desk.id));
            for stored in stored.collect::<Vec<_>>() {
                self.overheard.is_back(&stored);
            }
        }
        // Of what the user left nobody hands on what no disk took, so the writer has to get it
        // done.
        let mut left_behind = self.others.iter().filter(|tab| tab.leaving.is_some());
        if left_behind.any(|tab| self.disk.writer.owes(tab.desk.id)) {
            self.disk.unblock();
            self.disk.flush().await;
        }
        // The next process can open what the user left, while what still runs here goes on.
        let disk = &self.disk;
        for tab in self.others.iter_mut().filter(|tab| tab.sealed.is_none()) {
            tab.sealed = Some(disk.file(tab.desk.id));
        }
        self.next_process();
        let mut tabs = Vec::new();
        for left in left {
            tabs.push(self.reopen(left, &unsent).await?);
        }
        hosts_go_on();
        drop(mailboxes);
        self.others.retain(|tab| tab.leaving.is_some());
        self.others.iter_mut().for_each(|tab| tab.nth = 0);
        let mut tabs = tabs.into_iter();
        if let Some(tab) = tabs.next() {
            self.tab = tab;
        }
        self.others.extend(tabs);
        Ok(())
    }

    /// As whoever goes on after the UI does. A session with a message comes back from its
    /// file, or from the writer that owes it. Any other starts anew with all the tab had. What
    /// its user sent is in the box, or he heard that it never went out.
    async fn reopen(&mut self, left: TabLeft, unsent: &[String]) -> Result<Tab, String> {
        let TabLeft {
            id,
            cwd,
            config,
            draft,
            ..
        } = left;
        if let Some(had) = self.disk.document(id) {
            return self.open(resume(id), Wanted::of(&had)).await;
        }
        let is_it = |tab: &&Tab| tab.desk.id == id && tab.leaving.is_none();
        let before = self.tabs().find(is_it);
        let (wanted, unsaid) = before
            .map(|tab| (tab.handed_on(), tab.unsaid()))
            .ok_or(OF_NO_TAB)?;
        let refused = self.process.censor.dropped();
        let mut unsaid = unsaid.iter().filter(|text| !refused.contains(*text));
        let is_told = |text: &String| unsent.iter().any(|note| note.contains(text));
        let lost = unsaid.find(|text| !draft.text.contains(*text) && !is_told(text));
        ensure(lost.is_none(), || {
            format!("{OTHER_BOX} {:?}, without {lost:?}", draft.text)
        })?;
        let mut request = new_session(Some(id), cwd);
        if let OpenSession::New { config: start, .. } = &mut request {
            *start = config;
        }
        let mut tab = self.open(request, wanted).await?;
        tab.desk.app.input_box.set_input(&draft.text);
        Ok(tab.with_box(draft.text))
    }

    /// The process ends for good, once all is settled.
    pub(super) async fn quit_for_good(&mut self) -> Checked {
        self.disk.unblock();
        self.quit(End::InTime, SessionEndReason::Shutdown).await?;
        let owed = self.disk.writer.owed();
        ensure(owed.is_empty(), || format!("{NEVER_WRITTEN}: {owed:?}"))
    }

    /// The power goes, and the next process opens what the host had written. All
    /// that came longer ago than its gap is in there, unless `cut` takes some of the last
    /// append back.
    pub(super) async fn crash(&mut self, cut: Option<u16>) -> Checked {
        while self.tap() {}
        let id = self.tab.desk.id;
        let due = self.overheard.moments(id);
        let held = self.overheard.held(id);
        let sent: Vec<_> = self.tabs().map(Tab::sent_for_good).collect();
        let censored = self.process.censor.dropped();
        let is_due = cut.is_none() && self.disk.is_well();
        if is_due {
            sleep(GAP + A_TICK).await;
            self.disk.flush().await;
        }
        let file = self.disk.file(id);
        let opened = self.tab.opened.as_deref();
        let disk = self.disk.crashed(id, cut, opened.unwrap_or_default());
        // The host stores the transcript, which is ahead of what the agent says of it. The tab
        // may not have heard of a drop by then either. One that comes later than this is no
        // reason for a prompt to be missing on that disk.
        sleep(A_TICK).await;
        while self.tap() {}
        let refused = self.process.censor.dropped();
        for (tab, sent) in self.tabs().zip(&sent).filter(|_| is_due) {
            let id = tab.desk.id;
            if let Some(stored) = disk.stored(id).filter(|_| tab.sealed.is_none()) {
                let said = self.overheard.said(id).cloned().collect();
                check_alone(&stored)
                    .and_then(|()| check_kept(&stored, sent, &refused, &said))
                    .map_err(|why| format!("after the crash: {why}"))?;
            }
        }
        let least = if is_due { due } else { (1, 1) };
        let was_empty = self.overheard.was_empty(id, least.0);
        // What only the open repaired is no reason to write.
        let is_as_opened = least == (1, 1) && self.tab.opened.is_some() && self.tab.opened == file;
        let stored = match AppSession::read_only(id, &disk.storage) {
            Ok(stored) => {
                check_alone(&stored)?;
                if !is_as_opened {
                    self.overheard.check_was(&stored, least)?;
                }
                if is_due {
                    let mut queued = stored.meta.queued_messages.iter();
                    let back = queued.find(|text| censored.contains(*text));
                    ensure(back.is_none(), || {
                        format!("{back:?} was dropped, and waits")
                    })?;
                    self.tab.wanted().check(&stored)?;
                }
                if is_due && !was_empty {
                    let on_disk = Held::of(&stored, &disk.storage)?;
                    on_disk.check(&held)?;
                }
                Some(stored)
            }
            Err(error) => {
                ensure(error.is_not_found() && (was_empty || !is_due), || {
                    format!("the file does not load: {error}")
                })?;
                None
            }
        };

        // Nobody hears the rest.
        self.disk.unblock();
        stop_work();
        self.shut_down(End::InTime, SessionEndReason::Shutdown)
            .await?;
        self.graves.push(mem::replace(&mut self.disk, disk));
        self.next_process();
        self.tab = match stored {
            Some(stored) => {
                self.overheard.is_back(&stored);
                self.open(resume(id), Wanted::of(&stored)).await?
            }
            None => {
                let anew = new_session(None, CWD.into());
                self.open(anew, Wanted::new(CWD)).await?
            }
        };
        self.others.clear();
        Ok(())
    }

    fn next_process(&mut self) {
        let script = self.process.script.of_the_next_process();
        let censor = self.process.censor.clone();
        self.process = Process::new(&self.disk, (self.feed, self.tail), script, censor);
        self.is_deaf = false;
        work_ignores_stops(false);
        self.overheard.start_over();
    }
}
