//! What `-c`, `-r`, `--fork-session` and `--session-id` mean. One definition,
//! so the TUI, the SDK and `--print` cannot disagree about a flag again. The
//! TUI on this machine resolves them against storage ([`resolve`]). The
//! headless modes and `--remote` do through their host ([`open`]).

use std::fmt::Display;
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;

use color_eyre::Result;
use color_eyre::eyre::{Report, eyre};
use maki_acp::router::plain_line;
use maki_agent::session::StoredSession;
use maki_otel::emit::{START_CONTINUE, START_FRESH, START_RESUME};
use maki_protocol::{
    ApiError, HostInfo, ListFilter, Mode, OpenSession as HostOpen, Policy, RejectCode, SessionApi,
    SessionId, SessionInfo, StartConfig,
};
use maki_server::persist::StorageWriter;
use maki_storage::StateDir;
use maki_storage::id::{MakiId, SessionRef};
use maki_storage::sessions::{SessionClaim, SessionError, StoredMode, StoredThinking};
use maki_ui::{OpenSession, TabLeft};
use thiserror::Error;
use tracing::{info, warn};

use crate::cli::Cli;
use crate::cmd::folder_of_host;
use crate::remote::Target;

const NO_PREVIOUS_SESSION: &str = "no previous session found for this directory, starting new";
const LATEST_UNREADABLE: &str = "failed to load latest session, starting new";
/// Between them the id, and why behind them.
const LAST_SESSION: &str = "The last session here";
const STARTS_OVER: &str = "cannot be opened, so this is a new one:";
/// The same for a tab of a `/reload`.
const LOST_SESSION: &str = "A tab could not go on with its session";
const INPUT_STAYS: &str = "so it has a new one, with what was in its input:";
const PICKER_NEEDS_ID: &str = "-r/--resume needs a session id with --print or --fork-session";
const ID_IN_USE: &str = "--session-id names a session that already exists";
const ID_IN_USE_HINT: &str = "pass -r/--resume to continue it, or --fork-session to copy it";
/// For a run that already passed `--fork-session`. Suggesting the flag they
/// just used reads like we did not listen.
const ID_IN_USE_FORK_HINT: &str = "pass -r/--resume to continue it, or drop --session-id";
/// Both ways out, since neither is obviously right: a copy keeps the history
/// but splits off from it, and dropping the flag starts over here.
const BUSY_HINT: &str = "  --fork-session  work on a copy of it
  or drop -c/-r to start a new session here";
const OPENS_THERE: &str = "open it in its own folder";

pub struct Resolved {
    /// The id this run writes under: the resumed one, `--session-id`, a fresh
    /// fork id, or a generated one. Always concrete, so every caller can report
    /// it before the run starts, and always spelled the way whoever named it
    /// spelled it, since every `session_id` the run reports is this reference.
    pub id: SessionRef,
    pub start_type: &'static str,
    /// The right to write [`Self::id`], and nothing else: the session a copy
    /// was read from stays free. A second run on the same session is refused
    /// right here, before any request goes out.
    claim: SessionClaim,
    /// The transcript to restore, under [`Self::id`] either way: the stored
    /// session itself when the run continues it in place, or the copy a fork or
    /// a redirecting `--session-id` already wrote under the new id.
    session: Option<StoredSession>,
    /// Why `-c` starts a new session although there is one to go on with.
    pub notice: Option<String>,
}

impl Resolved {
    /// What the TUI needs: the stored session itself, or a fresh one. Either
    /// way it carries [`Self::id`], so a tab cannot open under one id while the
    /// run writes another.
    pub fn into_session(self, model_spec: &str, cwd: &str) -> OpenSession {
        if let Some(session) = self.session {
            return OpenSession::loaded(session, self.claim);
        }
        let mut session = StoredSession::new(model_spec, cwd);
        session.id = self.id.id();
        OpenSession {
            session,
            claim: self.claim,
            is_on_disk: false,
        }
    }
}

/// What `-r` or `-c` points at, settled before anything is claimed or read.
enum Source {
    /// The caller's own spelling of the id. [`MakiId`] renders canonical
    /// base58, so rebuilding this from the id would answer a client that
    /// resumed by hex uuid with a different string for the session it just
    /// named, and correlating by that string is the whole reason [`SessionRef`]
    /// keeps a raw form at all.
    Named(SessionRef),
    Latest(MakiId),
}

impl Source {
    fn from_flags(cli: &Cli, cwd: &str, storage: &StateDir) -> Result<Option<Self>> {
        match &cli.resume {
            Some(Some(raw)) => return parse_id(raw).map(|reference| Some(Self::Named(reference))),
            Some(None) if cli.print || cli.fork_session => return Err(eyre!(PICKER_NEEDS_ID)),
            // A fresh tab for the session picker to open over.
            Some(None) => return Ok(None),
            None => {}
        }
        if !cli.continue_session {
            return Ok(None);
        }
        match StoredSession::latest_id(cwd, storage) {
            Ok(Some(id)) => return Ok(Some(Self::Latest(id))),
            Ok(None) => info!(NO_PREVIOUS_SESSION),
            Err(e) => warn!(error = %e, "{LATEST_UNREADABLE}"),
        }
        Ok(None)
    }

    fn reference(&self) -> SessionRef {
        match self {
            Self::Named(reference) => reference.clone(),
            // Nobody spelled this id, so canonical is the only spelling of it.
            Self::Latest(id) => SessionRef::from(*id),
        }
    }

    fn start_type(&self) -> &'static str {
        match self {
            Self::Named(_) => START_RESUME,
            Self::Latest(_) => START_CONTINUE,
        }
    }

    /// [`Self::unreadable`] as a host refuses: a latest session that is gone
    /// or will not load starts over, one another process holds does not.
    fn starts_over(&self, error: &ApiError) -> bool {
        matches!(self, Self::Latest(_))
            && matches!(error, ApiError::NotFound { .. } | ApiError::Internal { .. })
    }

    /// Starting over suits a latest session that is missing or will not
    /// parse. A busy one is intact and just belongs to someone else, and
    /// quietly opening another session would hide that. A session named by id
    /// has to open or fail loudly. Returns what the user has to hear.
    fn unreadable(&self, e: SessionError) -> Result<String> {
        match self {
            Self::Latest(_) if !e.is_busy() => Ok(self.given_up(&e)),
            _ => Err(with_busy_hint(e)),
        }
    }

    fn given_up(&self, error: &impl Display) -> String {
        warn!(%error, "{LATEST_UNREADABLE}");
        let id = self.reference();
        plain_line(&format!("{LAST_SESSION}, {id}, {STARTS_OVER} {error}"))
    }
}

