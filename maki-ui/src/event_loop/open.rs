//! Opens sessions for the tabs: what the user or a plugin goes to, and the session of a tab
//! again whose host ended.

use std::collections::VecDeque;
use std::future::{Future, pending};
use std::mem;
use std::sync::Arc;
use std::time::Duration;

use color_eyre::Result;
use maki_lua::agent_autocmd::HostEvent;
use maki_protocol::{
    ApiError, Draft, HostLink, LinkState, OpenSession as HostedSession, SessionApi, SessionId,
    SessionInfo, SessionView, StartConfig, UiAnswer, UiCallId,
};
use maki_storage::id::{MakiId, MakiIdParseError};
use maki_storage::model::{persist_model, push_recent};
use tokio::time::{sleep, timeout};
use tokio_util::task::AbortOnDropHandle;
use tracing::debug;

use super::models::resolve_model;
use super::tab::{Behind, Tab, why_over};
use super::{AGENT_SHUTDOWN_TIMEOUT, EventLoop, SessionStatus, answered};
use crate::agent::{RemoteTab, TabQueue, is_refused};
use crate::app::next::STAYED_MSG;
use crate::app::session::policy;
use crate::app::{App, Client};
use crate::components::ExitRequest;
use crate::components::keybindings::key;
use crate::reopen::{Lives, renew};
use crate::{InputLeft, OpenedTab, TabLeft};

const FORKED_MSG: &str = "Forked, {key} to switch back";
const OPENING_MSG: &str = "Opening a session...";
const NO_NEXT: &str = "no other session";

/// How often the next host is asked for the session of one that ended. The process before may
/// still hold it, or have yet to store it, for some seconds.
const REOPEN_TRIES: u32 = 10;
const REOPEN_PAUSE: Duration = Duration::from_secs(1);

/// How long a `/new` or a `/fork` waits for a setting picked right before it.
const SETTINGS_WAIT: Duration = Duration::from_secs(3);
pub(super) const NOT_REOPENED: &str = "the host could not open it again";
const RENEWING: &str = "Asking the host to start anew...";
const ONE_TAB_MSG: &str = "all tabs share the host of this folder, so /cd works with one tab only";
const BACK_ON: &str = "Back on";

/// The way to a session, and the session as its host told it.
pub(super) type OnHost = (RemoteTab, SessionView, SessionInfo);

pub(super) type OpenedThere = Result<OnHost, ApiError>;

/// The tab on a session that the next host has, and what the user has to hear of that.
pub(super) type Reopened = Result<(FirstTab, Option<String>), ApiError>;

/// What the user has to hear of a `/reload` or `/trust` on another host.
pub(super) type Renewal = Result<Option<String>, ApiError>;

/// Everything needed to put a tab on a session.
pub(super) struct SpawnCtx {
    pub(super) client: Client,
    /// The host of all tabs, for what is of no session and to open another one.
    pub(super) api: Arc<dyn SessionApi>,
    /// The way to it.
    pub(super) way: Arc<dyn HostLink>,
    /// The user was told that it is out of reach.
    pub(super) is_away: bool,
}

impl SpawnCtx {
    /// A tab on a session that a request opened.
    pub(super) fn tab_on(&self, on_host: OnHost) -> Tab {
        self.first_tab(FirstTab {
            on_host,
            draft: None,
            waiting: Vec::new(),
            input: None,
            lives: Lives::default(),
        })
    }

    pub(super) fn first_tab(&self, first: FirstTab) -> Tab {
        let (app, end) = first.seat(self.client.clone());
        Tab::new(app, end)
    }

    /// Has the host open what `request` says for the tab on `queue`. A setting the user picked
    /// right before goes first. The request names none that he took back, and could overtake it.
    pub(super) fn opens(
        &self,
        queue: &TabQueue,
        request: HostedSession,
    ) -> impl Future<Output = OpenedThere> + use<> {
        let (api, way) = (Arc::clone(&self.api), Arc::clone(&self.way));
        let heard = queue.when_settings_heard();
        async move {
            if let Some(heard) = heard {
                let _ = timeout(SETTINGS_WAIT, heard).await;
            }
            open_there(api, way, request).await
        }
    }

