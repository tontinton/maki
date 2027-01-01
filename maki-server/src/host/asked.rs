//! What plugins ask, from the one queue all of it comes by. [`route`] hands what shows
//! something to its session. What asks something is answered in a task of its own, so nothing
//! behind it waits for a disk, a provider or a client: a read runs on the driver of the
//! session, a change is the command a client would send, and three things are asked of a client.

use std::fs;
use std::future::Future;
use std::io::ErrorKind;
use std::mem;
use std::path::{Path, PathBuf, absolute};
use std::sync::{Arc, Weak};

use maki_agent::Transcript;
use maki_agent::agent::SessionExport;
use maki_agent::session::{StoredSession, store_new};
use maki_agent::tools::MAIN_TASK_ID;
use maki_lua::session_snapshot::{MODE_BUILD, MODE_PLAN};
use maki_lua::{
    ModelRequest, NO_UI_ERR, PlanRequest, SessionRequest, SessionSnapshot, TaskRequest, UiAction,
    UiReply, fetch_provider_usage,
};
use maki_protocol::{
    ApiError, BackgroundMode, Command, CommandKey, ConfigChange, ExcludedTools, Mode, OpenSession,
    Policy, PromptInput, QuestionMode, SessionApi, SessionId, StartConfig, SubscriptionId, Task,
    UiAnswer, UiAsk, UiCallId,
};
use maki_providers::Timeouts;
use maki_storage::StateDir;
use maki_storage::id::MakiId;
use maki_storage::model::{persist_model, persist_thinking, push_recent};
use maki_storage::sessions::{SessionClaim, SessionError};
use serde_json::json;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, WeakUnboundedSender};
use tokio::sync::oneshot;
use tokio::task;

use super::driver::Driver;
use super::{
    Hosted, Hosting, LocalHost, Request, answered, blocking, mint, session_ref, stored_title,
};
use crate::persist::retitle_unopened;
use crate::services::quota;

const NOT_LIVE: &str = "session not live";
const NOBODY_LOOKS: &str = "no session is on screen";
pub(super) const DELETES_FOCUSED: &str = "cannot delete the focused session";
const STARTED: &str = "started";
const QUEUED: &str = "queued";
const BLANK_PROMPT: &str = "text must not be blank";
const UNKNOWN_MODE: &str = "unknown mode; expected \"build\" or \"plan\"";
const NO_FAST: &str = "Fast mode needs Anthropic Opus 4.6+ with an API key, or an eligible Codex model with a ChatGPT subscription";
const NOT_RUNNING: &str = "task is not running: ";
/// What a plugin reads for an editor nobody opened, or whose text is not in the file.
const NOT_EDITED: i32 = -1;
/// An edited file crosses the wire whole, twice.
const MAX_BYTES: u64 = 1024 * 1024;
const NO_FILE: &str = "it is no file";
const TOO_LARGE: &str = "it is too large to edit elsewhere";
const NO_TEXT: &str = "it is no UTF-8 text";
pub(super) const CHANGED_SINCE: &str = "the file changed since it was opened";

/// Ends with the plugins or the host. Whoever asks then hears at once that nobody answers.
///
/// Plugins load before the first tab is there. So on a host of tabs, what is about the
/// session on screen waits until there is one.
pub(super) async fn route(
    mut shown: UnboundedReceiver<UiAction>,
    host: Weak<Hosting>,
    direct: Option<UnboundedSender<UiAction>>,
) {
    let Some(mut looked_at) = host.upgrade().map(|it| it.registry.looked_at.subscribe()) else {
        return;
    };
    let mut early = Vec::new();
    loop {
        let actions = tokio::select! {
            biased;
            Ok(()) = looked_at.changed(), if !early.is_empty() => mem::take(&mut early),
            action = shown.recv() => match action {
                Some(action) => vec![action],
                None => return,
            },
        };
        for action in actions {
            let Some(host) = host.upgrade() else {
                return;
            };
            let is_early = host.params.is_tui && host.registry.looked_at().is_none();
            if is_early && is_for_the_screen(&action) {
                early.push(action);
                continue;
            }
            // One nobody takes is dropped, and the plugin reads an error for that.
            if let Some(action) = LocalHost(host).take(action)
                && let Some(direct) = &direct
            {
                let _ = direct.send(action);
            }
        }
    }
}