/// Everything here follows from one question: is the id this run writes under
/// the one it loaded its transcript from? Only then is the run continuing that
/// transcript *in place*, which is what decides both the start it reports and
/// the one stored transcript it may write over. A fork answers no by
/// construction, and so does a `--session-id` naming anything but the session
/// being resumed, which is why both land on a transcript of their own, report
/// [`START_FRESH`], and find the original as off
/// limits as any other session's.
///
/// A run claims only the id it writes. The source of a copy is read without a
/// claim, so another run holding it open does not stop the copy.
pub fn resolve(cli: &Cli, cwd: &str, storage: &StateDir) -> Result<Resolved> {
    let source = Source::from_flags(cli, cwd, storage)?;
    // `--fork-session` promises to leave the original alone, so its transcript
    // is never a candidate to write over, however the id lands.
    let in_place = source
        .as_ref()
        .filter(|_| !cli.fork_session)
        .map(Source::reference);
    let id = target_id(cli, in_place.clone())?;

    let Some(source) = source else {
        return unwritten(id, cli.fork_session, storage);
    };
    if continues_in_place(in_place.as_ref(), &id) {
        let notice = match StoredSession::claim_and_load(id.id(), storage) {
            Ok((mut session, claim)) => {
                session.set_cwd(cwd.to_owned());
                return Ok(Resolved {
                    id,
                    start_type: source.start_type(),
                    claim,
                    session: Some(session),
                    notice: None,
                });
            }
            Err(e) => source.unreadable(e)?,
        };
        return Ok(Resolved {
            notice: Some(notice),
            ..unwritten(target_id(cli, None)?, cli.fork_session, storage)?
        });
    }

    // The target is claimed before the source is read, so `--fork-session`
    // onto its own source id fails as an id already in use.
    let claim = claim_unused(&id, cli.fork_session, storage)?;
    let (session, notice) = match StoredSession::read_only(source.reference().id(), storage) {
        Ok(session) => (Some(copy(session, &claim, cwd, storage)?), None),
        Err(e) => (None, Some(source.unreadable(e)?)),
    };
    Ok(Resolved {
        id,
        start_type: START_FRESH,
        claim,
        session,
        notice,
    })
}

/// Opens a tab again that the UI before a `/reload` left. Its session comes from the `writer`
/// if no disk has all of it yet, else from its file. Without either it never had a message, and
/// starts anew under its id.
///
/// Nobody held the session meanwhile, so another maki can have it by now. Then the tab gets a
/// new one, and the user has to hear what comes along with it.
pub fn reopen(
    left: TabLeft,
    writer: &StorageWriter,
    storage: &StateDir,
) -> (OpenSession, Option<String>) {
    let id = left.id;
    if let Some((session, claim)) = writer.unsaved(id) {
        let unsaved = OpenSession {
            session: Arc::unwrap_or_clone(session),
            claim,
            is_on_disk: false,
        };
        return (unsaved, None);
    }
    match reload(&left, storage) {
        Ok(tab) => (tab, None),
        Err(error) => {
            warn!(%error, session_id = %id, "a tab lost its session over a reload");
            let notice = plain_line(&format!("{LOST_SESSION}, {id}, {INPUT_STAYS} {error}"));
            (anew(&left, SessionClaim::fresh(storage)), Some(notice))
        }
    }
}

/// Not through [`OpenSession::loaded`], which has `-c` go on with the session. That stays the
/// one the user opened last, which need not be in the last tab.
fn reload(left: &TabLeft, storage: &StateDir) -> Result<OpenSession, SessionError> {
    let claim = SessionClaim::acquire(left.id, storage)?;
    let session = match StoredSession::load_claimed(&claim, storage) {
        Err(error) if error.is_not_found() => return Ok(anew(left, claim)),
        loaded => loaded?,
    };
    Ok(OpenSession {
        session,
        claim,
        is_on_disk: true,
    })
}

/// A session with nothing in it but what the tab had.
fn anew(left: &TabLeft, claim: SessionClaim) -> OpenSession {
    let config = &left.config;
    let model = config.model.as_deref().unwrap_or_default();
    let mut session = StoredSession::new(model, &left.cwd.to_string_lossy());
    session.id = claim.id();
    let meta = &mut session.meta;
    if let Some(Mode::Plan { path }) = &config.mode {
        meta.mode = Some(StoredMode::Plan);
        // Most blank tabs have only the name of a file yet, and the next name does as well.
        let plan = path.as_ref().filter(|path| path.exists());
        meta.plan_path = plan.map(|path| path.to_string_lossy().into_owned());
    }
    let level = config.thinking.as_deref();
    meta.thinking = level.and_then(|level| StoredThinking::parse_setting(level).ok());
    meta.thinking_explicit = meta.thinking.is_some();
    meta.fast = config.fast.unwrap_or_default();
    meta.workflow = config.workflow.unwrap_or_default();
    meta.yolo = config.yolo;
    meta.context_window = config.context_window;
    left.draft.store(meta);
    OpenSession {
        session,
        claim,
        is_on_disk: false,
    }
}

/// [`resolve`] for a user who can open another TUI: a session that a background host of
/// this machine runs names the command that reaches it.
pub async fn resolve_here(cli: &Cli, cwd: &str, storage: &StateDir) -> Result<Resolved> {
    let error = match resolve(cli, cwd, storage) {
        Ok(resolved) => return Ok(resolved),
        Err(error) => error,
    };
    if let Some(Busy(
        busy @ SessionError::Busy {
            id,
            owner: Some(owner),
        },
    )) = error.downcast_ref()
        && let Some(folder) = folder_of_host(*owner, storage).await
    {
        let here = Target::Local { folder: None };
        let command = here.resume_command(&id.to_string(), &folder);
        return Err(eyre!(ways_out(busy, Some(&command))));
    }
    Err(error)
}

/// `--session-id` when given, else the session continued in place, else a
/// new one.
fn target_id(cli: &Cli, in_place: Option<SessionRef>) -> Result<SessionRef> {
    match &cli.session_id {
        Some(raw) => parse_id(raw),
        None => Ok(in_place.unwrap_or_else(SessionRef::generate)),
    }
}

