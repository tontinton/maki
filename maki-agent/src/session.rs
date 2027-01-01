//! The one vocabulary every driver uses to talk about a persisted session.

use std::sync::Arc;

use arc_swap::ArcSwap;
use maki_providers::{ContextGauge, Message, TokenUsage};
use maki_storage::frame::StoredFrame;
use maki_storage::id::{MakiId, SessionRef};
use maki_storage::sessions::{
    Session, SessionClaim, SessionError, StoredMode, StoredThinking, derived_title,
};
use maki_storage::{StateDir, now_epoch};
use thiserror::Error;

use crate::agent::{
    CallIds, History, HistorySnapshot, RunContextBuilder, SharedHeader, SharedMessages,
    publish_live_session,
};
use crate::types::EventSender;
use crate::{
    AgentInput, AgentMode, AgentRunParams, RunLedger, RunTotals, SessionSpend, ToolOutput,
};

pub const NOTHING_TO_STORE: &str = "session has no messages, nothing to store";

/// The one spelling of a persisted maki session. It cannot live in
/// maki-storage: [`ToolOutput`] is ours, and maki-storage must not depend on us.
pub type StoredSession = Session<Message, TokenUsage, ToolOutput>;

/// The calls `message` makes, whose state a session keeps beside its log.
pub fn tool_use_ids(message: &Message) -> Vec<String> {
    message
        .tool_uses()
        .map(|(id, _, _)| id.to_owned())
        .collect()
}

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
    /// host writes back into it, so all it holds survives without a second
    /// parse of the file. `None` when nothing is stored under the id yet, or
    /// when the driver keeps the session itself.
    pub session: Option<Arc<StoredSession>>,
    /// What the state stored beside `history` uses, see [`CallIds::stored`].
    pub call_ids: CallIds,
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
            call_ids: CallIds::default(),
        }
    }

    /// A run continuing a session the driver already loaded.
    pub fn stored(id: SessionRef, mut session: StoredSession) -> Self {
        Self {
            id,
            history: session.drain_messages(),
            context_size: session.meta.context_size,
            frame: session.frame().cloned(),
            call_ids: CallIds::stored(&session),
            session: Some(Arc::new(session)),
        }
    }
}

/// Everything a session run owns: what it said, how big that is, what it
/// spent, and what it says of itself to readers. The host writes all of it: it
/// reads the transcript off [`Self::transcript`] and the bill off the
/// [`SessionSpend`] it handed in.
///
/// Dropping the track takes the session from `maki.session.read` and
/// `export`, so a driver holds on to it until the plugins heard the session
/// end.
pub struct SessionTrack {
    history: History,
    gauge: ContextGauge,
    transcript: SharedMessages,
    header: SessionHeader,
    /// `header` as readers see it, published whenever a turn starts or ends.
    published: SharedHeader,
    /// The last turn's, which a compaction's frame keeps.
    workflow: bool,
    /// Every turn's ledger is a child of its runs' one, so a round lands here
    /// once, when it is paid, even from work that moved off a turn that ended
    /// long ago.
    spend: SessionSpend,
    /// What the session had spent before this process opened it.
    opened_usage: TokenUsage,
    /// The part of its runs' spend some turn's ledger reported.
    reported: RunTotals,
}