/// Whether it names no session, and so means the one on screen.
fn is_for_the_screen(action: &UiAction) -> bool {
    matches!(
        action,
        UiAction::OpenWin { session: None, .. }
            | UiAction::OpenPick { session: None, .. }
            | UiAction::FlashFor { session: None, .. }
            | UiAction::Session { session: None, .. }
            | UiAction::Model { session: None, .. }
            | UiAction::Task { session: None, .. }
            | UiAction::Plan { session: None, .. }
            | UiAction::OpenEditor { session: None, .. }
            | UiAction::ProviderUsage { .. }
    )
}

/// Whom the code of a plugin runs for.
pub(super) struct Asker {
    pub(super) session: Option<MakiId>,
    pub(super) client: Option<Arc<str>>,
}

impl Asker {
    /// The session a request names goes ahead of the one it came from.
    fn about(self, named: Option<&str>) -> Result<Self, String> {
        let named = named.map(parsed).transpose()?;
        Ok(Self {
            session: named.or(self.session),
            ..self
        })
    }
}

fn parsed(id: &str) -> Result<MakiId, String> {
    id.parse::<MakiId>().map_err(said)
}

fn said(error: impl ToString) -> String {
    error.to_string()
}

fn answer<T: Send + 'static>(
    reply_tx: oneshot::Sender<T>,
    reply: impl Future<Output = T> + Send + 'static,
) {
    tokio::spawn(async move {
        let _ = reply_tx.send(reply.await);
    });
}

impl LocalHost {
    /// Hands back what is about the input box, the terminal or a command of the UI in this
    /// process.
    fn take(self, action: UiAction) -> Option<UiAction> {
        let looked_at = self.registry.looked_at();
        let asker = |session: Option<MakiId>, client| Asker {
            session: session.or(looked_at),
            client,
        };
        match action {
            UiAction::OpenWin { session, .. }
            | UiAction::OpenPick { session, .. }
            | UiAction::FlashFor { session, .. } => self.show(&asker(session, None), action),
            UiAction::CommandDone { session, .. } => {
                self.show(&asker(Some(session), None), action);
            }
            UiAction::Session {
                session,
                client,
                req,
                reply_tx,
            } => answer(reply_tx, self.session(asker(session, client), req)),
            UiAction::Model {
                session,
                client,
                req,
                reply_tx,
            } => answer(reply_tx, self.model(asker(session, client), req)),
            UiAction::Task {
                session,
                client,
                req,
                reply_tx,
            } => answer(reply_tx, self.task(asker(session, client), req)),
            UiAction::Plan {
                session,
                req,
                reply_tx,
            } => answer(reply_tx, self.plan(asker(session, None), req)),
            UiAction::ExportSession { id, reply_tx } => {
                answer(reply_tx, self.export(asker(Some(id), None)));
            }
            UiAction::ProviderUsage { slug, reply_tx } => answer(reply_tx, self.usage(slug)),
            UiAction::OpenEditor {
                session,
                client,
                path,
                reply_tx,
            } => answer(reply_tx, self.edit_for(asker(session, client), path)),
            action => return Some(action),
        }
        None
    }

    /// For a process that runs one session and has no UI: a plugin that names none means
    /// `session`.
    pub fn runs_only(&self, session: &SessionId) {
        if let Ok(session) = session_ref(session) {
            self.registry.looked_at.send_replace(Some(session.id()));
        }
    }