/// A run with no transcript to restore, under an id nothing was written for.
fn unwritten(id: SessionRef, forking: bool, storage: &StateDir) -> Result<Resolved> {
    let claim = claim_unused(&id, forking, storage)?;
    Ok(Resolved {
        id,
        start_type: START_FRESH,
        claim,
        session: None,
        notice: None,
    })
}

/// A copy is a session of its own from the moment it resolves, written before
/// the run starts rather than at the end of its first turn. Every consumer then
/// reads the fork from one place: the TUI opens the file it was handed, a
/// headless turn writes back to the same one instead of creating a blank
/// session under the new id, and a fork whose run dies early is still there.
fn copy(
    session: StoredSession,
    claim: &SessionClaim,
    cwd: &str,
    storage: &StateDir,
) -> Result<StoredSession> {
    let id = claim.id();
    let mut copy = session
        .fork(id, cwd, storage)
        .map_err(|e| eyre!("failed to fork into session {id}: {e}"))?;
    copy.save(claim, storage)
        .map_err(|e| eyre!("failed to write session {id}: {e}"))?;
    Ok(copy)
}

/// The one question [`Resolved`] is built on, so the start a run reports and
/// the transcript it is allowed to replace cannot disagree about whether it is
/// the same session.
fn continues_in_place(in_place: Option<&SessionRef>, id: &SessionRef) -> bool {
    in_place.is_some_and(|original| original.id() == id.id())
}

/// An id this run is about to write from scratch: a generated one, or the
/// `--session-id` a fork or a redirect lands on. A run replaces the transcript
/// it writes to, so finding one there is refused rather than silently emptied.
/// The lock comes before the `exists` check, so two runs naming the same new
/// `--session-id` cannot both pass it.
fn claim_unused(id: &SessionRef, forking: bool, storage: &StateDir) -> Result<SessionClaim> {
    let claim = SessionClaim::acquire(id.id(), storage).map_err(with_busy_hint)?;
    if StoredSession::exists(id.id(), storage) {
        let hint = match forking {
            true => ID_IN_USE_FORK_HINT,
            false => ID_IN_USE_HINT,
        };
        return Err(eyre!("{ID_IN_USE}: {id}\n{hint}"));
    }
    Ok(claim)
}

/// Another process has the session open.
#[derive(Debug, Error)]
#[error("{}", ways_out(.0, None))]
struct Busy(SessionError);

/// A busy session is the one failure with more than one sensible way out, so
/// its message lists them.
fn with_busy_hint(e: SessionError) -> Report {
    match e.is_busy() {
        true => Report::new(Busy(e)),
        false => eyre!("{e}"),
    }
}

/// `there` is the command that opens the session where it runs, if that is known.
fn ways_out(error: &impl Display, there: Option<&str>) -> String {
    let there = there.map(|command| format!("  {command}  {OPENS_THERE}\n"));
    format!("{error}\n{}{BUSY_HINT}", there.unwrap_or_default())
}

/// A session opened on its host, and how it started.
pub struct Opened {
    pub info: SessionInfo,
    pub start_type: &'static str,
    /// See [`Resolved::notice`].
    pub notice: Option<String>,
}

/// Opens what the flags name on `host`, as [`resolve`] does in storage:
/// `-c` resumes the session a person had open last in `cwd`, `-r` the one
/// named, `--fork-session` or a `--session-id` naming another session forks
/// it, and anything else opens a new one. The host claims, reads and forks,
/// so it works the same on a host in another process.
pub async fn open(
    host: &dyn SessionApi,
    cli: &Cli,
    cwd: &Path,
    policy: Policy,
    config: StartConfig,
) -> Result<Opened> {
    let source = match &cli.resume {
        Some(Some(raw)) => Some(Source::Named(parse_id(raw)?)),
        Some(None) => return Err(eyre!(PICKER_NEEDS_ID)),
        None if cli.continue_session => latest(host, cwd).await.map(Source::Latest),
        None => None,
    };
    let target: Option<SessionRef> = cli.session_id.as_deref().map(parse_id).transpose()?;
    let open_new = async || -> Result<Opened> {
        let request = HostOpen::New {
            id: target.clone().map(host_id),
            cwd: cwd.to_path_buf(),
            policy: policy.clone(),
            config: config.clone(),
            mcp_servers: Vec::new(),
        };
        let info = host
            .open(request)
            .await
            .map_err(|e| refused(e, &host.info(), target.as_ref(), cli.fork_session, None))?;
        Ok(Opened {
            info,
            start_type: START_FRESH,
            notice: None,
        })
    };
    let Some(source) = source else {
        return open_new().await;
    };
    let original = source.reference();
    let in_place = !cli.fork_session
        && target
            .as_ref()
            .is_none_or(|target| continues_in_place(Some(&original), target));
    let request = match in_place {
        true => HostOpen::Resume {
            id: host_id(original),
            cwd: Some(cwd.to_path_buf()),
            policy: policy.clone(),
            config: config.clone(),
            mcp_servers: Vec::new(),
        },
        false => HostOpen::Fork {
            source: host_id(original),
            id: target.clone().map(host_id),
            cwd: Some(cwd.to_path_buf()),
            at: None,
            policy: policy.clone(),
            config: config.clone(),
            mcp_servers: Vec::new(),
        },
    };
    let start_type = match in_place {
        true => source.start_type(),
        false => START_FRESH,
    };
    let info = match host.open(request).await {
        Ok(info) => info,
        Err(e) if source.starts_over(&e) => {
            return Ok(Opened {
                notice: Some(source.given_up(&e)),
                ..open_new().await?
            });
        }
        Err(e) => {
            let there = command_there(host, cli, cwd, &e).await;
            let info = host.info();
            return Err(refused(e, &info, target.as_ref(), cli.fork_session, there));
        }
    };
    Ok(Opened {
        info,
        start_type,
        notice: None,
    })
}

/// The command that opens a session another process has in the folder it is stored in, on
/// the machine that `cli` names. The host of that folder runs it, as this one runs sessions
/// of `cwd` alone. `None` in `cwd`, where no other host can have it.
async fn command_there(
    host: &dyn SessionApi,
    cli: &Cli,
    cwd: &Path,
    error: &ApiError,
) -> Option<String> {
    let (Some(Some(target)), ApiError::AlreadyOpen { session }) = (&cli.remote, error) else {
        return None;
    };
    let id: MakiId = session.0.parse().ok()?;
    let stored = host.list(ListFilter::default()).await.ok()?;
    let is_it = |other: &SessionId| other.0.parse::<MakiId>().is_ok_and(|other| other == id);
    let found = stored.into_iter().find(|stored| is_it(&stored.id))?;
    (found.cwd != cwd).then(|| target.resume_command(&id.to_string(), &found.cwd))
}