impl SessionTrack {
    /// Publishes the transcript and the settings under the session's id, so
    /// `maki.session.messages`, `export` and `read` work under a headless
    /// driver too, before anything is saved.
    ///
    /// Bills the session to `spend`, which the driver keeps to read what this
    /// process spent once nothing can add to it.
    ///
    /// Every change to the transcript goes to `events` for as long as the
    /// track lives, between runs too. No run reports it on its own.
    pub fn open(resumed: Resumed, spend: SessionSpend, events: EventSender, cwd: &str) -> Self {
        let transcript: SharedMessages =
            Arc::new(ArcSwap::from_pointee(HistorySnapshot::default()));
        let history = History::restored(resumed.history)
            .with_call_ids(resumed.call_ids)
            .with_frame(resumed.frame)
            .with_mirror(Arc::clone(&transcript))
            .reporting_to(events);
        // The model is a turn's to name, and a new session has the title its
        // first turn gives it.
        let (header, workflow) = match resumed.session {
            Some(session) => (SessionHeader::of(&session), session.meta.workflow),
            None => (SessionHeader::of(&StoredSession::new("", cwd)), false),
        };
        let published = Arc::new(ArcSwap::from_pointee(header.clone()));
        publish_live_session(resumed.id.id(), &transcript, &published);
        Self {
            history,
            gauge: ContextGauge::restored(resumed.context_size),
            transcript,
            opened_usage: header.usage,
            header,
            published,
            workflow,
            spend,
            reported: RunTotals::default(),
        }
    }

    /// The transcript as it stands, for whoever writes it. It runs ahead of
    /// the events that report it.
    pub fn transcript(&self) -> &SharedMessages {
        &self.transcript
    }

    pub(crate) fn history(&self) -> &History {
        &self.history
    }

    pub(crate) fn call_ids(&self) -> &CallIds {
        self.history.call_ids()
    }