    /// Why an ask about the session on screen has no answer.
    fn nobody_looks(&self) -> &'static str {
        match self.plugins {
            Some(_) => NOBODY_LOOKS,
            None => NO_UI_ERR,
        }
    }

    /// One of a session that is not live is dropped, and a window then reads as closed.
    fn show(&self, asker: &Asker, action: UiAction) {
        if let Ok(hosted) = self.live_of(asker) {
            let _ = hosted.requests.send(Request::Shown(Box::new(action)));
        }
    }

    fn live_of(&self, asker: &Asker) -> Result<Hosted, String> {
        let id = asker.session.ok_or_else(|| self.nobody_looks())?;
        self.registry.find(id).ok_or_else(|| NOT_LIVE.into())
    }

    /// A read of the live session, which has all that the plugin may ask about by then.
    pub(super) async fn look<T: Send + 'static>(
        &self,
        asker: &Asker,
        look: impl FnOnce(&Driver) -> T + Send + 'static,
    ) -> Result<T, String> {
        let hosted = self.live_of(asker)?;
        drop(hosted.passing.lock().await);
        hosted.look(&hosted.name, look).await.map_err(said)
    }

    /// A change, as a client sends it.
    async fn act(&self, asker: &Asker, command: Command) -> UiReply {
        let on_its_way = self.commands.acquire().await;
        let hosted = self.live_of(asker)?;
        let session = &hosted.name;
        // The client is one of the session it asked from, and the plugin can name another.
        let client = asker.client.as_deref().map(|id| SubscriptionId(id.into()));
        let is_its = |client: &SubscriptionId| self.subscription(client).as_ref() == Ok(session);
        let by = client.filter(is_its);
        let by = by.unwrap_or_else(SubscriptionId::plugins);
        let acked = hosted.take(session, by, CommandKey(mint()), command).await;
        let acked = acked.map_err(said)?;
        drop(on_its_way);
        let acked = answered(&hosted.requests, acked, session).await.flatten();
        acked.map(|_| json!(true)).map_err(said)
    }

    async fn configure(&self, asker: &Asker, change: ConfigChange) -> UiReply {
        self.act(asker, Command::Config { change }).await
    }

    fn ask(
        &self,
        asker: &Asker,
        ask: UiAsk,
    ) -> Result<oneshot::Receiver<(UiCallId, UiAnswer)>, String> {
        let hosted = self.live_of(asker)?;
        let to = asker.client.as_deref().map(|id| SubscriptionId(id.into()));
        let (reply, answer) = oneshot::channel();
        let _ = hosted.requests.send(Request::Ask { to, ask, reply });
        Ok(answer)
    }

    /// Has a client show something. It can take its time, and a host that ends must not wait
    /// for it.
    async fn have(self, asker: &Asker, ask: UiAsk) -> UiReply {
        let answer = self.ask(asker, ask)?;
        drop(self);
        match answer.await.map_err(|_| NO_UI_ERR)? {
            (_, UiAnswer::Refused { why }) => Err(why),
            _ => Ok(json!(true)),
        }
    }

    async fn session(self, asker: Asker, req: SessionRequest) -> UiReply {
        match req {
            SessionRequest::Current => {
                let current = asker.session.ok_or_else(|| self.nobody_looks())?;
                Ok(json!(current))
            }
            SessionRequest::List => {
                let folder = self.look(&asker, Driver::folder).await?;
                let storage = self.params.storage.clone();
                let list = move || StoredSession::list(&folder.to_string_lossy(), &storage);
                let listed = blocking(list).await.map_err(said)?;
                serde_json::to_value(listed.map_err(said)?).map_err(said)
            }
            SessionRequest::Live => {
                // In the order they were made.
                let mut ids = self.registry.live();
                ids.sort_unstable();
                let mut listed = Vec::with_capacity(ids.len());
                for id in ids {
                    let live = Asker {
                        session: Some(id),
                        client: None,
                    };
                    listed.extend(self.look(&live, Driver::listed).await.ok());
                }
                Ok(listed.into())
            }
            SessionRequest::New {
                transcript,
                prompt,
                focus,
            } => self.create(asker, *transcript, prompt, focus).await,
            SessionRequest::Focus { id } => {
                let session = self.registry.name_of(parsed(&id)?);
                let focus = true;
                self.have(&asker, UiAsk::OpenSession { session, focus })
                    .await
            }
            SessionRequest::Delete { id } => {
                let asker = asker.about(Some(&id))?;
                if self.look(&asker, Driver::is_looked_at).await == Ok(true) {
                    return Err(DELETES_FOCUSED.into());
                }
                match self.delete(self.registry.name_of(parsed(&id)?)).await {
                    // One that is gone already is as gone as the plugin wants it.
                    Ok(()) | Err(ApiError::NotFound { .. }) => Ok(json!(true)),
                    Err(why) => Err(said(why)),
                }
            }
            SessionRequest::Read { id } => {
                let asker = asker.about(id.as_deref())?;
                if self.live_of(&asker).is_ok() {
                    return self.look(&asker, Driver::snapshot).await?;
                }
                let id = asker.session.ok_or_else(|| self.nobody_looks())?;
                let stored = SessionSnapshot::unhosted(id, self.params.storage.clone());
                serde_json::to_value(stored.await?).map_err(said)
            }
            SessionRequest::Prompt { id, text } => {
                let asker = asker.about(id.as_deref())?;
                self.prompt(&asker, text).await
            }
            SessionRequest::SetMode { id, mode } => {
                let asker = asker.about(id.as_deref())?;
                let (now, plan) = self.look(&asker, Driver::plan).await?;
                let next = match mode.as_str() {
                    MODE_BUILD => Mode::Build,
                    // It goes on with the plan the session has.
                    MODE_PLAN => Mode::Plan {
                        path: plan.map(|plan| plan.path),
                    },
                    other => return Err(format!("{UNKNOWN_MODE}, got {other:?}")),
                };
                if now == mode {
                    return Ok(json!(true));
                }
                self.configure(&asker, ConfigChange::Mode { mode: next })
                    .await
            }
            SessionRequest::SetTitle { id, title } => {
                let (id, asker) = (parsed(&id)?, asker.about(Some(&id))?);
                if self.live_of(&asker).is_ok() {
                    return self.act(&asker, Command::SetTitle { title }).await;
                }
                let (title, storage) = (stored_title(&title)?, self.params.storage.clone());
                let renamed = blocking(move || retitle_unopened(id, title, &storage)).await;
                renamed.map_err(said)?.map_err(said)?;
                Ok(json!(true))
            }
        }
    }

    async fn prompt(&self, asker: &Asker, text: String) -> UiReply {
        if text.trim().is_empty() {
            return Err(BLANK_PROMPT.into());
        }
        let starts = self.look(asker, Driver::is_free).await?;
        let images = Vec::new();
        let input = PromptInput { text, images };
        // No client typed it, so each shows it as a plugin's and can stop it.
        let nobody = Asker {
            client: None,
            ..*asker
        };
        self.act(&nobody, Command::Prompt { input }).await?;
        Ok(json!(if starts { STARTED } else { QUEUED }))
    }

    async fn stored(&self, asker: &Asker) -> Result<StoredSession, String> {
        let id = asker.session.ok_or(NOBODY_LOOKS)?;
        let storage = self.params.storage.clone();
        let read = blocking(move || StoredSession::read_only(id, &storage)).await;
        read.map_err(said)?.map_err(said)
    }

    async fn export(self, asker: Asker) -> Result<SessionExport, String> {
        if self.live_of(&asker).is_ok() {
            return self.look(&asker, Driver::export).await?;
        }
        self.stored(&asker).await.map(SessionExport::stored)
    }

    async fn model(self, asker: Asker, req: ModelRequest) -> UiReply {
        let (spec, thinking, fast, context_window) = match req {
            ModelRequest::Get => return self.look(&asker, Driver::model_state).await?,
            ModelRequest::Available => {
                let models = self.look(&asker, |session| session.view().models.clone());
                let models = models.await?;
                return Ok(models
                    .models
                    .iter()
                    .map(|model| json!(model.spec))
                    .collect());
            }
            ModelRequest::Set {
                spec,
                thinking,
                fast,
                context_window,
            } => (spec, thinking, fast, context_window),
        };
        if let Some(spec) = spec {
            let model = spec.clone();
            self.configure(&asker, ConfigChange::Model { model })
                .await?;
            self.remember(move |dir| {
                persist_model(dir, &spec);
                push_recent(dir, &spec);
            });
        }
        if let Some(level) = thinking {
            let picked = self.look(&asker, move |session| session.thinking(&level));
            let picked = picked.await??;
            let thinking = Some(picked.to_string());
            self.configure(&asker, ConfigChange::Thinking { thinking })
                .await?;
            self.remember(move |dir| persist_thinking(dir, picked));
        }
        if let Some(on) = fast {
            if on && !self.look(&asker, Driver::model).await??.may_have_fast() {
                return Err(NO_FAST.into());
            }
            self.configure(&asker, ConfigChange::Fast { on }).await?;
        }
        if let Some(tokens) = context_window {
            self.configure(&asker, ConfigChange::ContextWindow { tokens })
                .await?;
        }
        self.look(&asker, Driver::model_state).await?
    }

    /// The clients are in this process, and so are their files.
    fn is_here(&self) -> bool {
        self.params.settings.folder.is_none()
    }

    /// The next maki of this user starts with what a plugin picked, as with what he picks. A
    /// client elsewhere keeps its own.
    fn remember(&self, write: impl FnOnce(&StateDir) + Send + 'static) {
        if self.is_here() {
            let dir = self.params.storage.clone();
            task::spawn_blocking(move || write(&dir));
        }
    }

    async fn task(self, asker: Asker, req: TaskRequest) -> UiReply {
        match req {
            TaskRequest::List => {
                let client = asker.client.clone();
                let list = move |session: &Driver| session.tasks_for(client.as_deref());
                self.look(&asker, list).await
            }
            TaskRequest::Focus { id } => {
                if id != MAIN_TASK_ID {
                    self.task_of(&asker, &id).await?;
                }
                self.have(&asker, UiAsk::ShowTask { task: id }).await
            }
            TaskRequest::Remove { id } => {
                let Task { call, part, .. } = self.task_of(&asker, &id).await?;
                self.act(&asker, Command::TaskForget { call, part }).await
            }
            TaskRequest::Stop { id, session } => {
                // The one its row came from.
                let asker = asker.about(Some(&session))?;
                let Task { call, status, .. } = self.task_of(&asker, &id).await?;
                // A part that ended would take the call around it along.
                if !status.is_live() {
                    return Err(format!("{NOT_RUNNING}{id}"));
                }
                self.act(&asker, Command::TaskStop { call }).await
            }
        }
    }

    async fn task_of(&self, asker: &Asker, id: &str) -> Result<Task, String> {
        let id = id.to_owned();
        self.look(asker, move |session| session.task(&id)).await?
    }

    async fn plan(self, asker: Asker, PlanRequest::Read { session }: PlanRequest) -> UiReply {
        let asker = asker.about(session.as_deref())?;
        let (mode, plan) = self.look(&asker, Driver::plan).await?;
        let read = blocking(move || {
            let shown = plan.as_ref().filter(|plan| plan.shown);
            json!({
                "mode": mode,
                "path": plan.as_ref().map(|plan| plan.path.display().to_string()),
                "ready": shown.is_some(),
                "content": shown.and_then(|plan| fs::read_to_string(&plan.path).ok()),
            })
        });
        read.await.map_err(said)
    }

    async fn usage(self, slug: String) -> UiReply {
        let live = self.registry.live();
        let provider = quota::provider(&live, &slug, Timeouts::default()).await?;
        fetch_provider_usage(provider.as_ref(), &slug).await
    }

    async fn edit_for(self, asker: Asker, path: PathBuf) -> i32 {
        let Ok(hosted) = self.live_of(&asker) else {
            return NOT_EDITED;
        };
        let (requests, is_here) = (hosted.requests.downgrade(), self.is_here());
        drop((hosted, self));
        edit(asker, requests, is_here, path).await
    }

    /// Every new session starts from its file, so all that the document and the session it
    /// came from say of it takes the way of one that is opened again.
    async fn create(
        self,
        asker: Asker,
        transcript: Transcript,
        prompt: Option<String>,
        focus: bool,
    ) -> UiReply {
        let client = asker.client.clone();
        let blank = self.look(&asker, move |session| {
            let can_show = !focus || session.can_ask(client.as_deref());
            can_show.then(|| session.blank())
        });
        let blank = blank.await?.ok_or(NO_UI_ERR)?;
        let session = transcript.into_session(blank).map_err(said)?;
        if !focus && prompt.is_none() {
            let storage = self.params.storage.clone();
            let stored = blocking(move || store_new(session, &storage)).await;
            return Ok(json!(stored.map_err(said)?.map_err(said)?));
        }
        let is_blank = session.messages().is_empty();
        let (cwd, yolo) = (PathBuf::from(&session.cwd), session.meta.yolo);
        let id = self.write(session).await?;
        if is_blank {
            self.registry.blanks().insert(id);
        }
        // Nobody but a client can open a session among the tabs of this process.
        let only_attaches = self.params.is_tui;
        if !only_attaches {
            self.start(id, cwd, yolo).await?;
        }
        let host = Arc::downgrade(&self.0);
        let shown = if focus || only_attaches {
            let session = SessionId(id.to_string());
            self.have(&asker, UiAsk::OpenSession { session, focus })
                .await
        } else {
            Ok(json!(true))
        };
        let host = LocalHost(host.upgrade().ok_or(NO_UI_ERR)?);
        if let Err(why) = shown {
            if is_blank {
                host.registry.blanks().remove(&id);
                let _ = host.delete(SessionId(id.to_string())).await;
            }
            return Err(why);
        }
        if let Some(text) = prompt {
            let new = Asker {
                session: Some(id),
                client: None,
            };
            host.prompt(&new, text).await?;
        }
        Ok(json!(id))
    }

    async fn write(&self, mut session: StoredSession) -> Result<MakiId, String> {
        let storage = self.params.storage.clone();
        let written = blocking(move || {
            let claim = SessionClaim::acquire(session.id, &storage)?;
            session.save(&claim, &storage)?;
            Ok::<_, SessionError>(session.id)
        });
        written.await.map_err(said)?.map_err(said)
    }

    /// Opens it as a client does one that a tab is to show.
    async fn start(&self, id: MakiId, cwd: PathBuf, yolo: Option<bool>) -> Result<(), String> {
        let open = OpenSession::Resume {
            id: SessionId(id.to_string()),
            cwd: Some(cwd),
            policy: Policy {
                background: BackgroundMode::Wake,
                questions: QuestionMode::Ask,
                tools: ExcludedTools::default(),
            },
            config: StartConfig {
                yolo,
                ..StartConfig::default()
            },
            mcp_servers: Vec::new(),
        };
        self.open(open).await.map(drop).map_err(said)
    }
}

