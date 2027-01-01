//! What `-c`, `-r`, `--fork-session` and `--session-id` mean. One definition,
//! so the TUI, the SDK and `--print` cannot disagree about a flag again. Each
//! asks its host for the session ([`open`]), which claims, reads and forks. And how
//! a tab gets its session again after a `/reload` or another dial ([`reopen`]).

use std::fmt::Display;
use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use color_eyre::Result;
use color_eyre::eyre::{Report, eyre};
use maki_agent::session::StoredSession;
use maki_otel::emit::{START_CONTINUE, START_FRESH, START_RESUME};
use maki_protocol::{
    ApiError, HostInfo, HostLink, LinkState, ListFilter, OpenSession as HostOpen, Policy,
    RejectCode, SessionApi, SessionId, SessionInfo, StartConfig, plain_line,
};
use maki_server::LocalHost;
use maki_storage::StateDir;
use maki_storage::id::{MakiId, SessionRef};
use maki_storage::sessions::SessionError;
use maki_ui::{OpenedTab, TabLeft, tab_policy};
use thiserror::Error;
use tokio::time::sleep;
use tracing::{info, warn};

use crate::cli::Cli;
use crate::cmd::folder_of_host;
use crate::remote::{Machine, Target};

const NO_PREVIOUS_SESSION: &str = "no previous session found for this directory, starting new";
const LATEST_UNREADABLE: &str = "failed to load latest session, starting new";
/// Between them the id, and why behind them.
const LAST_SESSION: &str = "The last session here";
const STARTS_OVER: &str = "cannot be opened, so this is a new one:";
/// The same for a tab that is opened again.
const LOST_SESSION: &str = "A tab could not go on with its session";
const INPUT_STAYS: &str = "so it has a new one, with what was in its input:";
/// How often a tab asks for its session over a link that drops each time. Each of them waits
/// until that is up again.
const REOPEN_TRIES: u32 = 10;
const REOPEN_PAUSE: Duration = Duration::from_secs(1);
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

/// What `-r` or `-c` points at, settled before the host is asked for it.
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

    /// Starting over suits a latest session that is missing or will not
    /// parse. A busy one is intact and just belongs to someone else, and
    /// quietly opening another session would hide that. A session named by id
    /// has to open or fail loudly.
    fn starts_over(&self, error: &ApiError) -> bool {
        matches!(self, Self::Latest(_))
            && matches!(error, ApiError::NotFound { .. } | ApiError::Internal { .. })
    }

    /// What the user has to hear of that.
    fn given_up(&self, error: &ApiError) -> String {
        warn!(%error, "{LATEST_UNREADABLE}");
        let id = self.reference();
        let error = match error {
            ApiError::Internal { message } => message.clone(),
            error => error.to_string(),
        };
        plain_line(&format!("{LAST_SESSION}, {id}, {STARTS_OVER} {error}"))
    }
}

/// The host cannot open a session, and there is more than one sensible way out.
#[derive(Debug, Error)]
#[error("{text}")]
struct Refused {
    session: SessionId,
    text: String,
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
    /// Why `-c` starts a new session although there is one to go on with.
    pub notice: Option<String>,
}