    /// The session of `tab` ended, or its host did.
    pub(super) fn end_if_lost(&self, tab: &mut Tab) {
        if !tab.has_ended() || tab.app.is_over() {
            return;
        }
        if !tab.end.starts_over() {
            let Client { host, link, .. } = &self.client;
            let why = why_over(host.as_deref(), &link.borrow(), tab.end.why_over());
            tab.take_undelivered();
            tab.app.lose_session(why);
        } else if !tab.app.is_awaiting_next() {
            // The user may be on his way to another one, which takes the tab or leaves it.
            tab.reopen(Arc::clone(&self.api), Arc::clone(&self.way));
        }
    }

    /// The host of `tab` ended, and the next one answered for its session. The tab is on that
    /// again, or keeps its chat and its box and says why not.
    pub(super) fn finish_reopening(&self, tab: &mut Tab, reopened: Option<Reopened>) {
        let why = match reopened {
            Some(Ok((first, notice))) => {
                // The next app recalls it.
                tab.app.save_input_history();
                let client = self.client.clone();
                let lives = first.lives;
                let (app, end) = first.take_over(client, &mut tab.app);
                let next = Tab {
                    lives,
                    ..Tab::new(app, end)
                };
                let before = mem::replace(tab, next);
                return tab.tell_lost(notice.into_iter().chain(before.unsent));
            }
            None | Some(Err(ApiError::Ended { .. } | ApiError::NotFound { .. })) => {
                NOT_REOPENED.to_owned()
            }
            Some(Err(error)) => error.describe(&self.api.info()),
        };
        let Client { host, link, .. } = &self.client;
        let why = why_over(host.as_deref(), &link.borrow(), Some(&why));
        let unrun = tab.app.take_unrun();
        tab.app.take_back(unrun);
        tab.app.lose_session(why);
    }

    /// What the host is to switch to, as the user picked `spec`. Kept for the next `maki` only
    /// if the host is in this process, as no other one has the models of this machine.
    pub(super) fn pick_model(&self, spec: String) -> Result<String, String> {
        let Some(own) = &self.client.own_host else {
            return Ok(spec);
        };
        let model = resolve_model(&own.model_policy, &spec)?.spec();
        let memory = &self.client.picker_memory;
        memory.record_recent(&spec, &own.model_policy);
        let picked = model.clone();
        self.client.state_writer.persist(move |dir| {
            persist_model(dir, &picked);
            push_recent(dir, &spec);
        });
        Ok(model)
    }
}

/// A tab the UI starts with, or that takes the place of one whose host ended.
pub(crate) struct FirstTab {
    pub(super) on_host: OnHost,
    pub(super) draft: Option<Draft>,
    pub(super) waiting: Vec<String>,
    pub(super) input: Option<InputLeft>,
    pub(super) lives: Lives,
}

impl FirstTab {
    pub(crate) async fn open(
        host: Arc<dyn SessionApi>,
        way: Arc<dyn HostLink>,
        opened: OpenedTab,
    ) -> Result<Self, ApiError> {
        let OpenedTab {
            session,
            draft,
            waiting,
            input,
        } = opened;
        Ok(Self {
            on_host: subscribe(host, way, session).await?,
            draft,
            waiting,
            input,
            lives: Lives::default(),
        })
    }

    pub(crate) fn seat(self, client: Client) -> (App, RemoteTab) {
        let (tab, view, SessionInfo { cwd, .. }) = self.on_host;
        let mut app = tab.app(&cwd, view, client);
        // A yolo goes along to the next session only once the tab knows that none is a deny.
        tab.queue.read_permission_rules();
        if let Some(Draft { text, writers }) = self.draft {
            app.restore_input(&text, writers);
        }
        if let Some(input) = self.input {
            app.go_on_from(input.without(&self.waiting));
        }
        app.send_waiting(&self.waiting);
        (app, tab)
    }

    /// In the place of the tab of `before`, whose host ended.
    pub(crate) fn take_over(self, client: Client, before: &mut App) -> (App, RemoteTab) {
        let (mut app, tab) = self.seat(client);
        let unrun = before.take_unrun();
        app.take_over(before, unrun);
        (app, tab)
    }

    /// There is no screen to show it on.
    pub(crate) async fn leave(self) {
        let (tab, told, _) = self.on_host;
        tab.leave(told).await;
    }
}