/// Has the client of `asker` edit the file at `path`, and returns the exit code of the editor.
/// The user hears why there was none. The editor can be open for an hour, so this keeps neither
/// the session of `requests` nor its host.
pub(super) async fn edit(
    asker: Asker,
    requests: WeakUnboundedSender<Request>,
    is_here: bool,
    path: PathBuf,
) -> i32 {
    let tell = |request: Request| {
        if let Some(requests) = requests.upgrade() {
            let _ = requests.send(request);
        }
    };
    let refused = |text: String| {
        let flash = UiAction::FlashFor {
            session: asker.session,
            client: asker.client.clone(),
            text,
        };
        tell(Request::Shown(Box::new(flash)));
        NOT_EDITED
    };
    let (path, sent) = match is_here {
        true => (path, None),
        false => match blocking(move || to_send(path))
            .await
            .map_err(said)
            .flatten()
        {
            Ok((path, text)) => (path, Some(text)),
            Err(why) => return refused(why),
        },
    };
    let to = asker.client.as_deref().map(|id| SubscriptionId(id.into()));
    let ask = UiAsk::Edit {
        path: path.clone(),
        text: sent.clone(),
    };
    let (reply, answer) = oneshot::channel();
    tell(Request::Ask { to, ask, reply });
    match (answer.await, sent) {
        (Ok((call, UiAnswer::Edited { code, text })), Some(sent)) => {
            let Some(text) = text else {
                return code;
            };
            let written = blocking(move || write_if_still(&path, &sent, &text)).await;
            let failed = written.map_err(said).flatten().err();
            let code = if failed.is_none() { code } else { NOT_EDITED };
            tell(Request::CallOver { call, failed });
            code
        }
        (Ok((_, UiAnswer::Edited { code, .. })), None) => code,
        (Ok((_, UiAnswer::Refused { why })), _) => refused(why),
        (Ok((_, UiAnswer::Done)) | Err(_), _) => NOT_EDITED,
    }
}

/// The file by its whole path, which a copy is named after, and what is in it.
fn to_send(path: PathBuf) -> Result<(PathBuf, String), String> {
    let path = absolute(&path).unwrap_or(path);
    match text_of(&path) {
        Ok(text) => Ok((path, text)),
        Err(why) => Err(format!("{}: {why}", path.display())),
    }
}

/// A file that is not there yet has no text, as an editor starts one.
fn text_of(path: &Path) -> Result<String, String> {
    let about = match fs::metadata(path) {
        Ok(about) => about,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(String::new()),
        Err(e) => return Err(said(e)),
    };
    if !about.is_file() {
        return Err(NO_FILE.into());
    }
    if about.len() > MAX_BYTES {
        return Err(TOO_LARGE.into());
    }
    let bytes = fs::read(path).map_err(said)?;
    String::from_utf8(bytes).map_err(|_| NO_TEXT.into())
}

/// Writes `text` over what was `sent`, and over nothing else.
fn write_if_still(path: &Path, sent: &str, text: &str) -> Result<(), String> {
    match text_of(path) {
        Ok(now) if now == sent => fs::write(path, text).map_err(said),
        _ => Err(CHANGED_SINCE.into()),
    }
}