/// The session `host` goes on with in `cwd`, which it may not be able to read.
async fn latest(host: &dyn SessionApi, cwd: &Path) -> Option<MakiId> {
    let filter = ListFilter {
        cwd: Some(cwd.to_path_buf()),
        last_only: true,
        ..ListFilter::default()
    };
    let sessions = match host.list(filter).await {
        Ok(sessions) => sessions,
        Err(e) => {
            warn!(error = %e, "{LATEST_UNREADABLE}");
            return None;
        }
    };
    let last = sessions.first();
    let last = last.and_then(|session| session.id.0.parse().ok());
    if last.is_none() {
        info!(NO_PREVIOUS_SESSION);
    }
    last
}

/// The id as the caller spelled it, which every report of the run repeats.
fn host_id(reference: SessionRef) -> SessionId {
    SessionId(reference.to_string())
}

fn refused(
    error: ApiError,
    host: &HostInfo,
    target: Option<&SessionRef>,
    forking: bool,
    there: Option<String>,
) -> Report {
    match error {
        ApiError::Rejected {
            code: RejectCode::SessionExists,
            message,
        } => {
            let id = target.map_or(message, ToString::to_string);
            let hint = match forking {
                true => ID_IN_USE_FORK_HINT,
                false => ID_IN_USE_HINT,
            };
            eyre!("{ID_IN_USE}: {id}\n{hint}")
        }
        ApiError::AlreadyOpen { .. } => {
            let error = plain_line(&error.to_string());
            eyre!(ways_out(&error, there.as_deref()))
        }
        // The message names the value, which the user passed.
        ApiError::Rejected {
            code: RejectCode::InvalidValue | RejectCode::UnknownModel,
            message,
        } => eyre!(message),
        ApiError::Unsupported { .. } => eyre!(error.describe(host)),
        error => Report::new(error),
    }
}

