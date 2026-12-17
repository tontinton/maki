//! The one vocabulary every driver uses to talk about a persisted session.

use std::sync::Arc;

use arc_swap::ArcSwap;
use maki_providers::{ContextGauge, Message, TokenUsage};
use maki_storage::StateDir;
use maki_storage::frame::StoredFrame;
use maki_storage::id::{MakiId, SessionRef};
use maki_storage::sessions::{
    SAVE_FAILED, Session, SessionClaim, SessionError, SessionMeta, StoredMode, StoredThinking,
};
use thiserror::Error;
use tracing::warn;

use crate::agent::{
    History, HistorySnapshot, RunContextBuilder, SharedHeader, SharedMessages, publish_live_session,
};
use crate::types::EventSender;
use crate::{
    AgentInput, AgentMode, AgentRunParams, RunLedger, RunTotals, SessionMailbox, ToolOutput,
};

pub const NOTHING_TO_STORE: &str = "session has no messages, nothing to store";

/// The one spelling of a persisted maki session. It cannot live in
/// maki-storage: [`ToolOutput`] is ours, and maki-storage must not depend on us.
pub type StoredSession = Session<Message, TokenUsage, ToolOutput>;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("{NOTHING_TO_STORE}")]
    Empty,
    #[error(transparent)]
    Session(#[from] SessionError),
}

/// Writes a session nobody holds yet, under its own claim, which drops once
/// it is on disk.
pub fn store_new(session: StoredSession, dir: &StateDir) -> Result<MakiId, StoreError> {
    let claim = SessionClaim::acquire(session.id, dir)?;
    save_new(session, &claim, dir)
}

/// Every new session reaches the disk through here. One with no messages is
/// refused, since the picker and `--continue` would offer it as a dead entry.
/// The check runs on what is about to be written, so a history that repaired
/// down to nothing is caught too.
pub fn save_new(
    mut session: StoredSession,
    claim: &SessionClaim,
    dir: &StateDir,
) -> Result<MakiId, StoreError> {
    if session.messages().is_empty() {
        return Err(StoreError::Empty);
    }
    session.save(claim, dir)?;
    Ok(session.id)
}

/// The tool ids a turn names. Every subagent transcript and tool output is
/// keyed by one, so this is the shape reachability is computed from.
pub fn message_tool_ids(message: &Message) -> Vec<String> {
    message
        .tool_uses()
        .map(|(id, _, _)| id.to_owned())
        .collect()
}

/// A session read to show or export and never write: kept to what its live
/// transcript reaches, so opening a session whose log still holds what a
/// compaction summarized pulls the live conversation into memory and not the
/// whole history of it. The file is left exactly as it was, archives included,
/// which is where the records a reader cannot name anymore belong.
pub fn read_pruned(id: MakiId, dir: &StateDir) -> Result<StoredSession, SessionError> {
    let mut session = StoredSession::read_only(id, dir)?;
    session.prune_unreachable(message_tool_ids);
    Ok(session)
}

/// What a session says about itself besides its transcript: what export and
/// `maki.session.read` answer with.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionHeader {
    pub cwd: String,
    /// Empty until a turn picks one.
    pub model: String,
    pub title: String,
    pub mode: Option<StoredMode>,
    pub thinking: Option<StoredThinking>,
    pub fast: bool,
    pub usage: TokenUsage,
    pub context_size: u32,
    pub updated_at: u64,
    /// A turn is running. Always false for a session read from disk.
    pub working: bool,
}

impl SessionHeader {
    pub fn of(session: &StoredSession) -> Self {
        Self {
            cwd: session.cwd.clone(),
            model: session.model.clone(),
            title: session.title.clone(),
            mode: session.meta.mode,
            thinking: session.meta.thinking,
            fast: session.meta.fast,
            usage: session.token_usage,
            context_size: session.meta.context_size,
            updated_at: session.updated_at,
            working: false,
        }
    }
}

/// A transcript a driver starts from. The id comes from the caller, because
/// every entry point resolves one and reports it before the run starts, and a
/// second answer minted here would not be the one the user was told.
pub struct Resumed {
    pub id: SessionRef,
    /// The transcript to run on. It is moved out of [`Self::session`] when
    /// there is one, so the two never hold two copies of it.
    pub history: Vec<Message>,
    /// The provider's last prompt count for `history`, so a resumed run budgets
    /// from a measurement instead of an estimate.
    pub context_size: u32,
    /// The prefix `history` was sent under, so the next request can extend it
    /// instead of starting the cache and the model's reasoning over.
    pub frame: Option<Arc<StoredFrame>>,
    /// The stored session `history` came out of, if the driver read one. The
    /// run writes back into it, so the title, spending and meta survive without
    /// a second parse of the file. `None` when nothing is stored under the id
    /// yet, or when the driver owns the session and persists it itself.
    pub session: Option<StoredSession>,
}

impl Resumed {
    /// A session nothing has been stored for yet. Not [`Default`], because
    /// minting an id is a decision, and reaching for it by accident writes a
    /// transcript under an id nobody reported.
    pub fn fresh() -> Self {
        Self::empty(SessionRef::generate())
    }

    /// A run under `id` with nothing read from disk for it.
    pub fn empty(id: SessionRef) -> Self {
        Self {
            id,
            history: Vec::new(),
            context_size: 0,
            frame: None,
            session: None,
        }
    }

    /// A run continuing a session the driver already loaded.
    pub fn stored(id: SessionRef, mut session: StoredSession) -> Self {
        Self {
            id,
            history: session.drain_messages(),
            context_size: session.meta.context_size,
            frame: session.frame().cloned(),
            session: Some(session),
        }
    }
}