    /// One turn against this transcript. The returned guard is the only way to
    /// reach [`AgentRunParams`], and what readers hear of the session follows
    /// the turn as it drops. An [`Agent`](crate::Agent) built from it borrows
    /// the guard, so borrowck puts that after the run without the driver
    /// arranging it.
    ///
    /// The settings come from `input`: they are what the turn really runs
    /// under, so readers never report a mode the driver switched away from.
    ///
    /// The turn's ledger opens with what moved work spent that no turn
    /// reported yet. Moved work sends no events a frontend sees, so this
    /// turn's `Done` is where that spend shows up.
    pub fn turn(&mut self, model_spec: String, input: &AgentInput) -> SessionTurn<'_> {
        self.header.mode = Some(match input.mode {
            AgentMode::Build => StoredMode::Build,
            AgentMode::Plan(_) => StoredMode::Plan,
        });
        self.header.thinking = Some(input.thinking.into());
        self.header.fast = input.fast;
        self.workflow = input.workflow;
        self.turn_as_before(model_spec)
    }

    /// See [`History::report_under`].
    pub(crate) fn report_under(&mut self, run_id: u64) {
        self.history.report_under(run_id);
    }

    /// A [`Self::turn`] with no input, like a `/compact`, so the settings
    /// stay what the last turn ran under.
    pub fn turn_as_before(&mut self, model_spec: String) -> SessionTurn<'_> {
        let unreported = self.spend.runs.totals().since(&self.reported);
        let ledger = RunLedger::carrying(&self.spend.runs, unreported);
        self.header.model = model_spec;
        self.publish(true);
        SessionTurn {
            track: self,
            ledger,
        }
    }

    /// See [`History::rewind`].
    pub fn rewind(&mut self, through: Option<&str>) -> bool {
        let cut = self.history.rewind(through, &mut self.gauge);
        if cut {
            self.settle();
        }
        cut
    }

    /// What the session says of itself once a turn or a rewind changed it.
    fn settle(&mut self) {
        let snapshot = self.history.snapshot();
        let typed = snapshot.title_source.as_deref();
        if let Some(title) = derived_title(&self.header.title, typed, &snapshot.messages) {
            self.header.title = title;
        }
        self.header.usage = self.opened_usage;
        self.header.usage += self.spend.totals().usage;
        self.header.context_size = self.gauge.size();
        self.header.updated_at = now_epoch();
        self.publish(false);
    }

    fn publish(&self, working: bool) {
        self.published.store(Arc::new(SessionHeader {
            working,
            ..self.header.clone()
        }));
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
        self.track.workflow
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
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use maki_providers::{
        ContentBlock, ImageMediaType, ImageSource, Role, TaskAnswer, TaskEnd, TaskSettled,
    };
    use maki_storage::frame::PromptFacts;
    use maki_storage::sessions::{
        SESSIONS_DIR, SessionClaim, SessionMeta, StoredSubagent, generate_title,
    };
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::sync::mpsc::unbounded_channel;

    use crate::tools::RequestTools;
    use crate::{InputSource, RunContext, SessionDefaults};

    use super::*;
    use crate::agent::testing::sync_builder;
    use crate::agent::{live_header, live_history, retitle_live};

    const CWD: &str = "/project";
    const MODEL_SPEC: &str = "anthropic/claude-test";
    const PROMPT: &str = "fix the login bug";
    const SET_TITLE: &str = "a title a client set";
    const WRAPPED_PROMPT: &str = "Memories: the login uses OAuth.\n\nfix the login bug";
    const OBSERVATION: &str = "build failed";
    const TITLE: &str = "a title the user set";
    const PLAN_PATH: &str = "/plans/plan.md";
    const ORPHAN_RESULT: &str = "ok";
    const STATE_CALL: &str = "call_0";
    const STATE_CALL_USED: &str = "a new call must not take an id that stored state still uses";
    const IMAGE_CALL: &str = "toolu_image";
    const IMAGE_TOOL: &str = "view_image";
    const IMAGE_RESULT: &str = "[image: pic.png 1KB]";
    const IMAGE_DATA: &str = "aGVsbG8=";
    const FRAME_SYSTEM: &str = "system the session was sent under";
    const FRAME_FINGERPRINT: &str = "0123456789abcdef";
    const FRAME_MCP_TOOL: &str = "srv__tool";
    const FRAME_KEPT: &str = "a resumed process must send the prefix the transcript was sent under";
    const THINKING: StoredThinking = StoredThinking::Adaptive;
    const TURN_INPUT_TOKENS: u64 = 1_000;
    const TURNS: u64 = 2;
    const SETTINGS_TRACKED: &str = "readers must hear what the last turn ran under";
    const USAGE_SUMMED: &str = "every turn's bill must add up on the session";
    const BACKGROUND_TASK_ID: &str = "toolu_bg";
    const TURN_COST: f64 = 0.25;
    const LATE_COST: f64 = 0.5;
    const LATE_INPUT_TOKENS: u64 = 300;
    const LATE_REPORTED: &str = "the next turn must report what moved work spent after its turn";
    const LATE_REPORTED_ONCE: &str = "late spend already reported must not be billed twice";
    const LANDED_WAITS: &str = "what the transcript has must not wait any more";
    const APART_ON_NO_BILL: &str = "what a plugin's own session spends is on no run's bill or cap";

    fn track_of(resumed: Resumed) -> SessionTrack {
        SessionTrack::open(resumed, SessionSpend::default(), unheard(), CWD)
    }

    fn unheard() -> EventSender {
        EventSender::new(unbounded_channel().0, 0)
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
            unheard(),
            sync_builder(|_, _| RunContext::fixed(String::new(), RequestTools::default())),
        )
    }

    fn push_prompt(track: &mut SessionTrack, text: &str) {
        let mut turn = track.turn(MODEL_SPEC.into(), &input(AgentMode::Build));
        run_params(&mut turn)
            .history
            .push(Message::user(text.into()));
    }

    /// A compaction can take a moved call out of the messages and leave its
    /// tab, transcript, output and receipt behind.
    #[test_case(|session: &mut StoredSession| session.insert_tool_output(STATE_CALL.into(), Arc::new(ToolOutput::Plain(ORPHAN_RESULT.into()))) ; "a_tool_output")]
    #[test_case(|session: &mut StoredSession| session.set_subagents(vec![stored_subagent(STATE_CALL)]) ; "a_subagent")]
    #[test_case(|session: &mut StoredSession| session.set_subagent_messages(STATE_CALL.into(), vec![Message::user(PROMPT.into())], tool_use_ids) ; "a_subagent_transcript")]
    #[test_case(|session: &mut StoredSession| session.set_subagent_messages(BACKGROUND_TASK_ID.into(), vec![calling(STATE_CALL)], tool_use_ids) ; "a_call_in_a_transcript")]
    #[test_case(|session: &mut StoredSession| session.meta.pending_background.push(STATE_CALL.into()) ; "a_receipt")]
    #[test_case(|session: &mut StoredSession| session.meta.forgotten_tasks.push(STATE_CALL.into()) ; "a_deleted_task")]
    fn a_resume_counts_the_ids_of_stored_state_as_used(store: fn(&mut StoredSession)) {
        let mut session = StoredSession::new(MODEL_SPEC, CWD);
        store(&mut session);

        let track = track_of(Resumed::stored(SessionRef::from(session.id), session));

        assert!(track.call_ids().contains(STATE_CALL), "{STATE_CALL_USED}");
    }

    fn calling(id: &str) -> Message {
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::tool_use(
                id,
                IMAGE_TOOL,
                serde_json::json!({}),
            )],
            ..Default::default()
        }
    }

    fn stored_subagent(id: &str) -> StoredSubagent {
        StoredSubagent {
            tool_use_id: id.into(),
            name: TITLE.into(),
            model: None,
            thinking: None,
            fast: false,
            plugin: None,
            parent_call: None,
            cost: None,
            started_at: None,
            ended_at: None,
            error: None,
        }
    }

    /// A reopened session draws each image under its call again, so the link
    /// is in the file with the image, and the repair of a resume keeps it.
    #[test]
    fn an_image_keeps_its_call_through_a_reload() {
        let tmp = TempDir::new().unwrap();
        let dir = StateDir::from_path(tmp.path().to_path_buf());
        let linked = ContentBlock::Image {
            source: ImageSource::new(ImageMediaType::Png, IMAGE_DATA.into()),
            tool_use_id: Some(IMAGE_CALL.into()),
        };
        let mut session = StoredSession::new(MODEL_SPEC, CWD);
        session.replace_messages(vec![
            Message::user(PROMPT.into()),
            calling(IMAGE_CALL),
            Message {
                content: vec![
                    ContentBlock::tool_result(IMAGE_CALL, IMAGE_RESULT, false),
                    linked.clone(),
                ],
                ..Default::default()
            },
        ]);
        let id = store_new(session, &dir).unwrap();

        let loaded = StoredSession::load(id, &dir).unwrap();
        let restored = History::restored(loaded.messages().to_vec());

        let results = restored.as_slice().last().unwrap();
        assert_eq!(results.content.last(), Some(&linked));
    }

    /// A write cut short can keep a receipt, and a reply behind it, and lose the
    /// record that says a result is owed. One settled in an earlier write is not.
    #[test]
    fn a_receipt_cut_off_from_its_record_is_owed() {
        let tmp = TempDir::new().unwrap();
        let dir = StateDir::from_path(tmp.path().to_path_buf());
        let receipt_for = |id: &str| Message {
            receipts: vec![id.into()],
            ..Message::user(ORPHAN_RESULT.into())
        };
        let mut session = StoredSession::new(MODEL_SPEC, CWD);
        let claim = SessionClaim::acquire(session.id, &dir).unwrap();
        session.push_message(receipt_for(STATE_CALL));
        claim.persist(&session).unwrap();
        session.push_message(receipt_for(BACKGROUND_TASK_ID));
        session.push_message(calling(IMAGE_CALL));
        claim.persist(&session).unwrap();
        lose_the_last_record(&dir, session.id);

        let loaded = StoredSession::read_only(session.id, &dir).unwrap();
        assert_eq!(loaded.messages(), session.messages());
        assert_eq!(loaded.meta.pending_background, [BACKGROUND_TASK_ID]);
    }

    fn lose_the_last_record(dir: &StateDir, id: MakiId) {
        let log = dir.path().join(SESSIONS_DIR).join(format!("{id}.jsonl"));
        let written = fs::read_to_string(&log).unwrap();
        let (kept, _record) = written.trim_end().rsplit_once('\n').unwrap();
        fs::write(&log, kept).unwrap();
    }

    /// The first write after a load starts the file over. What only a newer build
    /// can read is archived before that. An unknown block is kept in the file, and
    /// what old builds wrote and no build reads any more is no loss.
    #[test_case(true, r#""t":"msg","d":{"role":"narrator","content":[]}"# ; "newer_role")]
    #[test_case(true, r#""t":"sub_msg","sub":"a","d":{"role":"user","content":[],"kind":"aside"}"# ; "newer_kind_in_a_subagent")]
    #[test_case(true, r#""t":"out","id":"a","d":{"Hologram":{"text":"x"}}"# ; "newer_output")]
    #[test_case(true, r#""t":"out","id":"a","d":"Hologram""# ; "newer_output_without_fields")]
    #[test_case(false, r#""t":"msg","d":{"role":"user","content":[{"type":"hologram"}]}"# ; "newer_block")]
    #[test_case(false, r#""t":"out","id":"a","d":{"GlobResult":{"files":["a.rs"]}}"# ; "old_glob")]
    #[test_case(false, r#""t":"out","id":"a","d":{"GrepResult":{"entries":[{"path":"a.rs","matches":[]}]}}"# ; "old_grep")]
    #[test_case(false, r#""t":"out","id":"a","d":{"Diff":{"path":"a.rs","hunks":[],"summary":"s"}}"# ; "old_diff")]
    #[test_case(false, r#""t":"out","id":"a","d":{"MemoryRead":{"path":"a.md","lines":[]}}"# ; "old_memory_read")]
    #[test_case(false, r#""t":"out","id":"a","d":{"MemoryWrite":{"path":"a.md","lines":[]}}"# ; "old_memory_write")]
    #[test_case(false, r#""t":"out","id":"a","d":{"QuestionAnswers":[{"question":"q","answer":"a"}]}"# ; "old_question")]
    fn only_a_loss_to_a_newer_build_is_archived(is_archived: bool, fields: &str) {
        let tmp = TempDir::new().unwrap();
        let dir = StateDir::from_path(tmp.path().to_path_buf());
        let mut session = StoredSession::new(MODEL_SPEC, CWD);
        session.push_message(Message::user(PROMPT.into()));
        let id = store_new(session, &dir).unwrap();
        let log = dir.path().join(SESSIONS_DIR).join(format!("{id}.jsonl"));
        let found = fs::read_to_string(&log).unwrap() + "{" + fields + "}\n";
        fs::write(&log, found).unwrap();

        let (mut session, claim) = StoredSession::claim_and_load(id, &dir).unwrap();
        session.push_message(Message::user(OBSERVATION.into()));
        claim.persist(&session).unwrap();

        let windows = StoredSession::archive_windows(id, &dir);
        assert_eq!(windows.len(), usize::from(is_archived));
    }

    /// The record before a write cut short still says that the answer is owed and
    /// the prompt is queued, while the transcript has both already. The same words
    /// queued twice wait once more, and a receipt nobody answered stays owed.
    #[test]
    fn what_landed_without_its_record_waits_no_more() {
        let tmp = TempDir::new().unwrap();
        let dir = StateDir::from_path(tmp.path().to_path_buf());
        let answer = Message {
            answers: Some(TaskAnswer::Settles(TaskSettled {
                task: BACKGROUND_TASK_ID.into(),
                end: TaskEnd::Finished,
            })),
            ..Message::observation(OBSERVATION.into())
        };
        let steered = Message::user_display(WRAPPED_PROMPT.into(), PROMPT.into());
        let mut session = StoredSession::new(MODEL_SPEC, CWD);
        let claim = SessionClaim::acquire(session.id, &dir).unwrap();
        session.push_message(Message {
            receipts: vec![BACKGROUND_TASK_ID.into(), STATE_CALL.into()],
            ..Message::user(PROMPT.into())
        });
        session.meta.pending_background = vec![BACKGROUND_TASK_ID.into(), STATE_CALL.into()];
        session.meta.queued_messages = [PROMPT, TITLE, PROMPT].map(str::to_owned).to_vec();
        claim.persist(&session).unwrap();
        session.push_message(answer);
        session.push_message(steered);
        claim.persist(&session).unwrap();
        lose_the_last_record(&dir, session.id);

        let meta = StoredSession::read_only(session.id, &dir).unwrap().meta;
        assert_eq!(meta.pending_background, [STATE_CALL], "{LANDED_WAITS}");
        assert_eq!(meta.queued_messages, [TITLE, PROMPT], "{LANDED_WAITS}");
    }

    /// The typed text reaches the title while the transcript keeps the rewrite.
    #[test]
    fn a_wrapped_prompt_gives_the_typed_title() {
        let id = MakiId::generate();
        let mut track = track_of(Resumed::empty(SessionRef::from(id)));
        let mut turn = track.turn(MODEL_SPEC.into(), &input(AgentMode::Build));
        let history = run_params(&mut turn).history;
        history.offer_title_source(PROMPT, WRAPPED_PROMPT);
        history.push(Message::user(WRAPPED_PROMPT.into()));
        drop(turn);

        assert_eq!(live_header(id).unwrap().title, PROMPT);
        let snapshot = track.transcript().load();
        assert_eq!(snapshot.title_source.as_deref(), Some(PROMPT));
        assert_eq!(snapshot.messages[0].user_text(), Some(WRAPPED_PROMPT));
    }

    /// A turn that never touches the frame shows it beside the transcript all
    /// the same, for the host to store. Otherwise every resume starts a new
    /// prefix and loses the cache and the thinking.
    #[test]
    fn the_frame_survives_a_resume_and_the_next_turn() {
        let frame = Arc::new(StoredFrame::new(
            FRAME_SYSTEM.into(),
            FRAME_FINGERPRINT.into(),
            Some(PromptFacts {
                cwd: CWD.into(),
                ..Default::default()
            }),
            vec![serde_json::json!({ "name": FRAME_MCP_TOOL })],
        ));
        let mut track = track_of(Resumed {
            history: vec![Message::user(PROMPT.into())],
            frame: Some(Arc::clone(&frame)),
            ..Resumed::fresh()
        });
        push_prompt(&mut track, OBSERVATION);

        let snapshot = track.transcript().load_full();
        assert_eq!(snapshot.frame.as_ref(), Some(&frame), "{FRAME_KEPT}");
        let mut stored = Arc::new(StoredSession::new(MODEL_SPEC, CWD));
        StoredSession::checkpoint(
            &mut stored,
            Some(&snapshot),
            SessionMeta::default(),
            TokenUsage::default(),
            tool_use_ids,
            Vec::new,
        );
        let stored = Arc::unwrap_or_clone(stored);
        let reopened = track_of(Resumed::stored(SessionRef::from(stored.id), stored));
        assert_eq!(reopened.history.frame(), Some(&frame), "{FRAME_KEPT}");
    }

    /// `maki.session.messages` under a headless driver reads what the track
    /// publishes, so the restored transcript and every turn after it have to
    /// be there, and gone once the run ends.
    #[test]
    fn open_publishes_the_live_transcript_until_dropped() {
        let id = MakiId::generate();
        let mut track = track_of(Resumed {
            history: vec![Message::user(PROMPT.into())],
            ..Resumed::empty(SessionRef::from(id))
        });

        let restored = live_history(id).expect("an open track is live");
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].user_text(), Some(PROMPT));

        push_prompt(&mut track, OBSERVATION);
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
        let id = MakiId::generate();
        let mut track = track_of(Resumed::empty(SessionRef::from(id)));

        let opened = live_header(id).expect("an open track publishes its header");
        assert_eq!(opened.cwd, CWD);
        assert!(!opened.working);

        let turn = track.turn(MODEL_SPEC.into(), &input(AgentMode::Build));
        let running = live_header(id).unwrap();
        assert_eq!(running.model, MODEL_SPEC);
        assert!(running.working);
        drop(turn);

        push_prompt(&mut track, PROMPT);
        let finished = live_header(id).unwrap();
        assert!(!finished.working);
        assert_eq!(
            finished.title,
            generate_title(&[Message::user(PROMPT.into())])
        );

        retitle_live(id, SET_TITLE.into());
        let turn = track.turn(MODEL_SPEC.into(), &input(AgentMode::Build));
        drop(turn);
        assert_eq!(live_header(id).unwrap().title, SET_TITLE);

        drop(track);
        assert!(live_header(id).is_none());
    }

    #[test]
    fn each_turn_tells_its_settings_and_adds_its_usage() {
        let id = MakiId::generate();
        let mut track = track_of(Resumed::empty(SessionRef::from(id)));
        for _ in 0..TURNS {
            let mut turn = track.turn(MODEL_SPEC.into(), &input(AgentMode::Plan(PLAN_PATH.into())));
            turn.ledger().add(tokens(TURN_INPUT_TOKENS), None, None);
            run_params(&mut turn)
                .history
                .push(Message::user(PROMPT.into()));
        }

        let header = live_header(id).unwrap();
        assert_eq!(header.mode, Some(StoredMode::Plan), "{SETTINGS_TRACKED}");
        assert_eq!(header.thinking, Some(THINKING), "{SETTINGS_TRACKED}");
        assert!(header.fast, "{SETTINGS_TRACKED}");
        assert_eq!(
            header.usage.input,
            TURN_INPUT_TOKENS * TURNS,
            "{USAGE_SUMMED}"
        );
    }

    #[test]
    fn a_turn_that_pays_on_an_empty_history_still_reports_its_usage() {
        let id = MakiId::generate();
        let mut track = track_of(Resumed::empty(SessionRef::from(id)));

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
    /// reports the late spend, once, and the session counts it.
    #[test]
    fn moved_work_spend_lands_on_the_next_turn_once() {
        let id = MakiId::generate();
        let mut track = track_of(Resumed::empty(SessionRef::from(id)));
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
            live_header(id).unwrap().usage.input,
            TURN_INPUT_TOKENS + LATE_INPUT_TOKENS,
            "{USAGE_SUMMED}"
        );
    }

    /// Moved work can pay while a later turn runs. That turn's ledger is not
    /// the one it bills, so the turn after reports it.
    #[test]
    fn spend_during_a_later_turn_is_reported_by_the_next() {
        let mut track = track_of(Resumed::fresh());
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

    /// A session a plugin opened by the chat's id bills apart from every run,
    /// and the budget cap never sees it.
    #[test]
    fn spend_apart_from_every_run_is_on_no_bill() {
        let spend = SessionSpend {
            runs: Arc::new(RunLedger::capped(TURN_COST + LATE_COST)),
            ..SessionSpend::default()
        };
        let mut track = SessionTrack::open(Resumed::fresh(), spend.clone(), unheard(), CWD);
        drop(turn_leaving_moved_work(&mut track));
        let plugin = RunLedger::child(&spend.apart);
        plugin.add(tokens(LATE_INPUT_TOKENS), Some(LATE_COST), None);

        let next = track.turn(MODEL_SPEC.into(), &input(AgentMode::Build));
        assert_eq!(next.ledger().totals().usage.input, 0, "{APART_ON_NO_BILL}");
        assert!(!next.ledger().exhausted(), "{APART_ON_NO_BILL}");
        drop(next);

        assert_eq!(spend.totals().cost, Some(TURN_COST + LATE_COST));
    }
}