pub(super) struct Opening {
    /// The tab that asked.
    pub(super) from: MakiId,
    pub(super) place: Place,
    pub(super) draft: Option<String>,
    /// A plugin wants the user there, and waits to hear how that went.
    pub(super) call: Option<UiCallId>,
    pub(super) task: Option<AbortOnDropHandle<OpenedThere>>,
}

/// Where a session comes up.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Place {
    /// In place of one that is done.
    New,
    /// Beside the one it came from.
    Fork,
    /// In place of a blank one, as the user picked it.
    Picked,
    /// In a tab behind the one on screen.
    Behind,
}

impl Place {
    pub(super) fn of(request: &HostedSession, focus: bool) -> Self {
        match request {
            _ if !focus => Self::Behind,
            HostedSession::New { .. } => Self::New,
            HostedSession::Fork { .. } => Self::Fork,
            HostedSession::Resume { .. } => Self::Picked,
        }
    }

    /// Whether the tab of `app` goes for the session. One that works always stays, as nothing
    /// may run where nobody sees it.
    pub(super) fn takes(self, app: &App) -> bool {
        let is_idle = SessionStatus::of(app) == SessionStatus::Idle;
        match self {
            Self::New => is_idle,
            Self::Picked => is_idle && app.is_blank(),
            Self::Fork | Self::Behind => false,
        }
    }
}

/// The oldest session the host opens, or never, while none is asked for.
pub(super) async fn opened_there(openings: &mut VecDeque<Opening>) -> Option<OpenedThere> {
    match openings.front_mut() {
        Some(opening) => answered(&mut opening.task).await,
        None => pending().await,
    }
}

/// Opens what `request` says on `host`, and a tab on it.
pub(super) async fn open_there(
    host: Arc<dyn SessionApi>,
    way: Arc<dyn HostLink>,
    request: HostedSession,
) -> OpenedThere {
    let info = host.open(request).await?;
    subscribe(host, way, info).await
}

pub(super) async fn subscribe(
    host: Arc<dyn SessionApi>,
    way: Arc<dyn HostLink>,
    info: SessionInfo,
) -> OpenedThere {
    let (tab, view) = RemoteTab::open(host, way, info.id.clone()).await?;
    Ok((tab, view, info))
}

/// The session of `left` on the next host, as its own ended, the last of those with these
/// `lives`. Fails with what ends the tab.
pub(crate) async fn open_again(
    host: Arc<dyn SessionApi>,
    way: Arc<dyn HostLink>,
    left: TabLeft,
    mut lives: Lives,
) -> Reopened {
    lives.end()?;
    let mut tries = 0;
    loop {
        lives.begin();
        let error = match try_again(&host, &way, &left).await {
            Ok((first, notice)) => return Ok((FirstTab { lives, ..first }, notice)),
            Err(error) => error,
        };
        if is_refused(&*way, &error) {
            return Err(error);
        }
        match &error {
            // One of the link, and of a host on its way down, passes.
            ApiError::Transport { .. } => lives.end()?,
            _ => tries += 1,
        }
        if tries == REOPEN_TRIES {
            return Err(error);
        }
        debug!(%error, "the host did not open the session again yet");
        sleep(REOPEN_PAUSE).await;
    }
}

async fn try_again(
    host: &Arc<dyn SessionApi>,
    way: &Arc<dyn HostLink>,
    left: &TabLeft,
) -> Reopened {
    let resumed = host.open(left.resume()).await;
    let (opened, notice) = left.reopened(&**host, resumed).await?;
    let first = FirstTab::open(Arc::clone(host), Arc::clone(way), opened).await?;
    Ok((first, notice))
}

fn parse_session_id(id: &str) -> Result<MakiId, String> {
    id.parse().map_err(|e: MakiIdParseError| e.to_string())
}

fn refused_by_user() -> UiAnswer {
    let why = STAYED_MSG.to_owned();
    UiAnswer::Refused { why }
}