/// Everything a session run owns: what it said, how big that is, what it
/// spent, and where it is written. [`AgentRunParams`] already wants `history`
/// and `gauge` under one owner, and the store joins them so a driver cannot
/// hold a transcript it never persists.
///
/// The transcript is only reachable through [`Self::turn`] or
/// [`Self::turn_as_before`], whose guard writes it back when it drops, so
/// "built an agent and forgot to persist it" is not a mistake a driver can
/// make.
///
/// Work moved off a turn can keep spending after the last turn ended.
/// Dropping the track writes that spend, so a driver drops it once the work
/// is stopped.
pub struct SessionTrack {
    history: History,
    gauge: ContextGauge,
    store: SessionStore,
    /// Every turn's ledger is its child, so a round lands here once, when it
    /// is paid, even from work that moved off a turn that ended long ago.
    spend: Arc<RunLedger>,
    /// What the session had spent before this process opened it.
    opened_usage: TokenUsage,
    /// The part of `spend` some turn's ledger reported.
    reported: RunTotals,
}

impl SessionTrack {
    /// Built once the provider resolves, so a run that never started leaves no
    /// file behind.
    ///
    /// Takes the claim by value, so nobody else can write the session for as
    /// long as this track can. It also names the dir the run writes to, the
    /// one its history was read from.
    ///
    /// Holds `mailbox`, so the live session outlives the last write, which
    /// stores the receipts still in it.
    ///
    /// Publishes the transcript and the settings under the session's id, so
    /// `maki.session.messages`, `export` and `read` work under a headless
    /// driver too, before anything is saved.
    ///
    /// Bills the session to `spend`, which the driver keeps to read what this
    /// process spent once nothing can add to it.
    pub fn open(
        resumed: Resumed,
        claim: SessionClaim,
        mailbox: SessionMailbox,
        spend: Arc<RunLedger>,
        cwd: &str,
    ) -> Self {
        let mirror: SharedMessages = Arc::new(ArcSwap::from_pointee(HistorySnapshot::default()));
        let store = SessionStore::open(claim, mailbox, resumed.session, cwd);
        publish_live_session(resumed.id.id(), &mirror, &store.header);
        Self {
            opened_usage: store.session.token_usage,
            store,
            history: History::restored(resumed.history)
                .with_frame(resumed.frame)
                .with_mirror(mirror),
            gauge: ContextGauge::restored(resumed.context_size),
            spend,
            reported: RunTotals::default(),
        }
    }

    /// One turn against this transcript. The returned guard is the only way to
    /// reach [`AgentRunParams`] and it persists on drop. An
    /// [`Agent`](crate::Agent) built from it borrows the guard, so borrowck
    /// puts the write after the run without the driver arranging it.
    ///
    /// The spec lands here rather than at the end because a driver picks its
    /// model before it builds the agent. Since this is the only path to a
    /// write, no stored session can carry a spec no turn ran on.
    ///
    /// The settings come from `input` for the same reason: they are what the
    /// turn really runs under, so readers and the saved file never report a
    /// mode the driver switched away from.
    ///
    /// The turn's ledger opens with what moved work spent that no turn
    /// reported yet. Moved work sends no events a frontend sees, so this
    /// turn's `Done` is where that spend shows up.
    pub fn turn(&mut self, model_spec: String, input: &AgentInput) -> SessionTurn<'_> {
        let meta = &mut Arc::make_mut(&mut self.store.session).meta;
        meta.mode = Some(match input.mode {
            AgentMode::Build => StoredMode::Build,
            AgentMode::Plan(_) => StoredMode::Plan,
        });
        meta.thinking = Some(input.thinking.into());
        meta.fast = input.fast;
        meta.workflow = input.workflow;
        self.turn_as_before(model_spec)
    }

    /// A [`Self::turn`] with no input, like a `/compact`, so the settings
    /// stay what the last turn ran under.
    pub fn turn_as_before(&mut self, model_spec: String) -> SessionTurn<'_> {
        let unreported = self.spend.totals().since(&self.reported);
        let ledger = RunLedger::carrying(&self.spend, unreported);
        Arc::make_mut(&mut self.store.session).set_model(model_spec);
        self.store.publish_header(true);
        SessionTurn {
            track: self,
            ledger,
        }
    }

    /// Puts what the session spent on it, and writes it when that or the
    /// transcript moved since the last write. A turn that changed nothing
    /// writes nothing: a write would move `updated_at`, which reorders
    /// `--continue`, stamp a model no turn ran on, and commit the
    /// restore-time repair over the only copy of the transcript.
    fn settle(&mut self) {
        let mut usage = self.opened_usage;
        usage += self.spend.totals().usage;
        if usage == self.store.session.token_usage && !self.history.has_unsaved() {
            return;
        }
        let history = &mut self.history;
        let store = &mut self.store;
        match store.record_turn(history.snapshot(), self.gauge.size(), usage) {
            Ok(()) => history.mark_saved(),
            // Only headless runs save through here (the TUI has its own
            // writer), so printing cannot tear a drawn frame.
            Err(e) => {
                warn!(error = %e, session_id = %store.session.id, "failed to persist session");
                eprintln!("{SAVE_FAILED}{}: {e}", store.session.id);
            }
        }
    }
}

impl Drop for SessionTrack {
    fn drop(&mut self) {
        self.settle();
    }
}

/// A turn in progress. See [`SessionTrack::turn`].
pub struct SessionTurn<'a> {
    track: &'a mut SessionTrack,
    ledger: Arc<RunLedger>,
}

impl SessionTurn<'_> {
    /// What the turn's agent bills to. The session's spend holds all of it,
    /// so the agent must be built with this one.
    pub fn ledger(&self) -> Arc<RunLedger> {
        Arc::clone(&self.ledger)
    }

    /// The tool catalog the last prompt ran with, stored ones included, so a
    /// turn with no input of its own keeps the frame that prompt had.
    pub fn workflow(&self) -> bool {
        self.track.store.session.meta.workflow
    }

    pub fn run_params(
        &mut self,
        event_tx: EventSender,
        context: RunContextBuilder,
    ) -> AgentRunParams<'_> {
        AgentRunParams {
            history: &mut self.track.history,
            gauge: &mut self.track.gauge,
            event_tx,
            context,
        }
    }
}

impl Drop for SessionTurn<'_> {
    fn drop(&mut self) {
        self.track.reported += self.ledger.totals();
        self.track.settle();
        self.track.store.publish_header(false);
    }
}