/// Opens what the flags name on `host`: `-c` resumes the session a person had open last in `cwd`, `-r` the one
/// named, `--fork-session` or a `--session-id` naming another session forks
/// it, and anything else opens a new one. It works the same on a host in another
/// process.
pub async fn open(
    host: &dyn SessionApi,
    cli: &Cli,
    cwd: &Path,
    policy: Policy,
    config: StartConfig,
) -> Result<Opened> {
    let source = match &cli.resume {
        Some(Some(raw)) => Some(Source::Named(parse_id(raw)?)),
        Some(None) if cli.print || cli.fork_session => {
            return Err(eyre!(PICKER_NEEDS_ID));
        }
        // A fresh session for the picker to open over.
        Some(None) => None,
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
    // `--fork-session` promises to leave the original alone, however the id lands.
    let in_place = !cli.fork_session
        && target
            .as_ref()
            .is_none_or(|target| original.id() == target.id());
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

/// [`open`] for the first tab on the host of this process.
pub async fn open_here(
    host: &LocalHost,
    cli: &Cli,
    cwd: &Path,
    config: StartConfig,
    storage: &StateDir,
) -> Result<Opened> {
    match open(host, cli, cwd, tab_policy(), config).await {
        Ok(opened) => Ok(opened),
        Err(refused) => Err(why_here(refused, storage).await),
    }
}

/// What a host of this process refused, as the files here say it. They know which process has
/// a session open, and if that is a background host there is a command that reaches it.
async fn why_here(refused: Report, storage: &StateDir) -> Report {
    if let Some(ApiError::Internal { message }) = refused.downcast_ref() {
        return eyre!(message.clone());
    }
    let session = match refused.downcast_ref() {
        // One without a message has no file yet, and another maki can have it all the same.
        Some(ApiError::NotFound { session }) => Some(session),
        _ => {
            let unopened = refused.downcast_ref::<Refused>();
            unopened.map(|refused| &refused.session)
        }
    };
    let Some(Ok(id)) = session.map(|session| session.0.parse::<MakiId>()) else {
        return refused;
    };
    let Err(why) = StoredSession::claim_and_load(id, storage) else {
        return refused;
    };
    let SessionError::Busy { owner, .. } = &why else {
        return refused;
    };
    let folder = match *owner {
        Some(owner) => folder_of_host(owner, storage).await,
        None => None,
    };
    let here = Target {
        machine: Machine::Local,
        folder: None,
    };
    let there = folder.map(|folder| here.resume_command(&id.to_string(), &folder));
    eyre!(ways_out(&why, there.as_deref()))
}

/// Opens a tab again that the last UI left to `host`, which `resume` asks for its session by
/// [`TabLeft::resume`], and again if the `link` there drops. That comes from the writer of the
/// process if no disk has all of it yet, else from its file. Without either it never had a
/// message, and starts anew under its id.
///
/// If nobody held the session meanwhile, another maki can have it by now. Then the tab gets a
/// new one. Returns what the user has to hear of that, and of a setting that is gone.
pub async fn reopen<R: Future<Output = Result<SessionInfo, ApiError>>>(
    host: &dyn SessionApi,
    link: &dyn HostLink,
    left: &TabLeft,
    resume: impl Fn() -> R,
) -> Result<(OpenedTab, Option<String>)> {
    let mut tries = 0;
    let error = loop {
        let error = match left.reopened(host, resume().await).await {
            Ok(opened) => return Ok(opened),
            Err(error) => error,
        };
        let is_gone = matches!(*link.state().borrow(), LinkState::Gone(_));
        if is_gone || !matches!(error, ApiError::Transport { .. }) {
            break error;
        }
        tries += 1;
        if tries == REOPEN_TRIES {
            return Err(Report::new(error));
        }
        sleep(REOPEN_PAUSE).await;
    };
    warn!(%error, session_id = %left.id, "a tab lost its session between two UIs");
    let notice = plain_line(&format!(
        "{LOST_SESSION}, {}, {INPUT_STAYS} {error}",
        left.id
    ));
    let (tab, _) = left.anew(host, None).await?;
    Ok((tab, Some(notice)))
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
            let text = format!("{ID_IN_USE}: {id}\n{hint}");
            let session = SessionId(id);
            Report::new(Refused { session, text })
        }
        ApiError::AlreadyOpen { ref session } => {
            let session = session.clone();
            let said = plain_line(&error.to_string());
            let text = ways_out(&said, there.as_deref());
            Report::new(Refused { session, text })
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
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use clap::Parser;
    use maki_protocol::{
        BackgroundMode, Command, CommandAck, CommandKey, Draft, ExcludedTools, HostInfo,
        QuestionMode, SameProcess, SessionSummary, SessionTotals, SubscribeRequest, Subscription,
        SubscriptionId,
    };
    use maki_providers::{Message, TokenUsage};
    use maki_server::HostParams;
    use maki_server::testing::sessions::log_in;
    use maki_server::testing::{ScriptedProvider, ScriptedStack};
    use maki_storage::sessions::SessionClaim;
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
    /// The id as it was typed, and the words of a tab on another host.
    const NO_SESSION_ERROR: &str = "no session 01965087-4c71-7f00-8000-000000000000";
    const FRESH_MODEL: &str = "anthropic/claude-fresh";
    const CONTEXT_SIZE: u32 = 4_242;
    const ID_PLACEHOLDER: &str = "{id}";
    const SURVIVED: &str = "a refused run must leave the session it pointed at alone";
    const COPY_ON_DISK: &str = "a copy has to be a session on disk before the run starts";
    const RESUME_CWD: &str = "/project/resume";
    const STORED_INPUT_TOKENS: u64 = 1_234;
    /// A session id spelled as the hex uuid a Claude Code compatible client
    /// sends, rather than the base58 a `MakiId` renders.
    const HEX_SESSION_ID: &str = "01965087-4c71-7f00-8000-0000000000aa";
    const SPELLING: &str = "the reported id must keep the spelling the caller sent";
    const NOTHING_OPENED: &str = "the run opened nothing";
    const NOT_USED: &str = "not used by an open";
    const OPENS: &str = "the run opens a session";
    const LINK_DROPPED: &str = "the link dropped";
    const MINTED_ID: &str = "minted-by-the-host";
    const OLDER_ID: &str = "CNK1hV6GWoysH3KQMm5wv";
    const NEWEST_ID: &str = "CNK1hV6GWoysH3KQMm5ww";
    const TEMPDIR: &str = "create a temp dir";
    const CLAIMED: &str = "claim the session";
    const SAVED: &str = "write session to disk";
    const BROKEN: &str = "nobody can open it";
    const HELD_ELSEWHERE: &str = "another run holds it";
    const SOURCE_ON_DISK: &str = "the source is on disk";
    const ID_PARSES: &str = "the test id is a valid session id";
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

    /// The own host of a TUI, as each start makes one.
    fn host(storage: &StateDir) -> LocalHost {
        let stack = ScriptedStack::new(ScriptedProvider::new(Vec::new()));
        LocalHost::new(HostParams {
            is_tui: true,
            ..HostParams::new(Arc::new(stack), storage.clone())
        })
    }

    async fn start(
        host: &LocalHost,
        args: &[&str],
        stored: MakiId,
        cwd: &str,
        storage: &StateDir,
    ) -> Result<Opened> {
        let config = StartConfig::default();
        let cli = cli(args, stored);
        open_here(host, &cli, Path::new(cwd), config, storage).await
    }

    async fn refusal(args: &[&str], stored: MakiId, cwd: &str, storage: &StateDir) -> String {
        match start(&host(storage), args, stored, cwd, storage).await {
            Err(e) => e.to_string(),
            Ok(opened) => panic!("{EXPECTED_ERROR} {}", opened.info.id),
        }
    }

    fn opened_id(opened: &Opened) -> MakiId {
        opened.info.id.0.parse().expect(ID_PARSES)
    }

    fn user_texts(id: MakiId, storage: &StateDir) -> Vec<String> {
        let stored = StoredSession::load(id, storage).expect(COPY_ON_DISK);
        let texts = stored.messages().iter().filter_map(|m| m.user_text());
        texts.map(str::to_owned).collect()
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
    #[test_case(&["-c", "--session-id", ID_PLACEHOLDER], START_CONTINUE, true ; "an id the run already resolved to")]
    #[test_case(&["-r", ID_PLACEHOLDER, "--session-id", ID_PLACEHOLDER], START_RESUME, true ; "the resumed id spelled twice")]
    #[tokio::test]
    async fn flags_pick_a_session_and_a_start_type(
        args: &[&str],
        expected_start: &str,
        is_stored: bool,
    ) {
        let (_dir, storage, cwd, stored) = storage_with_stored_session();
        let host = host(&storage);
        let opened = start(&host, args, stored, &cwd, &storage).await;
        let opened = opened.expect(OPENS);

        assert_eq!(opened.start_type, expected_start);
        assert_eq!(opened_id(&opened) == stored, is_stored);
    }

    /// A copy claims only the id it writes, so a session another run has open
    /// copies like a closed one and comes out of it byte for byte the same.
    #[test_case(&["-c", "--fork-session"] ; "forking the latest session")]
    #[test_case(&["-r", ID_PLACEHOLDER, "--fork-session"] ; "forking a named session")]
    #[test_case(&["-c", "--session-id", UNUSED_SESSION_ID] ; "redirecting the latest session")]
    #[tokio::test]
    async fn a_session_another_run_holds_can_still_be_copied(args: &[&str]) {
        let (_dir, storage, cwd, stored) = storage_with_stored_session();
        let _other_run = SessionClaim::acquire(stored, &storage).expect(HELD_ELSEWHERE);
        let source_file = log_in(storage.path(), stored);
        let before = fs::read(&source_file).expect(SOURCE_ON_DISK);

        let host = host(&storage);
        let opened = start(&host, args, stored, &cwd, &storage).await;
        let copy = opened_id(&opened.expect(OPENS));

        assert_ne!(copy, stored);
        assert_eq!(user_texts(copy, &storage), [STORED_MESSAGE]);
        let after = fs::read(&source_file).expect(SURVIVED);
        assert_eq!(after, before, "{SURVIVED}");
    }

    /// The user would take it for lost history, or go on without a word of it.
    #[test_case(|_| HALF_A_HEADER.into() ; "a_file_cut_short")]
    #[test_case(|log| log.replacen(LOG_FORMAT, NEWER_FORMAT, 1) ; "one_of_a_newer_maki")]
    #[tokio::test]
    async fn continue_says_why_it_starts_over(breaks: fn(&str) -> String) {
        let (_dir, storage, cwd) = empty_storage();
        let stored = save_session(&storage, &cwd, STORED_SPEC, STORED_MESSAGE);
        let log = log_in(storage.path(), stored);
        let whole = fs::read_to_string(&log).expect(SOURCE_ON_DISK);
        let broken = breaks(&whole);
        assert_ne!(broken, whole);
        fs::write(&log, &broken).unwrap();
        let why = StoredSession::load(stored, &storage).expect_err(BROKEN);

        let host = host(&storage);
        let opened = start(&host, &["-c"], stored, &cwd, &storage).await;
        let opened = opened.expect(OPENS);

        assert_ne!(opened_id(&opened), stored);
        let notice = opened.notice.expect(STARTS_OVER);
        assert!(notice.contains(&stored.to_string()), "{notice}");
        assert!(notice.ends_with(&plain_line(&why.to_string())), "{notice}");
        assert_eq!(fs::read_to_string(&log).expect(SURVIVED), broken);
        // Named, it is refused with the same words.
        let named = refusal(&["-r", ID_PLACEHOLDER], stored, &cwd, &storage).await;
        assert_eq!(named, why.to_string());
    }

    /// Both ways of copying write the new session before the run starts, so a run that
    /// dies in its first turn leaves it. The original is still there to resume.
    #[test_case(&["-r", ID_PLACEHOLDER, "--fork-session"] ; "a fork")]
    #[test_case(&["-r", ID_PLACEHOLDER, "--session-id", UNUSED_SESSION_ID] ; "a redirected write target")]
    #[tokio::test]
    async fn a_copy_is_a_session_of_its_own(args: &[&str]) {
        let (_dir, storage, cwd, stored) = storage_with_stored_session();
        let elsewhere = tempdir().expect(TEMPDIR);
        let folder = elsewhere.path().to_string_lossy();

        let host = host(&storage);
        let opened = start(&host, args, stored, &folder, &storage).await;
        let opened = opened.expect(OPENS);

        assert_eq!(opened.start_type, START_FRESH);
        let copy = StoredSession::load(opened_id(&opened), &storage).expect(COPY_ON_DISK);
        assert_eq!(copy.messages().len(), 1);
        assert_eq!(copy.cwd, folder, "{COPY_CWD}");
        assert_eq!(copy.token_usage.input, 0, "{COPY_USAGE}");
        let original = StoredSession::load(stored, &storage).expect(SURVIVED);
        assert_eq!(original.cwd, cwd, "{SURVIVED}");
        let spent = original.token_usage.input;
        assert_eq!(spent, STORED_INPUT_TOKENS, "{SURVIVED}");
    }

    /// Every `session_id` a run reports is the one of its host, so a caller that
    /// named the session by hex uuid has to be answered with the string it
    /// sent: an SDK client correlating by that string cannot be handed a second
    /// spelling of the session it just asked for.
    #[test_case(&["-r", HEX_SESSION_ID], true ; "resuming an id spelled as hex")]
    #[test_case(&["--session-id", HEX_SESSION_ID], false ; "writing under an id spelled as hex")]
    #[tokio::test]
    async fn the_reported_id_keeps_the_callers_spelling(args: &[&str], stored: bool) {
        let (_dir, storage, cwd) = empty_storage();
        let id: MakiId = HEX_SESSION_ID.parse().expect(ID_PARSES);
        if stored {
            save_session_as(&storage, id, &cwd, STORED_SPEC, STORED_MESSAGE);
        }

        let host = host(&storage);
        let opened = start(&host, args, id, &cwd, &storage).await;

        assert_eq!(opened.expect(OPENS).info.id.0, HEX_SESSION_ID, "{SPELLING}");
    }

    /// A run replaces the transcript it writes to, so `--session-id` pointing
    /// at somebody else's session has to stop: the answer to a typo cannot be
    /// deleted history. A fork gets no exemption, it continues nothing in
    /// place, and `--fork-session` promises to leave the original alone.
    #[test_case(&["--session-id", ID_PLACEHOLDER], ID_IN_USE_HINT ; "an id already in use")]
    #[test_case(&["-r", ID_PLACEHOLDER, "--session-id", ID_PLACEHOLDER, "--fork-session"], ID_IN_USE_FORK_HINT ; "a fork claiming the id it forked from")]
    #[tokio::test]
    async fn a_claimed_session_id_is_refused(args: &[&str], hint: &str) {
        let (_dir, storage, cwd, stored) = storage_with_stored_session();

        let error = refusal(args, stored, &cwd, &storage).await;

        assert!(error.contains(ID_IN_USE), "{error}");
        assert!(error.contains(hint), "{error}");
        assert_eq!(stored_messages(&storage, stored), 1, "{SURVIVED}");
    }

    /// A session flag that cannot be opened has to fail loudly. Starting fresh
    /// on the same terminal looks exactly like the history was lost.
    #[test_case(&["-r", MALFORMED_SESSION_ID], INVALID_ID_ERROR ; "a malformed id to resume")]
    #[test_case(&["--session-id", MALFORMED_SESSION_ID], INVALID_ID_ERROR ; "a malformed id to write under")]
    #[test_case(&["-r", UNUSED_SESSION_ID], NO_SESSION_ERROR ; "an id nothing was written for")]
    #[test_case(&["-r", "--print"], PICKER_NEEDS_ID ; "no picker in print mode")]
    #[test_case(&["-r", "--print", "--input-format", "stream-json"], PICKER_NEEDS_ID ; "no picker in sdk mode")]
    #[test_case(&["-r", "--fork-session"], PICKER_NEEDS_ID ; "no picker for a fork")]
    #[tokio::test]
    async fn an_unopenable_session_flag_errors(args: &[&str], expected: &str) {
        let (_dir, storage, cwd, stored) = storage_with_stored_session();

        let error = refusal(args, stored, &cwd, &storage).await;

        assert!(error.contains(expected), "{error}");
    }

    /// Two runs on one session used to both load it and both write it back, and
    /// whichever finished last wiped the other's turns. The second one is refused
    /// before any request goes out, in words that name the process. `-c` must refuse
    /// too, not quietly start a new session and hide the conflict.
    #[test_case(&["-c"], ID_PLACEHOLDER ; "two continues of the same session")]
    #[test_case(&["-r", ID_PLACEHOLDER], ID_PLACEHOLDER ; "two resumes of the same session")]
    #[test_case(&["--session-id", UNUSED_SESSION_ID], UNUSED_SESSION_ID ; "two runs naming one new session id")]
    #[tokio::test]
    async fn a_busy_session_at_the_start_is_a_plain_line(args: &[&str], busy: &str) {
        let (_dir, storage, cwd, stored) = storage_with_stored_session();
        let busy = busy.replace(ID_PLACEHOLDER, &stored.to_string());
        let busy: MakiId = busy.parse().expect(ID_PARSES);
        let _other_run = SessionClaim::acquire(busy, &storage).expect(HELD_ELSEWHERE);
        let why = SessionClaim::acquire(busy, &storage).expect_err(BROKEN);

        let error = refusal(args, stored, &cwd, &storage).await;

        assert_eq!(error, format!("{why}\n{BUSY_HINT}"));
        assert_eq!(stored_messages(&storage, stored), 1, "{SURVIVED}");
    }

    /// The chat is gone, and an empty one under the same id would hide that.
    #[test_case(true ; "one_with_messages")]
    #[test_case(false ; "one_that_never_had_any")]
    #[tokio::test]
    async fn a_session_whose_file_went_over_a_reload_is_told(has_messages: bool) {
        let (_dir, storage, cwd) = empty_storage();
        let left = TabLeft {
            id: MakiId::generate(),
            cwd: cwd.into(),
            config: StartConfig::default(),
            draft: Draft::default(),
            input: None,
            has_messages,
            is_worth_a_return: has_messages,
        };

        let host = host(&storage);
        let resume = || host.open_again(left.resume());
        let reopened = reopen(&host, &SameProcess, &left, resume).await;
        let (tab, notice) = reopened.expect(OPENS);

        assert_eq!(tab.session.id.0 != left.id.to_string(), has_messages);
        assert_eq!(notice.is_some(), has_messages);
    }

    /// A host that answers every open with the id it was proposed, or the
    /// source's, and lists `stored`. Another process has the session `busy`.
    struct Recorder {
        stored: Vec<SessionSummary>,
        busy: Option<SessionId>,
        /// So often the link drops before it answers an open.
        drops: Mutex<u32>,
        opened: Mutex<Vec<HostOpen>>,
    }

    impl Recorder {
        fn listing(stored: Vec<SessionSummary>) -> Self {
            Self {
                stored,
                busy: None,
                drops: Mutex::default(),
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
            let drops = *self.drops.lock().unwrap();
            if drops > 0 {
                *self.drops.lock().unwrap() = drops - 1;
                let message = LINK_DROPPED.into();
                return Err(ApiError::Transport { message });
            }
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

    /// The chat is still there, and a new session in its place would hide that.
    #[test_case(1, true ; "once_more")]
    #[test_case(u32::MAX, false ; "each_time")]
    #[tokio::test(start_paused = true)]
    async fn a_link_that_drops_as_a_tab_comes_back_costs_no_session(drops: u32, is_back: bool) {
        let host = Recorder {
            drops: Mutex::new(drops),
            ..Recorder::listing(Vec::new())
        };
        let left = TabLeft {
            id: HEX_SESSION_ID.parse().expect(ID_PARSES),
            cwd: RESUME_CWD.into(),
            config: StartConfig::default(),
            draft: Draft::default(),
            input: None,
            has_messages: true,
            is_worth_a_return: true,
        };

        let resume = || host.open(left.resume());
        let reopened = reopen(&host, &SameProcess, &left, resume).await;

        let reopened = reopened
            .map(|(tab, notice)| (tab.session.id.0, notice))
            .ok();
        assert_eq!(reopened, is_back.then(|| (left.id.to_string(), None)));
        let opened = host.opened.lock().unwrap();
        let is_asked = |opened: &HostOpen| matches!(opened, HostOpen::Resume { .. });
        assert!(opened.iter().all(is_asked));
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
    #[test_case(&["--remote", "box", "-r"], Asked::New(None) ; "the_list_of_a_remote_tui_opens_over_a_new_one")]
    #[tokio::test]
    async fn a_run_asks_its_host_for_what_the_flags_name(args: &[&str], expected: Asked) {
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