pub(crate) fn parse_id<T: FromStr<Err: Display>>(raw: &str) -> Result<T> {
    raw.parse()
        .map_err(|e| eyre!("invalid session id {raw:?}: {e}"))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use clap::Parser;
    use maki_protocol::{
        BackgroundMode, Command, CommandAck, CommandKey, ExcludedTools, HostInfo, QuestionMode,
        SessionSummary, SessionTotals, SubscribeRequest, Subscription, SubscriptionId,
    };
    use maki_providers::{Message, TokenUsage};
    use maki_server::HostSettings;
    use maki_server::testing::scripted_host;
    use maki_storage::sessions::SESSIONS_DIR;
    use tempfile::{TempDir, tempdir};
    use test_case::test_case;

    use super::*;

    const STORED_SPEC: &str = "zai/glm-4.6";
    const DECOY_SPEC: &str = "openai/gpt-5";
    const STORED_MESSAGE: &str = "the turn the stored session already had";
    const DECOY_MESSAGE: &str = "an older session in the same directory";
    const MALFORMED_SESSION_ID: &str = "not-a-session-id";
    const UNUSED_SESSION_ID: &str = "01965087-4c71-7f00-8000-000000000000";
    const INVALID_ID_ERROR: &str = "invalid session id";
    const NOT_FOUND_ERROR: &str = "not found";
    const FRESH_MODEL: &str = "anthropic/claude-fresh";
    const CONTEXT_SIZE: u32 = 4_242;
    const ID_PLACEHOLDER: &str = "{id}";
    const SURVIVED: &str = "a refused run must leave the session it pointed at alone";
    const COPY_ON_DISK: &str = "a copy has to be a session on disk before the run starts";
    const FORK_CWD: &str = "/project/fork";
    const RESUME_CWD: &str = "/project/resume";
    const STORED_INPUT_TOKENS: u64 = 1_234;
    /// A session id spelled as the hex uuid a Claude Code compatible client
    /// sends, rather than the base58 a `MakiId` renders.
    const HEX_SESSION_ID: &str = "01965087-4c71-7f00-8000-0000000000aa";
    const SPELLING: &str = "the reported id must keep the spelling the caller sent";
    const NOTHING_OPENED: &str = "the run opened nothing";
    const NOT_USED: &str = "not used by an open";
    const OPENS: &str = "the run opens a session";
    const MINTED_ID: &str = "minted-by-the-host";
    const OLDER_ID: &str = "CNK1hV6GWoysH3KQMm5wv";
    const NEWEST_ID: &str = "CNK1hV6GWoysH3KQMm5ww";
    const ORIGINAL_FREE: &str = "a fork holds its copy, not the session it copied";
    const TEMPDIR: &str = "create a temp dir";
    const CLAIMED: &str = "claim the session";
    const SAVED: &str = "write session to disk";
    const RESOLVES: &str = "the flags resolve to a session";
    const MISSING_HISTORY_OK: &str = "missing history must not be an error";
    const HELD_ELSEWHERE: &str = "another run holds it";
    const SOURCE_ON_DISK: &str = "the source is on disk";
    const ID_PARSES: &str = "the test id is a valid session id";
    const CARRIES_TARGET_ID: &str = "the copy has to carry the id the run writes under";
    const COPY_CWD: &str = "a copy belongs to the directory that forked it";
    const COPY_USAGE: &str = "a copy pays for the turns it runs, not the ones it inherited";
    const EXPECTED_ERROR: &str = "expected an error, got session";
    const HALF_A_HEADER: &str = r#"{"t":"head"#;
    const LOG_FORMAT: &str = r#""v":"#;
    const NEWER_FORMAT: &str = r#""v":9"#;

    fn empty_storage() -> (TempDir, StateDir, String) {
        let dir = tempdir().expect(TEMPDIR);
        let storage = StateDir::from_path(dir.path().join("state"));
        let cwd = dir.path().to_string_lossy().into_owned();
        (dir, storage, cwd)
    }

    fn save_session(storage: &StateDir, cwd: &str, spec: &str, text: &str) -> MakiId {
        save_session_as(storage, MakiId::generate(), cwd, spec, text)
    }

    fn save_session_as(
        storage: &StateDir,
        id: MakiId,
        cwd: &str,
        spec: &str,
        text: &str,
    ) -> MakiId {
        let mut session = StoredSession::new(spec, cwd);
        session.id = id;
        session.push_message(Message::user(text.to_owned()));
        session.meta.context_size = CONTEXT_SIZE;
        session.token_usage = TokenUsage {
            input: STORED_INPUT_TOKENS,
            ..Default::default()
        };
        let claim = SessionClaim::acquire(id, storage).expect(CLAIMED);
        session.save(&claim, storage).expect(SAVED);
        session.id
    }

    /// Two sessions in one cwd, so `--continue` has to actually pick instead of
    /// taking the only one there is. Saving claims the cwd index `latest` reads
    /// first, so saving the target last pins the order rather than leaning on a
    /// one second `updated_at`.
    fn storage_with_stored_session() -> (TempDir, StateDir, String, MakiId) {
        let (dir, storage, cwd) = empty_storage();
        save_session(&storage, &cwd, DECOY_SPEC, DECOY_MESSAGE);
        let id = save_session(&storage, &cwd, STORED_SPEC, STORED_MESSAGE);
        (dir, storage, cwd, id)
    }

    /// Built from the real parser, so what is under test is the flag a user
    /// types rather than a hand-set field. `{id}` stands in for the stored id,
    /// which the parameterized cases cannot spell in an attribute.
    fn cli(args: &[&str], stored: MakiId) -> Cli {
        let owned: Vec<String> = std::iter::once("maki".to_owned())
            .chain(
                args.iter()
                    .map(|a| a.replace(ID_PLACEHOLDER, &stored.to_string())),
            )
            .collect();
        Cli::parse_from(owned)
    }

    fn user_texts(resolved: &Resolved) -> Vec<&str> {
        resolved
            .session
            .as_ref()
            .map(|s| s.messages().iter().filter_map(|m| m.user_text()).collect())
            .unwrap_or_default()
    }

    fn refusal(cli: &Cli, cwd: &str, storage: &StateDir) -> String {
        match resolve(cli, cwd, storage) {
            Err(e) => e.to_string(),
            Ok(r) => panic!("{EXPECTED_ERROR} {}", r.id),
        }
    }

    fn stored_messages(storage: &StateDir, id: MakiId) -> usize {
        StoredSession::load(id, storage)
            .expect(SURVIVED)
            .messages()
            .len()
    }

    #[test_case(&[], START_FRESH, false ; "no flags is a fresh session")]
    #[test_case(&["-r"], START_FRESH, false ; "bare resume waits for the picker")]
    #[test_case(&["-r", "--model", FRESH_MODEL], START_FRESH, false ; "bare resume takes a model for the fresh tab")]
    #[test_case(&["-r", ID_PLACEHOLDER], START_RESUME, true ; "an explicit id resumes")]
    #[test_case(&["-c"], START_CONTINUE, true ; "continue takes the latest session")]
    fn flags_pick_a_session_and_a_start_type(
        args: &[&str],
        expected_start: &str,
        expect_history: bool,
    ) {
        let (_dir, storage, cwd, stored) = storage_with_stored_session();
        let resolved = resolve(&cli(args, stored), &cwd, &storage).expect(RESOLVES);

        assert_eq!(resolved.start_type, expected_start);
        if expect_history {
            assert_eq!(resolved.id.id(), stored);
            assert_eq!(user_texts(&resolved), vec![STORED_MESSAGE]);
        } else {
            assert_ne!(resolved.id.id(), stored);
            assert!(resolved.session.is_none());
        }
    }

    /// Nothing about copying a session is a reason to keep it locked.
    #[test]
    fn a_fork_leaves_the_session_it_copied_free() {
        let (_dir, storage, cwd, stored) = storage_with_stored_session();

        let resolved =
            resolve(&cli(&["--fork-session", "-c"], stored), &cwd, &storage).expect(RESOLVES);

        assert_ne!(resolved.id.id(), stored);
        SessionClaim::acquire(stored, &storage).expect(ORIGINAL_FREE);
    }

    /// A copy claims only the id it writes, so a session another run has open
    /// copies like a closed one and comes out of it byte for byte the same.
    #[test_case(&["-c", "--fork-session"] ; "forking the latest session")]
    #[test_case(&["-r", ID_PLACEHOLDER, "--fork-session"] ; "forking a named session")]
    #[test_case(&["-c", "--session-id", UNUSED_SESSION_ID] ; "redirecting the latest session")]
    fn a_session_another_run_holds_can_still_be_copied(args: &[&str]) {
        let (_dir, storage, cwd, stored) = storage_with_stored_session();
        let _other_run = SessionClaim::acquire(stored, &storage).expect(HELD_ELSEWHERE);
        let source_file = storage
            .path()
            .join(SESSIONS_DIR)
            .join(format!("{stored}.jsonl"));
        let before = fs::read(&source_file).expect(SOURCE_ON_DISK);

        let resolved = resolve(&cli(args, stored), &cwd, &storage).expect(RESOLVES);

        assert_ne!(resolved.id.id(), stored);
        assert_eq!(user_texts(&resolved), vec![STORED_MESSAGE]);
        let copy = StoredSession::load(resolved.id.id(), &storage).expect(COPY_ON_DISK);
        assert_eq!(copy.messages().len(), 1);
        assert_eq!(
            fs::read(&source_file).expect(SURVIVED),
            before,
            "{SURVIVED}"
        );
    }
    /// The user would take it for lost history, or go on without a word of it.
    #[test_case(|_| HALF_A_HEADER.into() ; "a_file_cut_short")]
    #[test_case(|log| log.replacen(LOG_FORMAT, NEWER_FORMAT, 1) ; "one_of_a_newer_maki")]
    #[tokio::test]
    async fn continue_says_why_it_starts_over(breaks: fn(&str) -> String) {
        let (host, state) = scripted_host(Vec::new(), HostSettings::default());
        let storage = StateDir::from_path(state.path().to_path_buf());
        let cwd = state.path().to_string_lossy().into_owned();
        let stored = save_session(&storage, &cwd, STORED_SPEC, STORED_MESSAGE);
        let log = storage
            .path()
            .join(SESSIONS_DIR)
            .join(format!("{stored}.jsonl"));
        let whole = fs::read_to_string(&log).expect(SOURCE_ON_DISK);
        let broken = breaks(&whole);
        assert_ne!(broken, whole);
        fs::write(&log, &broken).unwrap();
        let cli = cli(&["-c"], stored);

        let here = resolve(&cli, &cwd, &storage).expect(RESOLVES);
        let there = open(&*host, &cli, state.path(), policy(), StartConfig::default());
        let there = there.await.expect(OPENS);

        assert_ne!(here.id.id(), stored);
        assert_ne!(there.info.id.0, stored.to_string());
        for notice in [here.notice, there.notice] {
            let notice = notice.expect(STARTS_OVER);
            assert!(notice.contains(&stored.to_string()), "{notice}");
        }
        assert_eq!(fs::read_to_string(&log).expect(SURVIVED), broken);
    }

    /// `--continue` in a directory nobody has worked in yet is a fresh start,
    /// not a reason to refuse to launch.
    #[test]
    fn continue_without_history_is_fresh() {
        let (_dir, storage, cwd) = empty_storage();

        let resolved =
            resolve(&cli(&["-c"], MakiId::generate()), &cwd, &storage).expect(MISSING_HISTORY_OK);

        assert_eq!(resolved.start_type, START_FRESH);
        assert!(resolved.session.is_none());
    }

    /// A fork is the transcript under a new id, so the original is still there
    /// to resume afterwards.
    #[test]
    fn fork_copies_the_history_under_a_new_id() {
        let (_dir, storage, cwd, stored) = storage_with_stored_session();
        let resolved = resolve(
            &cli(&["-r", ID_PLACEHOLDER, "--fork-session"], stored),
            &cwd,
            &storage,
        )
        .expect(RESOLVES);

        assert_eq!(resolved.start_type, START_FRESH);
        assert_ne!(resolved.id.id(), stored);
        assert_eq!(user_texts(&resolved), vec![STORED_MESSAGE]);
        assert_eq!(
            resolved.session.as_ref().map(|s| s.id),
            Some(resolved.id.id()),
            "{CARRIES_TARGET_ID}"
        );
        assert_eq!(stored_messages(&storage, stored), 1, "{SURVIVED}");
    }

    /// Both ways of copying write the new session before the run starts, so
    /// every consumer reads one file: the tab the TUI opens, the transcript a
    /// headless turn writes back to, and the entry `maki session list` shows
    /// even when the run dies in its first turn.
    #[test_case(&["-r", ID_PLACEHOLDER, "--fork-session"] ; "a fork")]
    #[test_case(&["-r", ID_PLACEHOLDER, "--session-id", UNUSED_SESSION_ID] ; "a redirected write target")]
    fn a_copy_is_a_session_of_its_own(args: &[&str]) {
        let (_dir, storage, cwd, stored) = storage_with_stored_session();

        let resolved = resolve(&cli(args, stored), FORK_CWD, &storage).expect(RESOLVES);

        let copy = StoredSession::load(resolved.id.id(), &storage).expect(COPY_ON_DISK);
        assert_eq!(copy.messages().len(), 1);
        assert_eq!(copy.cwd, FORK_CWD, "{COPY_CWD}");
        assert_eq!(copy.token_usage.input, 0, "{COPY_USAGE}");
        let original = StoredSession::load(stored, &storage).expect(SURVIVED);
        assert_eq!(original.cwd, cwd, "{SURVIVED}");
        assert_eq!(
            original.token_usage.input, STORED_INPUT_TOKENS,
            "{SURVIVED}"
        );
    }

    #[test]
    fn an_in_place_resume_adopts_the_current_workspace() {
        let (_dir, storage, _cwd, stored) = storage_with_stored_session();

        let session = resolve(&cli(&["-r", ID_PLACEHOLDER], stored), RESUME_CWD, &storage)
            .expect(RESOLVES)
            .into_session(STORED_SPEC, RESUME_CWD)
            .session;

        assert_eq!(session.cwd, RESUME_CWD);
    }

    /// `--session-id` names where the run is written, which is a separate
    /// question from which transcript it continues. Naming the session being
    /// resumed is a no-op rather than a collision, the run was going to write
    /// there anyway.
    #[test_case(&["-c", "--session-id", ID_PLACEHOLDER] ; "an id the run already resolved to")]
    #[test_case(&["-r", ID_PLACEHOLDER, "--session-id", ID_PLACEHOLDER] ; "the resumed id spelled twice")]
    fn session_id_names_the_id_the_run_writes_under(args: &[&str]) {
        let (_dir, storage, cwd, stored) = storage_with_stored_session();

        let resolved = resolve(&cli(args, stored), &cwd, &storage).expect(RESOLVES);

        assert_eq!(resolved.id.id(), stored);
        assert_eq!(user_texts(&resolved), vec![STORED_MESSAGE]);
    }

    /// `--session-id` naming anything but the session being resumed is a copy
    /// under a new id, not a continuation of the old one, so it reports the
    /// start a fork reports and leaves the original's transcript alone.
    #[test]
    fn a_redirected_session_id_starts_fresh_and_keeps_the_original() {
        let (_dir, storage, cwd, stored) = storage_with_stored_session();
        let target: MakiId = UNUSED_SESSION_ID.parse().expect(ID_PARSES);

        let resolved = resolve(
            &cli(
                &["-r", ID_PLACEHOLDER, "--session-id", UNUSED_SESSION_ID],
                stored,
            ),
            &cwd,
            &storage,
        )
        .expect(RESOLVES);

        assert_eq!(resolved.start_type, START_FRESH);
        assert_eq!(resolved.id.id(), target);
        assert_eq!(user_texts(&resolved), vec![STORED_MESSAGE]);
        assert_eq!(
            resolved.session.as_ref().map(|s| s.id),
            Some(target),
            "{CARRIES_TARGET_ID}"
        );
        assert_eq!(stored_messages(&storage, stored), 1, "{SURVIVED}");
    }

    /// Every `session_id` a run reports is [`Resolved::id`], so a caller that
    /// named the session by hex uuid has to be answered with the string it
    /// sent: an SDK client correlating by that string cannot be handed a second
    /// spelling of the session it just asked for.
    #[test_case(&["-r", HEX_SESSION_ID], true ; "resuming an id spelled as hex")]
    #[test_case(&["--session-id", HEX_SESSION_ID], false ; "writing under an id spelled as hex")]
    fn the_reported_id_keeps_the_callers_spelling(args: &[&str], stored: bool) {
        let (_dir, storage, cwd) = empty_storage();
        let id: MakiId = HEX_SESSION_ID.parse().expect(ID_PARSES);
        if stored {
            save_session_as(&storage, id, &cwd, STORED_SPEC, STORED_MESSAGE);
        }

        let resolved = resolve(&cli(args, id), &cwd, &storage).expect(RESOLVES);

        assert_eq!(resolved.id.as_str(), HEX_SESSION_ID, "{SPELLING}");
        assert_eq!(resolved.id.id(), id);
    }

    /// A run replaces the transcript it writes to, so `--session-id` pointing
    /// at somebody else's session has to stop: the answer to a typo cannot be
    /// deleted history. A fork gets no exemption, it continues nothing in
    /// place, and `--fork-session` promises to leave the original alone.
    #[test_case(&["--session-id", ID_PLACEHOLDER], ID_IN_USE_HINT ; "an id already in use")]
    #[test_case(&["-r", ID_PLACEHOLDER, "--session-id", ID_PLACEHOLDER, "--fork-session"], ID_IN_USE_FORK_HINT ; "a fork claiming the id it forked from")]
    fn a_claimed_session_id_is_refused(args: &[&str], hint: &str) {
        let (_dir, storage, cwd, stored) = storage_with_stored_session();

        let error = refusal(&cli(args, stored), &cwd, &storage);

        assert!(error.contains(ID_IN_USE), "{error}");
        assert!(error.contains(hint), "{error}");
        assert_eq!(stored_messages(&storage, stored), 1, "{SURVIVED}");
    }

    /// A session flag that cannot be opened has to fail loudly. Starting fresh
    /// on the same terminal looks exactly like the history was lost.
    #[test_case(&["-r", MALFORMED_SESSION_ID], INVALID_ID_ERROR ; "a malformed id to resume")]
    #[test_case(&["--session-id", MALFORMED_SESSION_ID], INVALID_ID_ERROR ; "a malformed id to write under")]
    #[test_case(&["-r", UNUSED_SESSION_ID], NOT_FOUND_ERROR ; "an id nothing was written for")]
    #[test_case(&["-r", "--print"], PICKER_NEEDS_ID ; "no picker in print mode")]
    #[test_case(&["-r", "--print", "--input-format", "stream-json"], PICKER_NEEDS_ID ; "no picker in sdk mode")]
    #[test_case(&["-r", "--fork-session"], PICKER_NEEDS_ID ; "no picker for a fork")]
    fn an_unopenable_session_flag_errors(args: &[&str], expected: &str) {
        let (_dir, storage, cwd, stored) = storage_with_stored_session();

        let error = refusal(&cli(args, stored), &cwd, &storage);

        assert!(error.contains(expected), "{error}");
    }

    /// Two runs on one session used to both load it and both write it back, and
    /// whichever finished last wiped the other's turns. The second one is now
    /// refused before any request goes out. `-c` must refuse too, not quietly
    /// start a new session and hide the conflict.
    #[test_case(&["-c"] ; "two continues of the same session")]
    #[test_case(&["-r", ID_PLACEHOLDER] ; "two resumes of the same session")]
    #[test_case(&["-c", "--session-id", ID_PLACEHOLDER] ; "a redirect onto a session already running")]
    #[test_case(&["--session-id", UNUSED_SESSION_ID] ; "two runs naming one new session id")]
    fn a_session_another_run_holds_is_refused(args: &[&str]) {
        let (_dir, storage, cwd, stored) = storage_with_stored_session();
        let _first = resolve(&cli(args, stored), &cwd, &storage).expect(RESOLVES);

        let error = refusal(&cli(args, stored), &cwd, &storage);

        assert!(error.contains(BUSY_HINT), "{error}");
        assert_eq!(stored_messages(&storage, stored), 1, "{SURVIVED}");
    }

    /// The tab the TUI opens is the session `Resolved` reported, so a tab
    /// cannot open under one id while the run writes another.
    #[test_case(&[] ; "a fresh session")]
    #[test_case(&["-c"] ; "a continued session")]
    #[test_case(&["-c", "--fork-session"] ; "a fork")]
    fn the_tab_opens_under_the_resolved_id(args: &[&str]) {
        let (_dir, storage, cwd, stored) = storage_with_stored_session();
        let resolved = resolve(&cli(args, stored), &cwd, &storage).expect(RESOLVES);
        let reported = resolved.id.id();
        assert_eq!(
            resolved.into_session(FRESH_MODEL, &cwd).session.id,
            reported
        );
    }

    /// A host that answers every open with the id it was proposed, or the
    /// source's, and lists `stored`. Another process has the session `busy`.
    struct Recorder {
        stored: Vec<SessionSummary>,
        busy: Option<SessionId>,
        opened: Mutex<Vec<HostOpen>>,
    }

    impl Recorder {
        fn listing(stored: Vec<SessionSummary>) -> Self {
            Self {
                stored,
                busy: None,
                opened: Mutex::default(),
            }
        }

        fn opened(&self) -> HostOpen {
            self.opened.lock().unwrap().pop().expect(NOTHING_OPENED)
        }
    }

    #[async_trait]
    impl SessionApi for Recorder {
        async fn open(&self, req: HostOpen) -> Result<SessionInfo, ApiError> {
            let id = match &req {
                HostOpen::New { id, .. } | HostOpen::Fork { id, .. } => id.clone(),
                HostOpen::Resume { id, .. } => Some(id.clone()),
            };
            self.opened.lock().unwrap().push(req);
            if let Some(session) = self.busy.clone() {
                return Err(ApiError::AlreadyOpen { session });
            }
            Ok(SessionInfo {
                id: id.unwrap_or_else(|| SessionId(MINTED_ID.into())),
                cwd: RESUME_CWD.into(),
                history_cwd: None,
                host: HostInfo::default(),
            })
        }

        /// The last of them is the one opened last.
        async fn list(&self, filter: ListFilter) -> Result<Vec<SessionSummary>, ApiError> {
            Ok(match filter.last_only {
                true => self.stored.last().cloned().into_iter().collect(),
                false => self.stored.clone(),
            })
        }

        async fn send(
            &self,
            _sub: &SubscriptionId,
            _key: CommandKey,
            _cmd: Command,
        ) -> Result<CommandAck, ApiError> {
            Err(unused())
        }

        async fn subscribe(&self, _req: SubscribeRequest) -> Result<Subscription, ApiError> {
            Err(unused())
        }

        async fn detach(&self, _sub: &SubscriptionId) -> Result<(), ApiError> {
            Err(unused())
        }

        async fn close(&self, _id: SessionId) -> Result<SessionTotals, ApiError> {
            Err(unused())
        }

        async fn delete(&self, _id: SessionId) -> Result<(), ApiError> {
            Err(unused())
        }

        fn info(&self) -> HostInfo {
            HostInfo::default()
        }
    }

    fn policy() -> Policy {
        Policy {
            background: BackgroundMode::Blocking,
            questions: QuestionMode::Excluded,
            tools: ExcludedTools::default(),
        }
    }

    fn unused() -> ApiError {
        ApiError::Unsupported {
            feature: NOT_USED.into(),
        }
    }

    fn listed(id: &str, updated_at: u64) -> SessionSummary {
        SessionSummary {
            id: SessionId(id.into()),
            cwd: RESUME_CWD.into(),
            title: None,
            updated_at: Some(updated_at),
            state: None,
            needs_input: false,
        }
    }

    /// What a run names, by its source and its own id: `None` for a new
    /// session, the source's id for a resume.
    #[derive(Debug, PartialEq)]
    enum Asked {
        New(Option<String>),
        Resume(String),
        Fork { source: String, id: Option<String> },
    }

    fn asked(opened: HostOpen) -> Asked {
        match opened {
            HostOpen::New { id, .. } => Asked::New(id.map(|id| id.0)),
            HostOpen::Resume { id, .. } => Asked::Resume(id.0),
            HostOpen::Fork { source, id, .. } => Asked::Fork {
                source: source.0,
                id: id.map(|id| id.0),
            },
        }
    }

    #[test_case(&[], Asked::New(None) ; "nothing_named_opens_a_new_one")]
    #[test_case(&["--session-id", UNUSED_SESSION_ID], Asked::New(Some(UNUSED_SESSION_ID.into())) ; "a_chosen_id")]
    #[test_case(&["-r", HEX_SESSION_ID], Asked::Resume(HEX_SESSION_ID.into()) ; "resume_keeps_the_spelling")]
    #[test_case(&["-r", HEX_SESSION_ID, "--fork-session"], Asked::Fork { source: HEX_SESSION_ID.into(), id: None } ; "fork")]
    #[test_case(&["-r", HEX_SESSION_ID, "--session-id", UNUSED_SESSION_ID], Asked::Fork { source: HEX_SESSION_ID.into(), id: Some(UNUSED_SESSION_ID.into()) } ; "a_redirect_forks_under_the_chosen_id")]
    #[test_case(&["-c"], Asked::Resume(NEWEST_ID.into()) ; "continue_resumes_the_one_the_host_names")]
    #[tokio::test]
    async fn a_headless_run_asks_its_host_for_what_the_flags_name(args: &[&str], expected: Asked) {
        let host = Recorder::listing(vec![listed(OLDER_ID, 1), listed(NEWEST_ID, 2)]);
        let cli = Cli::parse_from(std::iter::once("maki").chain(args.iter().copied()));

        open(
            &host,
            &cli,
            Path::new(RESUME_CWD),
            policy(),
            StartConfig::default(),
        )
        .await
        .expect(OPENS);

        assert_eq!(asked(host.opened()), expected);
    }

    /// The id goes in as the user spelled it, and the command has it as every list does.
    #[test_case(Some("box"), "/srv/my lib", Some("'box:/srv/my lib'") ; "in_the_host_of_another_folder")]
    #[test_case(Some("local"), "/srv/lib", Some("local:/srv/lib") ; "in_another_host_of_this_machine")]
    #[test_case(Some("box"), "/srv/a\n  reboot", Some("'box:/srv/a   reboot'") ; "in_a_folder_of_two_lines")]
    #[test_case(Some("box"), RESUME_CWD, None ; "in_a_plain_maki_of_this_folder")]
    #[test_case(None, "/srv/lib", None ; "a_script_reaches_no_host")]
    #[tokio::test]
    async fn a_session_open_elsewhere_names_the_way_there(
        remote: Option<&str>,
        folder: &str,
        expected: Option<&str>,
    ) {
        let id: MakiId = HEX_SESSION_ID.parse().expect(ID_PARSES);
        let stored = SessionSummary {
            cwd: folder.into(),
            ..listed(&id.to_string(), 1)
        };
        let host = Recorder {
            busy: Some(SessionId(HEX_SESSION_ID.into())),
            ..Recorder::listing(vec![listed(NEWEST_ID, 2), stored])
        };
        let args = ["maki", "-r", HEX_SESSION_ID].into_iter();
        let cli = Cli::parse_from(args.chain(remote.into_iter().flat_map(|at| ["--remote", at])));

        let refused = open(
            &host,
            &cli,
            Path::new(RESUME_CWD),
            policy(),
            StartConfig::default(),
        )
        .await;

        let error = refused.err().expect(EXPECTED_ERROR).to_string();
        assert!(error.contains(BUSY_HINT), "{error}");
        let command = expected.map(|target| format!("  maki --remote {target} -r {id}  "));
        assert_eq!(error.contains("--remote"), command.is_some(), "{error}");
        assert!(
            command.is_none_or(|command| error.contains(&command)),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_headless_run_has_no_picker_for_a_bare_resume() {
        let host = Recorder::listing(vec![listed(NEWEST_ID, 1)]);
        let cli = Cli::parse_from(["maki", "-p", "-r"]);

        let refused = open(
            &host,
            &cli,
            Path::new(RESUME_CWD),
            policy(),
            StartConfig::default(),
        )
        .await;

        let Err(error) = refused else {
            panic!("{PICKER_NEEDS_ID}");
        };
        assert_eq!(error.to_string(), PICKER_NEEDS_ID);
    }

    #[tokio::test]
    async fn continue_with_nothing_listed_starts_a_new_one() {
        let host = Recorder::listing(Vec::new());
        let cli = Cli::parse_from(["maki", "-c"]);

        let opened = open(
            &host,
            &cli,
            Path::new(RESUME_CWD),
            policy(),
            StartConfig::default(),
        )
        .await
        .expect(OPENS);

        assert_eq!(opened.start_type, START_FRESH);
        assert_eq!(asked(host.opened()), Asked::New(None));
    }
}