struct SessionStore {
    claim: SessionClaim,
    mailbox: SessionMailbox,
    /// An `Arc` because [`Session::checkpoint`] adopts into one. Nothing else
    /// holds it between turns, so editing it copies nothing.
    session: Arc<StoredSession>,
    /// `session`'s header as readers see it, republished whenever it moves.
    header: SharedHeader,
}

impl SessionStore {
    /// Opening touches no file: the driver either read the session already or
    /// there is nothing under the id to read. A session nothing was written for
    /// yet is held in memory until [`Self::record_turn`] has something to
    /// store, so every file on disk has a transcript in it. The blank model
    /// spec is [`SessionTrack::turn`]'s to fill, and it runs before any write.
    fn open(
        claim: SessionClaim,
        mailbox: SessionMailbox,
        stored: Option<StoredSession>,
        cwd: &str,
    ) -> Self {
        let session = stored.unwrap_or_else(|| {
            let mut session = StoredSession::new("", cwd);
            session.id = claim.id();
            session
        });
        Self {
            claim,
            mailbox,
            header: Arc::new(ArcSwap::from_pointee(SessionHeader::of(&session))),
            session: Arc::new(session),
        }
    }

    fn publish_header(&self, working: bool) {
        self.header.store(Arc::new(SessionHeader {
            working,
            ..SessionHeader::of(&self.session)
        }));
    }