impl EventLoop<'_> {
    /// What becomes of it is in [`Self::finish_open_there`].
    pub(super) fn open_there(
        &mut self,
        idx: usize,
        request: HostedSession,
        place: Place,
        draft: Option<String>,
        call: Option<UiCallId>,
    ) {
        let queue = &self.sessions[idx].end.queue;
        let opening = tokio::spawn(self.ctx.opens(queue, request));
        let app = &mut self.sessions[idx].app;
        if place != Place::Behind {
            app.awaits_next();
            app.flash(OPENING_MSG.into());
        }
        self.openings.push_back(Opening {
            from: app.state.id,
            place,
            draft,
            call,
            task: Some(AbortOnDropHandle::new(opening)),
        });
    }

    pub(super) fn finish_open_there(&mut self, opened: Option<OpenedThere>) {
        let Some(opening) = self.openings.pop_front() else {
            return;
        };
        let from = self.position(opening.from);
        if let Some(from) = from {
            self.sessions[from].app.save_input_history();
        }
        let opened = match opened {
            Some(Ok(on_host)) => Ok(self.ctx.tab_on(on_host)),
            Some(Err(error)) => Err(error.describe(&self.ctx.api.info())),
            None => Err(NO_NEXT.to_owned()),
        };
        let is_behind = opening.place == Place::Behind;
        let waits = from.filter(|from| {
            let app = &self.sessions[*from].app;
            !is_behind && app.is_awaiting_next()
        });
        let is_wanted = is_behind || waits.is_some();
        if let (Some(from), Some(call)) = (from, opening.call) {
            let app = &self.sessions[from].app;
            match &opened {
                Ok(_) if is_wanted => self.answer_opened(from, call, !is_behind),
                Ok(_) => app.answer_call(call, refused_by_user()),
                Err(why) => app.answer_call(call, UiAnswer::Refused { why: why.clone() }),
            }
        }
        match (opened, waits) {
            (Ok(next), Some(from)) => self.go_to(from, next, opening.place, opening.draft),
            (Ok(next), None) if is_wanted && self.position(next.id()).is_none() => {
                self.push_runtime(next);
            }
            // The user took it back as it came, or has a tab on it by now.
            (Ok(next), None) => self.leave_tab(next),
            (Err(why), Some(from)) => self.sessions[from].app.no_next(why),
            (Err(_), None) => {}
        }
    }

    /// The user goes on from the tab `from` in `next`, with what he typed for it meanwhile.
    fn go_to(&mut self, from: usize, mut next: Tab, place: Place, draft: Option<String>) {
        let known = self.position(next.id());
        let app = &mut self.sessions[from].app;
        let mut typed = app.take_typed();
        let takes = known.is_none() && place.takes(app);
        if takes {
            app.hand_typeahead_to(&mut next.app);
        }
        if takes && place == Place::New {
            app.hand_on_draft(&mut typed);
        }
        let app = match known {
            Some(at) => &mut self.sessions[at].app,
            None => &mut next.app,
        };
        let actions = app.go_on_with(draft, typed);
        let at = match known {
            Some(at) => {
                self.leave_tab(next);
                at
            }
            None if takes => {
                let left = mem::replace(&mut self.sessions[from], next);
                if place == Place::New {
                    left.app.fire_session_event(HostEvent::SessionReset {});
                }
                self.leave_tab(left);
                from
            }
            None => self.push_runtime(next),
        };
        self.set_focused(at);
        let app = self.focused_app();
        if place == Place::Fork {
            app.flash(FORKED_MSG.replace("{key}", key::SESSIONS.label));
        }
        if place != Place::Picked {
            let id = app.state.id.to_string();
            (self.on_started)(&id);
        }
        self.dispatch(at, actions);
    }

    /// The user goes on, and hears once the host does what never got there.
    fn leave_tab(&mut self, rt: Tab) {
        let (_, leaving) = rt.leave(Behind::Nobody);
        let tell = self.warn_tx.clone();
        self.left.push(tokio::spawn(async move {
            let notes = leaving.await;
            for note in &notes {
                let _ = tell.send(note.clone());
            }
            notes
        }));
    }

    /// Goes where a plugin wants the user, or has the session in a tab behind.
    pub(super) fn open_for_plugin(
        &mut self,
        idx: usize,
        call: UiCallId,
        session: SessionId,
        focus: bool,
    ) {
        let app = &mut self.sessions[idx].app;
        let id = match parse_session_id(&session.0) {
            Ok(id) => id,
            Err(why) => return app.answer_call(call, UiAnswer::Refused { why }),
        };
        if let Some(at) = self.position(id) {
            self.answer_opened(idx, call, focus);
            if focus {
                self.set_focused(at);
            }
            return;
        }
        let app = &mut self.sessions[idx].app;
        if let Some(why) = app.cannot_open().filter(|_| focus) {
            let why = why.to_owned();
            return app.answer_call(call, UiAnswer::Refused { why });
        }
        let request = HostedSession::Resume {
            id: session,
            cwd: None,
            policy: policy(),
            config: StartConfig::default(),
            mcp_servers: Vec::new(),
        };
        let place = Place::of(&request, focus);
        self.open_there(idx, request, place, None, Some(call));
    }

    /// The session is there. The user goes to it from the one that asked, so that one hears
    /// first that he looks away.
    fn answer_opened(&mut self, from: usize, call: UiCallId, focus: bool) {
        let app = &mut self.sessions[from].app;
        if focus {
            app.looks_at(None);
        }
        app.answer_call(call, UiAnswer::Done);
    }

    /// The user took the `/new` back, or its tab is gone.
    pub(super) fn drop_unwanted_opening(&mut self) {
        let is_wanted = |opening: &Opening| {
            let from = self.sessions.iter().find(|rt| rt.id() == opening.from);
            opening.place == Place::Behind || from.is_some_and(|rt| rt.app.is_awaiting_next())
        };
        let unwanted = self.openings.iter().position(|it| !is_wanted(it));
        let unwanted = unwanted.and_then(|at| self.openings.remove(at));
        let Some(Opening {
            from, call, task, ..
        }) = unwanted
        else {
            return;
        };
        if let (Some(from), Some(call)) = (self.position(from), call) {
            let app = &self.sessions[from].app;
            app.answer_call(call, refused_by_user());
        }
        // The host may have opened it by now, and would keep it for nobody.
        self.left.push(tokio::spawn(async move {
            if let Some(task) = task
                && let Ok(Ok(Ok((tab, told, _)))) = timeout(AGENT_SHUTDOWN_TIMEOUT, task).await
            {
                tab.leave(told).await;
            }
            Vec::new()
        }));
    }

    /// The tabs whose sessions ended, or whose host did.
    pub(super) fn end_lost_sessions(&mut self) {
        for rt in &mut self.sessions {
            self.ctx.end_if_lost(rt);
        }
    }

    /// Each tab has its session opened again once the host is gone, as if that had crashed.
    pub(super) fn renew_host(&mut self, idx: usize, trusts: bool) {
        for rt in &mut self.sessions {
            rt.lives = Lives::default();
        }
        let app = &mut self.sessions[idx].app;
        let session = trusts.then(|| SessionId(app.state.id.to_string()));
        app.flash(RENEWING.into());
        let renewal = tokio::spawn(renew(Arc::clone(&self.ctx.api), session));
        self.renewal = Some(AbortOnDropHandle::new(renewal));
    }

    /// In the chat, as it can be long and a flash is gone too soon.
    pub(super) fn finish_renewal(&mut self, renewed: Option<Renewal>) {
        let said = match renewed {
            Some(Ok(said)) => said,
            Some(Err(error)) => Some(error.describe(&self.ctx.api.info())),
            None => None,
        };
        if let Some(said) = said {
            self.focused_app().show_notice(said);
        }
    }

    /// Any other tab would be left without a host, or keep one that the next dial lets go of.
    pub(super) fn move_there(&mut self, idx: usize, folder: String) {
        let is_alone = self.sessions.len() == 1 && self.openings.is_empty();
        let app = &mut self.sessions[idx].app;
        if !is_alone {
            return app.flash(ONE_TAB_MSG.into());
        }
        app.quit_with(ExitRequest::Redial(Some(folder)));
    }

    pub(super) fn note_link(&mut self) {
        let Some(host) = &self.ctx.client.host else {
            return;
        };
        let back = format!("{BACK_ON} {host}");
        let is_up = *self.ctx.client.link.borrow_and_update() == LinkState::Up;
        if is_up && mem::take(&mut self.ctx.is_away) {
            self.focused_app().flash(back);
        } else {
            self.ctx.is_away = !is_up;
        }
    }
}