    /// `context_size` travels with the messages, since a resumed session seeds
    /// its gauge from it. Stored without one, the next process is back to
    /// estimating a transcript this one had measured.
    ///
    /// An empty transcript is not a session, the same rule [`save_new`]
    /// holds a new one to. An empty log is one the picker offers and `--continue`
    /// resolves to, so a run killed before its first turn would leave a dead
    /// entry behind for good. The same guard stops a history that sanitized
    /// down to nothing from replacing the copy it was restored from.
    ///
    /// The receipts still unsettled go with the transcript that holds them,
    /// so a process that dies with work out leaves a resume something to
    /// tell the model.
    ///
    /// The transcript is adopted the way the TUI's writer adopts it, so after
    /// this process's first write a turn that only grew it is an append.
    fn record_turn(
        &mut self,
        snapshot: &HistorySnapshot,
        context_size: u32,
        usage: TokenUsage,
    ) -> Result<(), SessionError> {
        if snapshot.messages.is_empty() {
            Arc::make_mut(&mut self.session).token_usage = usage;
            return Ok(());
        }
        let meta = SessionMeta {
            context_size,
            pending_background: self.mailbox.unsettled(),
            ..self.session.meta.clone()
        };
        StoredSession::checkpoint(
            &mut self.session,
            Some(snapshot),
            meta,
            usage,
            message_tool_ids,
        );
        self.claim.persist(&self.session)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use maki_providers::{ContentBlock, Role};
    use maki_storage::frame::PromptFacts;
    use maki_storage::id::MakiId;
    use maki_storage::sessions::{SESSIONS_DIR, generate_title};
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::sync::mpsc::unbounded_channel;

    use crate::tools::RequestTools;
    use crate::{BackgroundNotice, InputSource, RunContext, SessionDefaults, TaskEnd};

    use super::*;
    use crate::agent::testing::sync_builder;
    use crate::agent::{live_header, live_history};

    const SESSION_ID: &str = "01965087-4c71-7f00-8000-000000000000";
    const CWD: &str = "/project";
    const MODEL_SPEC: &str = "anthropic/claude-test";
    const OTHER_SPEC: &str = "other/model";
    const CONTEXT_SIZE: u32 = 42_000;
    const PROMPT: &str = "fix the login bug";
    const WRAPPED_PROMPT: &str = "Memories: the login uses OAuth.\n\nfix the login bug";
    const OBSERVATION: &str = "build failed";
    const TITLE: &str = "a title the user set";
    const PLAN_PATH: &str = "/plans/plan.md";
    const NO_EMPTY_FILE: &str = "a session with no transcript must not be on disk";
    const NO_EMPTY_LATEST: &str = "an empty session must not be what --continue resolves to";
    const NOT_WIPED: &str = "an empty history must not replace the transcript it came from";
    const UNTOUCHED: &str = "a run that changed nothing must not rewrite the log";
    const RETRIED: &str = "a turn a failed write dropped has to reach disk on the next one";
    const REPAIRED: &str = "a turn that ran on the repaired transcript has to store it repaired";
    const APPENDED: &str =
        "a later turn must append to the file the first one wrote, not replace it";
    const LINKED_LOG: &str = "linked.jsonl";
    const ORPHAN_TOOL_ID: &str = "tool-nobody-called";
    const ORPHAN_RESULT: &str = "ok";
    const DEAD_TASK: &str = "task-no-message-names";
    const FRAME_SYSTEM: &str = "system the session was sent under";
    const FRAME_FINGERPRINT: &str = "0123456789abcdef";
    const FRAME_MCP_TOOL: &str = "srv__tool";
    const FRAME_KEPT: &str = "a resumed process must send the prefix the transcript was sent under";
    const THINKING: StoredThinking = StoredThinking::Adaptive;
    const TURN_INPUT_TOKENS: u64 = 1_000;
    const TURNS: u64 = 2;
    const SETTINGS_TRACKED: &str = "readers and the file must report what the last turn ran under";
    const USAGE_SUMMED: &str =
        "every turn's bill must add up on the session, in memory and on disk";
    const BACKGROUND_TASK_ID: &str = "toolu_bg";
    const BACKGROUND_RESULT: &str = "build finished";
    const UNSETTLED_STORED: &str = "a receipt the model still waits on must reach the meta";
    const SETTLED_CLEARED: &str = "a result a run read must leave the meta";
    const TURN_COST: f64 = 0.25;
    const LATE_COST: f64 = 0.5;
    const LATE_INPUT_TOKENS: u64 = 300;
    const LATE_REPORTED: &str = "the next turn must report what moved work spent after its turn";
    const LATE_REPORTED_ONCE: &str = "late spend already reported must not be billed twice";
    const LATE_STORED: &str =
        "what moved work spent after the last turn must count once, with no turn to carry it";

    fn session_id() -> MakiId {
        SESSION_ID.parse().unwrap()
    }

    fn log_path(tmp: &TempDir) -> PathBuf {
        tmp.path()
            .join(SESSIONS_DIR)
            .join(format!("{}.jsonl", session_id()))
    }

    /// Stores a prompt followed by a tool result with no call in front of it,
    /// which is what a transcript cut off mid-turn leaves behind, and reopens
    /// it. [`History::restored`] drops the orphan, so the reopened run holds a
    /// repaired copy that differs from the file.
    fn reopen_with_orphan(tmp: &TempDir) -> SessionTrack {
        let orphan = Message {
            role: Role::User,
            content: vec![ContentBlock::tool_result(
                ORPHAN_TOOL_ID,
                ORPHAN_RESULT,
                false,
            )],
            ..Default::default()
        };
        push_turn(&mut track_on(tmp), MODEL_SPEC, |params| {
            params.history.push(Message::user(PROMPT.into()));
            params.history.push(orphan);
        });
        open_track(
            Resumed::stored(SessionRef::from(session_id()), load(tmp)),
            claim(tmp),
        )
    }

    fn state_dir(tmp: &TempDir) -> StateDir {
        StateDir::from_path(tmp.path().to_path_buf())
    }

    fn load(tmp: &TempDir) -> StoredSession {
        StoredSession::load(session_id(), &state_dir(tmp)).unwrap()
    }

    fn resumed() -> Resumed {
        Resumed::empty(SessionRef::from(session_id()))
    }

    fn claim(tmp: &TempDir) -> SessionClaim {
        SessionClaim::acquire(session_id(), &state_dir(tmp)).expect("nothing else holds it")
    }

    fn open_track(resumed: Resumed, claim: SessionClaim) -> SessionTrack {
        let mailbox = SessionMailbox::register(resumed.id.id());
        SessionTrack::open(resumed, claim, mailbox, Arc::default(), CWD)
    }

    fn track_on(tmp: &TempDir) -> SessionTrack {
        open_track(resumed(), claim(tmp))
    }

    fn input(mode: AgentMode) -> AgentInput {
        let defaults = SessionDefaults {
            fast: true,
            workflow: false,
            thinking: Some(THINKING),
        };
        AgentInput::from_defaults(
            PROMPT.into(),
            mode,
            Vec::new(),
            defaults,
            InputSource::Headless,
        )
    }

    fn run_params<'a>(turn: &'a mut SessionTurn<'_>) -> AgentRunParams<'a> {
        turn.run_params(
            EventSender::new(unbounded_channel().0, 0),
            sync_builder(|_, _| RunContext::fixed(String::new(), RequestTools::default())),
        )
    }

    fn push_turn(track: &mut SessionTrack, spec: &str, edit: impl FnOnce(AgentRunParams<'_>)) {
        let mut turn = track.turn(spec.to_owned(), &input(AgentMode::Build));
        edit(run_params(&mut turn));
    }

    fn push_prompt(track: &mut SessionTrack, spec: &str, text: &str) {
        push_turn(track, spec, |params| {
            params.history.push(Message::user(text.into()))
        });
    }

    /// A run killed before its first turn has to leave nothing behind, neither
    /// a file under its id nor something for `--continue` to land on. `maki -p`
    /// is the reason: it is short, scripted and interrupted often, and the
    /// previous session in the directory has to stay the one `-c` finds.
    #[test_case(false ; "a run that never took a turn")]
    #[test_case(true ; "a turn that produced no messages")]
    fn a_run_with_no_transcript_leaves_nothing_behind(took_turn: bool) {
        let tmp = TempDir::new().unwrap();
        let mut track = track_on(&tmp);
        if took_turn {
            push_turn(&mut track, MODEL_SPEC, |_| {});
        }
        drop(track);

        assert!(
            StoredSession::load(session_id(), &state_dir(&tmp)).is_err(),
            "{NO_EMPTY_FILE}"
        );
        assert!(
            StoredSession::claim_latest(CWD, &state_dir(&tmp))
                .expect("an empty store is readable")
                .is_none(),
            "{NO_EMPTY_LATEST}"
        );
    }

    /// The same guard from the other side: once a transcript is stored, a turn
    /// that ends with an empty history leaves it alone instead of emptying the
    /// only copy of it.
    #[test]
    fn an_empty_history_does_not_wipe_a_stored_transcript() {
        let tmp = TempDir::new().unwrap();
        let mut track = track_on(&tmp);
        push_prompt(&mut track, MODEL_SPEC, PROMPT);
        push_turn(&mut track, MODEL_SPEC, |params| params.history.truncate(0));

        assert_eq!(load(&tmp).messages().len(), 1, "{NOT_WIPED}");
    }

    /// What a driver pushes through `run_params` is on disk once the turn ends,
    /// under the id, cwd, spec, title and measured size a resumed run reads
    /// back. Nothing here calls a save, ending the turn is the save.
    ///
    /// The observation is in there because it is the message kind a transcript
    /// can lose silently: it is not part of the model's reply, so nothing
    /// downstream complains when it fails to round trip.
    #[test]
    fn a_finished_turn_round_trips_through_disk() {
        let tmp = TempDir::new().unwrap();
        let mut track = track_on(&tmp);
        let messages = vec![
            Message::user(PROMPT.into()),
            Message::observation(OBSERVATION.into()),
        ];
        push_turn(&mut track, MODEL_SPEC, |params| {
            for message in &messages {
                params.history.push(message.clone());
            }
            *params.gauge = ContextGauge::restored(CONTEXT_SIZE);
        });

        let loaded = load(&tmp);
        assert_eq!(loaded.id, session_id());
        assert_eq!(loaded.cwd, CWD);
        assert_eq!(loaded.model, MODEL_SPEC);
        assert_eq!(loaded.title, generate_title(&messages));
        assert_eq!(loaded.messages().len(), 2);
        assert!(loaded.messages()[1].is_observation());
        assert_eq!(
            loaded.meta.context_size, CONTEXT_SIZE,
            "a resumed session seeds its gauge from this, so it has to be stored"
        );
    }

    /// Headless runs save only through `record_turn`, so the typed text has
    /// to reach the title through it while the log keeps the rewrite.
    #[test]
    fn a_wrapped_prompt_saves_the_typed_title() {
        let tmp = TempDir::new().unwrap();
        let mut track = track_on(&tmp);
        push_turn(&mut track, MODEL_SPEC, |params| {
            params.history.offer_title_source(PROMPT, WRAPPED_PROMPT);
            params.history.push(Message::user(WRAPPED_PROMPT.into()));
        });

        let loaded = load(&tmp);
        assert_eq!(loaded.title, PROMPT);
        assert_eq!(loaded.messages()[0].user_text(), Some(WRAPPED_PROMPT));
    }

    /// `updated_at` counts whole seconds, so a rewrite in the same second as
    /// the seed could leave the bytes as they were. The orphan closes that
    /// gap: the reopened history has already dropped it, so any rewrite at
    /// all changes the file.
    #[test_case(0 ; "a run that took no turn")]
    #[test_case(1 ; "a turn that changed nothing")]
    fn a_run_that_changed_nothing_leaves_the_file_alone(turns: usize) {
        let tmp = TempDir::new().unwrap();
        let mut track = reopen_with_orphan(&tmp);
        let before = std::fs::read(log_path(&tmp)).unwrap();

        for _ in 0..turns {
            push_turn(&mut track, OTHER_SPEC, |_| {});
        }
        drop(track);

        assert_eq!(
            std::fs::read(log_path(&tmp)).unwrap(),
            before,
            "{UNTOUCHED}"
        );
    }

    /// Compaction lands on the store as a shorter list, and the tool state
    /// of the turns it dropped has to go with them: otherwise it rides every
    /// later rewrite and lands in each archive again.
    #[test]
    fn record_turn_drops_tool_state_the_summary_dropped() {
        fn call(id: &str) -> Message {
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::tool_use(id, "bash", serde_json::json!({}))],
                ..Default::default()
            }
        }
        fn output() -> Arc<ToolOutput> {
            Arc::new(ToolOutput::Plain("output".into()))
        }
        let tmp = TempDir::new().unwrap();
        let mut track = track_on(&tmp);
        let session = Arc::make_mut(&mut track.store.session);
        session.insert_tool_output("gone".into(), output());
        session.insert_tool_output("kept".into(), output());

        track
            .store
            .record_turn(
                &HistorySnapshot::new(vec![call("gone"), call("kept")]),
                CONTEXT_SIZE,
                TokenUsage::default(),
            )
            .unwrap();
        assert!(load(&tmp).tool_outputs().contains_key("gone"));

        track
            .store
            .record_turn(
                &HistorySnapshot::new(vec![Message::user("summary".into()), call("kept")]),
                CONTEXT_SIZE,
                TokenUsage::default(),
            )
            .unwrap();
        let compacted = load(&tmp);
        assert!(!compacted.tool_outputs().contains_key("gone"));
        assert!(compacted.tool_outputs().contains_key("kept"));
    }

    /// A task moved to the background saves its transcript only when the
    /// prompt ends, so a plain appended turn must not prune the state it
    /// holds under ids the log has never seen.
    #[test]
    fn record_turn_keeps_state_of_runs_beside_the_chat() {
        let tmp = TempDir::new().unwrap();
        let mut track = track_on(&tmp);
        Arc::make_mut(&mut track.store.session)
            .insert_tool_output("live".into(), Arc::new(ToolOutput::Plain("x".into())));

        track
            .store
            .record_turn(
                &HistorySnapshot::new(vec![Message::user("next turn".into())]),
                CONTEXT_SIZE,
                TokenUsage::default(),
            )
            .unwrap();

        assert!(load(&tmp).tool_outputs().contains_key("live"));
    }

    /// A summary that swallows the turns a task was spawned in takes that
    /// task's transcript and outputs into the same rewrite, while a task whose
    /// result is still owed keeps everything it needs to report back with.
    #[test]
    fn record_turn_prunes_the_task_state_a_summary_orphaned() {
        fn call(id: &str) -> Message {
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::tool_use(id, "task", serde_json::json!({}))],
                ..Default::default()
            }
        }
        let tmp = TempDir::new().unwrap();
        let mut track = track_on(&tmp);
        for task in ["task-summarized", "task-running"] {
            let session = Arc::make_mut(&mut track.store.session);
            session.set_subagent_messages(
                task.into(),
                vec![call(&format!("{task}-tool"))],
                message_tool_ids,
            );
            session.insert_tool_output(task.into(), Arc::new(ToolOutput::Plain("receipt".into())));
            session.insert_tool_output(
                format!("{task}-tool"),
                Arc::new(ToolOutput::Plain("output".into())),
            );
        }
        track
            .store
            .record_turn(
                &HistorySnapshot::new(vec![call("task-summarized"), call("task-running")]),
                CONTEXT_SIZE,
                TokenUsage::default(),
            )
            .unwrap();
        track.store.mailbox.track("task-running");

        track
            .store
            .record_turn(
                &HistorySnapshot::new(vec![Message::user("so far".into())]),
                CONTEXT_SIZE,
                TokenUsage::default(),
            )
            .unwrap();

        let stored = load(&tmp);
        for task in ["task-summarized", "task-running"] {
            let kept = task == "task-running";
            assert_eq!(
                stored.subagent_messages().contains_key(task),
                kept,
                "{task} transcript"
            );
            for id in [task.to_owned(), format!("{task}-tool")] {
                assert_eq!(stored.tool_outputs().contains_key(&id), kept, "{id} output");
            }
        }
    }

    /// A reader that shows or exports a session leaves it alone: pruning to
    /// what the transcript reaches happens in memory, and the file keeps every
    /// record, archives included, for whoever asks for an older window.
    #[test]
    fn a_read_only_load_prunes_memory_and_leaves_the_file_alone() {
        let tmp = TempDir::new().unwrap();
        let mut session = StoredSession::new(MODEL_SPEC, CWD);
        session.id = session_id();
        session.push_message(Message::user(PROMPT.into()));
        session.set_subagent_messages(
            DEAD_TASK.into(),
            vec![Message::user("working".into())],
            message_tool_ids,
        );
        session.insert_tool_output(
            DEAD_TASK.into(),
            Arc::new(ToolOutput::Plain("output".into())),
        );
        session.save(&claim(&tmp), &state_dir(&tmp)).unwrap();
        let before = std::fs::read(log_path(&tmp)).unwrap();

        let pruned = read_pruned(session_id(), &state_dir(&tmp)).unwrap();

        assert!(pruned.subagent_messages().is_empty());
        assert!(!pruned.tool_outputs().contains_key(DEAD_TASK));
        assert_eq!(
            std::fs::read(log_path(&tmp)).unwrap(),
            before,
            "{UNTOUCHED}"
        );
    }

    #[test]
    fn a_turn_that_changed_something_writes_the_repair_with_it() {
        let tmp = TempDir::new().unwrap();
        push_prompt(&mut reopen_with_orphan(&tmp), OTHER_SPEC, "second");

        let has_tool_result = load(&tmp)
            .messages()
            .iter()
            .flat_map(|m| &m.content)
            .any(|b| matches!(b, ContentBlock::ToolResult { .. }));
        assert!(!has_tool_result, "{REPAIRED}");
    }

    /// The second turn changes nothing, so only the flag the failed write
    /// left set can make it save.
    #[test]
    fn a_failed_save_is_retried_by_the_next_turn() {
        let tmp = TempDir::new().unwrap();
        let mut track = track_on(&tmp);
        // A directory where the rewrite puts its temp file: `File::create`
        // cannot replace it, so the save fails before anything lands.
        let blocker = log_path(&tmp).with_extension("jsonl.tmp");
        std::fs::create_dir(&blocker).unwrap();
        push_prompt(&mut track, MODEL_SPEC, PROMPT);
        assert!(
            StoredSession::load(session_id(), &state_dir(&tmp)).is_err(),
            "the blocked write cannot have landed"
        );

        std::fs::remove_dir(&blocker).unwrap();
        push_turn(&mut track, MODEL_SPEC, |_| {});
        drop(track);

        assert_eq!(load(&tmp).messages().len(), 1, "{RETRIED}");
    }

    /// A hard link keeps the inode the first turn wrote, which a rename-based
    /// rewrite would leave behind.
    #[test_case(true ; "a turn that grew the transcript")]
    #[test_case(false ; "a turn that only paid")]
    fn a_later_turn_appends_to_the_file_the_first_wrote(grows: bool) {
        let tmp = TempDir::new().unwrap();
        let mut track = track_on(&tmp);
        push_prompt(&mut track, MODEL_SPEC, PROMPT);
        let linked = tmp.path().join(LINKED_LOG);
        std::fs::hard_link(log_path(&tmp), &linked).unwrap();
        let first = std::fs::read(&linked).unwrap();

        let mut turn = track.turn(MODEL_SPEC.into(), &input(AgentMode::Build));
        turn.ledger().add(tokens(TURN_INPUT_TOKENS), None, None);
        if grows {
            run_params(&mut turn)
                .history
                .push(Message::user(OBSERVATION.into()));
        }
        drop(turn);

        let second = std::fs::read(&linked).unwrap();
        assert!(
            second.len() > first.len() && second.starts_with(&first),
            "{APPENDED}"
        );
        assert_eq!(second, std::fs::read(log_path(&tmp)).unwrap(), "{APPENDED}");
    }

    /// The next process continues the transcript instead of starting one
    /// beside it, which is the whole point of `-c` and `-r`. The title and plan
    /// are set only in memory, so they reach disk only if the run writes back
    /// into the session it was handed rather than reading the file again.
    #[test]
    fn reopening_resumes_the_stored_session() {
        let tmp = TempDir::new().unwrap();
        push_prompt(&mut track_on(&tmp), MODEL_SPEC, PROMPT);
        let mut stored = load(&tmp);
        stored.set_title(TITLE.to_owned());
        stored.meta.plan_path = Some(PLAN_PATH.to_owned());

        let mut track = open_track(
            Resumed::stored(SessionRef::from(session_id()), stored),
            claim(&tmp),
        );
        push_prompt(&mut track, OTHER_SPEC, PROMPT);

        let loaded = load(&tmp);
        assert_eq!(loaded.messages().len(), 2);
        assert_eq!(loaded.model, OTHER_SPEC);
        assert_eq!(loaded.title, TITLE);
        assert_eq!(loaded.meta.plan_path.as_deref(), Some(PLAN_PATH));
    }

    /// A turn that never touches the frame still saves the transcript, and
    /// must save the frame next to it. Otherwise every resume starts a new
    /// prefix and loses the cache and the thinking.
    #[test]
    fn the_frame_survives_a_resume_and_the_next_turn() {
        let tmp = TempDir::new().unwrap();
        let frame = Arc::new(StoredFrame::new(
            FRAME_SYSTEM.into(),
            FRAME_FINGERPRINT.into(),
            Some(PromptFacts {
                cwd: CWD.into(),
                ..Default::default()
            }),
            vec![serde_json::json!({ "name": FRAME_MCP_TOOL })],
        ));
        let resumed = Resumed {
            history: vec![Message::user(PROMPT.into())],
            frame: Some(Arc::clone(&frame)),
            ..resumed()
        };
        let mut track = open_track(resumed, claim(&tmp));
        push_prompt(&mut track, MODEL_SPEC, OBSERVATION);
        drop(track);

        let stored = load(&tmp);
        assert_eq!(stored.frame(), Some(&frame), "{FRAME_KEPT}");
        let reopened = open_track(
            Resumed::stored(SessionRef::from(session_id()), stored),
            claim(&tmp),
        );
        assert_eq!(reopened.history.frame(), Some(&frame), "{FRAME_KEPT}");
    }

    /// `maki.session.messages` under a headless driver reads what the track
    /// publishes, so the restored transcript and every turn after it have to
    /// be there, and gone once the run ends. The id is minted so no other test
    /// holding the shared one can publish over it.
    #[test]
    fn open_publishes_the_live_transcript_until_dropped() {
        let tmp = TempDir::new().unwrap();
        let id = MakiId::generate();
        let resumed = Resumed {
            history: vec![Message::user(PROMPT.into())],
            ..Resumed::empty(SessionRef::from(id))
        };
        let claim = SessionClaim::acquire(id, &state_dir(&tmp)).expect("nothing else holds it");
        let mut track = open_track(resumed, claim);

        let restored = live_history(id).expect("an open track is live");
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].user_text(), Some(PROMPT));

        push_prompt(&mut track, MODEL_SPEC, OBSERVATION);
        let pushed = live_history(id).expect("an open track is live");
        assert_eq!(pushed.len(), 2);
        assert_eq!(pushed[1].user_text(), Some(OBSERVATION));

        drop(track);
        assert!(live_history(id).is_none());
    }

    /// Export and `read` of a headless session answer from this before the
    /// first save, so it has to follow the turn: the model it runs on, the
    /// title it earned, and whether one is running.
    #[test]
    fn open_publishes_the_header_and_each_turn_moves_it() {
        let tmp = TempDir::new().unwrap();
        let id = MakiId::generate();
        let claim = SessionClaim::acquire(id, &state_dir(&tmp)).expect("nothing else holds it");
        let mut track = open_track(Resumed::empty(SessionRef::from(id)), claim);

        let opened = live_header(id).expect("an open track publishes its header");
        assert_eq!(opened.cwd, CWD);
        assert!(!opened.working);

        let turn = track.turn(MODEL_SPEC.into(), &input(AgentMode::Build));
        let running = live_header(id).unwrap();
        assert_eq!(running.model, MODEL_SPEC);
        assert!(running.working);
        drop(turn);

        push_prompt(&mut track, MODEL_SPEC, PROMPT);
        let finished = live_header(id).unwrap();
        assert!(!finished.working);
        assert_eq!(
            finished.title,
            generate_title(&[Message::user(PROMPT.into())])
        );

        drop(track);
        assert!(live_header(id).is_none());
    }

    /// A process that dies with work out leaves only the meta to say so, and
    /// a result a run has read is no longer something to report lost.
    #[test]
    fn each_turn_stores_the_receipts_still_unsettled() {
        let tmp = TempDir::new().unwrap();
        let id = MakiId::generate();
        let mailbox = SessionMailbox::register(id);
        let claim = SessionClaim::acquire(id, &state_dir(&tmp)).expect("nothing else holds it");
        let mut track = open_track(Resumed::empty(SessionRef::from(id)), claim);
        let stored = || StoredSession::load(id, &state_dir(&tmp)).unwrap();

        mailbox.track(BACKGROUND_TASK_ID);
        push_prompt(&mut track, MODEL_SPEC, PROMPT);
        assert_eq!(
            stored().meta.pending_background,
            [BACKGROUND_TASK_ID],
            "{UNSETTLED_STORED}"
        );

        mailbox.settle(
            BACKGROUND_TASK_ID,
            Some(BackgroundNotice {
                markdown: false,
                text: BACKGROUND_RESULT.into(),
                display: None,
                wake: true,
                end: TaskEnd::Finished,
            }),
        );
        push_turn(&mut track, MODEL_SPEC, |params| {
            for notice in mailbox.drain() {
                params.history.push(notice);
            }
        });
        assert!(
            stored().meta.pending_background.is_empty(),
            "{SETTLED_CLEARED}"
        );
    }

    /// A headless driver keeps no other record of its settings or its spend,
    /// so the turn has to put them on the session, where `read`, `export` and
    /// the next resume look.
    #[test]
    fn each_turn_records_its_settings_and_adds_its_usage() {
        let tmp = TempDir::new().unwrap();
        let id = MakiId::generate();
        let claim = SessionClaim::acquire(id, &state_dir(&tmp)).expect("nothing else holds it");
        let mut track = open_track(Resumed::empty(SessionRef::from(id)), claim);
        let usage = TokenUsage {
            input: TURN_INPUT_TOKENS,
            ..Default::default()
        };
        for _ in 0..TURNS {
            let mut turn = track.turn(MODEL_SPEC.into(), &input(AgentMode::Plan(PLAN_PATH.into())));
            turn.ledger().add(usage, None, None);
            run_params(&mut turn)
                .history
                .push(Message::user(PROMPT.into()));
        }

        let header = live_header(id).unwrap();
        let stored = SessionHeader::of(&StoredSession::load(id, &state_dir(&tmp)).unwrap());
        for header in [&*header, &stored] {
            assert_eq!(header.mode, Some(StoredMode::Plan), "{SETTINGS_TRACKED}");
            assert_eq!(header.thinking, Some(THINKING), "{SETTINGS_TRACKED}");
            assert!(header.fast, "{SETTINGS_TRACKED}");
            assert_eq!(
                header.usage.input,
                TURN_INPUT_TOKENS * TURNS,
                "{USAGE_SUMMED}"
            );
        }
    }

    #[test]
    fn a_turn_that_pays_on_an_empty_history_still_reports_its_usage() {
        let tmp = TempDir::new().unwrap();
        let id = MakiId::generate();
        let claim = SessionClaim::acquire(id, &state_dir(&tmp)).expect("nothing else holds it");
        let mut track = open_track(Resumed::empty(SessionRef::from(id)), claim);

        let turn = track.turn(MODEL_SPEC.into(), &input(AgentMode::Build));
        turn.ledger().add(tokens(TURN_INPUT_TOKENS), None, None);
        drop(turn);

        assert_eq!(
            live_header(id).unwrap().usage.input,
            TURN_INPUT_TOKENS,
            "{USAGE_SUMMED}"
        );
    }

    fn tokens(input: u64) -> TokenUsage {
        TokenUsage {
            input,
            ..Default::default()
        }
    }

    /// A turn that pays its own round and moves work off, which keeps billing
    /// the turn's ledger through the one returned.
    fn turn_leaving_moved_work(track: &mut SessionTrack) -> Arc<RunLedger> {
        let mut turn = track.turn(MODEL_SPEC.into(), &input(AgentMode::Build));
        turn.ledger()
            .add(tokens(TURN_INPUT_TOKENS), Some(TURN_COST), None);
        run_params(&mut turn)
            .history
            .push(Message::user(PROMPT.into()));
        RunLedger::child(&turn.ledger())
    }

    /// A moved subagent keeps billing the ledger of the turn it left after
    /// that turn reported, and its events reach no frontend. The next turn
    /// reports the late spend, once, and the session stores it.
    #[test]
    fn moved_work_spend_lands_on_the_next_turn_once() {
        let tmp = TempDir::new().unwrap();
        let mut track = track_on(&tmp);
        let moved = turn_leaving_moved_work(&mut track);
        moved.add(tokens(LATE_INPUT_TOKENS), Some(LATE_COST), None);

        let reports: Vec<RunTotals> = (0..TURNS)
            .map(|_| {
                let mut turn = track.turn(MODEL_SPEC.into(), &input(AgentMode::Build));
                run_params(&mut turn)
                    .history
                    .push(Message::user(PROMPT.into()));
                turn.ledger().totals()
            })
            .collect();

        assert_eq!(reports[0].usage.input, LATE_INPUT_TOKENS, "{LATE_REPORTED}");
        assert_eq!(reports[0].cost, Some(LATE_COST), "{LATE_REPORTED}");
        assert_eq!(reports[1].usage.input, 0, "{LATE_REPORTED_ONCE}");
        assert_eq!(reports[1].cost, None, "{LATE_REPORTED_ONCE}");
        assert_eq!(
            SessionHeader::of(&load(&tmp)).usage.input,
            TURN_INPUT_TOKENS + LATE_INPUT_TOKENS,
            "{USAGE_SUMMED}"
        );
    }

    /// Moved work can pay while a later turn runs. That turn's ledger is not
    /// the one it bills, so the turn after reports it.
    #[test]
    fn spend_during_a_later_turn_is_reported_by_the_next() {
        let tmp = TempDir::new().unwrap();
        let mut track = track_on(&tmp);
        let moved = turn_leaving_moved_work(&mut track);
        let during = {
            let turn = track.turn(MODEL_SPEC.into(), &input(AgentMode::Build));
            moved.add(tokens(LATE_INPUT_TOKENS), Some(LATE_COST), None);
            turn.ledger().totals()
        };
        let next = track
            .turn(MODEL_SPEC.into(), &input(AgentMode::Build))
            .ledger()
            .totals();

        assert_eq!(during.usage.input, 0, "{LATE_REPORTED_ONCE}");
        assert_eq!(next.usage.input, LATE_INPUT_TOKENS, "{LATE_REPORTED}");
    }

    /// Work moved off the last turn keeps paying until it is stopped, and no
    /// turn may come to carry it: `-p` lapsing, a stopped task, a closed
    /// session. Dropping the track stores it, and the driver's spend reads
    /// it, each once, also when a later turn already carried part of it.
    #[test_case(0 ; "no turn after the move")]
    #[test_case(1 ; "a turn carried part of it")]
    fn spend_after_the_last_turn_lands_when_the_track_drops(turns_after_move: u32) {
        let tmp = TempDir::new().unwrap();
        let spend = Arc::<RunLedger>::default();
        let mailbox = SessionMailbox::register(session_id());
        let mut track =
            SessionTrack::open(resumed(), claim(&tmp), mailbox, Arc::clone(&spend), CWD);
        let moved = turn_leaving_moved_work(&mut track);
        for _ in 0..turns_after_move {
            moved.add(tokens(LATE_INPUT_TOKENS), Some(LATE_COST), None);
            push_prompt(&mut track, MODEL_SPEC, PROMPT);
        }
        moved.add(tokens(LATE_INPUT_TOKENS), Some(LATE_COST), None);
        drop(track);

        let late_rounds = u64::from(turns_after_move) + 1;
        let expected_input = TURN_INPUT_TOKENS + LATE_INPUT_TOKENS * late_rounds;
        assert_eq!(
            SessionHeader::of(&load(&tmp)).usage.input,
            expected_input,
            "{LATE_STORED}"
        );
        let spent = spend.totals();
        assert_eq!(spent.usage.input, expected_input, "{LATE_STORED}");
        assert_eq!(
            spent.cost,
            Some(TURN_COST + LATE_COST * late_rounds as f64),
            "{LATE_STORED}"
        );
    }

    /// `-p` lapsing with a moved call out: the driver's mailbox clones are
    /// gone by the time late spend makes the dropped track write. That write
    /// must still store the receipt, or a resume never tells the model its
    /// task was lost.
    #[test]
    fn the_last_write_keeps_receipts_after_the_driver_lets_go() {
        let tmp = TempDir::new().unwrap();
        let id = MakiId::generate();
        let mailbox = SessionMailbox::register(id);
        let claim = SessionClaim::acquire(id, &state_dir(&tmp)).expect("nothing else holds it");
        let mut track = SessionTrack::open(
            Resumed::empty(SessionRef::from(id)),
            claim,
            mailbox.clone(),
            Arc::default(),
            CWD,
        );
        mailbox.track(BACKGROUND_TASK_ID);
        let moved = turn_leaving_moved_work(&mut track);
        drop(mailbox);

        moved.add(tokens(LATE_INPUT_TOKENS), Some(LATE_COST), None);
        drop(track);

        let stored = StoredSession::load(id, &state_dir(&tmp)).unwrap();
        assert_eq!(
            stored.token_usage.input,
            TURN_INPUT_TOKENS + LATE_INPUT_TOKENS,
            "{LATE_STORED}"
        );
        assert_eq!(
            stored.meta.pending_background,
            [BACKGROUND_TASK_ID],
            "{UNSETTLED_STORED}"
        );
    }
}
