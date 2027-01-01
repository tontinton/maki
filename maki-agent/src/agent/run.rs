use std::mem;
use std::path::Path;
use std::slice::from_ref;
use std::sync::Arc;
use std::time::Instant;

use arc_swap::ArcSwap;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio::sync::mpsc::UnboundedReceiver;
use tracing::{debug, error, info, warn};

use maki_providers::provider::Provider;
use maki_providers::{
    ContentBlock, ContextGauge, FactSource, IMAGE_PLACEHOLDER, ImageSource, InputTransformation,
    Message, Model, ModelTier, RequestOptions, Role, StopReason, StreamResponse, TokenUsage,
    accept_sent_images, forgive_refused_images, model_registry, refuse_sent_images,
};
use maki_storage::frame::{LiveFacts, PromptFacts};

use super::compaction::{self, After, CompactSteer, CompactTrigger, CompactionPlan, Summarizer};
use super::display_order::{observation_detail, observation_line};
use super::frame::{
    FRAME_REBUILT, FrameFit, RunContextBuilder, context_update, fingerprint, fit_frame, new_frame,
};
use super::history::{Cutter, History, sanitize_cancelled_history};
use super::hook::{AgentHooks, AgentSlot};
use super::instructions::{CallInstructions, LoadedInstructions};
use super::streaming::{OutputBudget, StreamError, StreamRequest, stream_with_retry};
use super::tool_dispatch::{self, RecentCalls};
use crate::cancel::{CancelMap, CancelToken};
use crate::mcp::{McpSession, ToolDeferral};
use crate::permissions::{LOGIN_GIVE_UP, PermissionManager, TaggedAnswer};
use crate::prompt::ResolvedPrompts;
use crate::tools::hook::Verdict;
use crate::tools::{
    BackgroundFor, Deadline, FileAccess, LocalTools, ToolAudience, ToolContext, ToolFilter,
    ToolOutputMode, ToolRegistry,
};
use crate::{
    AgentConfig, AgentError, AgentEvent, AgentInput, AgentMode, DoneReason, EventSender,
    ExtractedCommand, InputSource, InterruptInput, InterruptSource, RunLedger, SessionMailbox,
    SteerKind, TurnCompleteEvent,
};
use maki_config::{ModelPolicy, ToolOutputLines};
use maki_storage::id::SessionRef;

const MAX_REAUTH_ATTEMPTS: u32 = 2;
/// One compaction is the whole remedy for an overflowing prompt, so a second
/// overflow in a row means it did not help and retrying only burns a summary.
const MAX_OVERFLOW_RECOVERIES: u32 = 1;
const NUDGE_PROMPT: &str = "You just executed tool calls but returned an empty response. Please process the tool results above and continue with the task.";
const CONTINUE_PROMPT: &str =
    "Your previous response was cut off at the output limit. Continue from where you left off.";
/// A model that stalls once often stalls again on the retry, so it gets
/// plenty of chances before the turn ends empty handed.
const MAX_NUDGES: u32 = 20;
const REFUSAL_NOTICE: &str = "The model declined to answer. It will likely decline again while that message is in the conversation: rewind to before it (Esc Esc) or switch models.";
/// Counted over non-padding messages.
const RECENT_TOOL_WINDOW: usize = 5;
const USER_INTERRUPT_TAG: &str = "user-interrupt";
const USER_INTERRUPT_NOTE: &str =
    "The user sent a new message while you were working. Address it and continue.";
const PARENT_INTERRUPT_TAG: &str = "parent-interrupt";
const PARENT_INTERRUPT_NOTE: &str = "Your parent agent or a plugin sent this while you were working, not the user. Address it and continue.";
/// A layer that always answers "continue" would never let the run end, and
/// the user would pay for every turn of it. So `agent.stop` gets this many in
/// a row, and the count starts over whenever the user speaks.
const MAX_STOP_CONTINUATIONS: u32 = 3;
const FIELD_TEXT: &str = "text";
const STOP_FINISHED: &str = "finished";
const STOP_MAX_TOKENS: &str = "max_tokens";
const EMPTIED_MESSAGE: &str = "A plugin emptied the message, so there was nothing to send.";
const NO_FRAME: &str = "no prompt frame to send the request under";
/// The reason the API gives when it drops the old model's thinking after a
/// switch. That is expected and does not mean the prefix moved.
const MODEL_BINDING_MISMATCH: &str = "model_binding_mismatch";
const MAX_LOGGED_PATHS: usize = 5;
const THINKING_DROPPED: &str =
    "The prompt changed under earlier reasoning, so it was dropped to keep the session going.";
const IMAGES_WITHHELD: &str = "The server refused the request, retrying without its images:";
/// Notices of what a run did by itself. The user can do nothing about them, so
/// a script's stderr leaves them out.
pub const FYI_NOTICES: [&str; 2] = [FRAME_REBUILT, THINKING_DROPPED];

fn served_window_notice(model: &str, served: u32, planned: u32) -> String {
    format!(
        "The server runs {model} with a {served}-token context, below the {planned} tokens maki planned for. Compacting to fit from now on. Raise the server's context length for more room."
    )
}

pub async fn resolve_compaction_model(
    provider: &Arc<dyn Provider>,
    model: &Model,
    timeouts: maki_providers::Timeouts,
    model_policy: &ModelPolicy,
) -> (Arc<dyn Provider>, Model) {
    // When the tier names the session model, the session's own copy wins,
    // since a rebuild would forget what it learned at runtime, like the
    // context window the server really serves.
    if let Some(spec) = model_registry::resolve_tier(Some(&*model.provider), ModelTier::Compaction)
        && spec != model.spec()
        && let Ok(mut m) = Model::from_spec_with_policy(&spec, model_policy).await
        && let Ok(p) = maki_providers::provider::from_model_async(&mut m, timeouts)
            .await
            .inspect_err(|err| warn!(provider = %m.provider, model = %m.id, error = %err, "compaction model unavailable, falling back to the session model"))
    {
        return (Arc::from(p), m);
    }
    (Arc::clone(provider), model.clone())
}

/// The model and provider a frontend is running. Shared, so a picker can swap
/// it while a run is in flight: [`Agent`] re-reads it every turn.
#[derive(Clone)]
pub struct ModelSlot {
    pub model: Model,
    pub provider: Arc<dyn Provider>,
}

enum TurnOutcome {
    Continue,
    Done(DoneReason),
}

#[derive(Clone)]
pub struct AgentParams {
    pub provider: Arc<dyn Provider>,
    pub model: Model,
    pub config: AgentConfig,
    pub tool_output_lines: ToolOutputLines,
    pub permissions: Arc<PermissionManager>,
    pub session_id: Option<SessionRef>,
    /// The chat session a plugin runs this agent for in the background, `None`
    /// for anything the user watches. Its file writes are denied while the
    /// chat plans, see [`crate::AgentSeed::background_write_block`]. Subagents
    /// inherit it, or a monitor could get around the block by starting one.
    pub background_for: BackgroundFor,
    pub task_id: Option<Arc<str>>,
    pub mailbox: Option<SessionMailbox>,
    pub timeouts: maki_providers::Timeouts,
    pub file_access: Arc<FileAccess>,
    pub prompt_slots: Arc<ResolvedPrompts>,
    pub subagent_cancels: Arc<CancelMap<String>>,
    /// Subagents inherit this, so a turn's totals cover everything it spawned.
    pub ledger: Arc<RunLedger>,
    pub audience: ToolAudience,
    pub model_policy: Arc<ModelPolicy>,
}

pub struct AgentRunParams<'h> {
    pub history: &'h mut History,
    /// Borrowed from the same owner as `history`, since it describes that
    /// transcript. A gauge rebuilt per run would forget every measurement the
    /// session made and fall back to the estimate.
    pub gauge: &'h mut ContextGauge,
    pub event_tx: EventSender,
    /// What the session would start with now. The history's frame is built
    /// from it once, and later only compared against it.
    pub context: RunContextBuilder,
}

pub struct Agent<'h> {
    provider: Arc<dyn Provider>,
    model: Arc<Model>,
    history: &'h mut History,
    gauge: &'h mut ContextGauge,
    event_tx: EventSender,
    context: RunContextBuilder,
    /// What the last context built for this run states. Building one renders
    /// the whole prompt and tools, so it happens at run start, after a
    /// compaction and on a model switch, the only times these facts change
    /// within a run, and not before every request.
    prompt_facts: Option<PromptFacts>,
    mode: AgentMode,
    user_response_rx: Option<Arc<Mutex<UnboundedReceiver<String>>>>,
    interrupt_source: Option<Arc<dyn InterruptSource>>,
    cancel: CancelToken,
    ledger: Arc<RunLedger>,
    num_turns: u32,
    /// Turns in a row that ended at the output cap.
    cut_turns: u32,
    recent_calls: RecentCalls,
    auto_compact: bool,
    loaded_instructions: LoadedInstructions,
    instruction_files: Arc<Vec<String>>,
    rollback_len: usize,
    carry_from: usize,
    /// A defer over input no turn has answered holds `carry_from` through the
    /// save turn.
    defer_pins: bool,
    mcp: Option<McpSession>,
    config: AgentConfig,
    tool_output_lines: ToolOutputLines,
    reauth_attempts: u32,
    overflow_recoveries: u32,
    permissions: Arc<PermissionManager>,
    opts: RequestOptions,
    session_id: Option<SessionRef>,
    background_for: BackgroundFor,
    /// The task whose tool call opened this run: `Some` only for a task
    /// child, whose hooks see it as `ctx.task_id`.
    task_id: Option<Arc<str>>,
    mailbox: Option<SessionMailbox>,
    timeouts: maki_providers::Timeouts,
    file_access: Arc<FileAccess>,
    prompt_slots: Arc<ResolvedPrompts>,
    subagent_cancels: Arc<crate::cancel::CancelMap<String>>,
    registry: Arc<ToolRegistry>,
    audience: ToolAudience,
    workflow: bool,
    local_tools: LocalTools,
    model_policy: Arc<ModelPolicy>,
    model_sync: Option<Arc<ArcSwap<ModelSlot>>>,
    stop_continuations: u32,
    /// The last tool round moved a call to the background. Its receipt tells
    /// the model to end the turn, so an empty reply after it is no stall.
    moved_last_round: bool,
    /// See [`Self::with_prompt_key`].
    prompt_key: Option<String>,
}

impl<'h> Agent<'h> {
    pub fn new(params: AgentParams, run: AgentRunParams<'h>) -> Self {
        Self {
            provider: params.provider,
            model: Arc::new(params.model),
            config: params.config,
            tool_output_lines: params.tool_output_lines,
            permissions: params.permissions,
            timeouts: params.timeouts,
            history: run.history,
            gauge: run.gauge,
            event_tx: run.event_tx,
            context: run.context,
            prompt_facts: None,
            mode: AgentMode::default(),
            user_response_rx: None,
            interrupt_source: None,
            cancel: CancelToken::none(),
            ledger: params.ledger,
            num_turns: 0,
            cut_turns: 0,
            recent_calls: RecentCalls::new(),
            auto_compact: compaction::auto_compact_enabled(),
            loaded_instructions: LoadedInstructions::new(),
            instruction_files: Arc::default(),
            rollback_len: 0,
            carry_from: 0,
            defer_pins: false,
            mcp: None,
            reauth_attempts: 0,
            overflow_recoveries: 0,
            opts: RequestOptions::default(),
            session_id: params.session_id,
            background_for: params.background_for,
            task_id: params.task_id,
            mailbox: params.mailbox,
            file_access: params.file_access,
            prompt_slots: params.prompt_slots,
            subagent_cancels: params.subagent_cancels,
            registry: Arc::clone(ToolRegistry::global_arc()),
            audience: params.audience,
            workflow: false,
            local_tools: LocalTools::default(),
            model_policy: params.model_policy,
            model_sync: None,
            stop_continuations: 0,
            moved_last_round: false,
            prompt_key: None,
        }
    }

    /// The run's prompt joins the history with `key` as its id: the host's
    /// queue item, which clients know it by. Messages queued before it in
    /// the same burst carry theirs in `EarlierInput::key`.
    pub fn with_prompt_key(mut self, key: Option<String>) -> Self {
        self.prompt_key = key;
        self
    }

    /// Lets the run follow the model its session switches to. Without it the
    /// run keeps the model it started with.
    pub fn with_model_sync(mut self, slot: Arc<ArcSwap<ModelSlot>>) -> Self {
        self.model_sync = Some(slot);
        self
    }

    pub fn with_registry(mut self, registry: Arc<ToolRegistry>) -> Self {
        self.registry = registry;
        self
    }

    pub fn with_mcp(mut self, mcp: Option<McpSession>) -> Self {
        self.mcp = mcp;
        self
    }

    /// Whoever holds the other end answers every ask of the run, a lapsed login
    /// ([`AgentEvent::AuthRequired`]) included.
    pub fn with_user_response_rx(mut self, rx: Arc<Mutex<UnboundedReceiver<String>>>) -> Self {
        self.user_response_rx = Some(rx);
        self
    }

    pub fn with_interrupt_source(mut self, source: Arc<dyn InterruptSource>) -> Self {
        self.interrupt_source = Some(source);
        self
    }

    pub fn with_cancel(mut self, cancel: CancelToken) -> Self {
        self.cancel = cancel;
        self
    }

    pub fn with_local_tools(mut self, local_tools: LocalTools) -> Self {
        self.local_tools = local_tools;
        self
    }

    pub fn with_mode(mut self, mode: AgentMode) -> Self {
        self.mode = mode;
        self
    }

    /// A subagent keeps the mode it was opened in. Whoever writes to it, a tab
    /// or a plugin, does not know that mode and always sends build.
    fn follow_mode(&mut self, mode: AgentMode) {
        if self.task_id.is_none() {
            self.mode = mode;
        }
    }

    pub fn with_loaded_instructions(
        mut self,
        loaded: LoadedInstructions,
        files: Arc<Vec<String>>,
    ) -> Self {
        self.loaded_instructions = loaded;
        self.instruction_files = files;
        self
    }

    /// Cancellation is an ending, not a failure: it comes back as
    /// `Ok(DoneReason::Cancelled)` so callers only report real errors.
    pub async fn run(&mut self, input: AgentInput) -> Result<DoneReason, AgentError> {
        let AgentInput {
            message,
            mode,
            images,
            preamble,
            earlier,
            thinking,
            fast,
            workflow,
            prompt: _,
            source,
        } = input;
        self.begin(RequestOptions {
            thinking,
            fast,
            ..Default::default()
        });
        self.follow_mode(mode);
        self.workflow = workflow;
        // Each message of a burst is judged on its own, and one kept message is
        // enough for the run to go on.
        let burst = earlier
            .into_iter()
            .map(|e| (e.message, e.images, e.preamble, e.key))
            .chain([(message, images, preamble, self.prompt_key.take())]);
        let mut prompt = None;
        for (message, images, preamble, key) in burst {
            if self.says_nothing(&message, &images, &preamble) {
                continue;
            }
            let kept = match self
                .filter_user_message(&message, images.len(), source, key.as_deref())
                .await
            {
                Err(AgentError::Cancelled) => return self.finish(Err(AgentError::Cancelled)),
                kept => kept?,
            };
            // A burst dropped whole or a run cancelled by now sends nothing,
            // so it must not rebuild the frame either. The next run sees the
            // same change. The input still lands.
            if kept.is_some() && prompt.is_none() {
                match self.refresh_frame().await {
                    Err(AgentError::Cancelled) => {}
                    refreshed => refreshed?,
                }
            }
            let kept = kept.map(|text| {
                self.history.offer_title_source(&message, &text);
                prompt = Some(text.clone());
                Message {
                    message_id: key,
                    ..Message::user_with_images(text, images)
                }
            });
            self.land_input(preamble, kept, true)?;
        }
        let Some(message) = prompt else {
            self.emit_done(DoneReason::Dropped)?;
            return Ok(DoneReason::Dropped);
        };

        info!(
            model = %self.model.id,
            mode = ?self.mode,
            message_len = message.len(),
            "agent run started"
        );
        if self.top_level() {
            // Tabs and frontends share one process, so attribution follows
            // whichever session actually runs a turn, not whoever last
            // called `set_session_id`.
            if let Some(session) = &self.session_id {
                maki_otel::set_session_id(session.as_str());
            }
            maki_otel::emit::user_prompt(&message);
        }
        self.drive().await
    }

    /// Goes on with the same history: lands {notices}, then whatever the
    /// interrupt source holds, the way it lands between turns, so the model
    /// reads it as an interrupt from whoever sent it. The history alone says
    /// whether there is anything to answer. After a cut turn its marker is
    /// enough, so a dropped message lets the cut work go on. After a finished
    /// answer with nothing new it sends nothing and ends `Dropped`, since a
    /// request must never end on the model's own reply.
    pub async fn resume(
        &mut self,
        notices: Vec<Message>,
        opts: RequestOptions,
    ) -> Result<DoneReason, AgentError> {
        self.begin(opts);
        let landed = async {
            self.land_input(notices, None, false)?;
            self.handle_queued_command().await
        }
        .await;
        if let Err(e) = landed {
            return self.finish(Err(e));
        }
        if !self.awaits_reply() {
            return self.finish(Ok(DoneReason::Dropped));
        }
        self.drive().await
    }

    fn awaits_reply(&self) -> bool {
        self.history
            .as_slice()
            .last()
            .is_some_and(|message| matches!(message.role, Role::User))
    }

    fn begin(&mut self, opts: RequestOptions) {
        self.rollback_len = self.history.len();
        self.carry_from = self.history.len();
        self.stop_continuations = 0;
        self.moved_last_round = false;
        self.opts = RequestOptions {
            display: self.config.thinking_display,
            ..opts
        };
    }

    async fn drive(&mut self) -> Result<DoneReason, AgentError> {
        if let Some((system, tools)) = self.history.request_prefix() {
            self.gauge
                .seed_if_empty(self.history.as_slice(), system, tools);
        }

        // Every frontend enters here, so busy time is measured here; a turn
        // that failed was still busy.
        let busy_since = Instant::now();
        let result = self.run_loop().await;
        if self.top_level() {
            maki_otel::emit::active_time(busy_since.elapsed());
        }
        self.finish(result)
    }

    /// Subagents are prompted by the machine inside the parent's window, so
    /// counting them would inflate prompts and busy time.
    fn top_level(&self) -> bool {
        self.audience.contains(ToolAudience::MAIN)
    }

    /// Only asked after the run's token fired. Before that nobody cut it.
    fn cutter(&self) -> Cutter {
        self.interrupt_source
            .as_ref()
            .map(|source| source.cut_by())
            .unwrap_or_default()
    }

    fn finish(&mut self, result: Result<DoneReason, AgentError>) -> Result<DoneReason, AgentError> {
        let reason = match result {
            Ok(reason) => reason,
            Err(AgentError::Cancelled) => {
                let cutter = self.cutter();
                sanitize_cancelled_history(self.history, self.rollback_len, cutter);
                DoneReason::Cancelled
            }
            Err(e) => return Err(e),
        };
        self.emit_done(reason)?;

        Ok(reason)
    }

    /// The preamble lands even when the message was dropped. It holds what the
    /// user already ran (a `!cmd` result), and that is not a layer's to judge.
    /// The mailbox waits for a kept message. Draining it for a dropped one
    /// would bury its notes in a run that ends right away, and eat the wake
    /// they would have caused. A caller that draws the burst's prompts one by
    /// one drains it only with the last, so a note's line comes after every
    /// prompt it was saved ahead of. Whatever changed goes right before the
    /// message, so the model reads the change first and a rewind takes both.
    fn land_input(
        &mut self,
        preamble: Vec<Message>,
        message: Option<Message>,
        drain_mailbox: bool,
    ) -> Result<(), AgentError> {
        for message in preamble {
            self.land_observation(message)?;
        }
        let Some(message) = message else {
            return Ok(());
        };
        if drain_mailbox {
            self.land_mailbox()?;
        }
        self.tell_changes();
        if !message.content.is_empty() {
            self.history.push(message);
        }
        Ok(())
    }

    /// A run that was cut leaves the notices to the next one. If a `/reload` or
    /// a quit cut it, the session may be saved already, and whatever lands after
    /// that is lost.
    fn land_mailbox(&mut self) -> Result<(), AgentError> {
        if self.cancel.is_cancelled() {
            return Ok(());
        }
        let Some(mailbox) = &self.mailbox else {
            return Ok(());
        };
        for message in mailbox.drain() {
            self.land_observation(message)?;
        }
        Ok(())
    }

    /// The run of a wake brings no words, and finds the results it is for in the
    /// mailbox. By now another run can have read them, or a rewind cut their calls,
    /// and then the model has nothing to answer.
    fn says_nothing(&self, text: &str, images: &[ImageSource], preamble: &[Message]) -> bool {
        let mut mailbox = self.mailbox.iter();
        is_blank(text)
            && images.is_empty()
            && preamble.is_empty()
            && !mailbox.any(SessionMailbox::has_notices)
    }

    /// The line follows the observation into history, so frontends draw it
    /// once and a restore draws it too. `detail` is what the model reads.
    fn land_observation(&mut self, message: Message) -> Result<(), AgentError> {
        let line = observation_line(&message).map(str::to_owned);
        let detail = line
            .as_ref()
            .and(observation_detail(&message))
            .map(str::to_owned);
        let end = message.answered().map(|settled| settled.end);
        let markdown = message.markdown;
        self.history.push(message);
        if let Some(text) = line {
            self.event_tx.send(AgentEvent::ObservationLine {
                text,
                detail,
                markdown,
                end,
            })?;
        }
        Ok(())
    }

    fn turns_exhausted(&self) -> bool {
        self.config
            .max_turns
            .is_some_and(|max| self.num_turns >= max)
    }

    async fn run_loop(&mut self) -> Result<DoneReason, AgentError> {
        loop {
            // Ahead of `try_auto_compact`: a switch landing after the check
            // would compact against the old window and then overflow the new
            // one.
            self.sync_model().await;
            if self.turns_exhausted() {
                return Ok(DoneReason::MaxTurns);
            }
            if self.ledger.exhausted() {
                return Ok(DoneReason::MaxBudget);
            }
            self.follow_served_window().await?;
            self.try_auto_compact().await?;
            match self.turn().await? {
                TurnOutcome::Continue => {}
                TurnOutcome::Done(reason) => return Ok(reason),
            }
        }
    }

    /// The frame lives on while its fingerprint matches. Other tools (a plugin
    /// reload, a model with other capabilities, the workflow toggle) or new
    /// host prompt text can't be told in a message, so they start a new frame,
    /// and the user hears that the cache is gone.
    async fn refresh_frame(&mut self) -> Result<(), AgentError> {
        let build = (self.context)(&self.model, self.workflow);
        let candidate = self
            .cancel
            .race(build)
            .await
            .map_err(|_| AgentError::Cancelled)?;
        self.prompt_facts.clone_from(&candidate.facts);
        if fit_frame(self.history, candidate, self.mcp.as_ref(), &self.model) == FrameFit::Rebuilt {
            info!(session = ?self.session_id, model = %self.model.id, "frame fingerprint changed, rebuilt the frame");
            self.event_tx.send(AgentEvent::Notice {
                text: FRAME_REBUILT.into(),
            })?;
        }
        Ok(())
    }

    /// Appends an update when the facts differ from what the model last
    /// heard. Every fact is compared every time, so no path that changes one
    /// (a run start, an interrupt switching modes, a model switch, a
    /// compaction) has to remember to tell it.
    fn tell_changes(&mut self) {
        // Plan mode is in no rendered prompt, so only the agent knows it.
        let now = LiveFacts {
            plan: self.mode.plan_path().map(Path::to_path_buf),
            prompt: self.prompt_facts.clone(),
        };
        if let Some(update) = self
            .history
            .told()
            .and_then(|told| context_update(&told, &now, &self.prompt_slots))
        {
            self.history.push(update);
        }
    }

    /// Picks up a model selected or refreshed while the run was working. The
    /// prompt stays, and the next request tells the model about the switch.
    ///
    /// Three kinds of switch wait for the next run. Another provider shapes
    /// history its own way (signed thinking blocks, reasoning fields). Turning
    /// thinking on mid tool loop leaves the last assistant turn without the
    /// thinking block Anthropic then demands. And a model with other tools
    /// (or without tool search) needs a new frame, which only a run start may
    /// build.
    async fn sync_model(&mut self) {
        let Some(slot) = &self.model_sync else {
            return;
        };
        let current = slot.load_full();
        if current.model == *self.model
            || current.model.provider != self.model.provider
            || current.model.supports_thinking() != self.model.supports_thinking()
        {
            return;
        }
        let build = (self.context)(&current.model, self.workflow);
        let Ok(candidate) = self.cancel.race(build).await else {
            return;
        };
        let fingerprint = fingerprint(&candidate, self.mcp.as_ref(), &current.model);
        if self
            .history
            .frame()
            .is_none_or(|frame| frame.fingerprint != fingerprint)
        {
            debug!(model = %current.model.id, "model switch waits for the next run, its frame differs");
            return;
        }
        info!(model = %current.model.id, "adopted model update mid-run");
        self.prompt_facts = candidate.facts;
        self.provider = Arc::clone(&current.provider);
        self.model = Arc::new(current.model.clone());
        self.history.refit_live(&self.model);
    }

    /// A local server may load the model with less room than it supports, and
    /// then it quietly cuts the oldest tokens instead of letting maki compact
    /// them. So the budget follows what the server says it serves. The slot
    /// learns it too, or the next `sync_model` would hand back the old window.
    async fn follow_served_window(&mut self) -> Result<(), AgentError> {
        let Some(served) = self.provider.served_context_window(&self.model).await else {
            return Ok(());
        };
        let planned = self.model.context_window;
        if served == planned {
            return Ok(());
        }
        // A session cap, a model row, and a ceiling only ever lower the
        // window, so a server reporting more room must not lift them.
        if served > planned
            && matches!(
                self.model.sources.context_window,
                FactSource::Session | FactSource::Config
            )
        {
            return Ok(());
        }
        info!(session = ?self.session_id, model = %self.model.id, served, planned, "following the served context window");
        if served < planned {
            self.event_tx.send(AgentEvent::Notice {
                text: served_window_notice(&self.model.id, served, planned),
            })?;
        }
        self.model = Arc::new(Model {
            context_window: served,
            ..(*self.model).clone()
        });
        if let Some(slot) = &self.model_sync {
            slot.rcu(|current| {
                let mut next = ModelSlot::clone(current);
                if next.model.provider == self.model.provider && next.model.id == self.model.id {
                    next.model.context_window = served;
                }
                next
            });
        }
        Ok(())
    }

    /// Right before every request. A new process may have no frame yet, and
    /// MCP servers that connected since the last request join here too.
    async fn prepare_request(&mut self) -> Result<(), AgentError> {
        if self.history.live_frame().is_none() {
            self.refresh_frame().await?;
        }
        if let Some(mcp) = &self.mcp {
            self.history
                .append_late_tools(mcp, ToolDeferral::for_model(&self.model));
        }
        // After a cut-off answer the request continues it, and an update
        // there would get a reply instead. The next request tells it.
        let continues_answer =
            self.history.as_slice().last().is_some_and(|m| {
                matches!(m.role, Role::Assistant) || is_synthetic(m, CONTINUE_PROMPT)
            });
        if !continues_answer {
            self.tell_changes();
        }
        Ok(())
    }

    async fn turn(&mut self) -> Result<TurnOutcome, AgentError> {
        if self.cancel.is_cancelled() {
            return Err(AgentError::Cancelled);
        }
        self.prepare_request().await?;
        let Some((system, tools)) = self.history.request_prefix() else {
            return Err(no_frame());
        };
        let (mut response, duration_ms, ttft_ms) = match stream_with_retry(
            StreamRequest {
                provider: &*self.provider,
                model: &self.model,
                messages: self.history.as_slice(),
                system,
                tools,
                opts: self.opts,
                output_budget: OutputBudget::Planned(self.config.max_turn_output),
                session_id: self.session_id.as_ref(),
                retry: self.timeouts.retry,
                call_ids: Some(self.history.call_ids()),
            },
            Some(self.gauge),
            &self.event_tx,
            &self.cancel,
        )
        .await
        {
            Ok(answered) => {
                self.reauth_attempts = 0;
                self.overflow_recoveries = 0;
                accept_sent_images(&self.model, self.history.as_slice());
                self.history.note_sent(
                    self.opts,
                    answered.output_budget,
                    answered.sent_at.into_std(),
                );
                (answered.response, answered.duration_ms, answered.ttft_ms)
            }
            Err(StreamError::Cancelled { cut }) => {
                if let Some(cut) = cut {
                    let text = cut.streamed.text.trim_end().to_owned();
                    // Reported before the note joins history: the turn is
                    // what streamed, and the note is only for the model.
                    // The note takes the id the reply streamed under, so
                    // clients see it replace the chunks, and its `Usage`
                    // names the same message.
                    let (duration_ms, ttft_ms) = (cut.duration_ms, cut.ttft_ms);
                    let (message, usage) = cut.into_turn();
                    let message_id = message.message_id.clone();
                    self.emit_turn_complete(message, usage, None, duration_ms, ttft_ms)?;
                    if !text.is_empty() {
                        let note = self.cutter().cut_reply_note();
                        self.history.push(Message {
                            role: Role::Assistant,
                            content: vec![ContentBlock::Text {
                                text: format!("{text}\n\n{note}"),
                            }]
                            .into(),
                            message_id,
                            ..Default::default()
                        });
                    }
                }
                return Err(AgentError::Cancelled);
            }
            Err(StreamError::Other(e)) if e.is_auth_error() => {
                return self.wait_for_reauth(e).await;
            }
            Err(StreamError::Other(e)) if e.is_context_overflow() => {
                return self.recover_from_overflow(e).await;
            }
            Err(StreamError::Other(e)) if e.is_thinking_unbound() => {
                return self.recover_unbound_thinking(e);
            }
            Err(StreamError::Refused(e)) => {
                return self.recover_refused_body(e);
            }
            Err(StreamError::Other(e)) => {
                error!(error = %e, model = %self.model.id, self.num_turns, "stream_message failed");
                return Err(e);
            }
        };
        self.num_turns += 1;
        self.note_input_transformations(&response.input_transformations);

        let stop_reason = response.stop_reason;
        let cut = stop_reason == Some(StopReason::MaxTokens);
        self.cut_turns = if cut { self.cut_turns + 1 } else { 0 };
        let refused = stop_reason == Some(StopReason::Refusal);
        if refused {
            // What came before the refusal is void, and a tool call in it
            // must not run.
            Arc::make_mut(&mut response.message.content).clear();
        }
        let has_tools = response.message.has_tool_calls();
        info!(
            input_tokens = response.usage.input,
            output_tokens = response.usage.output,
            cache_creation = response.usage.cache_creation,
            cache_read = response.usage.cache_read,
            has_tools,
            self.num_turns,
            model = %self.model.id,
            stop_reason = stop_reason.map_or("none", Into::into),
            "API response received"
        );

        // The gauge already took the provider's own count inside the stream.
        self.emit_turn_complete(
            response.message.clone(),
            response.usage,
            response.stop_reason,
            duration_ms,
            ttft_ms,
        )?;

        if has_tools {
            let history_len_before = self.history.len();
            self.moved_last_round = self.process_tool_calls(response).await?;
            self.gauge
                .append(&self.history.as_slice()[history_len_before..]);
        } else {
            if refused {
                warn!(model = %self.model.id, self.num_turns, "model refused to answer");
                // Under the reply's id, so the marker replaces what streamed for
                // every client.
                self.history.push(Message {
                    message_id: response.message.message_id,
                    ..Message::empty_marker()
                });
                self.event_tx.send(AgentEvent::Notice {
                    text: REFUSAL_NOTICE.into(),
                })?;
            } else if response.message.first_text_content().is_some() {
                self.history.push(response.message);
            } else if self.recover_stalled_turn()? {
                return Ok(TurnOutcome::Continue);
            }

            if cut && self.cut_turns <= self.config.max_continuation_turns {
                warn!(
                    self.num_turns,
                    self.cut_turns, "response truncated (max_tokens), re-prompting"
                );
                if !self.turns_exhausted() && !self.ledger.exhausted() {
                    self.history
                        .push(Message::synthetic(CONTINUE_PROMPT.into()));
                }
                return Ok(TurnOutcome::Continue);
            }
        }

        // Everything the turn appended is answered, so a compaction from here
        // on may summarize it. Input arriving after this point may not, and a
        // defer over unanswered input holds the carry for this one turn.
        if !mem::take(&mut self.defer_pins) {
            self.carry_from = self.history.len();
        }

        if self.handle_queued_command().await? {
            return Ok(TurnOutcome::Continue);
        }

        // The request is going out anyway, so a notice rides along behind the
        // tool results. After a final answer it stays queued: that is the wake.
        if has_tools {
            self.land_mailbox()?;
            return Ok(TurnOutcome::Continue);
        }
        let reason = stop_reason.into();
        // Asking again only buys the same refusal at full prompt price.
        if !refused && self.keep_going(reason).await? {
            return Ok(TurnOutcome::Continue);
        }
        Ok(TurnOutcome::Done(reason))
    }

    /// After a model switch the API flags the old model's thinking again on
    /// every request, which is normal, so it only gets a debug line. Anything
    /// else means the prefix moved, and an enforcing account would answer
    /// that with a 400. We log one line per request, not one per block, so a
    /// long session cannot flood the log and hide the warning.
    fn note_input_transformations(&self, transformations: &[InputTransformation]) {
        let (model_switch, moved): (Vec<_>, Vec<_>) = transformations
            .iter()
            .partition(|t| t.reason == MODEL_BINDING_MISMATCH);
        if !model_switch.is_empty() {
            debug!(session = ?self.session_id, model = %self.model.id, count = model_switch.len(), "thinking from another model not carried over");
        }
        if let Some(first) = moved.first() {
            let paths = moved
                .iter()
                .take(MAX_LOGGED_PATHS)
                .map(|t| t.path.as_str())
                .collect::<Vec<_>>()
                .join(",");
            warn!(session = ?self.session_id, model = %self.model.id, count = moved.len(), kind = %first.kind, reason = %first.reason, paths = %paths, "thinking block failed the prefix check");
        }
    }

    /// The session's own model and gauge, even when a compaction summarizes
    /// with another model, because that is the run the layers are steering.
    fn hooks(&self) -> AgentHooks<'_> {
        AgentHooks {
            registry: &self.registry,
            session_id: self.session_id.as_ref(),
            task_id: self.task_id.as_deref(),
            model: &self.model,
            cancel: &self.cancel,
            context_size: self.gauge.size(),
        }
    }

    /// `None` means a layer dropped the message. A rewrite is what history
    /// keeps, and the frontend hears about it so the transcript can show the
    /// two differ. A rewrite down to nothing counts as a drop, or the model
    /// would be asked to answer a transcript with nothing new in it. Blank
    /// text comes back empty, since providers refuse a whitespace-only block.
    async fn filter_user_message(
        &self,
        message: &str,
        images: usize,
        source: InputSource,
        item: Option<&str>,
    ) -> Result<Option<String>, AgentError> {
        let verdict = self.judge_user_message(message, images, source).await?;
        self.heed_verdict(verdict, message, images, source, item)
    }

    /// Fails once the run is cut, and then the message is in no run.
    async fn judge_user_message(
        &self,
        message: &str,
        images: usize,
        source: InputSource,
    ) -> Result<Verdict, AgentError> {
        if is_blank(message) && images == 0 {
            return Ok(Verdict::Unchanged);
        }
        let hooks = self.hooks();
        let verdict = hooks
            .fire(
                AgentSlot::UserMessage,
                || json!({ FIELD_TEXT: message, "images": images, "source": source.as_str() }),
            )
            .await;
        // A layer that redacts must not be skipped by pressing Esc on it.
        if self.cancel.is_cancelled() && hooks.wraps(AgentSlot::UserMessage) {
            return Err(AgentError::Cancelled);
        }
        Ok(verdict)
    }

    /// See [`Self::filter_user_message`].
    fn heed_verdict(
        &self,
        verdict: Verdict,
        message: &str,
        images: usize,
        source: InputSource,
        item: Option<&str>,
    ) -> Result<Option<String>, AgentError> {
        let dropped = |reason: String| {
            info!(source = source.as_str(), %reason, "agent.user_message dropped the message");
            self.event_tx.send(AgentEvent::Steered {
                kind: SteerKind::MessageDropped,
                text: reason,
                item: item.map(str::to_owned),
            })?;
            Ok(None)
        };
        let text = match verdict {
            Verdict::Replaced(value) => match value.get(FIELD_TEXT).and_then(Value::as_str) {
                Some(text) if is_blank(text) && images == 0 => {
                    return dropped(EMPTIED_MESSAGE.into());
                }
                Some(text) if text != message => {
                    info!(
                        source = source.as_str(),
                        "agent.user_message rewrote the message"
                    );
                    self.steer(SteerKind::MessageRewritten, text.to_owned())?;
                    text.to_owned()
                }
                _ => message.to_owned(),
            },
            Verdict::Denied(reason) => return dropped(reason),
            Verdict::Unchanged | Verdict::Ask { .. } => message.to_owned(),
        };
        Ok(Some(if is_blank(&text) { String::new() } else { text }))
    }

    fn steer(&self, kind: SteerKind, text: String) -> Result<(), AgentError> {
        self.event_tx.send(AgentEvent::Steered {
            kind,
            text,
            item: None,
        })
    }

    /// True when a layer kept the run going, with its message now last in
    /// history. A run out of turns is not asked, because its continuation
    /// would just sit there unanswered.
    async fn keep_going(&mut self, reason: DoneReason) -> Result<bool, AgentError> {
        if self.stop_continuations >= MAX_STOP_CONTINUATIONS || self.turns_exhausted() {
            return Ok(false);
        }
        let reason = match reason {
            DoneReason::MaxTokens => STOP_MAX_TOKENS,
            _ => STOP_FINISHED,
        };
        let last_message = self
            .history
            .as_slice()
            .last()
            .filter(|m| matches!(m.role, Role::Assistant))
            .and_then(Message::first_text_content)
            .unwrap_or_default();
        let verdict = self
            .hooks()
            .fire(AgentSlot::Stop, || {
                json!({
                    "reason": reason,
                    "last_message": last_message,
                    "num_turns": self.num_turns,
                })
            })
            .await;
        if self.cancel.is_cancelled() {
            return Err(AgentError::Cancelled);
        }
        let Verdict::Replaced(value) = verdict else {
            return Ok(false);
        };
        let Some(message) = compaction::continue_text(&value) else {
            return Ok(false);
        };
        self.stop_continuations += 1;
        info!(
            continuations = self.stop_continuations,
            "agent.stop kept the run going"
        );
        self.steer(SteerKind::Continued, message.to_owned())?;
        self.history.push(Message::synthetic(message.to_owned()));
        Ok(true)
    }

    /// The gauge is a chars/4 floor, so a prompt can overflow with the
    /// compaction threshold still unmet. Compaction is the only way out and it
    /// is exactly what the gauge would have asked for, so run it and retry.
    /// The counter resets on every successful stream, so a second overflow
    /// means compaction did not help and the error is the honest answer.
    async fn recover_from_overflow(&mut self, err: AgentError) -> Result<TurnOutcome, AgentError> {
        if !self.auto_compact || self.overflow_recoveries >= MAX_OVERFLOW_RECOVERIES {
            error!(error = %err, model = %self.model.id, self.num_turns, "stream_message failed");
            return Err(err);
        }
        self.overflow_recoveries += 1;
        warn!(
            context_size = self.gauge.size(),
            error = %err,
            "prompt overflowed below the compaction threshold"
        );
        self.compact_now(CompactTrigger::Overflow).await?;
        Ok(TurnOutcome::Continue)
    }

    /// The account enforces thinking binding and something before a thinking
    /// block moved: an evicted image, a tool that joined in full. A new frame
    /// never gets here, because it clears the signatures when it is built.
    /// The same body fails the same way every time, so every thinking block
    /// goes, once. That edit is valid on every endpoint and leaves the prefix
    /// append-only from here on. With none left to drop, the error is the
    /// honest answer.
    fn recover_unbound_thinking(&mut self, err: AgentError) -> Result<TurnOutcome, AgentError> {
        let dropped = self.history.strip_thinking();
        if dropped == 0 {
            error!(error = %err, model = %self.model.id, self.num_turns, "stream_message failed");
            return Err(err);
        }
        warn!(session = ?self.session_id, model = %self.model.id, dropped, error = %err, "thinking bound to a moved prefix, dropped it all");
        self.event_tx.send(AgentEvent::Notice {
            text: THINKING_DROPPED.into(),
        })?;
        Ok(TurnOutcome::Continue)
    }

    /// A server that refuses a body refuses it again on every later turn, and
    /// the session is stuck. Each server explains the cause in its own words,
    /// but images are the usual reason (a model that claims vision it lacks,
    /// a format it cannot read, a size limit), and they are the one part of a
    /// request we can drop without breaking it. So we blame images this model
    /// never took, newest first, and retry without them. Only the wire loses
    /// them, history keeps the pixels. Each round blames at least one more
    /// image, so this ends. Once a retry is refused with nothing left to
    /// blame, our guess was wrong, so we take the blame back and show the
    /// real error.
    fn recover_refused_body(&mut self, err: AgentError) -> Result<TurnOutcome, AgentError> {
        let withheld = refuse_sent_images(&self.model, self.history.as_slice());
        if withheld == 0 {
            let restored = forgive_refused_images(&self.model, self.history.as_slice());
            error!(error = %err, model = %self.model.id, self.num_turns, restored, "stream_message failed");
            return Err(err);
        }
        warn!(session = ?self.session_id, model = %self.model.id, withheld, error = %err, "server refused a request with images, retrying without them");
        self.event_tx.send(AgentEvent::Notice {
            text: format!("{IMAGES_WITHHELD} {}", err.user_message()),
        })?;
        Ok(TurnOutcome::Continue)
    }

    async fn wait_for_reauth(&mut self, err: AgentError) -> Result<TurnOutcome, AgentError> {
        if self.reauth_attempts >= MAX_REAUTH_ATTEMPTS {
            error!(error = %err, attempts = self.reauth_attempts, "max re-auth attempts reached");
            return Err(err);
        }
        let Some(rx) = self.user_response_rx.as_ref() else {
            error!(error = %err, model = %self.model.id, self.num_turns, "stream_message failed");
            return Err(err);
        };
        self.reauth_attempts += 1;
        warn!(error = %err, attempt = self.reauth_attempts, "auth error, waiting for re-authentication");
        // Ahead of the event, or another ask could take its answer.
        let Ok(mut rx) = self.cancel.race(rx.lock()).await else {
            return Err(AgentError::Cancelled);
        };
        self.event_tx.send(AgentEvent::AuthRequired)?;
        // A permission answer names its ask, so it is never this one's: a
        // deny for an ask withdrawn meanwhile must not stand for a login.
        loop {
            match self.cancel.race(rx.recv()).await {
                Ok(Some(raw)) => match TaggedAnswer::decode(&raw) {
                    Some(tagged) => warn!(
                        answered = %tagged.request_id,
                        "discarding a permission answer while waiting for re-authentication"
                    ),
                    None if raw == LOGIN_GIVE_UP => {
                        error!(error = %err, model = %self.model.id, self.num_turns, "stream_message failed");
                        return Err(err);
                    }
                    None => {
                        self.provider.refresh_auth().await?;
                        return Ok(TurnOutcome::Continue);
                    }
                },
                _ => return Err(AgentError::Cancelled),
            }
        }
    }

    fn emit_turn_complete(
        &self,
        message: Message,
        usage: TokenUsage,
        stop_reason: Option<StopReason>,
        duration_ms: u64,
        ttft_ms: Option<u64>,
    ) -> Result<(), AgentError> {
        let cost = self.model.billed_cost(&usage, self.opts.fast);
        let subsidised_list_cost = self.model.subsidised_list_cost(&usage, self.opts.fast);
        // The ledger banks the un-subsidised list price for every model, not
        // just subsidised ones, so `Done.list_cost` is a real total on a
        // metered run instead of the auto-compaction turns alone. The two
        // agree on a subsidised model, which is why the event can narrow to
        // the reference figure the UI shows beside its `$0` bill.
        self.ledger
            .add(usage, cost, self.model.list_cost(&usage, self.opts.fast));
        self.ledger
            .record(&self.model.spec(), usage, cost, subsidised_list_cost);
        self.event_tx
            .send(AgentEvent::TurnComplete(Box::new(TurnCompleteEvent {
                message,
                usage,
                model: self.model.id.clone(),
                provider: Arc::clone(&self.model.provider),
                cost,
                subsidised_list_cost,
                context_size: Some(self.gauge.size()),
                context_window: self.model.context_window,
                stop_reason,
                duration_ms,
                ttft_ms,
            })))
    }

    fn emit_done(&self, reason: DoneReason) -> Result<(), AgentError> {
        let totals = self.ledger.totals();
        info!(
            self.num_turns,
            total_input = totals.usage.input,
            total_output = totals.usage.output,
            %reason,
            "agent run completed"
        );
        self.event_tx.send(AgentEvent::Done {
            usage: totals.usage,
            cost: totals.cost,
            list_cost: totals.list_cost,
            context_size: self.gauge.size(),
            context_window: self.model.context_window,
            num_turns: self.num_turns,
            reason,
        })
    }

    /// The turn came back without text, so [`Message::empty_marker`] takes its
    /// place in history. Returns true when the model was nudged to try again.
    fn recover_stalled_turn(&mut self) -> Result<bool, AgentError> {
        let nudges = self.history.recent_nudges();
        let nudge = !self.moved_last_round
            && nudges < MAX_NUDGES
            && self.history.has_recent_tool_results(RECENT_TOOL_WINDOW);
        self.history.push(Message::empty_marker());
        if !nudge {
            return Ok(false);
        }

        warn!(
            nudges = nudges + 1,
            "empty response after tool calls, nudging model to continue"
        );
        self.event_tx.send(AgentEvent::Nudge)?;
        self.history.push(Message::synthetic(NUDGE_PROMPT.into()));
        Ok(true)
    }

    /// Fails closed: the filter is the frame's, and without one no tool may
    /// run under some other set. `true` when a call moved to the background.
    async fn process_tool_calls(&mut self, response: StreamResponse) -> Result<bool, AgentError> {
        let filter = self
            .history
            .live_frame()
            .map(|live| Arc::clone(live.tools.filter()))
            .ok_or_else(no_frame)?;
        let ctx = self.tool_context(filter);
        tool_dispatch::process_tool_calls(response, &mut self.recent_calls, self.history, &ctx)
            .await
    }

    fn tool_context(&self, tool_filter: Arc<ToolFilter>) -> ToolContext {
        ToolContext {
            provider: Arc::clone(&self.provider),
            model: Arc::clone(&self.model),
            event_tx: self.event_tx.clone(),
            mode: self.mode.clone(),
            session_id: self.session_id.clone(),
            background_for: self.background_for.clone(),
            task_id: self.task_id.clone(),
            context_size: self.gauge.size(),
            tool_use_id: None,
            user_response_rx: self.user_response_rx.clone(),
            loaded_instructions: self.loaded_instructions.clone(),
            instruction_files: self.instruction_files.clone(),
            call_instructions: CallInstructions::default(),
            call: None,
            mailbox: self.mailbox.clone(),
            cancel: self.cancel.clone(),
            mcp: self.mcp.clone(),
            deadline: Deadline::default(),
            config: self.config.clone(),
            tool_filter,
            tool_output_lines: self.tool_output_lines,
            output_mode: ToolOutputMode::Compact,
            permissions: Arc::clone(&self.permissions),
            timeouts: self.timeouts,
            file_access: Arc::clone(&self.file_access),
            prompt_slots: Arc::clone(&self.prompt_slots),
            opts: self.opts,
            subagent_cancels: Arc::clone(&self.subagent_cancels),
            ledger: Arc::clone(&self.ledger),
            registry: Arc::clone(&self.registry),
            workflow: self.workflow,
            audience: self.audience,
            local_tools: Arc::clone(&self.local_tools),
            live_sink: None,
            model_policy: Arc::clone(&self.model_policy),
            call_ids: self.history.call_ids().clone(),
        }
    }

    /// The threshold gate, and the landing spot of a plugin's compaction
    /// request. A landing compaction leaves the continuation message the
    /// model answers next.
    async fn try_auto_compact(&mut self) -> Result<(), AgentError> {
        if let Some(request) = self.mailbox.as_ref().and_then(SessionMailbox::take_compact)
            && self.compact_now(CompactTrigger::Requested(request)).await?
        {
            return Ok(());
        }
        let context_size = self.gauge.size();
        // A deferred compaction is owed here even when the gauge, an estimate,
        // reads back under the threshold. It is honored only while the window
        // is no bigger than the budget the defer was spent under.
        let usable = compaction::usable(&self.model, &self.config);
        let owed = self.gauge.defer_owed(usable);
        if !self.auto_compact
            || (!owed
                && !compaction::is_overflow(u64::from(context_size), &self.model, &self.config))
        {
            return Ok(());
        }
        info!(context_size, owed, "auto-compacting");
        self.compact_now(CompactTrigger::Auto).await?;
        Ok(())
    }

    /// True when a compaction or a defer's nudge landed. A layer may skip any
    /// compaction but an overflow. It may also defer an automatic or requested
    /// one: the model gets a nudge to save its work, and the next gate
    /// compacts. A deferred request goes back to the mailbox marked as such,
    /// so if the run ends first the idle host still runs it, and a compaction
    /// landing first answers it. A task child has no idle host, so it never
    /// defers a request.
    async fn compact_now(&mut self, trigger: CompactTrigger) -> Result<bool, AgentError> {
        let requeue = self.mailbox.as_ref().filter(|_| self.task_id.is_none());
        let can_defer = trigger.can_defer(self.gauge, &self.model, requeue);
        let plan =
            compaction::steer_compaction(&self.hooks(), &self.config, &trigger, can_defer).await;
        match plan {
            CompactionPlan::Skipped => return Ok(false),
            CompactionPlan::Deferred(text) => {
                self.defer_pins = self.carry_from < self.history.len();
                let nudge = Message::synthetic(text.clone());
                self.gauge.append(from_ref(&nudge));
                self.history.push(nudge);
                let usable = compaction::usable(&self.model, &self.config);
                trigger.defer(self.gauge, requeue, usable);
                self.steer(SteerKind::CompactDeferred, text)?;
            }
            CompactionPlan::Proceed(steer) => {
                if trigger.announces() {
                    self.event_tx.send(AgentEvent::AutoCompacting {
                        context_size: self.gauge.size(),
                        context_window: self.model.context_window,
                    })?;
                }
                self.do_compact(steer).await?;
            }
        }
        Ok(true)
    }

    async fn do_compact(&mut self, steer: CompactSteer) -> Result<(), AgentError> {
        // Compaction replaces the whole transcript, so input no turn has
        // answered yet would be summarized away before the model ever saw it,
        // images and all. `carry_from` is where that input starts: the run's
        // own prompt, plus anything queued in since the last turn ended.
        let carry_len = self.history.len().saturating_sub(self.carry_from);
        // Asked for before the transcript goes, while a cancel can still end
        // the run with nothing changed.
        let build = (self.context)(&self.model, self.workflow);
        let next = self
            .cancel
            .race(build)
            .await
            .map_err(|_| AgentError::Cancelled)?;
        let (compact_provider, compact_model) = resolve_compaction_model(
            &self.provider,
            &self.model,
            self.timeouts,
            &self.model_policy,
        )
        .await;
        let hooks = self.hooks();
        let facts = next.facts.clone();
        let frame = new_frame(next, self.mcp.as_ref(), &self.model);
        let summarizer = Summarizer {
            provider: &*compact_provider,
            model: &compact_model,
            session_provider: &*self.provider,
            event_tx: &self.event_tx,
            hooks: &hooks,
            retry: self.timeouts.retry,
            ledger: &self.ledger,
        };
        let compacted = compaction::compact_history(
            &summarizer,
            self.history,
            &steer,
            carry_len,
            &frame,
            &self.config,
        )
        .await?;
        let landed = compaction::land(
            self.history,
            self.gauge,
            frame,
            compacted,
            steer.continue_text,
            After::Run,
            self.mailbox.as_ref(),
            &self.config,
            &self.model,
        );
        self.rollback_len = landed.lead;
        // The kept tail is in front of the model by the next request, so it
        // is no longer carried. Only the input no turn has answered is.
        self.carry_from = landed.carry_from;
        self.defer_pins = false;
        // The old prefix has nothing worth keeping now, so the new prompt picks
        // up every fact told since.
        self.prompt_facts = facts;
        landed.announce(&self.event_tx)
    }

    async fn handle_queued_command(&mut self) -> Result<bool, AgentError> {
        // What waits once a cancel fired is for the next run. This one would take it and
        // answer nothing.
        if self.cancel.is_cancelled() {
            return Ok(false);
        }
        let Some(ref source) = self.interrupt_source else {
            return Ok(false);
        };
        let Some(cmd) = source.poll() else {
            return Ok(false);
        };
        // True only when something new landed for the model. Going on without
        // it would send the finished answer back as the last message.
        match cmd {
            // The burst lands as consecutive user messages, so one request
            // carries all of it.
            ExtractedCommand::Interrupt(inputs) => {
                let mut kept_any = false;
                let last = inputs.len().saturating_sub(1);
                for (index, InterruptInput { input, key }) in inputs.into_iter().enumerate() {
                    let (text, images) = (&input.message, input.images.len());
                    let verdict = self.judge_user_message(text, images, input.source).await?;
                    // Only now does the run have it. A host keeps one queued that a cut
                    // run never got to, so it must not hear of it before.
                    self.event_tx.send(AgentEvent::QueueItemConsumed {
                        text: text.clone(),
                        images: input.images.clone(),
                    })?;
                    if self.says_nothing(text, &input.images, &input.preamble) {
                        continue;
                    }
                    let is_wake = is_blank(text) && images == 0;
                    let kept =
                        self.heed_verdict(verdict, text, images, input.source, key.as_deref())?;
                    let message = kept.map(|text| {
                        self.history.offer_title_source(&input.message, &text);
                        Message {
                            message_id: key,
                            ..interrupt_message(text, input.images, input.source)
                        }
                    });
                    if message.is_some() {
                        self.follow_mode(input.mode);
                        // The user spoke, so `agent.stop` gets its full
                        // allowance back.
                        self.stop_continuations = 0;
                        kept_any = true;
                    }
                    // Each prompt is drawn as it is consumed, so a note
                    // drained earlier would show up between them. A wake is only
                    // there for the notes.
                    self.land_input(input.preamble, message, index == last || is_wake)?;
                }
                Ok(kept_any)
            }
            ExtractedCommand::Compact(trigger) => self.compact_now(trigger).await,
        }
    }
}

fn is_blank(text: &str) -> bool {
    text.trim().is_empty()
}

/// True for the message that asks the model to go on after a reply was cut or
/// came back empty, so the replies on both sides of it are one answer.
pub fn asks_to_go_on(message: &Message) -> bool {
    is_synthetic(message, CONTINUE_PROMPT) || is_synthetic(message, NUDGE_PROMPT)
}

fn is_synthetic(message: &Message, text: &str) -> bool {
    message.display_text.as_deref() == Some("") && message.first_text_content() == Some(text)
}

fn no_frame() -> AgentError {
    AgentError::Config {
        message: NO_FRAME.into(),
    }
}

fn interrupt_message(message: String, images: Vec<ImageSource>, source: InputSource) -> Message {
    let (tag, note) = match Cutter::of(source) {
        Cutter::Parent => (PARENT_INTERRUPT_TAG, PARENT_INTERRUPT_NOTE),
        Cutter::User => (USER_INTERRUPT_TAG, USER_INTERRUPT_NOTE),
    };
    let wrapped = format!("<{tag}>\n{note}\n\n{message}\n</{tag}>");
    Message {
        display_text: Some(if message.is_empty() && !images.is_empty() {
            IMAGE_PLACEHOLDER.into()
        } else {
            message
        }),
        ..Message::user_with_images(wrapped, images)
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use std::future::ready;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use maki_config::project::{self, TrustMode};
    use maki_config::{DefaultEffect, ModelPolicy, PermissionsConfig};
    use maki_providers::provider::Provider;
    use maki_providers::{
        ContentBlock, Message, Model, Role, StopReason, StreamResponse, TokenUsage,
    };

    use super::AgentParams;
    use crate::agent::frame::{RunContext, RunContextBuilder};
    use crate::agent::history::{History, USER_CANCEL_MARKER};
    use crate::cancel::CancelMap;
    use crate::permissions::PermissionManager;
    use crate::prompt::ResolvedPrompts;
    use crate::tools::{BackgroundFor, FileAccess, RequestTools, ToolAudience};
    use crate::{AgentConfig, RunLedger, ToolOutputLines};

    const TEST_DIR: &str = "/tmp";
    const SYSTEM: &str = "system";
    pub(crate) const RESPONSE_TEXT: &str = "response";

    pub(crate) fn agent_params(provider: Arc<dyn Provider>, model: Model) -> AgentParams {
        AgentParams {
            provider,
            model,
            config: AgentConfig::default(),
            tool_output_lines: ToolOutputLines::default(),
            permissions: Arc::new(PermissionManager::new(
                PermissionsConfig {
                    default: DefaultEffect::Allow,
                    rules: vec![],
                    ..Default::default()
                },
                PathBuf::from(TEST_DIR),
                project::resolve_noninteractive(Path::new(TEST_DIR), TrustMode::Session)
                    .project_config,
                Arc::default(),
            )),
            session_id: None,
            background_for: BackgroundFor::None,
            task_id: None,
            mailbox: None,
            timeouts: maki_providers::Timeouts::default(),
            file_access: FileAccess::fresh(),
            prompt_slots: Arc::new(ResolvedPrompts::default()),
            subagent_cancels: Arc::new(CancelMap::new()),
            ledger: Arc::new(RunLedger::default()),
            audience: ToolAudience::MAIN,
            model_policy: Arc::new(ModelPolicy::default()),
        }
    }

    pub(crate) fn fixed_context() -> RunContext {
        RunContext::fixed(SYSTEM.into(), RequestTools::default())
    }

    pub(crate) fn default_model() -> Model {
        Model::from_spec("anthropic/claude-sonnet-4-20250514").unwrap()
    }

    pub(crate) fn text_response(stop_reason: StopReason) -> StreamResponse {
        StreamResponse {
            message: Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: RESPONSE_TEXT.into(),
                }]
                .into(),
                ..Default::default()
            },
            usage: TokenUsage::default(),
            stop_reason: Some(stop_reason),
            ..Default::default()
        }
    }

    #[track_caller]
    pub(crate) fn assert_ends_with_cancel_marker(history: &History) {
        let last = history.as_slice().last().unwrap();
        assert!(matches!(last.role, Role::User));
        assert!(
            matches!(&last.content[0], ContentBlock::Text { text } if text == USER_CANCEL_MARKER)
        );
    }

    pub(crate) fn sync_builder(
        build: impl Fn(&Model, bool) -> RunContext + Send + Sync + 'static,
    ) -> RunContextBuilder {
        Arc::new(move |model, workflow| Box::pin(ready(build(model, workflow))))
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::collections::{BTreeMap, HashSet, VecDeque};
    use std::future::{pending, ready};
    use std::iter;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use maki_config::ThinkingDisplay;
    use maki_providers::model::FastSupport;
    use maki_providers::provider::{BoxFuture, Provider};
    use maki_providers::test_support::isolated_home;
    use maki_providers::{
        CompactionMark, ContentBlock, FastPricing, ImageMediaType, Message, Model, ModelPricing,
        ProviderEvent, RequestOptions, Role, StopReason, StreamResponse, ThinkingSupport,
        TokenUsage, adapt_images_for_model, estimate_message_tokens,
    };
    use maki_storage::StateDir;
    use maki_storage::frame::{FactsUpdate, PlanChange};
    use maki_storage::id::MakiId;
    use serde_json::Value;
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::join;
    use tokio::sync::Mutex as AsyncMutex;
    use tokio::sync::mpsc::UnboundedSender;
    use tokio::sync::mpsc::unbounded_channel;
    use tokio::time::sleep;

    use super::compaction::{CompactReason, FIELD_CONTINUE};
    use super::testing::{
        RESPONSE_TEXT, agent_params, assert_ends_with_cancel_marker, default_model, fixed_context,
        sync_builder, text_response,
    };
    use super::*;
    use crate::CompactRequest;
    use crate::agent::Transcript;
    use crate::agent::frame::RunContext;
    use crate::agent::history::USER_CANCEL_MARKER;
    use crate::agent::hook::testing::{Seen, script, script_compact};
    use crate::agent::hook::{
        CompactAnswer, CompactJob, CompactResult, SummaryInputs, SummaryMode,
    };
    use crate::agent::streaming::Streamed;
    use crate::mcp::test_support::stub_session;
    use crate::mcp::tool_names;
    use crate::permissions::{LOGIN_RETRY, PermissionAnswer};
    use crate::prompt::{PromptId, Slot, SlotEntry};
    use crate::session::{Resumed, StoredSession, store_new};
    use crate::template::Vars;
    use crate::tools::RequestTools;
    use crate::tools::{
        DescriptionContext, ExecFuture, HeaderFuture, HeaderResult, MovedCall, ParseError, Tool,
        ToolExecResult, ToolInvocation, ToolRegistry, ToolSource,
    };
    use crate::{CallIds, EarlierInput, Envelope, ToolOutput};

    const MOVING_TOOL: &str = "moving_probe";
    const MOVING_RECEIPT: &str = "Moved to the background. End your turn.";
    const QUEUED_MESSAGES: [&str; 3] = ["first", "second", "third"];
    const THOUGHT: &str = "pondered";
    const THOUGHT_SIGNATURE: &str = "sig";
    const STALE_THINKING_MSG: &str = "thinking from before a new frame must not stay signed";
    const KEPT_THINKING_MSG: &str = "a new frame must keep the reasoning text";
    const PLAN_ENDED: &str = "Plan mode ended. You may edit files again.";
    const CUSTOM_SYSTEM: &str = "You analyse information.";
    const CUSTOM_CONVENTIONS: &str = "State the evidence and uncertainty.";
    const CUSTOM_PLAN: &str = "Draft an analysis in {plan_path}.";
    const FIRST_IDENTITY: &str = "You are the first research assistant.";
    const LAST_IDENTITY: &str = "You are the last research assistant.";
    const DEFAULT_IDENTITY_PREFIX: &str = "You are Maki, an interactive CLI coding agent.";
    const ONE_GAUGE_MSG: &str =
        "TurnComplete, Done, and the compaction trigger must read one context gauge";
    const NOTICE_BODY: &str = "Background task find auth finished:\n\nok";
    const NOTICE_LINE: &str = "Background agent finished: find auth";
    /// What a provider that numbers its calls from zero sends every turn.
    const REPEATED_ID: &str = "call_0";
    const OTHER_ID: &str = "call_1";
    const FRESH_ID: &str = "call_0_1";
    const ONE_ID_PER_CALL_MSG: &str = "rows, results and requests must name a call alike";
    const MARKER_REPLACES_MSG: &str =
        "the marker must take the id the refused reply streamed under";
    const REPLACED_MSG: &str = "a compaction must tell the whole history it leaves";
    const STORED_AS_IT_WAS: &str = "stored messages must go out as they were sent before";
    const OVERLOADED: u16 = 529;
    const PREFILL_MS: u64 = 200;
    const GENERATION_MS: u64 = 20;
    /// While [`StreamingTurn`] generates.
    const CUT_MS: u64 = PREFILL_MS + GENERATION_MS / 2;

    struct MockInterruptSource {
        commands: Mutex<VecDeque<ExtractedCommand>>,
    }

    impl MockInterruptSource {
        fn new(commands: Vec<ExtractedCommand>) -> Arc<Self> {
            Arc::new(Self {
                commands: Mutex::new(commands.into()),
            })
        }
    }

    impl InterruptSource for MockInterruptSource {
        fn poll(&self) -> Option<ExtractedCommand> {
            self.commands.lock().unwrap().pop_front()
        }
    }

    /// Messages are kept serialized, because the cache and the thinking
    /// bindings compare bytes, not values.
    struct CapturedRequest {
        model: String,
        system: String,
        tools: Value,
        messages: Vec<Value>,
        opts: RequestOptions,
    }

    impl CapturedRequest {
        fn thinking(&self) -> Vec<ContentBlock> {
            self.messages
                .iter()
                .map(|m| serde_json::from_value::<Message>(m.clone()).unwrap())
                .flat_map(|m| Arc::unwrap_or_clone(m.content))
                .filter(ContentBlock::is_thinking)
                .collect()
        }
    }

    /// The contract that keeps the cache and every thinking block valid:
    /// `system` and `tools` only ever grow at the end, and so do messages.
    #[track_caller]
    fn assert_append_only(prev: &CapturedRequest, next: &CapturedRequest) {
        assert_eq!(prev.system, next.system, "system changed");
        let (prev_tools, next_tools) = (
            prev.tools.as_array().unwrap(),
            next.tools.as_array().unwrap(),
        );
        assert!(next_tools.starts_with(prev_tools), "tools were edited");
        assert!(
            next.messages.starts_with(&prev.messages),
            "earlier messages were edited"
        );
    }

    struct MockProvider {
        responses: Mutex<Vec<StreamResponse>>,
        requests: Arc<Mutex<Vec<CapturedRequest>>>,
        served_window: Option<u32>,
        cache_ttl: Option<Duration>,
    }

    impl MockProvider {
        fn new(responses: Vec<StreamResponse>) -> Self {
            Self {
                responses: Mutex::new(responses),
                requests: Arc::default(),
                served_window: None,
                cache_ttl: None,
            }
        }
    }

    impl Provider for MockProvider {
        fn stream_message<'a>(
            &'a self,
            model: &'a Model,
            messages: &'a [Message],
            system: &'a str,
            tools: &'a Value,
            _: &'a UnboundedSender<ProviderEvent>,
            opts: RequestOptions,
            _: Option<&'a SessionRef>,
        ) -> BoxFuture<'a, Result<StreamResponse, AgentError>> {
            Box::pin(async move {
                self.requests.lock().unwrap().push(CapturedRequest {
                    model: model.id.clone(),
                    system: system.to_owned(),
                    tools: tools.clone(),
                    messages: messages
                        .iter()
                        .map(|m| serde_json::to_value(m).unwrap())
                        .collect(),
                    opts,
                });
                let mut responses = self.responses.lock().unwrap();
                assert!(!responses.is_empty(), "MockProvider: no more responses");
                Ok(responses.remove(0))
            })
        }

        fn list_models(&self) -> BoxFuture<'_, Result<Vec<maki_providers::ModelInfo>, AgentError>> {
            Box::pin(async { unimplemented!() })
        }

        fn served_context_window<'a>(&'a self, _: &'a Model) -> BoxFuture<'a, Option<u32>> {
            Box::pin(async { self.served_window })
        }

        fn prompt_cache_ttl(&self) -> Option<Duration> {
            self.cache_ttl
        }
    }

    /// Reports `reported` as the prompt's usage (if any), streams `delta`
    /// (if any), fires `cancel_after_delta` (if any), then fails with
    /// `fail_status`, ends with `reply` or hangs until cancelled.
    #[derive(Default)]
    struct StubStreamProvider {
        reported: Option<TokenUsage>,
        thinking: Option<&'static str>,
        delta: Option<&'static str>,
        cancel_after_delta: Mutex<Option<crate::cancel::CancelTrigger>>,
        fail_status: Option<u16>,
        reply: Mutex<Option<StreamResponse>>,
    }

    impl Provider for StubStreamProvider {
        fn stream_message<'a>(
            &'a self,
            _: &'a Model,
            _: &'a [Message],
            _: &'a str,
            _: &'a Value,
            ptx: &'a UnboundedSender<ProviderEvent>,
            _: RequestOptions,
            _: Option<&'a SessionRef>,
        ) -> BoxFuture<'a, Result<StreamResponse, AgentError>> {
            Box::pin(async move {
                if let Some(event) = self.reported.as_ref().and_then(ProviderEvent::prompt_usage) {
                    ptx.send(event).unwrap();
                }
                if let Some(text) = self.thinking {
                    ptx.send(ProviderEvent::ThinkingDelta { text: text.into() })
                        .unwrap();
                }
                if let Some(text) = self.delta {
                    ptx.send(ProviderEvent::TextDelta { text: text.into() })
                        .unwrap();
                }
                if let Some(trigger) = self.cancel_after_delta.lock().unwrap().take() {
                    trigger.cancel();
                }
                if let Some(status) = self.fail_status {
                    return Err(AgentError::api(status, "stub"));
                }
                let reply = self.reply.lock().unwrap().take();
                match reply {
                    Some(reply) => Ok(reply),
                    None => std::future::pending().await,
                }
            })
        }

        fn list_models(&self) -> BoxFuture<'_, Result<Vec<maki_providers::ModelInfo>, AgentError>> {
            Box::pin(async { unimplemented!() })
        }
    }

    fn tool_search_model() -> Model {
        Model::from_spec("anthropic/claude-sonnet-4-5").unwrap()
    }

    fn empty_response() -> StreamResponse {
        assistant_response(vec![])
    }

    fn thinking_response() -> StreamResponse {
        assistant_response(vec![ContentBlock::Thinking {
            thinking: "stalled".into(),
            signature: None,
            reasoning_id: None,
            progress_update: false,
        }])
    }

    fn thought_response() -> StreamResponse {
        let mut response = text_response(StopReason::EndTurn);
        Arc::make_mut(&mut response.message.content).insert(
            0,
            ContentBlock::Thinking {
                thinking: THOUGHT.into(),
                signature: Some(THOUGHT_SIGNATURE.into()),
                reasoning_id: None,
                progress_update: false,
            },
        );
        response
    }

    fn is_signed(block: &ContentBlock) -> bool {
        matches!(
            block,
            ContentBlock::Thinking {
                signature: Some(_),
                ..
            } | ContentBlock::RedactedThinking { .. }
        )
    }

    fn assistant_response(content: Vec<ContentBlock>) -> StreamResponse {
        StreamResponse {
            message: Message {
                role: Role::Assistant,
                content: content.into(),
                ..Default::default()
            },
            usage: TokenUsage::default(),
            stop_reason: Some(StopReason::EndTurn),
            ..Default::default()
        }
    }

    fn make_agent(
        provider: impl Provider + 'static,
        history: &mut History,
    ) -> (Agent<'_>, UnboundedReceiver<Envelope>) {
        make_agent_with(Arc::new(provider), default_model(), history)
    }

    /// The leaked gauge outlives the agent that borrows it, so no caller here
    /// has to own one.
    fn make_agent_with(
        provider: Arc<dyn Provider>,
        model: Model,
        history: &mut History,
    ) -> (Agent<'_>, UnboundedReceiver<Envelope>) {
        make_agent_with_gauge(provider, model, history, Box::leak(Box::default()))
    }

    fn make_agent_with_gauge<'a>(
        provider: Arc<dyn Provider>,
        model: Model,
        history: &'a mut History,
        gauge: &'a mut ContextGauge,
    ) -> (Agent<'a>, UnboundedReceiver<Envelope>) {
        let (raw_tx, event_rx) = unbounded_channel();
        let mut agent = Agent::new(
            agent_params(provider, model),
            AgentRunParams {
                history,
                gauge,
                event_tx: EventSender::new(raw_tx, 0),
                context: sync_builder(|_, _| fixed_context()),
            },
        );
        agent.registry = Arc::new(ToolRegistry::new());
        (agent, event_rx)
    }

    fn queued_interrupt(inputs: Vec<AgentInput>) -> ExtractedCommand {
        ExtractedCommand::Interrupt(inputs.into_iter().map(InterruptInput::from).collect())
    }

    fn default_input() -> AgentInput {
        AgentInput {
            message: "hello".into(),
            mode: AgentMode::Build,
            images: Vec::new(),
            preamble: Vec::new(),
            earlier: Vec::new(),
            thinking: Default::default(),
            fast: false,
            workflow: false,
            prompt: None,
            source: InputSource::Tui,
        }
    }

    #[test_case(false ; "section_replacement")]
    #[test_case(true ; "complete_replacement")]
    #[tokio::test]
    async fn prompt_policy_reuses_then_rebuilds_the_request_frame(complete: bool) {
        let mock = MockProvider::new((0..3).map(|_| text_response(StopReason::EndTurn)).collect());
        let requests = Arc::clone(&mock.requests);
        let provider: Arc<dyn Provider> = Arc::new(mock);
        let mut history = History::new(Vec::new());
        for changed in [true, true, false] {
            let mut prompts = ResolvedPrompts::default();
            if changed {
                if complete {
                    prompts.set_template(PromptId::System, CUSTOM_SYSTEM.into());
                } else {
                    prompts.set_section(
                        PromptId::System,
                        Slot::Conventions,
                        CUSTOM_CONVENTIONS.into(),
                    );
                }
            }
            let prompts = Arc::new(prompts);
            let (mut agent, mut events) =
                make_agent_with(Arc::clone(&provider), default_model(), &mut history);
            agent.prompt_slots = Arc::clone(&prompts);
            agent.context = sync_builder(move |model, _| {
                RunContext::render(&Vars::new(), "", &prompts, model, RequestTools::default())
            });
            agent.run(default_input()).await.unwrap();
            drop(agent);
            let rebuilt = drain_events(&mut events).iter().any(|event| {
                matches!(&event.event, AgentEvent::Notice { text } if text == FRAME_REBUILT)
            });
            assert_eq!(rebuilt, !changed);
        }
        let requests = requests.lock().unwrap();
        assert_append_only(&requests[0], &requests[1]);
        if complete {
            assert_eq!(requests[0].system, CUSTOM_SYSTEM);
        } else {
            assert!(requests[0].system.contains(CUSTOM_CONVENTIONS));
            assert!(
                !requests[0]
                    .system
                    .contains("Never assume a library is available")
            );
        }
        assert!(
            requests[2]
                .system
                .contains("Never assume a library is available")
        );
    }

    #[test_case(false ; "no_persona")]
    #[test_case(true ; "explicit_default_persona")]
    #[tokio::test]
    async fn legacy_frame_resume_does_not_announce_default_singletons(explicit_defaults: bool) {
        let mut prompts = ResolvedPrompts::default();
        if explicit_defaults {
            for slot in [Slot::Identity, Slot::Tone] {
                prompts.insert(
                    PromptId::System,
                    slot,
                    SlotEntry {
                        plugin: Arc::from("persona"),
                        content: PromptId::System.default_section(slot).into(),
                    },
                );
            }
        }
        let prompts = Arc::new(prompts);
        let model = default_model();
        let context =
            RunContext::render(&Vars::new(), "", &prompts, &model, RequestTools::default());
        let mut history = History::new(Vec::new());
        fit_frame(&mut history, context, None, &model);
        let mut stored = history.frame().unwrap().as_ref().clone();
        stored.facts.as_mut().unwrap().hints.clear();
        let mut history = History::restored(Vec::new()).with_frame(Some(Arc::new(stored)));
        let (mut agent, mut events) = make_agent(
            MockProvider::new(vec![text_response(StopReason::EndTurn)]),
            &mut history,
        );
        agent.context = sync_builder(move |model, _| {
            RunContext::render(&Vars::new(), "", &prompts, model, RequestTools::default())
        });
        agent.run(default_input()).await.unwrap();
        drop(agent);
        assert!(updates(&history).is_empty());
        assert!(!drain_events(&mut events).iter().any(|event| {
            matches!(&event.event, AgentEvent::Notice { text } if text == FRAME_REBUILT)
        }));
    }

    #[test_case("{environment}\n{{instructions}}", true ; "environment_and_instructions")]
    #[test_case("A static analysis policy.", false ; "no_fact_markers")]
    #[tokio::test]
    async fn custom_main_template_reuses_frame_for_live_fact_changes(
        template: &str,
        renders_instructions: bool,
    ) {
        const OLD_DATE: &str = "2026-10-02";
        const OLD_ENV: &str = "Previous environment";
        const NEW_ENV: &str = "Current environment";
        const OLD_INSTRUCTIONS: &str = "Previous instructions";
        const NEW_INSTRUCTIONS: &str = "Current instructions";
        let mock = MockProvider::new((0..2).map(|_| text_response(StopReason::EndTurn)).collect());
        let requests = Arc::clone(&mock.requests);
        let provider: Arc<dyn Provider> = Arc::new(mock);
        let mut prompts = ResolvedPrompts::default();
        prompts.set_template(PromptId::System, template.into());
        let prompts = Arc::new(prompts);
        let mut history = History::new(Vec::new());
        for changed in [false, true] {
            let vars = Vars::new()
                .set("{environment}", if changed { NEW_ENV } else { OLD_ENV })
                .set("{cwd}", if changed { "/new" } else { "/old" })
                .set("{date}", if changed { NEXT_DATE } else { OLD_DATE });
            let instructions = if changed {
                NEW_INSTRUCTIONS
            } else {
                OLD_INSTRUCTIONS
            };
            let slots = Arc::clone(&prompts);
            let (mut agent, mut events) =
                make_agent_with(Arc::clone(&provider), default_model(), &mut history);
            agent.prompt_slots = Arc::clone(&prompts);
            agent.context = sync_builder(move |model, _| {
                RunContext::render(&vars, instructions, &slots, model, RequestTools::default())
            });
            agent.run(default_input()).await.unwrap();
            drop(agent);
            assert!(!drain_events(&mut events).iter().any(|event| {
                matches!(&event.event, AgentEvent::Notice { text } if text == FRAME_REBUILT)
            }));
        }
        let requests = requests.lock().unwrap();
        assert_append_only(&requests[0], &requests[1]);
        let updates = updates(&history);
        assert_eq!(updates.len(), 1);
        assert!(updates[0].contains("/new"));
        assert!(updates[0].contains(NEXT_DATE));
        assert_eq!(updates[0].contains(NEW_INSTRUCTIONS), renders_instructions);
    }

    #[tokio::test]
    async fn singleton_unload_updates_the_effective_identity() {
        let mock = MockProvider::new((0..3).map(|_| text_response(StopReason::EndTurn)).collect());
        let requests = Arc::clone(&mock.requests);
        let provider: Arc<dyn Provider> = Arc::new(mock);
        let mut history = History::new(Vec::new());
        for owners in [
            vec![("aaa", FIRST_IDENTITY), ("zzz", LAST_IDENTITY)],
            vec![("aaa", FIRST_IDENTITY)],
            Vec::new(),
        ] {
            let mut prompts = ResolvedPrompts::default();
            for (plugin, content) in owners {
                prompts.insert(
                    PromptId::System,
                    Slot::Identity,
                    SlotEntry {
                        plugin: Arc::from(plugin),
                        content: content.into(),
                    },
                );
            }
            let prompts = Arc::new(prompts);
            let (mut agent, _events) =
                make_agent_with(Arc::clone(&provider), default_model(), &mut history);
            agent.prompt_slots = Arc::clone(&prompts);
            agent.context = sync_builder(move |model, _| {
                RunContext::render(&Vars::new(), "", &prompts, model, RequestTools::default())
            });
            agent.run(default_input()).await.unwrap();
        }
        let requests = requests.lock().unwrap();
        assert!(requests[0].system.starts_with(LAST_IDENTITY));
        assert_append_only(&requests[0], &requests[1]);
        assert_append_only(&requests[1], &requests[2]);
        let second = requests[1]
            .messages
            .iter()
            .map(Value::to_string)
            .collect::<String>();
        let third = requests[2]
            .messages
            .iter()
            .map(Value::to_string)
            .collect::<String>();
        assert!(second.contains(FIRST_IDENTITY));
        assert!(third.contains("`prompt/identity` no longer applies."));
        assert!(!third.contains(DEFAULT_IDENTITY_PREFIX));
    }

    #[tokio::test]
    async fn changed_plan_policy_applies_on_next_entry() {
        let mock = MockProvider::new((0..4).map(|_| text_response(StopReason::EndTurn)).collect());
        let requests = Arc::clone(&mock.requests);
        let provider: Arc<dyn Provider> = Arc::new(mock);
        let mut history = History::new(Vec::new());
        for (custom, plan) in [(false, true), (true, true), (true, false), (true, true)] {
            let mut prompts = ResolvedPrompts::default();
            if custom {
                prompts.set_template(PromptId::Plan, CUSTOM_PLAN.into());
            }
            let prompts = Arc::new(prompts);
            let (mut agent, _events) =
                make_agent_with(Arc::clone(&provider), default_model(), &mut history);
            agent.prompt_slots = Arc::clone(&prompts);
            agent.context = sync_builder(move |model, _| {
                RunContext::render(&Vars::new(), "", &prompts, model, RequestTools::default())
            });
            agent
                .run(AgentInput {
                    mode: if plan {
                        AgentMode::Plan(Path::new("/plans/analysis.md").to_path_buf())
                    } else {
                        AgentMode::Build
                    },
                    ..default_input()
                })
                .await
                .unwrap();
        }
        let requests = requests.lock().unwrap();
        let messages = requests[1]
            .messages
            .iter()
            .map(Value::to_string)
            .collect::<String>();
        assert_eq!(messages.matches("Plan mode ACTIVE").count(), 1);
        assert!(!messages.contains("Draft an analysis in /plans/analysis.md."));
        let updates = updates(&history);
        assert_eq!(updates.len(), 3);
        assert!(
            updates
                .last()
                .unwrap()
                .contains("Draft an analysis in /plans/analysis.md.")
        );
    }

    #[tokio::test]
    async fn run_ingests_preamble_then_mailbox_then_user_message() {
        let id = maki_storage::id::MakiId::generate();
        let mailbox = SessionMailbox::register(id);
        SessionMailbox::notify(id, "mailbox".into(), None, false).unwrap();
        let mut history = History::new(Vec::new());
        let (mut agent, _event_rx) = make_agent(
            MockProvider::new(vec![text_response(StopReason::EndTurn)]),
            &mut history,
        );
        agent.mailbox = Some(mailbox);
        let mut input = default_input();
        input.preamble = vec![Message::observation("preamble".into())];

        agent.run(input).await.unwrap();
        drop(agent);

        assert_eq!(history.as_slice()[0].user_text(), Some("preamble"));
        assert_eq!(history.as_slice()[1].user_text(), Some("mailbox"));
        assert_eq!(history.as_slice()[2].user_text(), Some("hello"));
    }

    #[tokio::test]
    async fn queued_input_drains_preamble_and_mailbox() {
        let id = maki_storage::id::MakiId::generate();
        let mailbox = SessionMailbox::register(id);
        SessionMailbox::notify(id, "mailbox".into(), None, false).unwrap();
        let mut input = default_input();
        input.preamble = vec![Message::observation("preamble".into())];
        let source = MockInterruptSource::new(vec![queued_interrupt(vec![input])]);
        let mut history = History::new(Vec::new());
        let (mut agent, _event_rx) = make_agent(MockProvider::new(Vec::new()), &mut history);
        agent.mailbox = Some(mailbox);
        let mut agent = agent.with_interrupt_source(source);

        assert!(agent.handle_queued_command().await.unwrap());
        drop(agent);

        let text = history
            .as_slice()
            .iter()
            .map(Message::user_text)
            .collect::<Vec<_>>();
        assert_eq!(text, [Some("preamble"), Some("mailbox"), Some("hello")]);
        assert!(history.as_slice()[0].is_observation());
        assert!(history.as_slice()[1].is_observation());
    }

    #[tokio::test]
    async fn wake_only_run_does_not_insert_an_empty_user_turn() {
        let id = maki_storage::id::MakiId::generate();
        let mailbox = SessionMailbox::register(id);
        SessionMailbox::notify(id, "failed".into(), None, true).unwrap();
        let mut history = History::new(Vec::new());
        let (mut agent, _event_rx) = make_agent(
            MockProvider::new(vec![text_response(StopReason::EndTurn)]),
            &mut history,
        );
        agent.mailbox = Some(mailbox);
        let mut input = default_input();
        input.message.clear();

        agent.run(input).await.unwrap();
        drop(agent);

        assert_eq!(history.as_slice().len(), 2);
        assert!(history.as_slice()[0].is_observation());
        assert!(matches!(history.as_slice()[1].role, Role::Assistant));
    }

    /// The results it was for are gone, so the model must not get its own answer
    /// back as the last message.
    #[test_case(false ; "a_run_of_its_own")]
    #[test_case(true ; "steered_in")]
    #[tokio::test]
    async fn a_wake_with_nothing_left_to_tell_asks_the_model_nothing(is_steered: bool) {
        let answer = text_response(StopReason::EndTurn).message;
        let mock = MockProvider::new(Vec::new());
        let requests = Arc::clone(&mock.requests);
        let mut history = History::new(vec![Message::user(PENDING_PROMPT.into()), answer]);
        let (mut agent, _events) = make_agent(mock, &mut history);
        agent.mailbox = Some(SessionMailbox::register(MakiId::generate()));
        let mut wake = default_input();
        wake.message.clear();

        if is_steered {
            let source = MockInterruptSource::new(vec![queued_interrupt(vec![wake])]);
            let mut agent = agent.with_interrupt_source(source);
            assert!(!agent.handle_queued_command().await.unwrap());
        } else {
            assert_eq!(agent.run(wake).await.unwrap(), DoneReason::Dropped);
            drop(agent);
        }

        assert!(requests.lock().unwrap().is_empty());
        assert_eq!(history.len(), 2);
    }

    /// Where an accepted notice enters the loop.
    #[derive(Clone, Copy)]
    enum NoticePath {
        Wake,
        WakeBatchedWithPrompt,
        PromptPreamble,
        NextPrompt,
        Interrupt,
    }

    fn notice_lines(events: &[Envelope]) -> Vec<(&str, Option<&str>)> {
        events
            .iter()
            .filter_map(|envelope| match &envelope.event {
                AgentEvent::ObservationLine { text, detail, .. } => {
                    Some((text.as_str(), detail.as_deref()))
                }
                _ => None,
            })
            .collect()
    }

    fn observations(history: &History) -> Vec<&Message> {
        history
            .as_slice()
            .iter()
            .filter(|message| message.is_observation())
            .collect()
    }

    #[test_case(NoticePath::Wake ; "wake")]
    #[test_case(NoticePath::WakeBatchedWithPrompt ; "wake_batched_with_prompt")]
    #[test_case(NoticePath::PromptPreamble ; "prompt_preamble")]
    #[test_case(NoticePath::NextPrompt ; "next_prompt")]
    #[test_case(NoticePath::Interrupt ; "interrupt")]
    #[tokio::test]
    async fn an_accepted_notice_draws_its_line_once(path: NoticePath) {
        let id = maki_storage::id::MakiId::generate();
        let mailbox = SessionMailbox::register(id);
        SessionMailbox::notify(id, NOTICE_BODY.into(), Some(NOTICE_LINE), true).unwrap();
        let mut input = default_input();
        match path {
            NoticePath::Wake => {
                input.message.clear();
                assert!(mailbox.claim_wake());
            }
            NoticePath::WakeBatchedWithPrompt => {
                assert!(mailbox.claim_wake());
                input.earlier = vec![EarlierInput {
                    message: String::new(),
                    images: Vec::new(),
                    preamble: Vec::new(),
                    key: None,
                }];
            }
            NoticePath::PromptPreamble => input.preamble = mailbox.drain(),
            NoticePath::NextPrompt | NoticePath::Interrupt => {}
        }
        let mut history = History::new(Vec::new());
        let (mut agent, mut event_rx) = make_agent(
            MockProvider::new(vec![text_response(StopReason::EndTurn)]),
            &mut history,
        );
        agent.mailbox = Some(mailbox);

        if let NoticePath::Interrupt = path {
            let source = MockInterruptSource::new(vec![queued_interrupt(vec![input])]);
            let mut agent = agent.with_interrupt_source(source);
            assert!(agent.handle_queued_command().await.unwrap());
        } else {
            agent.run(input).await.unwrap();
        }

        assert_eq!(
            notice_lines(&drain_events(&mut event_rx)),
            [(NOTICE_LINE, Some(NOTICE_BODY))]
        );
        let landed = observations(&history);
        assert_eq!(landed.len(), 1);
        assert_eq!(landed[0].display_text.as_deref(), Some(NOTICE_LINE));
        assert_eq!(landed[0].first_text_content(), Some(NOTICE_BODY));
    }

    /// An interrupt burst is drawn prompt by prompt, so its notices land with
    /// the last prompt, or wait for the next landing when that one is dropped.
    #[test_case(false ; "last_kept")]
    #[test_case(true ; "last_dropped")]
    #[tokio::test]
    async fn an_interrupt_burst_lands_notices_with_its_last_prompt(drop_last: bool) {
        const LATER: &str = "later prompt";
        let id = maki_storage::id::MakiId::generate();
        let mailbox = SessionMailbox::register(id);
        SessionMailbox::notify(id, NOTICE_BODY.into(), Some(NOTICE_LINE), false).unwrap();
        let mut history = History::new(Vec::new());
        let (agent, mut event_rx) = make_agent(MockProvider::new(Vec::new()), &mut history);
        let mut agent =
            agent.with_interrupt_source(MockInterruptSource::new(vec![queued_interrupt(vec![
                default_input(),
                AgentInput {
                    message: LATER.into(),
                    ..default_input()
                },
            ])]));
        agent.mailbox = Some(mailbox.clone());
        script(&agent.registry, move |slot, value| match slot {
            AgentSlot::UserMessage if drop_last && value[FIELD_TEXT] == LATER => {
                Verdict::Denied(LATER.into())
            }
            _ => Verdict::Unchanged,
        });

        assert!(agent.handle_queued_command().await.unwrap());
        drop(agent);

        let kinds: Vec<_> = history
            .as_slice()
            .iter()
            .map(Message::is_observation)
            .collect();
        let events = drain_events(&mut event_rx);
        let lines = notice_lines(&events);
        if drop_last {
            assert_eq!(kinds, [false]);
            assert!(lines.is_empty());
            assert_eq!(mailbox.drain().len(), 1);
        } else {
            assert_eq!(kinds, [false, true, false]);
            assert_eq!(lines, [(NOTICE_LINE, Some(NOTICE_BODY))]);
        }
    }

    #[tokio::test]
    async fn an_unlabelled_notice_lands_without_a_line() {
        let id = maki_storage::id::MakiId::generate();
        let mailbox = SessionMailbox::register(id);
        SessionMailbox::notify(id, NOTICE_BODY.into(), None, false).unwrap();
        let mut history = History::new(Vec::new());
        let (mut agent, mut event_rx) = make_agent(
            MockProvider::new(vec![text_response(StopReason::EndTurn)]),
            &mut history,
        );
        agent.mailbox = Some(mailbox);

        agent.run(default_input()).await.unwrap();
        drop(agent);

        assert!(notice_lines(&drain_events(&mut event_rx)).is_empty());
        let landed = observations(&history);
        assert_eq!(landed.len(), 1);
        assert_eq!(landed[0].display_text, None);
    }

    /// Lands a notice when the loop looks for queued input, which is right
    /// after the tool results are in and before the next request goes out.
    struct NotifyOnce {
        session: MakiId,
        wake: bool,
        armed: AtomicBool,
    }

    impl NotifyOnce {
        fn new(session: MakiId, wake: bool) -> Arc<Self> {
            Arc::new(Self {
                session,
                wake,
                armed: AtomicBool::new(true),
            })
        }
    }

    impl InterruptSource for NotifyOnce {
        fn poll(&self) -> Option<ExtractedCommand> {
            if self.armed.swap(false, Ordering::Relaxed) {
                SessionMailbox::notify(
                    self.session,
                    NOTICE_BODY.into(),
                    Some(NOTICE_LINE),
                    self.wake,
                )
                .unwrap();
            }
            None
        }
    }

    #[tokio::test]
    async fn a_notice_landing_mid_run_follows_the_tool_results_in_the_next_request() {
        let id = MakiId::generate();
        let mailbox = SessionMailbox::register(id);
        let mock = MockProvider::new(vec![
            tool_call_response("glob", "t1"),
            text_response(StopReason::EndTurn),
        ]);
        let requests = Arc::clone(&mock.requests);
        let mut history = History::new(Vec::new());
        let (mut agent, mut event_rx) = make_agent(mock, &mut history);
        agent.mailbox = Some(mailbox.clone());
        let mut agent = agent.with_interrupt_source(NotifyOnce::new(id, false));

        agent.run(default_input()).await.unwrap();
        drop(agent);

        let messages = history.as_slice();
        let [.., results, notice, _answer] = messages else {
            panic!("history too short: {messages:?}");
        };
        assert!(
            results
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolResult { .. }))
        );
        assert!(notice.is_observation());
        assert_eq!(notice.first_text_content(), Some(NOTICE_BODY));
        assert_eq!(observations(&history).len(), 1);
        assert!(mailbox.drain().is_empty());
        assert_eq!(
            notice_lines(&drain_events(&mut event_rx)),
            [(NOTICE_LINE, Some(NOTICE_BODY))]
        );

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_append_only(&requests[0], &requests[1]);
        assert_eq!(
            requests[1].messages.last(),
            Some(&serde_json::to_value(notice).unwrap())
        );
    }

    #[tokio::test]
    async fn a_notice_landing_as_the_model_answers_stays_queued() {
        let id = MakiId::generate();
        let mailbox = SessionMailbox::register(id);
        let mock = MockProvider::new(vec![text_response(StopReason::EndTurn)]);
        let requests = Arc::clone(&mock.requests);
        let mut history = History::new(Vec::new());
        let (mut agent, mut event_rx) = make_agent(mock, &mut history);
        agent.mailbox = Some(mailbox.clone());
        let mut agent = agent.with_interrupt_source(NotifyOnce::new(id, true));

        agent.run(default_input()).await.unwrap();
        drop(agent);

        assert_eq!(requests.lock().unwrap().len(), 1);
        assert!(observations(&history).is_empty());
        assert!(notice_lines(&drain_events(&mut event_rx)).is_empty());
        assert!(mailbox.claim_wake());
        let woken = mailbox.drain();
        assert_eq!(woken.len(), 1);
        assert_eq!(woken[0].first_text_content(), Some(NOTICE_BODY));
    }

    #[tokio::test]
    async fn a_run_cut_before_it_reads_its_notices_leaves_them_queued() {
        let id = MakiId::generate();
        let mailbox = SessionMailbox::register(id);
        SessionMailbox::notify(id, NOTICE_BODY.into(), None, true).unwrap();
        assert!(mailbox.claim_wake());
        let (trigger, cancel) = CancelToken::new();
        trigger.cancel();
        let mut history = History::new(Vec::new());
        let (mut agent, _event_rx) = make_agent(MockProvider::new(Vec::new()), &mut history);
        agent.mailbox = Some(mailbox.clone());
        let mut agent = agent.with_cancel(cancel);
        let mut input = default_input();
        input.message.clear();

        assert_eq!(agent.run(input).await.unwrap(), DoneReason::Cancelled);
        drop(agent);

        assert!(observations(&history).is_empty());
        assert_eq!(mailbox.drain().len(), 1);
    }

    fn drain_events(rx: &mut UnboundedReceiver<Envelope>) -> Vec<Envelope> {
        let mut events = Vec::new();
        while let Ok(e) = rx.try_recv() {
            events.push(e);
        }
        events
    }

    fn compaction_events(events: &[Envelope]) -> Vec<&AgentEvent> {
        events
            .iter()
            .map(|envelope| &envelope.event)
            .filter(|event| {
                matches!(
                    event,
                    AgentEvent::AutoCompacting { .. }
                        | AgentEvent::CompactionStarted
                        | AgentEvent::CompactionDone { .. }
                )
            })
            .collect()
    }

    async fn run_agent(provider: MockProvider, max_turns: Option<u32>) -> (u32, DoneReason) {
        let mut history = History::new(Vec::new());
        let (mut agent, mut event_rx) = make_agent(provider, &mut history);
        agent.config.max_turns = max_turns;
        let _ = agent.run(default_input()).await;
        drain_events(&mut event_rx)
            .into_iter()
            .find_map(|e| match e.event {
                AgentEvent::Done {
                    num_turns, reason, ..
                } => Some((num_turns, reason)),
                _ => None,
            })
            .expect("expected Done event")
    }

    fn has_event(events: &[Envelope], predicate: impl Fn(&AgentEvent) -> bool) -> bool {
        events.iter().any(|e| predicate(&e.event))
    }

    fn has_interrupt_in_history(history: &[Message]) -> bool {
        history.iter().any(|m| {
            m.content.iter().any(
                |b| matches!(b, ContentBlock::Text { text } if text.contains(USER_INTERRUPT_TAG)),
            )
        })
    }

    fn tool_call_response(tool_name: &str, tool_id: &str) -> StreamResponse {
        StreamResponse {
            message: Message {
                role: Role::Assistant,
                content: vec![ContentBlock::tool_use(
                    tool_id,
                    tool_name,
                    serde_json::json!({"pattern": "*.nonexistent_test_xyz", "path": "/tmp"}),
                )]
                .into(),
                ..Default::default()
            },
            usage: TokenUsage::default(),
            stop_reason: Some(StopReason::ToolUse),
            ..Default::default()
        }
    }

    fn tool_use_response(tool_name: &str, input: Value) -> StreamResponse {
        StreamResponse {
            message: Message {
                role: Role::Assistant,
                content: vec![ContentBlock::tool_use("t1", tool_name, input)].into(),
                ..Default::default()
            },
            usage: TokenUsage::default(),
            stop_reason: Some(StopReason::ToolUse),
            ..Default::default()
        }
    }

    async fn search_turn(model: Model) -> (Vec<Value>, ContentBlock) {
        let provider = MockProvider::new(vec![
            tool_use_response(
                crate::mcp::TOOL_SEARCH_TOOL_NAME,
                serde_json::json!({"query": "fetch issue"}),
            ),
            text_response(StopReason::EndTurn),
        ]);
        let captured = Arc::clone(&provider.requests);
        let mut history = History::new(Vec::new());
        let (agent, _event_rx) = make_agent_with(Arc::new(provider), model, &mut history);
        let mut agent = agent.with_mcp(Some(crate::mcp::test_support::stub_session(&[(
            "srv.fetch_issue",
            "Fetch a GitHub issue",
        )])));
        agent.run(default_input()).await.unwrap();

        let tools = captured
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.tools.clone())
            .collect();
        let result = history
            .as_slice()
            .iter()
            .flat_map(|m| m.content.iter())
            .find(|b| matches!(b, ContentBlock::ToolResult { .. }))
            .cloned()
            .unwrap();
        (tools, result)
    }

    #[tokio::test]
    async fn mcp_definitions_refresh_per_request() {
        let _home = isolated_home();
        let (tools, result) = search_turn(Model::from_spec("openai/gpt-5").unwrap()).await;
        assert_eq!(tools.len(), 2);
        let first = tool_names(&tools[0]);
        assert!(first.contains(&crate::mcp::TOOL_SEARCH_TOOL_NAME));
        assert!(!first.contains(&"srv__fetch_issue"));
        assert!(tool_names(&tools[1]).contains(&"srv__fetch_issue"));
        assert!(
            matches!(&result, ContentBlock::ToolResult { loaded_tools, .. } if loaded_tools == &["srv__fetch_issue"]),
            "got: {result:?}"
        );
    }

    #[tokio::test]
    async fn native_deferral_keeps_tools_array_stable_across_a_load() {
        let _home = isolated_home();
        let (tools, result) = search_turn(tool_search_model()).await;
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0], tools[1]);
        let deferred = tools[0]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "srv__fetch_issue")
            .expect("deferred definition ships in the array");
        assert!(maki_providers::is_deferred_tool(deferred));
        assert!(
            matches!(&result, ContentBlock::ToolResult { loaded_tools, .. } if loaded_tools == &["srv__fetch_issue"]),
            "got: {result:?}"
        );
    }

    #[test_case(200_000, 32_768, true ; "smaller_window_compacts_and_tells")]
    #[test_case(32_768, 200_000, false ; "larger_window_is_silent")]
    #[test_case(200_000, 200_000, false ; "same_window_changes_nothing")]
    #[tokio::test]
    async fn budget_follows_the_served_window(planned: u32, served: u32, shrinks: bool) {
        let mut h = Harness::new(Vec::new());
        h.model = small_context_model(planned, 8_192);
        h.served_window = Some(served);
        let first_turn = StreamResponse {
            usage: TokenUsage {
                input: 30_000,
                ..Default::default()
            },
            ..tool_call_response("glob", "t1")
        };
        let replies = vec![
            first_turn,
            text_response(StopReason::EndTurn),
            text_response(StopReason::EndTurn),
        ];
        let start = h.model.clone();
        let mut slot = None;
        let (_, events) = h
            .run(default_input(), replies, |agent| {
                let shared = Arc::new(ArcSwap::from_pointee(ModelSlot {
                    model: start,
                    provider: Arc::clone(&agent.provider),
                }));
                agent.model_sync = Some(Arc::clone(&shared));
                agent.auto_compact = true;
                slot = Some(shared);
            })
            .await;

        let notice = served_window_notice(&h.model.id, served, planned);
        assert_eq!(
            has_event(
                &events,
                |event| matches!(event, AgentEvent::Notice { text } if *text == notice)
            ),
            shrinks
        );
        assert_eq!(
            has_event(&events, |event| matches!(
                event,
                AgentEvent::AutoCompacting { .. }
            )),
            shrinks
        );
        assert_eq!(
            events.iter().rev().find_map(|event| match &event.event {
                AgentEvent::TurnComplete(turn) => Some(turn.context_window),
                _ => None,
            }),
            Some(served)
        );
        assert_eq!(slot.unwrap().load().model.context_window, served);
    }

    /// A session cap only lowers the window, so a local server reporting more
    /// room than the cap must not lift it back into the slot or the prompt.
    #[tokio::test]
    async fn a_session_cap_survives_a_larger_served_window() {
        let mut h = Harness::new(Vec::new());
        let cap = 16_384;
        h.model = small_context_model(cap, 8_192);
        h.model.sources.context_window = FactSource::Session;
        h.served_window = Some(32_768);
        let replies = vec![
            tool_call_response("glob", "t1"),
            text_response(StopReason::EndTurn),
        ];
        let start = h.model.clone();
        let mut slot = None;
        let (_, events) = h
            .run(default_input(), replies, |agent| {
                let shared = Arc::new(ArcSwap::from_pointee(ModelSlot {
                    model: start,
                    provider: Arc::clone(&agent.provider),
                }));
                agent.model_sync = Some(Arc::clone(&shared));
                agent.auto_compact = true;
                slot = Some(shared);
            })
            .await;

        let notice = served_window_notice(&h.model.id, 32_768, cap);
        assert!(
            !has_event(
                &events,
                |event| matches!(event, AgentEvent::Notice { text } if *text == notice)
            ),
            "a larger served window must not lift a session cap"
        );
        let slot = slot.unwrap().load().model.clone();
        assert_eq!(slot.context_window, cap, "the slot keeps the cap");
        assert_eq!(
            slot.sources.context_window,
            FactSource::Session,
            "the cap keeps its source"
        );
        assert_eq!(
            events.iter().rev().find_map(|event| match &event.event {
                AgentEvent::TurnComplete(turn) => Some(turn.context_window),
                _ => None,
            }),
            Some(cap),
            "the model is told the cap, not the served window"
        );
    }

    fn small_context_model(context_window: u32, max_output_tokens: u32) -> Model {
        let mut model = default_model();
        model.context_window = context_window;
        model.max_output_tokens = Some(max_output_tokens);
        model
    }

    /// A truncated answer buys another turn, but only until one of the two
    /// budgets runs out: the continuation limit or the caller's `max_turns`.
    #[test_case(&[StopReason::EndTurn], None, 1, DoneReason::EndTurn ; "end_turn_completes")]
    #[test_case(&[StopReason::MaxTokens, StopReason::EndTurn], None, 2, DoneReason::EndTurn ; "max_tokens_continues")]
    #[test_case(&[StopReason::MaxTokens; 4], None, 4, DoneReason::MaxTokens ; "max_tokens_gives_up_after_limit")]
    #[test_case(&[StopReason::MaxTokens, StopReason::EndTurn], Some(1), 1, DoneReason::MaxTurns ; "turn_budget_exhausted")]
    #[tokio::test]
    async fn turn_counting(
        stops: &[StopReason],
        max_turns: Option<u32>,
        expected_turns: u32,
        expected_reason: DoneReason,
    ) {
        let responses: Vec<_> = stops.iter().map(|s| text_response(*s)).collect();
        let provider = MockProvider::new(responses);
        let (turns, reason) = run_agent(provider, max_turns).await;
        assert_eq!(turns, expected_turns);
        assert_eq!(reason, expected_reason);
    }

    /// The continuation limit counts cut turns in a row, so a long run is not
    /// out of continuations by its fourth turn, and a full turn resets it.
    /// Each retry ends with a synthetic user message so providers that reject
    /// assistant prefill accept the request.
    #[tokio::test]
    async fn a_full_turn_resets_the_continuation_limit() {
        let cut = || text_response(StopReason::MaxTokens);
        let provider = MockProvider::new(vec![
            cut(),
            cut(),
            cut(),
            tool_call_response("glob", "t1"),
            cut(),
            cut(),
            cut(),
            text_response(StopReason::EndTurn),
        ]);
        let requests = Arc::clone(&provider.requests);
        assert_eq!(run_agent(provider, None).await, (8, DoneReason::EndTurn));

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 8);
        for retry in [1, 2, 3, 5, 6, 7] {
            let last = requests[retry]
                .messages
                .last()
                .expect("retry request should have messages");
            assert_eq!(
                last["role"], "user",
                "retry turn {retry} must end with a user message"
            );
            assert_eq!(last["content"][0]["text"], CONTINUE_PROMPT);
        }
    }

    #[tokio::test]
    async fn requests_carry_the_configured_thinking_display() {
        let provider = Arc::new(MockProvider::new(vec![text_response(StopReason::EndTurn)]));
        let requests = Arc::clone(&provider.requests);
        let mut history = History::new(Vec::new());
        let model = Model::from_spec("anthropic/claude-sonnet-5-5").unwrap();
        let (mut agent, _event_rx) = make_agent_with(provider, model, &mut history);
        agent.config.thinking_display = ThinkingDisplay::Updates;
        agent.run(default_input()).await.unwrap();

        assert_eq!(
            requests.lock().unwrap()[0].opts.display,
            ThinkingDisplay::Updates
        );
    }

    /// `--max-budget-usd`: the turn that crosses the cap finishes, and the
    /// continuation it would have earned never reaches the provider.
    #[tokio::test]
    async fn spent_budget_stops_before_the_next_request() {
        let mut first = text_response(StopReason::MaxTokens);
        first.usage = TokenUsage {
            input: 1_000,
            output: 400,
            ..Default::default()
        };
        let provider = MockProvider::new(vec![first, text_response(StopReason::EndTurn)]);
        let mut history = History::new(Vec::new());
        let (mut agent, mut event_rx) = make_agent(provider, &mut history);
        agent.ledger = Arc::new(RunLedger::capped(0.000_001));
        let _ = agent.run(default_input()).await;
        drop(agent);

        let done = drain_events(&mut event_rx)
            .into_iter()
            .find_map(|e| match e.event {
                AgentEvent::Done {
                    num_turns, reason, ..
                } => Some((num_turns, reason)),
                _ => None,
            });
        assert_eq!(done, Some((1, DoneReason::MaxBudget)));
    }

    #[test_case(Some(true),  true,  true  ; "after_tool_use_turn")]
    #[test_case(Some(false), true,  true  ; "after_text_only_turn")]
    #[test_case(None,        false, false ; "channel_empty")]
    #[tokio::test]
    async fn interrupt_handling(
        queued: Option<bool>,
        expect_consumed: bool,
        expect_injected: bool,
    ) {
        let source = if queued.is_some() {
            Some(MockInterruptSource::new(vec![queued_interrupt(vec![
                default_input(),
            ])]))
        } else {
            None
        };

        let tool_use = queued.unwrap_or(true);
        let responses = if tool_use {
            vec![
                tool_call_response("glob", "t1"),
                text_response(StopReason::EndTurn),
            ]
        } else {
            vec![
                text_response(StopReason::EndTurn),
                text_response(StopReason::EndTurn),
            ]
        };

        let mut history = History::new(Vec::new());
        let (mut agent, mut event_rx) = make_agent(MockProvider::new(responses), &mut history);
        if let Some(s) = source {
            agent = agent.with_interrupt_source(s);
        }
        let _ = agent.run(default_input()).await;
        let events = drain_events(&mut event_rx);

        assert_eq!(
            has_event(&events, |e| matches!(
                e,
                AgentEvent::QueueItemConsumed { .. }
            )),
            expect_consumed,
        );
        assert_eq!(
            has_interrupt_in_history(history.as_slice()),
            expect_injected
        );
    }

    /// Stands in for a user picking another model while the run works. The
    /// agent only reads the slot between turns, so storing on every poll still
    /// leaves the opening request on the model the run started with.
    struct ModelPicker {
        slot: Arc<ArcSwap<ModelSlot>>,
        provider: Arc<dyn Provider>,
        model: Model,
    }

    impl InterruptSource for ModelPicker {
        fn poll(&self) -> Option<ExtractedCommand> {
            self.slot.store(Arc::new(ModelSlot {
                model: self.model.clone(),
                provider: Arc::clone(&self.provider),
            }));
            None
        }
    }

    const ADOPTED_MSG: &str =
        "the next request must go out on the new model, and the model told so";
    const HELD_MSG: &str = "this switch must wait for the next run, nothing may move";
    const SENT_FOLLOWS_MSG: &str = "the recorded request must name the model it went out on";
    const REFRESHED_WINDOW_MSG: &str =
        "discovered limits must reach the running agent before its compaction check";
    const REFRESHED_COMPACTION_MSG: &str = "auto-compaction must use the refreshed context window";

    #[test_case(200_000, 262_144, 180_000, false ; "discovery_expands_protocol_default")]
    #[test_case(1_000_000, 262_144, 220_000, true ; "discovery_shrinks_context_window")]
    #[test_case(200_000, 1_000_000, 180_000, false ; "discovery_expands_context_window")]
    #[tokio::test]
    async fn same_model_refresh_updates_auto_compaction(
        initial_window: u32,
        discovered_window: u32,
        context_size: u64,
        expected_compaction: bool,
    ) {
        let mut h = Harness::new(Vec::new());
        h.model = small_context_model(initial_window, 8_192);
        let refreshed = Model {
            context_window: discovered_window,
            ..h.model.clone()
        };
        let first_turn = StreamResponse {
            usage: TokenUsage {
                input: context_size,
                ..Default::default()
            },
            ..tool_call_response("glob", "t1")
        };
        let replies = vec![
            first_turn,
            text_response(StopReason::EndTurn),
            text_response(StopReason::EndTurn),
        ];
        let start = h.model.clone();
        let (_, events) = h
            .run(default_input(), replies, |agent| {
                let provider = Arc::clone(&agent.provider);
                let slot = Arc::new(ArcSwap::from_pointee(ModelSlot {
                    model: start,
                    provider: Arc::clone(&provider),
                }));
                agent.model_sync = Some(Arc::clone(&slot));
                agent.interrupt_source = Some(Arc::new(ModelPicker {
                    slot,
                    provider,
                    model: refreshed,
                }));
                agent.auto_compact = true;
            })
            .await;

        assert_eq!(
            has_event(&events, |event| matches!(
                event,
                AgentEvent::AutoCompacting { .. }
            )),
            expected_compaction,
            "{REFRESHED_COMPACTION_MSG}"
        );
        assert_eq!(
            events.iter().rev().find_map(|event| match &event.event {
                AgentEvent::TurnComplete(turn) => Some(turn.context_window),
                _ => None,
            }),
            Some(discovered_window),
            "{REFRESHED_WINDOW_MSG}"
        );
        if !expected_compaction {
            h.assert_append_only();
        }
        assert!(updates(&h.history).is_empty());
    }

    /// A picker can swap the model while a run sits between turns. The next
    /// request goes out on it under the same frame, and an update tells the
    /// model. Another provider, a thinking change or other tools wait for the
    /// next run (see `sync_model` for why).
    #[test_case("anthropic", ThinkingSupport::No, true, true ; "same_provider_thinking_and_tools")]
    #[test_case("anthropic", ThinkingSupport::No, false, false ; "tools_changed")]
    #[test_case("anthropic", ThinkingSupport::Yes, true, false ; "thinking_support_changed")]
    #[test_case("openai", ThinkingSupport::No, true, false ; "provider_changed")]
    #[tokio::test]
    async fn model_switched_between_turns(
        switched_provider: &str,
        switched_thinking: ThinkingSupport,
        same_tools: bool,
        adopted: bool,
    ) {
        let mock = MockProvider::new(vec![
            tool_call_response("glob", "t1"),
            text_response(StopReason::EndTurn),
        ]);
        let requests = Arc::clone(&mock.requests);
        let provider: Arc<dyn Provider> = Arc::new(mock);
        let start = Model {
            thinking_override: Some(ThinkingSupport::No),
            ..default_model()
        };
        let switched = Model {
            id: "claude-opus-4-1-20250805".into(),
            provider: switched_provider.into(),
            thinking_override: Some(switched_thinking),
            ..start.clone()
        };
        let slot = Arc::new(ArcSwap::from_pointee(ModelSlot {
            model: start.clone(),
            provider: Arc::clone(&provider),
        }));
        let picker = Arc::new(ModelPicker {
            slot: Arc::clone(&slot),
            provider: Arc::clone(&provider),
            model: switched.clone(),
        });
        let build = move |model: &Model, _: bool| {
            let tool = if same_tools {
                "glob".to_owned()
            } else {
                format!("tool_for_{}", model.id)
            };
            RunContext {
                system: "system".into(),
                tools: RequestTools::assembled(
                    serde_json::json!([{ "name": tool }]),
                    &AgentConfig::default(),
                    model,
                ),
                facts: Some(PromptFacts {
                    model: model.spec(),
                    ..Default::default()
                }),
                authored: String::new(),
            }
        };

        let mut history = History::new(Vec::new());
        let (agent, _event_rx) =
            make_agent_with(Arc::clone(&provider), start.clone(), &mut history);
        let mut agent = agent.with_model_sync(slot).with_interrupt_source(picker);
        agent.context = sync_builder(build);
        agent.run(default_input()).await.unwrap();
        drop(agent);

        let requests = requests.lock().unwrap();
        let expected = if adopted { &switched } else { &start };
        let msg = if adopted { ADOPTED_MSG } else { HELD_MSG };
        assert_eq!(requests[0].model, start.id);
        assert_eq!(requests[1].model, expected.id, "{msg}");
        assert_append_only(&requests[0], &requests[1]);
        let told = updates(&history)
            .iter()
            .any(|update| update.contains(&switched.spec()));
        assert_eq!(told, adopted, "{msg}");
        assert!(
            history.sent_prefix(expected).is_some(),
            "{SENT_FOLLOWS_MSG}"
        );
    }

    const NEXT_DATE: &str = "2026-10-03";
    const MEMORY_HINT: &str = "memory/after_instructions";
    const PLAN_FILE: &str = "/plans/p.md";
    const SWITCHED_MODEL: &str = "claude-opus-4-1-20250805";
    const PLAN_TOLD_ONCE_MSG: &str =
        "plan mode is in no rendered prompt, so after a compaction it must be told exactly once";

    /// What a frontend would render, under the test's control. The prompt
    /// spells out every fact, so a rebuilt prompt can never pass for the old one.
    #[derive(Clone, Default)]
    struct World {
        facts: Arc<Mutex<PromptFacts>>,
        tool: Arc<Mutex<&'static str>>,
        authored: Arc<Mutex<&'static str>>,
        /// The host wrote the prompt, so it states no facts maki knows of.
        host_written: Arc<AtomicBool>,
    }

    impl World {
        fn change(&self, f: impl FnOnce(&mut PromptFacts)) {
            f(&mut self.facts.lock().unwrap());
        }

        fn builder(&self) -> RunContextBuilder {
            let world = self.clone();
            sync_builder(move |model, _| {
                let facts = PromptFacts {
                    model: model.spec(),
                    ..world.facts.lock().unwrap().clone()
                };
                RunContext {
                    system: format!("system {facts:?}"),
                    tools: RequestTools::assembled(
                        serde_json::json!([{ "name": *world.tool.lock().unwrap() }]),
                        &AgentConfig::default(),
                        model,
                    ),
                    facts: (!world.host_written.load(Ordering::Relaxed)).then_some(facts),
                    authored: world.authored.lock().unwrap().to_string(),
                }
            })
        }
    }

    /// One session over many runs and restarts, with every request it sent.
    struct Harness {
        world: World,
        model: Model,
        history: History,
        requests: Arc<Mutex<Vec<CapturedRequest>>>,
        served_window: Option<u32>,
        cache_ttl: Option<Duration>,
    }

    impl Harness {
        fn new(prior: Vec<Message>) -> Self {
            Self {
                world: World::default(),
                model: default_model(),
                history: History::new(prior),
                requests: Arc::default(),
                served_window: None,
                cache_ttl: None,
            }
        }

        async fn run(
            &mut self,
            input: AgentInput,
            responses: Vec<StreamResponse>,
            configure: impl FnOnce(&mut Agent<'_>),
        ) -> (DoneReason, Vec<Envelope>) {
            let mut mock = MockProvider::new(responses);
            mock.requests = Arc::clone(&self.requests);
            mock.served_window = self.served_window;
            mock.cache_ttl = self.cache_ttl;
            let (mut agent, mut event_rx) =
                make_agent_with(Arc::new(mock), self.model.clone(), &mut self.history);
            agent.context = self.world.builder();
            configure(&mut agent);
            let reason = agent.run(input).await.unwrap();
            drop(agent);
            (reason, drain_events(&mut event_rx))
        }

        async fn run_in(&mut self, mode: AgentMode) -> Vec<Envelope> {
            let input = AgentInput {
                mode,
                ..default_input()
            };
            self.run(input, vec![text_response(StopReason::EndTurn)], |_| {})
                .await
                .1
        }

        /// A new process loading the session, cut to `kept` messages.
        fn restart(&mut self, kept: usize) {
            let mut messages = self.history.as_slice().to_vec();
            messages.truncate(kept);
            self.history = History::restored(messages).with_frame(self.history.frame().cloned());
        }

        fn assert_append_only(&self) {
            for pair in self.requests.lock().unwrap().windows(2) {
                assert_append_only(&pair[0], &pair[1]);
            }
        }
    }

    fn updates(history: &History) -> Vec<&str> {
        history
            .as_slice()
            .iter()
            .filter(|m| m.is_context_update())
            .filter_map(Message::first_text_content)
            .collect()
    }

    const RUN_START_BUILDS: u32 = 1;
    const REQUESTS_BEFORE_THE_SUMMARY: usize = 2;
    const UNPAID_SUMMARY_MSG: &str =
        "a compaction cancelled before it starts must not send the summary request";

    fn with_compact(agent: &mut Agent<'_>) {
        let compact = vec![ExtractedCommand::Compact(CompactTrigger::Manual(None))];
        agent.interrupt_source = Some(MockInterruptSource::new(compact));
    }

    /// Saving a memory used to reorder a hint line in the prompt and throw the
    /// whole cache away. Now that change, like a model switch, arrives as a
    /// message at the end.
    #[test_case(|h: &mut Harness| h.world.change(|f| { f.hints.insert(MEMORY_HINT.into(), "tags: b, a".into()); }), MEMORY_HINT ; "memory_write")]
    #[test_case(|h: &mut Harness| h.model.id = SWITCHED_MODEL.into(), SWITCHED_MODEL ; "model_switch")]
    #[tokio::test]
    async fn change_between_runs_is_appended(change: fn(&mut Harness), says: &str) {
        let mut h = Harness::new(Vec::new());
        h.run_in(AgentMode::Build).await;
        change(&mut h);
        h.run_in(AgentMode::Build).await;

        h.assert_append_only();
        let updates = updates(&h.history);
        assert_eq!(updates.len(), 1);
        assert!(updates[0].contains(says));
    }

    #[tokio::test]
    async fn plan_mode_round_trip_is_appended() {
        let mut h = Harness::new(Vec::new());
        let plan = AgentMode::Plan(PLAN_FILE.into());
        for mode in [plan.clone(), AgentMode::Build, plan] {
            h.run_in(mode).await;
        }

        h.assert_append_only();
        let updates = updates(&h.history);
        assert_eq!(updates.len(), 3);
        assert!(updates[0].contains(PLAN_FILE));
        assert!(updates[1].contains(PLAN_ENDED));
        assert!(updates[2].contains(PLAN_FILE));
    }

    /// Neither fits in an update. Other tools need another array, and a prompt
    /// the host wrote itself (an sdk `--system-prompt`) is not a fact.
    #[test_case(|w: &World| *w.tool.lock().unwrap() = "reloaded" ; "tools")]
    #[test_case(|w: &World| *w.authored.lock().unwrap() = "custom prompt" ; "authored_prompt")]
    #[tokio::test]
    async fn fingerprint_change_starts_a_new_frame_with_a_notice(change: fn(&World)) {
        let mut h = Harness::new(Vec::new());
        h.run(default_input(), vec![thought_response()], |_| {})
            .await;
        let first_frame = h.history.frame().cloned();
        change(&h.world);
        let events = h.run_in(AgentMode::Build).await;

        assert_ne!(h.history.frame().cloned(), first_frame);
        assert!(events.iter().any(|e| matches!(
            &e.event,
            AgentEvent::Notice { text } if text == FRAME_REBUILT
        )));
        let requests = h.requests.lock().unwrap();
        let thinking = requests.last().unwrap().thinking();
        assert!(!thinking.is_empty(), "{KEPT_THINKING_MSG}");
        assert!(!thinking.iter().any(is_signed), "{STALE_THINKING_MSG}");
    }

    #[test_case(false ; "before_the_run")]
    #[test_case(true ; "during_the_build")]
    #[tokio::test]
    async fn a_cancelled_run_leaves_the_frame_to_the_next_one(during_build: bool) {
        let rebuilt = |events: &[Envelope]| {
            events.iter().any(|e| {
                matches!(
                    &e.event,
                    AgentEvent::Notice { text } if text == FRAME_REBUILT
                )
            })
        };
        let mut h = Harness::new(Vec::new());
        h.run_in(AgentMode::Build).await;
        let first_frame = h.history.frame().cloned();
        *h.world.tool.lock().unwrap() = "reloaded";

        let (trigger, cancel) = CancelToken::new();
        let fire = trigger.handle();
        let (reason, events) = h
            .run(default_input(), Vec::new(), |agent| {
                agent.cancel = cancel;
                if during_build {
                    agent.context = Arc::new(move |_, _| {
                        let fire = fire.clone();
                        Box::pin(async move {
                            fire.fire();
                            pending().await
                        })
                    });
                } else {
                    fire.fire();
                }
            })
            .await;
        assert_eq!(reason, DoneReason::Cancelled);
        assert!(!rebuilt(&events));
        assert_eq!(h.history.frame().cloned(), first_frame);

        assert!(rebuilt(&h.run_in(AgentMode::Build).await));
        assert_ne!(h.history.frame().cloned(), first_frame);
    }

    /// Swapping maki's prompt for one the host wrote, or back, rebuilds the
    /// frame. No fact may be told blank, or repeated when the new prompt
    /// already states it, while plan mode is still told under either.
    #[test_case(false ; "rendered_to_host_written")]
    #[test_case(true ; "host_written_to_rendered")]
    #[tokio::test]
    async fn switching_who_wrote_the_prompt_tells_only_plan_mode(host_written_first: bool) {
        let mut h = Harness::new(Vec::new());
        h.world
            .host_written
            .store(host_written_first, Ordering::Relaxed);
        h.run_in(AgentMode::Plan(PLAN_FILE.into())).await;
        h.world.change(|f| f.date = NEXT_DATE.into());
        h.world
            .host_written
            .store(!host_written_first, Ordering::Relaxed);
        *h.world.authored.lock().unwrap() = "host prompt";
        h.run_in(AgentMode::Build).await;

        let updates = updates(&h.history);
        assert_eq!(updates.len(), 2);
        assert!(updates[0].contains(PLAN_FILE));
        assert!(updates[1].contains(PLAN_ENDED));
        assert!(!updates[1].contains(NEXT_DATE));
    }

    /// A new process keeps the stored prompt instead of rendering today's, and
    /// learns what the model last heard from the transcript alone. The frame
    /// can't help with that, because it never mentions plan mode, and a rewind
    /// can take back an update the model already got.
    #[test_case(false ; "resume")]
    #[test_case(true ; "rewind")]
    #[tokio::test]
    async fn restored_session_continues_the_prefix(rewind: bool) {
        let mut h = Harness::new(Vec::new());
        h.run_in(AgentMode::Plan(PLAN_FILE.into())).await;
        let kept = h.history.len();
        h.world.change(|f| f.date = NEXT_DATE.into());
        if rewind {
            h.run_in(AgentMode::Build).await;
            h.requests.lock().unwrap().pop();
        }
        h.restart(kept);
        h.run_in(AgentMode::Build).await;

        h.assert_append_only();
        let updates = updates(&h.history);
        let last = updates.last().unwrap();
        assert!(last.contains(NEXT_DATE));
        assert!(last.contains(PLAN_ENDED));
    }

    const ORIGIN_DATE: &str = "2026-10-01";
    const STALE_DATE: &str = "2026-09-30";
    const ORIGIN_CWD: &str = "/origin";
    const HERE_CWD: &str = "/here";
    const ELSEWHERE_CWD: &str = "/elsewhere";
    const ORIGIN_INSTRUCTIONS: &str = "\n\nProject instructions:\nbe nice";
    const HERE_INSTRUCTIONS: &str = "\n\nProject instructions:\nbe terse";
    const ORIGIN_HINT: &str = "tags: a";
    const STALE_UPDATE: &str = "<context-update>Date is now 2026-10-01.</context-update>";
    const RELOADED_TOOL: &str = "reloaded";
    const TOLD_WHAT_MOVED_MSG: &str =
        "a new frame must be followed by exactly what moved, never instructions or hints";
    const MESSAGES_KEPT_MSG: &str = "a rebuilt frame must not edit earlier messages";

    /// What the origin machine's prompt stated, with the model this test runs
    /// on, so only what a case changes differs.
    fn origin_facts() -> PromptFacts {
        PromptFacts {
            date: ORIGIN_DATE.into(),
            cwd: ORIGIN_CWD.into(),
            model: default_model().spec(),
            instructions: ORIGIN_INSTRUCTIONS.into(),
            hints: BTreeMap::from([(MEMORY_HINT.into(), ORIGIN_HINT.into())]),
        }
    }

    fn cwd_moved() -> FactsUpdate {
        FactsUpdate {
            cwd: Some(HERE_CWD.into()),
            ..FactsUpdate::default()
        }
    }

    fn date_moved(date: &str) -> FactsUpdate {
        FactsUpdate {
            date: Some(date.into()),
            ..FactsUpdate::default()
        }
    }

    fn prior_turn() -> Vec<Message> {
        vec![
            Message::user(QUEUED_MESSAGES[0].into()),
            text_response(StopReason::EndTurn).message,
        ]
    }

    /// Stored by `into_session` and opened the way every resume opens one.
    fn imported(facts: Option<PromptFacts>, messages: Vec<Message>) -> History {
        let mut session = Transcript {
            facts,
            messages,
            ..Transcript::default()
        }
        .into_session(StoredSession::new("", HERE_CWD))
        .unwrap();
        History::restored(session.drain_messages()).with_frame(session.frame().cloned())
    }

    /// The imported facts are older than the update after them, so the model
    /// holds the update's date and every diff has to start from there.
    async fn after_import(h: &mut Harness) -> usize {
        let stale_update = Message::context_update(STALE_UPDATE.into(), date_moved(ORIGIN_DATE));
        let facts = PromptFacts {
            date: STALE_DATE.into(),
            ..origin_facts()
        };
        h.history = imported(Some(facts), [vec![stale_update], prior_turn()].concat());
        h.world.change(|f| *f = origin_facts());
        h.history.len()
    }

    async fn after_rebuild_on_resume(h: &mut Harness) -> usize {
        h.world.change(|f| *f = origin_facts());
        h.run_in(AgentMode::Build).await;
        let resumed_len = h.history.len();
        *h.world.tool.lock().unwrap() = RELOADED_TOOL;
        h.restart(resumed_len);
        resumed_len
    }

    fn appended_updates(history: &History, from: usize) -> Vec<FactsUpdate> {
        history.as_slice()[from..]
            .iter()
            .filter_map(Message::facts_update)
            .cloned()
            .collect()
    }

    fn announced_rebuild(events: &[Envelope]) -> bool {
        events
            .iter()
            .any(|e| matches!(&e.event, AgentEvent::Notice { text } if text == FRAME_REBUILT))
    }

    #[test_case(|_: &mut PromptFacts| {}, vec![] ; "facts_match")]
    #[test_case(|f: &mut PromptFacts| f.cwd = HERE_CWD.into(), vec![cwd_moved()] ; "cwd_moved")]
    #[test_case(|f: &mut PromptFacts| f.date = NEXT_DATE.into(), vec![date_moved(NEXT_DATE)] ; "date_moved")]
    #[test_case(|f: &mut PromptFacts| { f.instructions = HERE_INSTRUCTIONS.into(); f.hints.clear(); }, vec![] ; "instructions_and_hints_never")]
    #[tokio::test]
    async fn first_run_after_import_tells_what_moved(
        change: fn(&mut PromptFacts),
        told: Vec<FactsUpdate>,
    ) {
        let mut h = Harness::new(Vec::new());
        let imported_len = after_import(&mut h).await;
        h.world.change(change);
        let events = h.run_in(AgentMode::Build).await;
        h.run_in(AgentMode::Build).await;

        h.assert_append_only();
        assert!(!announced_rebuild(&events), "an import loses no cache");
        assert_eq!(
            appended_updates(&h.history, imported_len),
            told,
            "{TOLD_WHAT_MOVED_MSG}"
        );
    }

    #[tokio::test]
    async fn import_without_facts_tells_nothing() {
        let mut h = Harness::new(Vec::new());
        h.history = imported(None, prior_turn());
        h.world.change(|f| *f = origin_facts());
        let events = h.run_in(AgentMode::Build).await;

        assert!(!announced_rebuild(&events));
        assert!(updates(&h.history).is_empty());
    }

    /// The same hole as an import: a fact only the old prompt stated used to
    /// be dropped silently when the frame was rebuilt on resume.
    #[test_case(|_: &mut PromptFacts| {}, vec![] ; "facts_match")]
    #[test_case(|f: &mut PromptFacts| f.cwd = HERE_CWD.into(), vec![cwd_moved()] ; "cwd_moved")]
    #[test_case(|f: &mut PromptFacts| f.date = NEXT_DATE.into(), vec![date_moved(NEXT_DATE)] ; "date_moved")]
    #[test_case(|f: &mut PromptFacts| { f.instructions = HERE_INSTRUCTIONS.into(); f.hints.clear(); }, vec![] ; "instructions_and_hints_never")]
    #[tokio::test]
    async fn rebuilt_frame_on_resume_tells_what_moved(
        change: fn(&mut PromptFacts),
        told: Vec<FactsUpdate>,
    ) {
        let mut h = Harness::new(Vec::new());
        let resumed_len = after_rebuild_on_resume(&mut h).await;
        h.world.change(change);
        let events = h.run_in(AgentMode::Build).await;
        h.run_in(AgentMode::Build).await;

        assert!(announced_rebuild(&events));
        assert_eq!(
            appended_updates(&h.history, resumed_len),
            told,
            "{TOLD_WHAT_MOVED_MSG}"
        );
        let requests = h.requests.lock().unwrap();
        assert!(
            requests[1].messages.starts_with(&requests[0].messages),
            "{MESSAGES_KEPT_MSG}"
        );
        assert_append_only(&requests[1], &requests[2]);
    }

    /// The correction rides on the update before the first prompt, so editing
    /// that prompt cuts it. The frame still knows what the transcript says.
    #[tokio::test]
    async fn rewind_past_the_correction_tells_it_again() {
        let mut h = Harness::new(Vec::new());
        let imported_len = after_import(&mut h).await;
        h.world.change(|f| f.cwd = HERE_CWD.into());
        h.run_in(AgentMode::Build).await;
        h.requests.lock().unwrap().clear();
        h.restart(imported_len);
        h.run_in(AgentMode::Build).await;
        h.run_in(AgentMode::Build).await;

        h.assert_append_only();
        assert_eq!(
            appended_updates(&h.history, imported_len),
            vec![cwd_moved()],
            "{TOLD_WHAT_MOVED_MSG}"
        );
    }

    /// A frame rebuilt after an update must not keep what that update told.
    /// Rewinding past the update leaves only the first frame's cwd in the
    /// transcript, so moving to the updated cwd again has to be told.
    #[tokio::test]
    async fn rewind_past_an_update_before_a_rebuild_tells_it_again() {
        let mut h = Harness::new(Vec::new());
        h.world.change(|f| *f = origin_facts());
        h.run_in(AgentMode::Build).await;
        let before_update = h.history.len();
        h.world.change(|f| f.cwd = HERE_CWD.into());
        h.run_in(AgentMode::Build).await;
        *h.world.tool.lock().unwrap() = RELOADED_TOOL;
        h.world.change(|f| f.cwd = ELSEWHERE_CWD.into());
        h.run_in(AgentMode::Build).await;
        h.restart(before_update);
        h.world.change(|f| f.cwd = HERE_CWD.into());
        h.run_in(AgentMode::Build).await;

        assert_eq!(
            appended_updates(&h.history, before_update),
            vec![cwd_moved()],
            "{TOLD_WHAT_MOVED_MSG}"
        );
    }

    /// What moved and what changed since are one update, never two in a row.
    #[test_case(after_import ; "import")]
    #[test_case(after_rebuild_on_resume ; "rebuild_on_resume")]
    #[tokio::test]
    async fn new_frame_tells_one_update_per_run_start(setup: impl AsyncFn(&mut Harness) -> usize) {
        let mut h = Harness::new(Vec::new());
        let from = setup(&mut h).await;
        h.world.change(|f| f.cwd = HERE_CWD.into());
        h.run_in(AgentMode::Plan(PLAN_FILE.into())).await;

        assert_eq!(
            appended_updates(&h.history, from),
            vec![FactsUpdate {
                plan: Some(PlanChange::Entered(PLAN_FILE.into())),
                ..cwd_moved()
            }]
        );
    }

    /// Which servers are up by now is luck, so a resumed process sends the MCP
    /// tools its frame went out with and only appends the new ones.
    #[tokio::test]
    async fn resumed_session_keeps_the_mcp_part_of_its_frame() {
        let _home = isolated_home();
        let mut h = Harness::new(Vec::new());
        h.model = tool_search_model();
        let reply = || vec![text_response(StopReason::EndTurn)];
        h.run(default_input(), reply(), |agent| {
            agent.mcp = Some(stub_session(&[("srv.first", "")]));
        })
        .await;
        h.restart(h.history.len());
        h.run(default_input(), reply(), |agent| {
            agent.mcp = Some(stub_session(&[("srv.first", ""), ("srv.second", "")]));
        })
        .await;

        h.assert_append_only();
        let requests = h.requests.lock().unwrap();
        let resumed = tool_names(&requests.last().unwrap().tools);
        assert_eq!(resumed.last(), Some(&"srv__second"));
        assert_eq!(
            h.history.frame().unwrap().mcp_tools.len(),
            resumed.len() - 1,
            "the appended tool is stored with the frame"
        );
    }

    #[tokio::test]
    async fn compaction_refreshes_the_frame() {
        let mut h = Harness::new(Vec::new());
        h.run_in(AgentMode::Build).await;
        h.world.change(|f| f.date = NEXT_DATE.into());
        let replies = (0..3).map(|_| thought_response()).collect();
        h.run(default_input(), replies, with_compact).await;

        let requests = h.requests.lock().unwrap();
        assert_append_only(&requests[0], &requests[1]);
        let after = requests.last().unwrap();
        assert!(after.system.contains(NEXT_DATE));
        assert!(
            !after.thinking().iter().any(is_signed),
            "{STALE_THINKING_MSG}"
        );
        assert!(updates(&h.history).is_empty());
    }

    const WARM_CACHE_TTL: Duration = Duration::from_secs(60 * 60);
    /// The turn, its fork, and the turn after the landing.
    const FORKED_RUN_REQUESTS: usize = 3;

    /// Asks for a fork over the whole part and passes on what it is served.
    fn fork_layer(req: CompactJob) -> BoxFuture<'static, Option<CompactAnswer>> {
        let inputs = SummaryInputs {
            mode: SummaryMode::Fork,
            ..SummaryInputs::default()
        };
        req.link.note_asked(&inputs);
        let reply = req.link.open(inputs);
        Box::pin(async move {
            let served = reply?.await.ok()?.ok()?;
            Some(CompactAnswer {
                result: served.result,
                plugin: None,
                author: None,
            })
        })
    }

    /// A fork reads the prompt cache only if it extends what the last turn
    /// really sent, so a fallback summary, with its own system and no tools,
    /// fails here too.
    #[tokio::test]
    async fn fork_extends_the_request_the_turn_sent() {
        let mut h = Harness::new(Vec::new());
        h.cache_ttl = Some(WARM_CACHE_TTL);
        let replies = (0..FORKED_RUN_REQUESTS)
            .map(|_| thought_response())
            .collect();
        h.run(default_input(), replies, |agent| {
            with_compact(agent);
            script_compact(&agent.registry, fork_layer);
        })
        .await;

        let requests = h.requests.lock().unwrap();
        let [turn, fork, _] = requests.as_slice() else {
            panic!(
                "expected {FORKED_RUN_REQUESTS} requests, got {}",
                requests.len()
            );
        };
        assert_append_only(turn, fork);
    }

    /// Once the transcript is summarized its frame is gone, and a run that
    /// stopped there would keep the old size on the gauge, for the next run to
    /// compact the summary again. So the cancel has to end it before that.
    #[tokio::test]
    async fn a_cancel_during_the_context_build_stops_the_compaction_before_it_starts() {
        let mut h = Harness::new(Vec::new());
        h.run_in(AgentMode::Build).await;
        let frame = h.history.frame().cloned();

        let (trigger, cancel) = CancelToken::new();
        let fire = trigger.handle();
        let world = h.world.builder();
        let builds = AtomicU32::new(0);
        let replies = vec![thought_response(), summary_response()];
        let (reason, events) = h
            .run(default_input(), replies, |agent| {
                with_compact(agent);
                agent.cancel = cancel;
                agent.context = Arc::new(move |model, workflow| {
                    let build = world(model, workflow);
                    if builds.fetch_add(1, Ordering::Relaxed) < RUN_START_BUILDS {
                        return build;
                    }
                    let fire = fire.clone();
                    Box::pin(async move {
                        fire.fire();
                        pending().await
                    })
                });
            })
            .await;

        assert_eq!(reason, DoneReason::Cancelled);
        assert!(compaction_events(&events).is_empty());
        assert_eq!(h.history.frame().cloned(), frame);
        assert_eq!(
            h.requests.lock().unwrap().len(),
            REQUESTS_BEFORE_THE_SUMMARY,
            "{UNPAID_SUMMARY_MSG}"
        );
    }

    /// The prompt a compaction builds can't say plan mode either. If the
    /// update was summarized away it has to be told again, and if it was
    /// carried over with the unanswered prompt it must not be told twice.
    #[test_case(false ; "summarized_away")]
    #[test_case(true ; "carried_over")]
    #[tokio::test]
    async fn plan_mode_survives_compaction(carried: bool) {
        let (prior, replies) = if carried {
            let prior = (0..OVERFLOW_CHUNKS)
                .map(|i| Message::user(format!("{OVERFLOW_CHUNK}{i}")))
                .collect();
            (prior, 2)
        } else {
            (Vec::new(), 3)
        };
        let mut h = Harness::new(prior);
        if carried {
            h.model = small_context_model(TINY_CONTEXT_WINDOW, TINY_MAX_OUTPUT);
        }
        let input = AgentInput {
            mode: AgentMode::Plan(PLAN_FILE.into()),
            ..default_input()
        };
        let replies = (0..replies)
            .map(|_| text_response(StopReason::EndTurn))
            .collect();
        h.run(input, replies, |agent| {
            if carried {
                agent.auto_compact = true;
            } else {
                with_compact(agent);
            }
        })
        .await;

        let updates = updates(&h.history);
        assert_eq!(updates.len(), 1, "{PLAN_TOLD_ONCE_MSG}");
        assert!(updates[0].contains(PLAN_FILE), "{PLAN_TOLD_ONCE_MSG}");
        let told_at = h
            .history
            .as_slice()
            .iter()
            .position(Message::is_context_update)
            .unwrap();
        let last_request = h.requests.lock().unwrap().last().unwrap().messages.len();
        assert!(told_at < last_request, "{PLAN_TOLD_ONCE_MSG}");
    }

    /// The model never sees a dropped message, so it must not see the change
    /// that came with it either. The next kept message brings it along, right
    /// in front of itself and after anything a dropped message left behind.
    #[tokio::test]
    async fn dropped_message_leaves_the_change_for_the_next_kept_one() {
        let mut h = Harness::new(Vec::new());
        h.run_in(AgentMode::Build).await;
        h.world.change(|f| f.date = NEXT_DATE.into());
        let drop_layer = |agent: &mut Agent<'_>| {
            script(&agent.registry, drop_blocked);
        };
        let blocked = AgentInput {
            message: BLOCKED.into(),
            ..default_input()
        };
        let (reason, _) = h.run(blocked, Vec::new(), drop_layer).await;
        assert_eq!(reason, DoneReason::Dropped);
        assert!(updates(&h.history).is_empty());

        let burst = AgentInput {
            earlier: vec![EarlierInput {
                message: BLOCKED.into(),
                images: Vec::new(),
                preamble: vec![Message::observation(SHELL_RESULT.into())],
                key: None,
            }],
            ..default_input()
        };
        h.run(burst, vec![text_response(StopReason::EndTurn)], drop_layer)
            .await;

        h.assert_append_only();
        let updates = updates(&h.history);
        assert_eq!(updates.len(), 1);
        assert!(updates[0].contains(NEXT_DATE));
        let messages = h.history.as_slice();
        let told_at = messages
            .iter()
            .position(Message::is_context_update)
            .unwrap();
        assert_eq!(messages[told_at - 1].user_text(), Some(SHELL_RESULT));
        assert_eq!(
            messages[told_at + 1].user_text(),
            Some(default_input().message.as_str())
        );
    }

    /// An interrupt can switch modes. The model hears it right before the
    /// message that switched, not whenever another change comes along.
    #[tokio::test]
    async fn interrupt_switching_mode_is_told_with_it() {
        let mut h = Harness::new(Vec::new());
        let interrupt = AgentInput {
            mode: AgentMode::Plan(PLAN_FILE.into()),
            ..default_input()
        };
        let replies = vec![
            tool_call_response("glob", "t1"),
            text_response(StopReason::EndTurn),
        ];
        h.run(default_input(), replies, |agent| {
            agent.interrupt_source = Some(MockInterruptSource::new(vec![queued_interrupt(vec![
                interrupt,
            ])]));
        })
        .await;

        h.assert_append_only();
        let messages = h.history.as_slice();
        let told_at = messages
            .iter()
            .position(Message::is_context_update)
            .unwrap();
        assert!(updates(&h.history)[0].contains(PLAN_FILE));
        assert!(has_interrupt_in_history(&messages[told_at + 1..]));
        let last_request = h.requests.lock().unwrap().last().unwrap().messages.len();
        assert_eq!(last_request, messages.len() - 1, "the update went out");
    }

    const CONTINUE_KEPT_MSG: &str =
        "an update is no unanswered input, so the compacted transcript must still say to continue";

    /// A switch to a smaller window compacts before the next request. The
    /// prompt the compaction builds already names the new model, so nothing
    /// is told, and the transcript still ends on the nudge to continue.
    #[tokio::test]
    async fn compaction_after_a_mid_run_switch_still_continues() {
        let mut h = Harness::new(Vec::new());
        let switched = Model {
            id: SWITCHED_MODEL.into(),
            ..small_context_model(TINY_CONTEXT_WINDOW, TINY_MAX_OUTPUT)
        };
        let big_turn = StreamResponse {
            usage: TokenUsage {
                input: u64::from(TINY_CONTEXT_WINDOW) * 10,
                ..Default::default()
            },
            ..tool_call_response("glob", "t1")
        };
        let replies = vec![
            big_turn,
            text_response(StopReason::EndTurn),
            text_response(StopReason::EndTurn),
        ];
        let start = h.model.clone();
        h.run(default_input(), replies, |agent| {
            let provider = Arc::clone(&agent.provider);
            let slot = Arc::new(ArcSwap::from_pointee(ModelSlot {
                model: start,
                provider: Arc::clone(&provider),
            }));
            agent.model_sync = Some(Arc::clone(&slot));
            agent.interrupt_source = Some(Arc::new(ModelPicker {
                slot,
                provider,
                model: switched,
            }));
            agent.auto_compact = true;
        })
        .await;

        let continue_text = compaction::continue_message(compaction::FALLBACK_RESUME, None);
        let messages = h.history.as_slice();
        assert!(
            messages
                .iter()
                .any(|m| m.first_text_content() == Some(continue_text.as_str())),
            "{CONTINUE_KEPT_MSG}"
        );
        assert!(updates(&h.history).is_empty(), "{CONTINUE_KEPT_MSG}");
        let requests = h.requests.lock().unwrap();
        assert_eq!(requests.last().unwrap().model, SWITCHED_MODEL);
    }

    /// The switch lands between a cut answer and the rest of it. An update
    /// after the continue prompt would get the reply instead, so the model
    /// hears of the switch once its tool call is answered.
    #[tokio::test]
    async fn model_switch_is_told_after_a_cut_answer_is_continued() {
        let mock = MockProvider::new(vec![
            text_response(StopReason::MaxTokens),
            tool_call_response("glob", "t1"),
            text_response(StopReason::EndTurn),
        ]);
        let requests = Arc::clone(&mock.requests);
        let provider: Arc<dyn Provider> = Arc::new(mock);
        let mut h = Harness::new(vec![Message::user(PENDING_PROMPT.into())]);
        let switched = ModelSlot {
            model: Model {
                id: SWITCHED_MODEL.into(),
                ..h.model.clone()
            },
            provider: Arc::clone(&provider),
        };
        let (mut agent, _event_rx) = make_agent_with(provider, h.model.clone(), &mut h.history);
        agent.context = h.world.builder();

        agent.turn().await.unwrap();
        agent.model_sync = Some(Arc::new(ArcSwap::from_pointee(switched)));
        agent.sync_model().await;
        agent.turn().await.unwrap();
        agent.turn().await.unwrap();

        let requests = requests.lock().unwrap();
        let last = |request: &CapturedRequest| -> Message {
            serde_json::from_value(request.messages.last().unwrap().clone()).unwrap()
        };
        assert_eq!(requests[1].model, SWITCHED_MODEL);
        assert_eq!(
            last(&requests[1]).first_text_content(),
            Some(CONTINUE_PROMPT)
        );
        let told = last(&requests[2]);
        assert!(told.is_context_update());
        assert!(told.first_text_content().unwrap().contains(SWITCHED_MODEL));
    }

    /// A request that ends on an answer continues it. An update after it
    /// would get a reply instead, so the change waits for a user turn.
    #[tokio::test]
    async fn change_waits_while_an_answer_is_continued() {
        let mut h = Harness::new(Vec::new());
        h.run_in(AgentMode::Build).await;
        h.world.change(|f| f.date = NEXT_DATE.into());
        let builder = h.world.builder();
        let (mut agent, _event_rx) = make_agent_with(
            Arc::new(MockProvider::new(Vec::new())),
            h.model.clone(),
            &mut h.history,
        );
        agent.context = builder;
        agent.refresh_frame().await.unwrap();

        agent.prepare_request().await.unwrap();
        assert!(matches!(
            agent.history.as_slice().last().unwrap().role,
            Role::Assistant
        ));
        agent.history.push(Message::user(PENDING_PROMPT.into()));
        agent.prepare_request().await.unwrap();
        assert!(agent.history.as_slice().last().unwrap().is_context_update());
    }

    /// The filter comes from the frame. Without one no tool may run under
    /// some other, wider set.
    #[tokio::test]
    async fn tool_calls_without_a_frame_fail_closed() {
        let mut history = History::new(Vec::new());
        let (mut agent, _event_rx) = make_agent(MockProvider::new(Vec::new()), &mut history);
        let err = agent
            .process_tool_calls(tool_call_response("glob", "t1"))
            .await
            .unwrap_err();
        assert!(matches!(err, AgentError::Config { message } if message == NO_FRAME));
    }
    /// Two responses are the whole budget: the opening turn, then the one turn
    /// that answers all three queued messages. Answering them one by one would
    /// ask the mock for a response it does not have.
    #[tokio::test]
    async fn queued_messages_are_delivered_in_one_turn() {
        let inputs = Vec::from(QUEUED_MESSAGES.map(|text| AgentInput {
            message: text.into(),
            ..default_input()
        }));
        let source = MockInterruptSource::new(vec![queued_interrupt(inputs)]);
        let mut history = History::new(Vec::new());
        let (agent, mut event_rx) = make_agent(
            MockProvider::new(vec![
                text_response(StopReason::EndTurn),
                text_response(StopReason::EndTurn),
            ]),
            &mut history,
        );

        let mut agent = agent.with_interrupt_source(source);
        agent.run(default_input()).await.unwrap();
        let events = drain_events(&mut event_rx);
        drop(agent);

        let user_texts: Vec<_> = history
            .as_slice()
            .iter()
            .filter(|m| matches!(m.role, Role::User))
            .filter_map(Message::user_text)
            .collect();
        assert_eq!(user_texts[1..], QUEUED_MESSAGES);
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e.event, AgentEvent::QueueItemConsumed { .. }))
                .count(),
            QUEUED_MESSAGES.len()
        );
    }

    /// A host finds each prompt it queued by its key, whether it rode ahead
    /// of the run's own prompt or joined the run in flight.
    #[tokio::test]
    async fn queued_messages_join_under_their_keys() {
        let [earlier, driving, joined] = QUEUED_MESSAGES;
        let source =
            MockInterruptSource::new(vec![ExtractedCommand::Interrupt(vec![InterruptInput {
                input: AgentInput {
                    message: joined.into(),
                    ..default_input()
                },
                key: Some(joined.into()),
            }])]);
        let mut history = History::new(Vec::new());
        let (agent, _event_rx) = make_agent(
            MockProvider::new(vec![
                text_response(StopReason::EndTurn),
                text_response(StopReason::EndTurn),
            ]),
            &mut history,
        );
        let mut agent = agent
            .with_interrupt_source(source)
            .with_prompt_key(Some(driving.into()));
        let input = AgentInput {
            message: driving.into(),
            earlier: vec![EarlierInput {
                message: earlier.into(),
                images: Vec::new(),
                preamble: Vec::new(),
                key: Some(earlier.into()),
            }],
            ..default_input()
        };
        agent.run(input).await.unwrap();
        drop(agent);

        let ids: Vec<_> = history
            .as_slice()
            .iter()
            .filter(|m| {
                m.user_text()
                    .is_some_and(|text| QUEUED_MESSAGES.contains(&text))
            })
            .map(|m| m.message_id.as_deref())
            .collect();
        assert_eq!(ids, QUEUED_MESSAGES.map(Some));
    }

    #[test_case(
        (0..10).map(|i| Message::user(format!("msg {i}"))).collect(),
        vec![ExtractedCommand::Compact(CompactTrigger::Manual(None))],
        vec![tool_call_response("glob", "t1"), text_response(StopReason::EndTurn), text_response(StopReason::EndTurn)]
        ; "compaction_via_interrupt_source"
    )]
    #[tokio::test]
    async fn compaction_through_interrupt(
        prior: Vec<Message>,
        commands: Vec<ExtractedCommand>,
        responses: Vec<StreamResponse>,
    ) {
        let source = MockInterruptSource::new(commands);

        let mut history = History::new(prior);
        let (agent, mut event_rx) = make_agent(MockProvider::new(responses), &mut history);
        let result = agent
            .with_interrupt_source(source)
            .run(default_input())
            .await;

        assert!(result.is_ok());
        assert!(matches!(
            compaction_events(&drain_events(&mut event_rx)).as_slice(),
            [
                AgentEvent::CompactionStarted,
                AgentEvent::CompactionDone { .. }
            ]
        ));
    }

    /// The summarizer runs on the ask that would have sent the full
    /// transcript, so the request never waits for a model answer.
    #[tokio::test]
    async fn mailbox_compact_request_compacts_before_the_first_request() {
        let id = MakiId::generate();
        let mailbox = SessionMailbox::register(id);
        SessionMailbox::request_compact(id, None).unwrap();
        let mut history = History::new(vec![Message::user("go".into())]);
        let (mut agent, mut event_rx) = make_agent(
            MockProvider::new(vec![
                text_response(StopReason::EndTurn),
                text_response(StopReason::EndTurn),
            ]),
            &mut history,
        );
        agent.mailbox = Some(mailbox.clone());

        agent.run(default_input()).await.unwrap();
        drop(agent);

        assert!(mailbox.take_compact().is_none());
        assert!(matches!(
            compaction_events(&drain_events(&mut event_rx)).as_slice(),
            [
                AgentEvent::CompactionStarted,
                AgentEvent::CompactionDone { .. }
            ]
        ));
    }

    fn deferring_agent<'h>(
        responses: Vec<StreamResponse>,
        history: &'h mut History,
    ) -> (Agent<'h>, UnboundedReceiver<Envelope>, SessionMailbox, Seen) {
        let id = MakiId::generate();
        let mailbox = SessionMailbox::register(id);
        SessionMailbox::request_compact(id, None).unwrap();
        let (mut agent, event_rx) = make_agent(MockProvider::new(responses), history);
        agent.mailbox = Some(mailbox.clone());
        let seen = script(
            &agent.registry,
            answer_only(
                AgentSlot::CompactBefore,
                json!({ compaction::FIELD_DEFER: DEFER_NUDGE }),
            ),
        );
        (agent, event_rx, mailbox, seen)
    }

    fn requested_asks(seen: &Seen) -> usize {
        let requested = Value::from(CompactReason::Requested.as_str());
        seen.lock()
            .unwrap()
            .iter()
            .filter(|(slot, value)| {
                *slot == AgentSlot::CompactBefore
                    && value
                        .as_object()
                        .is_some_and(|fields| fields.values().any(|field| *field == requested))
            })
            .count()
    }

    /// The save turn runs on the nudge, and the gate after it takes the
    /// request back out of the mailbox, where a second defer is refused.
    #[tokio::test]
    async fn a_requested_compaction_defers_once() {
        let mut history = History::new(Vec::new());
        let (mut agent, mut event_rx, mailbox, seen) = deferring_agent(
            vec![
                tool_call_response("glob", "t1"),
                summary_response(),
                text_response(StopReason::EndTurn),
            ],
            &mut history,
        );

        agent.run(default_input()).await.unwrap();

        let events = drain_events(&mut event_rx);
        assert_nudge_shown(&events);
        assert!(
            has_event(&events, |e| matches!(e, AgentEvent::CompactionDone { .. })),
            "the gate after the save turn compacts"
        );
        assert!(mailbox.take_compact().is_none());
        assert!(!agent.gauge.defer_used(), "the compaction renews the defer");
        assert_eq!(requested_asks(&seen), 2, "both gates ask about the request");
    }

    #[tokio::test]
    async fn a_deferred_request_outlives_the_run() {
        let mut history = History::new(Vec::new());
        let (mut agent, mut event_rx, mailbox, _seen) =
            deferring_agent(vec![text_response(StopReason::EndTurn)], &mut history);

        agent.run(default_input()).await.unwrap();

        let events = drain_events(&mut event_rx);
        assert_nudge_shown(&events);
        assert!(compaction_events(&events).is_empty(), "{DEFER_SKIPPED_MSG}");
        assert!(
            mailbox
                .take_compact()
                .is_some_and(|request| request.deferred)
        );
    }

    /// A deferred request is answered by whichever compaction lands next, so
    /// an overflow in between leaves no second compaction behind.
    #[tokio::test]
    async fn a_request_defers_once_across_compactions() {
        let mut history = History::new(vec![Message::user("go".into())]);
        let (mut agent, mut event_rx, mailbox, _seen) =
            deferring_agent(vec![summary_response()], &mut history);
        agent.carry_from = agent.history.len();

        agent.try_auto_compact().await.unwrap();
        agent.compact_now(CompactTrigger::Overflow).await.unwrap();
        agent.try_auto_compact().await.unwrap();

        let events = drain_events(&mut event_rx);
        assert_nudge_shown(&events);
        let landed = events
            .iter()
            .filter(|e| matches!(e.event, AgentEvent::CompactionDone { .. }))
            .count();
        assert_eq!(landed, 1, "{SETTLED_MSG}");
        assert!(mailbox.take_compact().is_none(), "{SETTLED_MSG}");
    }

    /// Whatever asked for it, a compaction that lands answers the request
    /// pending in the mailbox.
    #[test_case(|_: &SessionMailbox| CompactTrigger::Auto ; "auto")]
    #[test_case(|_: &SessionMailbox| CompactTrigger::Overflow ; "overflow")]
    #[test_case(|_: &SessionMailbox| CompactTrigger::Manual(None) ; "manual")]
    #[test_case(|m: &SessionMailbox| CompactTrigger::Requested(m.take_compact().unwrap()) ; "requested")]
    #[tokio::test]
    async fn any_landed_compaction_settles_the_pending_request(
        trigger: fn(&SessionMailbox) -> CompactTrigger,
    ) {
        let id = MakiId::generate();
        let mailbox = SessionMailbox::register(id);
        SessionMailbox::request_compact(id, None).unwrap();
        let trigger = trigger(&mailbox);
        mailbox.requeue_compact(CompactRequest {
            instructions: None,
            deferred: false,
        });
        let mut history = History::new(vec![Message::user("go".into())]);
        let (mut agent, _event_rx) =
            make_agent(MockProvider::new(vec![summary_response()]), &mut history);
        agent.mailbox = Some(mailbox.clone());
        agent.carry_from = agent.history.len();

        assert!(agent.compact_now(trigger).await.unwrap());

        assert!(mailbox.take_compact().is_none(), "{SETTLED_MSG}");
    }

    /// No idle host takes a request back out of a task child's mailbox.
    #[tokio::test]
    async fn a_task_child_compacts_a_request_without_a_defer() {
        const CHILD_TASK: &str = "toolu_child";
        let mut history = History::new(vec![Message::user("go".into())]);
        let (mut agent, mut event_rx, mailbox, seen) = deferring_agent(
            vec![summary_response(), text_response(StopReason::EndTurn)],
            &mut history,
        );
        agent.task_id = Some(Arc::from(CHILD_TASK));

        agent.run(default_input()).await.unwrap();

        let events = drain_events(&mut event_rx);
        assert!(has_event(&events, |e| matches!(
            e,
            AgentEvent::CompactionDone { .. }
        )));
        assert_eq!(nudges(agent.history.as_slice()), 0, "{CHILD_NO_DEFER_MSG}");
        assert!(mailbox.take_compact().is_none());
        assert_eq!(requested_asks(&seen), 1);
    }

    #[tokio::test]
    async fn turns_record_their_options() {
        let mock = MockProvider::new(vec![text_response(StopReason::EndTurn)]);
        let mut history = History::new(Vec::new());
        let (mut agent, _event_rx) = make_agent(mock, &mut history);
        let model = Arc::clone(&agent.model);

        agent
            .run(AgentInput {
                fast: true,
                ..default_input()
            })
            .await
            .unwrap();
        drop(agent);

        assert!(history.sent_prefix(&model).unwrap().opts.fast);
    }

    /// Waits, streams its reply, and waits again before it answers.
    struct StreamingTurn;

    impl Provider for StreamingTurn {
        fn stream_message<'a>(
            &'a self,
            _: &'a Model,
            _: &'a [Message],
            _: &'a str,
            _: &'a Value,
            ptx: &'a UnboundedSender<ProviderEvent>,
            _: RequestOptions,
            _: Option<&'a SessionRef>,
        ) -> BoxFuture<'a, Result<StreamResponse, AgentError>> {
            Box::pin(async move {
                sleep(Duration::from_millis(PREFILL_MS)).await;
                let _ = ptx.send(ProviderEvent::TextDelta {
                    text: RESPONSE_TEXT.into(),
                });
                sleep(Duration::from_millis(GENERATION_MS)).await;
                Ok(text_response(StopReason::EndTurn))
            })
        }

        fn list_models(&self) -> BoxFuture<'_, Result<Vec<maki_providers::ModelInfo>, AgentError>> {
            Box::pin(async { unimplemented!() })
        }
    }

    /// A reply cut mid-stream is billed as a turn too, and is timed until the cut.
    #[test_case(None, PREFILL_MS + GENERATION_MS ; "whole_reply")]
    #[test_case(Some(CUT_MS), CUT_MS ; "cut_reply")]
    #[tokio::test(start_paused = true)]
    async fn turn_complete_carries_the_response_timing(cut_at: Option<u64>, duration_ms: u64) {
        let mut history = History::new(vec![Message::user("go".into())]);
        let (agent, mut event_rx) = make_agent(StreamingTurn, &mut history);
        let (trigger, cancel) = CancelToken::new();
        let mut agent = agent.with_cancel(cancel);
        if let Some(cut_at) = cut_at {
            let cut = async {
                sleep(Duration::from_millis(cut_at)).await;
                trigger.cancel();
            };
            let (ended, ()) = join!(agent.run(default_input()), cut);
            assert_eq!(ended.unwrap(), DoneReason::Cancelled);
        } else {
            agent.run(default_input()).await.unwrap();
        }
        drop(agent);

        let events = drain_events(&mut event_rx);
        let timing = events
            .iter()
            .find_map(|e| match &e.event {
                AgentEvent::TurnComplete(tc) => Some((tc.duration_ms, tc.ttft_ms)),
                _ => None,
            })
            .expect("TurnComplete fires");
        assert_eq!(timing, (duration_ms, Some(PREFILL_MS)));
    }

    /// `TurnComplete`, `Done` and the auto-compaction trigger all report the
    /// same context number, so nobody downstream thinks it has spare room.
    #[tokio::test]
    async fn context_size_is_one_gauge_across_turn_complete_and_done() {
        let mut response = text_response(StopReason::EndTurn);
        response.usage = TokenUsage {
            input: 1_000,
            output: 400,
            cache_read: 250,
            cache_creation: 50,
            ..Default::default()
        };
        let expected = response.usage.total_input() as u32;
        let mut history = History::new(vec![Message::user("go".into())]);
        let (mut agent, mut event_rx) = make_agent(MockProvider::new(vec![response]), &mut history);
        agent.run(default_input()).await.unwrap();
        drop(agent);

        let events = drain_events(&mut event_rx);
        let reported: Vec<u32> = events
            .iter()
            .filter_map(|e| match &e.event {
                AgentEvent::TurnComplete(tc) => tc.context_size,
                AgentEvent::Done { context_size, .. } => Some(*context_size),
                _ => None,
            })
            .collect();
        assert_eq!(reported, vec![expected, expected], "{ONE_GAUGE_MSG}");
    }

    /// The ledger banks the un-subsidised list price for metered models too,
    /// so `Done.list_cost` is the whole run rather than whatever subset of
    /// turns happened to be subsidised. `TurnComplete` stays narrow: it only
    /// carries the reference figure shown beside a `$0` bill, and a metered
    /// model has none.
    #[tokio::test]
    async fn ledger_banks_list_cost_on_a_metered_model() {
        let mut response = text_response(StopReason::EndTurn);
        response.usage = TokenUsage {
            input: 1_000,
            output: 400,
            cache_read: 250,
            cache_creation: 50,
            ..Default::default()
        };
        let usage = response.usage;
        let mut history = History::new(vec![Message::user("go".into())]);
        let (mut agent, mut event_rx) = make_agent(MockProvider::new(vec![response]), &mut history);
        agent.run(default_input()).await.unwrap();
        drop(agent);

        let expected = default_model()
            .list_cost(&usage, false)
            .expect("the curated table prices this model");
        assert!(expected > 0.0);

        let events = drain_events(&mut event_rx);
        let turn_subsidised_list_cost = events.iter().find_map(|e| match &e.event {
            AgentEvent::TurnComplete(tc) => Some(tc.subsidised_list_cost),
            _ => None,
        });
        let done_list_cost = events.iter().find_map(|e| match &e.event {
            AgentEvent::Done { list_cost, .. } => Some(*list_cost),
            _ => None,
        });
        assert_eq!(turn_subsidised_list_cost, Some(None));
        assert_eq!(done_list_cost, Some(Some(expected)));
    }

    /// The summary request never asks for fast mode, so a fast session must
    /// not price it at fast rates, even when the summary turns out unusable
    /// and its retry is paid for too.
    #[test_case(|| text_response(StopReason::EndTurn), 1 ; "usable_summary")]
    #[test_case(thinking_response, 2 ; "unusable_summary_and_its_retry")]
    #[tokio::test]
    async fn fast_session_bills_compaction_at_standard_rates(
        response: fn() -> StreamResponse,
        attempts: u64,
    ) {
        const INPUT_TOKENS: u64 = 1_000;
        const OUTPUT_TOKENS: u64 = 100;
        let usage = TokenUsage {
            input: INPUT_TOKENS,
            output: OUTPUT_TOKENS,
            ..Default::default()
        };
        let provider = MockProvider::new(
            (0..attempts)
                .map(|_| StreamResponse {
                    usage,
                    ..response()
                })
                .collect(),
        );
        let requests = Arc::clone(&provider.requests);
        let mut model = default_model();
        model.supports_fast_override = Some(FastSupport::Supported);
        model.pricing = ModelPricing {
            input: 1.0,
            output: 2.0,
            fast: Some(FastPricing {
                input: 3.0,
                output: 6.0,
            }),
            ..Default::default()
        };
        let mut history = History::new(vec![Message::user(CARRIED.into())]);
        let (mut agent, _event_rx) = make_agent_with(Arc::new(provider), model, &mut history);
        agent.opts.fast = true;
        agent.carry_from = agent.history.len();

        let _ = agent.do_compact(CompactSteer::manual()).await;

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), attempts as usize);
        assert!(requests.iter().all(|request| !request.opts.fast));
        let billed = TokenUsage {
            input: INPUT_TOKENS * attempts,
            output: OUTPUT_TOKENS * attempts,
            ..Default::default()
        };
        let totals = agent.ledger.totals();
        assert_eq!(totals.usage, billed);
        assert_eq!(totals.cost, agent.model.billed_cost(&billed, false));
        assert_eq!(totals.list_cost, agent.model.list_cost(&billed, false));
    }

    #[test_case(true,  170_000, true  ; "enabled_and_over_threshold")]
    #[test_case(true,  150_000, false ; "enabled_but_below_threshold")]
    #[test_case(false, 170_000, false ; "disabled_even_over_threshold")]
    #[tokio::test]
    async fn try_auto_compact_behavior(enabled: bool, context_size: u32, expected: bool) {
        let responses = if expected {
            vec![text_response(StopReason::EndTurn)]
        } else {
            vec![]
        };
        let mut history = History::new(vec![Message::user("go".into())]);
        let (mut agent, mut event_rx) = make_agent(MockProvider::new(responses), &mut history);
        *agent.gauge = ContextGauge::restored(context_size);
        agent.model = Arc::new(small_context_model(200_000, 8_192));
        agent.auto_compact = enabled;
        agent.try_auto_compact().await.unwrap();
        drop(agent);
        let events = drain_events(&mut event_rx);
        assert_eq!(
            matches!(
                compaction_events(&events).as_slice(),
                [
                    AgentEvent::AutoCompacting { .. },
                    AgentEvent::CompactionStarted,
                    AgentEvent::CompactionDone { .. }
                ]
            ),
            expected,
        );
        if !expected {
            assert!(compaction_events(&events).is_empty());
        }
    }

    const OVERFLOW_CHUNK: &str = "restored transcript chunk ";
    const OVERFLOW_CHUNKS: u32 = 400;
    const TINY_CONTEXT_WINDOW: u32 = 1_000;
    const TINY_MAX_OUTPUT: u32 = 256;
    /// Wide enough that `usable` to `context_window - min_output` leaves room
    /// for a defer, unlike [`TINY_CONTEXT_WINDOW`] where the two coincide.
    const DEFER_CONTEXT_WINDOW: u32 = 200_000;
    const DEFER_MAX_OUTPUT: u32 = 8_192;
    const DEFER_GAUGE: u32 = 170_000;
    /// Reads under the defer model's threshold, so a gate sees no overflow
    /// while a defer is still owed.
    const DEFER_UNDER_THRESHOLD: u32 = 100_000;
    /// A window big enough that the deferred session reads as having room to spare.
    const GROWN_CONTEXT_WINDOW: u32 = 1_000_000;
    const PENDING_PROMPT: &str = "fix the flaky test in run.rs";
    const NEXT_PROMPT: &str = "now do the next thing";
    const COMPACT_FIRST_MSG: &str =
        "a resumed session over the threshold must compact before its first request";
    const PROMPT_KEPT_MSG: &str =
        "the prompt that started the run must survive the compaction verbatim";

    /// A resumed transcript that already fills the window has to be caught
    /// before the first request, and the prompt that triggered the run must
    /// not be summarized away along with it.
    #[tokio::test]
    async fn resumed_overflowing_history_compacts_before_first_request() {
        let prior = (0..OVERFLOW_CHUNKS)
            .map(|i| Message::user(format!("{OVERFLOW_CHUNK}{i}")))
            .collect();
        let mut history = History::new(prior);
        let (mut agent, mut event_rx) = make_agent(
            MockProvider::new(vec![
                text_response(StopReason::EndTurn),
                text_response(StopReason::EndTurn),
            ]),
            &mut history,
        );
        agent.model = Arc::new(small_context_model(TINY_CONTEXT_WINDOW, TINY_MAX_OUTPUT));
        agent.auto_compact = true;
        agent
            .run(AgentInput {
                message: PENDING_PROMPT.into(),
                ..default_input()
            })
            .await
            .unwrap();
        drop(agent);

        let first = drain_events(&mut event_rx)
            .into_iter()
            .map(|e| e.event)
            .find(|e| {
                matches!(
                    e,
                    AgentEvent::AutoCompacting { .. } | AgentEvent::TurnComplete(_)
                )
            });
        assert!(
            matches!(first, Some(AgentEvent::AutoCompacting { .. })),
            "{COMPACT_FIRST_MSG}"
        );
        assert!(
            history
                .as_slice()
                .iter()
                .flat_map(|m| m.content.iter())
                .any(|b| matches!(b, ContentBlock::Text { text } if text == PENDING_PROMPT)),
            "{PROMPT_KEPT_MSG}"
        );
    }

    /// A defer at the start of a request must not let the save turn mark the
    /// prompt answered: it stays carried verbatim across the compaction.
    #[tokio::test]
    async fn resumed_overflowing_history_carries_the_prompt_past_a_defer() {
        let prior = (0..OVERFLOW_CHUNKS)
            .map(|i| Message::user(format!("{OVERFLOW_CHUNK}{i}")))
            .collect();
        let mut history = History::new(prior);
        let (mut agent, mut event_rx) = make_agent(
            MockProvider::new(vec![
                tool_call_response("glob", "t1"),
                summary_response(),
                text_response(StopReason::EndTurn),
            ]),
            &mut history,
        );
        agent.model = Arc::new(small_context_model(DEFER_CONTEXT_WINDOW, DEFER_MAX_OUTPUT));
        *agent.gauge = ContextGauge::restored(DEFER_GAUGE);
        agent.auto_compact = true;
        script(
            &agent.registry,
            answer_only(
                AgentSlot::CompactBefore,
                json!({ compaction::FIELD_DEFER: DEFER_NUDGE }),
            ),
        );

        agent
            .run(AgentInput {
                message: PENDING_PROMPT.into(),
                ..default_input()
            })
            .await
            .unwrap();

        let events = drain_events(&mut event_rx);
        assert_nudge_shown(&events);
        assert!(
            has_event(&events, |e| matches!(e, AgentEvent::CompactionDone { .. })),
            "the save turn is followed by the compaction"
        );
        assert!(
            history
                .as_slice()
                .iter()
                .any(|m| m.first_text_content() == Some(PENDING_PROMPT)),
            "{PROMPT_KEPT_MSG}"
        );
    }

    const OVERFLOW_STATUS: u16 = 413;
    const OVERFLOW_MESSAGE: &str = "prompt is too long";
    const RECOVER_MSG: &str = "an overflow the gauge missed must compact and retry";
    const GIVE_UP_MSG: &str = "a second overflow in a row must surface, not compact again";

    /// Overflows the next `0` requests, then behaves.
    struct OverflowProvider(AtomicU32);

    impl Provider for OverflowProvider {
        fn stream_message<'a>(
            &'a self,
            _: &'a Model,
            _: &'a [Message],
            _: &'a str,
            _: &'a Value,
            _: &'a UnboundedSender<ProviderEvent>,
            _: RequestOptions,
            _: Option<&'a SessionRef>,
        ) -> BoxFuture<'a, Result<StreamResponse, AgentError>> {
            Box::pin(async {
                match self
                    .0
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
                {
                    Ok(_) => Err(AgentError::api(OVERFLOW_STATUS, OVERFLOW_MESSAGE)),
                    Err(_) => Ok(text_response(StopReason::EndTurn)),
                }
            })
        }

        fn list_models(&self) -> BoxFuture<'_, Result<Vec<maki_providers::ModelInfo>, AgentError>> {
            Box::pin(async { unimplemented!() })
        }
    }

    /// The gauge is an estimate, so a prompt can overflow with the threshold
    /// still unmet. That is what compaction is for, but only once: a second
    /// overflow means it did not help.
    #[test_case(0, true, RECOVER_MSG ; "unpredicted_overflow_compacts_and_retries")]
    #[test_case(MAX_OVERFLOW_RECOVERIES, false, GIVE_UP_MSG ; "exhausted_recoveries_surface_the_error")]
    #[tokio::test]
    async fn overflow_recovery(recoveries: u32, expected: bool, message: &str) {
        let mut history = History::new(vec![Message::user("go".into())]);
        let (mut agent, mut event_rx) =
            make_agent(OverflowProvider(AtomicU32::new(1)), &mut history);
        agent.auto_compact = true;
        agent.overflow_recoveries = recoveries;

        let recovered = agent.run(default_input()).await.is_ok();
        drop(agent);

        assert_eq!(recovered, expected, "{message}");
        assert_eq!(
            has_event(&drain_events(&mut event_rx), |e| matches!(
                e,
                AgentEvent::AutoCompacting { .. }
            )),
            expected,
            "{message}"
        );
    }

    const UNBOUND_MESSAGE: &str = "messages.1.content.0: Invalid `signature` in `thinking` block. The block is bound to a different conversation.";
    const UNBOUND_RECOVER_MSG: &str =
        "thinking bound to a moved prefix must be dropped once and the turn retried";
    const UNBOUND_GIVE_UP_MSG: &str = "with no thinking left to drop, the error must surface";

    /// Fails while a request still carries thinking, or always.
    struct UnboundThinkingProvider {
        always: bool,
    }

    impl Provider for UnboundThinkingProvider {
        fn stream_message<'a>(
            &'a self,
            _: &'a Model,
            messages: &'a [Message],
            _: &'a str,
            _: &'a Value,
            _: &'a UnboundedSender<ProviderEvent>,
            _: RequestOptions,
            _: Option<&'a SessionRef>,
        ) -> BoxFuture<'a, Result<StreamResponse, AgentError>> {
            let thinking = messages
                .iter()
                .flat_map(|m| m.content.iter())
                .any(ContentBlock::is_thinking);
            Box::pin(async move {
                if self.always || thinking {
                    Err(AgentError::api(400, UNBOUND_MESSAGE))
                } else {
                    Ok(text_response(StopReason::EndTurn))
                }
            })
        }

        fn list_models(&self) -> BoxFuture<'_, Result<Vec<maki_providers::ModelInfo>, AgentError>> {
            Box::pin(async { unimplemented!() })
        }
    }

    #[test_case(false, true, UNBOUND_RECOVER_MSG ; "drops_thinking_and_retries")]
    #[test_case(true, false, UNBOUND_GIVE_UP_MSG ; "nothing_left_to_drop_surfaces_the_error")]
    #[tokio::test]
    async fn unbound_thinking_recovery(always: bool, expected: bool, message: &str) {
        let mut history = History::new(vec![Message::user("go".into())]);
        fit_frame(&mut history, fixed_context(), None, &default_model());
        history.push(Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    thinking: "hmm".into(),
                    signature: Some("sig".into()),
                    reasoning_id: None,
                    progress_update: false,
                },
                ContentBlock::Text {
                    text: "done".into(),
                },
            ]
            .into(),
            ..Default::default()
        });
        let (mut agent, mut event_rx) =
            make_agent(UnboundThinkingProvider { always }, &mut history);

        let recovered = agent.run(default_input()).await.is_ok();
        drop(agent);

        assert_eq!(recovered, expected, "{message}");
        assert!(
            history
                .as_slice()
                .iter()
                .flat_map(|m| m.content.iter())
                .all(|b| !b.is_thinking()),
            "{message}"
        );
        assert!(
            has_event(&drain_events(&mut event_rx), |e| matches!(
                e,
                AgentEvent::Notice { text } if text == THINKING_DROPPED
            )),
            "{message}"
        );
    }

    const IMAGE_REFUSED_MESSAGE: &str = "could not process image";
    const PARTIAL_REPLY: &str = "Looking at the";
    const GOOD_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";
    const BAD_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

    /// Refuses with `status` every request that carries the `refused` image,
    /// or every request at all when `always` is set. With `mid_stream` the
    /// error comes after a bit of reply, like an error frame in the middle of
    /// a stream.
    struct ImageRefusingProvider {
        status: u16,
        refused: &'static str,
        always: bool,
        mid_stream: bool,
    }

    impl ImageRefusingProvider {
        fn refusing(refused: &'static str) -> Self {
            Self {
                status: 400,
                refused,
                always: false,
                mid_stream: false,
            }
        }
    }

    impl Provider for ImageRefusingProvider {
        fn stream_message<'a>(
            &'a self,
            _: &'a Model,
            messages: &'a [Message],
            _: &'a str,
            _: &'a Value,
            events: &'a UnboundedSender<ProviderEvent>,
            _: RequestOptions,
            _: Option<&'a SessionRef>,
        ) -> BoxFuture<'a, Result<StreamResponse, AgentError>> {
            let refused = self.always || carries_image(messages, self.refused);
            if refused && self.mid_stream {
                let _ = events.send(ProviderEvent::TextDelta {
                    text: PARTIAL_REPLY.into(),
                });
            }
            Box::pin(async move {
                if refused {
                    Err(AgentError::api(self.status, IMAGE_REFUSED_MESSAGE))
                } else {
                    Ok(text_response(StopReason::EndTurn))
                }
            })
        }

        fn list_models(&self) -> BoxFuture<'_, Result<Vec<maki_providers::ModelInfo>, AgentError>> {
            Box::pin(async { unimplemented!() })
        }
    }

    fn carries_image(messages: &[Message], data: &str) -> bool {
        messages
            .iter()
            .flat_map(|m| m.content.iter())
            .any(|b| matches!(b, ContentBlock::Image { source, .. } if *source.data == *data))
    }

    fn image_input(data: &str) -> AgentInput {
        AgentInput {
            images: vec![ImageSource::new(ImageMediaType::Png, data.into())],
            ..default_input()
        }
    }

    #[test_case(400, false, false, true,  true  ; "retries_without_the_image")]
    #[test_case(400, true,  false, false, true  ; "refused_without_it_gives_it_back")]
    #[test_case(403, true,  false, false, false ; "forbidden_leaves_it_alone")]
    #[test_case(400, false, true,  false, false ; "error_mid_reply_leaves_it_alone")]
    #[tokio::test]
    async fn refused_body_recovery(
        status: u16,
        always: bool,
        mid_stream: bool,
        recovers: bool,
        notices: bool,
    ) {
        let mut history = History::new(Vec::new());
        fit_frame(&mut history, fixed_context(), None, &default_model());
        let provider = ImageRefusingProvider {
            status,
            always,
            mid_stream,
            ..ImageRefusingProvider::refusing(BAD_PNG)
        };
        let (mut agent, mut event_rx) = make_agent(provider, &mut history);

        let recovered = agent.run(image_input(BAD_PNG)).await.is_ok();
        drop(agent);

        assert_eq!(recovered, recovers);
        assert!(
            carries_image(history.as_slice(), BAD_PNG),
            "history keeps the pixels"
        );
        assert_eq!(
            has_event(&drain_events(&mut event_rx), |e| matches!(
                e,
                AgentEvent::Notice { text } if text.starts_with(IMAGES_WITHHELD)
            )),
            notices
        );
        let next = adapt_images_for_model(&default_model(), history.as_slice()).await;
        assert_eq!(
            carries_image(&next, BAD_PNG),
            !recovers,
            "only a recovery keeps the image off the wire"
        );
    }

    /// The user pastes a screenshot under a model without vision, then
    /// switches to one that claims vision but cannot read it. Nothing new is
    /// left to blame, so the older image takes the blame, but never the one
    /// this model took before.
    #[tokio::test]
    async fn an_older_image_is_blamed_when_nothing_new_is_left() {
        let text_only = Model {
            supports_vision_override: Some(false),
            ..default_model()
        };
        let switched = Model {
            id: SWITCHED_MODEL.into(),
            ..default_model()
        };
        let mut history = History::new(Vec::new());
        fit_frame(&mut history, fixed_context(), None, &switched);
        for (model, input) in [
            (&switched, image_input(GOOD_PNG)),
            (&text_only, image_input(BAD_PNG)),
            (&switched, default_input()),
        ] {
            let (mut agent, _event_rx) = make_agent_with(
                Arc::new(ImageRefusingProvider::refusing(BAD_PNG)),
                model.clone(),
                &mut history,
            );
            assert!(agent.run(input).await.is_ok());
        }

        let next = adapt_images_for_model(&switched, history.as_slice()).await;
        assert!(carries_image(&next, GOOD_PNG));
        assert!(!carries_image(&next, BAD_PNG));
    }

    const QUEUED_INPUT: &str = "actually, check the other module first";
    const QUEUED_COMPACTED_MSG: &str = "the filled gauge must trigger a compaction";
    const QUEUED_KEPT_MSG: &str = "input queued mid-run must survive the compaction verbatim";

    /// The turn before it already appended an assistant message, so the tail
    /// alone cannot tell that this input is still unanswered.
    #[tokio::test]
    async fn compaction_carries_input_queued_mid_run() {
        let mut history = History::new(Vec::new());
        let filling = StreamResponse {
            usage: TokenUsage {
                input: u64::from(TINY_CONTEXT_WINDOW),
                ..Default::default()
            },
            ..text_response(StopReason::EndTurn)
        };
        let (mut agent, mut event_rx) = make_agent(
            MockProvider::new(vec![
                filling,
                text_response(StopReason::EndTurn),
                text_response(StopReason::EndTurn),
            ]),
            &mut history,
        );
        agent.model = Arc::new(small_context_model(TINY_CONTEXT_WINDOW, TINY_MAX_OUTPUT));
        agent.auto_compact = true;
        agent.interrupt_source = Some(MockInterruptSource::new(vec![queued_interrupt(vec![
            AgentInput {
                message: QUEUED_INPUT.into(),
                ..default_input()
            },
        ])]));
        agent.run(default_input()).await.unwrap();
        drop(agent);

        assert!(
            has_event(&drain_events(&mut event_rx), |e| matches!(
                e,
                AgentEvent::AutoCompacting { .. }
            )),
            "{QUEUED_COMPACTED_MSG}"
        );
        assert!(
            history
                .as_slice()
                .iter()
                .flat_map(|m| m.content.iter())
                .any(|b| matches!(b, ContentBlock::Text { text } if text.contains(QUEUED_INPUT))),
            "{QUEUED_KEPT_MSG}"
        );
    }

    const OVERFLOW_TAIL: &str = "the tail question";
    const OVERFLOW_TAIL_CARRIED_MSG: &str = "the kept tail must leave the carry once it lands";
    const OVERFLOW_TAIL_SUMMARIZED_MSG: &str = "an overflow after a kept tail must read the tail";
    const MIXED_CARRIED_PROMPT: &str = "next";

    /// An overflow right after a compaction that kept a tail must still dig
    /// the session out: the tail is in front of the model by the next
    /// request, so the overflow reads it and summarizes it instead of
    /// carrying it again.
    #[tokio::test]
    async fn overflow_after_a_kept_tail_summarizes_the_tail() {
        let mut history = History::new(vec![
            Message::user("o".repeat(40)),
            Message::user(OVERFLOW_TAIL.into()),
        ]);
        let provider = MockProvider::new(vec![summary_response(), summary_response()]);
        let requests = Arc::clone(&provider.requests);
        let (mut agent, _event_rx) = make_agent(provider, &mut history);
        agent.config.compaction_keep_recent = 4;
        agent.carry_from = agent.history.len();

        agent.do_compact(CompactSteer::manual()).await.unwrap();

        // The budget covers the tail question, so it is kept and not carried.
        // Nothing is carried, so the resume lands after the tail and the
        // carry starts there.
        assert_eq!(
            agent.carry_from,
            agent.history.len() - 1,
            "{OVERFLOW_TAIL_CARRIED_MSG}"
        );

        agent
            .do_compact(CompactSteer {
                reason: CompactReason::Overflow,
                instructions: None,
                continue_text: None,
            })
            .await
            .unwrap();

        let sent = serde_json::to_string(&requests.lock().unwrap()[1].messages).unwrap();
        assert!(
            sent.contains(OVERFLOW_TAIL),
            "{OVERFLOW_TAIL_SUMMARIZED_MSG}"
        );
        assert!(
            !agent
                .history
                .as_slice()
                .iter()
                .any(|m| m.first_text_content() == Some(OVERFLOW_TAIL)),
            "{OVERFLOW_TAIL_SUMMARIZED_MSG}"
        );
    }

    /// The budget keeps the tail, but the run's own prompt is still unanswered,
    /// so the carry resumes at the prompt, past the kept tail.
    #[tokio::test]
    async fn a_kept_tail_does_not_eat_the_unanswered_prompt() {
        let mut history = History::new(vec![
            Message::user("o".repeat(40)),
            Message::user(OVERFLOW_TAIL.into()),
            Message::user(MIXED_CARRIED_PROMPT.into()),
        ]);
        let (mut agent, _event_rx) =
            make_agent(MockProvider::new(vec![summary_response()]), &mut history);
        agent.config.compaction_keep_recent = 5;
        agent.carry_from = 2;

        agent.do_compact(CompactSteer::manual()).await.unwrap();

        let messages = agent.history.as_slice();
        assert_eq!(
            messages.len(),
            4,
            "the head, the kept tail and the carried prompt"
        );
        assert_eq!(
            agent.carry_from, 3,
            "the carry resumes at the unanswered prompt"
        );
        assert_eq!(messages[2].first_text_content(), Some(OVERFLOW_TAIL));
        assert_eq!(
            messages[agent.carry_from..]
                .first()
                .and_then(|m| m.first_text_content()),
            Some(MIXED_CARRIED_PROMPT)
        );
    }

    #[tokio::test]
    async fn cancel_token_aborts_during_api_call() {
        let (trigger, cancel) = CancelToken::new();
        trigger.cancel();

        let mut history = History::new(Vec::new());
        let (agent, mut event_rx) = make_agent(StubStreamProvider::default(), &mut history);
        let mut agent = agent.with_cancel(cancel);

        assert_eq!(
            agent.run(default_input()).await.unwrap(),
            DoneReason::Cancelled
        );
        drop(agent);
        assert_ends_with_cancel_marker(&history);
        assert!(has_event(&drain_events(&mut event_rx), |e| matches!(
            e,
            AgentEvent::Done {
                reason: DoneReason::Cancelled,
                ..
            }
        )));
    }

    #[tokio::test]
    async fn cancel_mid_stream_keeps_partial_text_in_history() {
        const PARTIAL: &str = "partial answer";
        let (trigger, cancel) = CancelToken::new();
        let provider = StubStreamProvider {
            delta: Some(PARTIAL),
            cancel_after_delta: Mutex::new(Some(trigger)),
            ..Default::default()
        };
        let mut history = History::new(Vec::new());
        let (agent, mut event_rx) = make_agent(provider, &mut history);
        let mut agent = agent.with_cancel(cancel);

        assert_eq!(
            agent.run(default_input()).await.unwrap(),
            DoneReason::Cancelled
        );
        drop(agent);
        assert_ends_with_cancel_marker(&history);
        let messages = history.as_slice();
        let partial = &messages[messages.len() - 2];
        let events = drain_events(&mut event_rx);
        let streamed_under = events.iter().find_map(|e| match &e.event {
            AgentEvent::ReplyStarted { id } => Some(id.clone()),
            _ => None,
        });
        let reported_under = events.iter().find_map(|e| match &e.event {
            AgentEvent::TurnComplete(turn) => turn.message.message_id.clone(),
            _ => None,
        });
        assert!(streamed_under.is_some());
        assert_eq!(reported_under, streamed_under);
        assert_eq!(
            partial.message_id, streamed_under,
            "the kept text commits over the reply that streamed, as the turn it billed"
        );
        assert!(matches!(partial.role, Role::Assistant));
        let expected = format!("{PARTIAL}\n\n{}", Cutter::User.cut_reply_note());
        assert!(
            matches!(&partial.content[0], ContentBlock::Text { text } if *text == expected),
            "kept text must carry the truncation note so the model never resumes it"
        );
    }

    const REPORTED_PROMPT: TokenUsage = TokenUsage {
        input: 1_234,
        output: 0,
        cache_creation: 567,
        cache_read: 89_012,
        cost: None,
    };

    /// The server billed the reply it began, so the run's bill counts it
    /// and the turn reports like any other, with no stop reason. It reports
    /// what streamed and nothing else: the cut note is the model's alone.
    /// The prompt is billed as the server counted it when it began, and
    /// estimated, uncached, only where it said nothing.
    #[test_case(None, Some("partial answer"), None ; "text")]
    #[test_case(Some("a thought"), None, None ; "thinking_only")]
    #[test_case(Some("a thought"), Some("partial answer"), None ; "thinking_and_text")]
    #[test_case(None, Some("partial answer"), Some(REPORTED_PROMPT) ; "reported_prompt")]
    #[tokio::test]
    async fn cancel_mid_stream_bills_the_cut_turn(
        thinking: Option<&'static str>,
        delta: Option<&'static str>,
        reported: Option<TokenUsage>,
    ) {
        const NO_CUT_TURN: &str = "a cut reply reports its turn";
        let (trigger, cancel) = CancelToken::new();
        let provider = StubStreamProvider {
            thinking,
            delta,
            reported,
            cancel_after_delta: Mutex::new(Some(trigger)),
            ..Default::default()
        };
        let streamed = Streamed {
            text: delta.unwrap_or_default().into(),
            thinking: thinking.unwrap_or_default().into(),
            ..Default::default()
        };
        let mut history = History::new(Vec::new());
        let (agent, mut event_rx) = make_agent(provider, &mut history);
        let mut agent = agent.with_cancel(cancel);

        agent.run(default_input()).await.unwrap();
        drop(agent);
        let (mut cut, mut billed) = (None, None);
        while let Ok(envelope) = event_rx.try_recv() {
            match envelope.event {
                AgentEvent::TurnComplete(turn) => cut = Some(turn),
                AgentEvent::Done { usage, .. } => billed = Some(usage),
                _ => {}
            }
        }
        let cut = cut.expect(NO_CUT_TURN);
        assert!(cut.message.message_id.is_some());
        let unnamed = Message {
            message_id: None,
            ..cut.message
        };
        assert_eq!(unnamed, streamed.into_message());
        assert_eq!(cut.stop_reason, None);
        assert!(cut.usage.output > 0, "{:?}", cut.usage);
        let prompt = TokenUsage {
            output: 0,
            ..cut.usage
        };
        match reported {
            Some(reported) => assert_eq!(prompt, reported),
            None => assert!(
                prompt.input > 0 && prompt.cache_read == 0 && prompt.cache_creation == 0,
                "{prompt:?}"
            ),
        }
        assert_eq!(billed, Some(cut.usage));
    }

    /// The `Retry` event already made the view drop the failed attempt's
    /// text, so history must not resurrect it (see `StreamError`).
    #[tokio::test]
    async fn cancel_during_retry_backoff_discards_failed_attempt_text() {
        const PARTIAL: &str = "doomed attempt";
        let (trigger, cancel) = CancelToken::new();
        let provider = StubStreamProvider {
            delta: Some(PARTIAL),
            fail_status: Some(529),
            ..Default::default()
        };
        let mut history = History::new(Vec::new());
        let (agent, mut event_rx) = make_agent(provider, &mut history);
        let mut agent = agent.with_cancel(cancel);

        let mut trigger = Some(trigger);
        let pump = tokio::spawn(async move {
            while let Some(envelope) = event_rx.recv().await {
                if matches!(envelope.event, AgentEvent::Retry { .. })
                    && let Some(t) = trigger.take()
                {
                    t.cancel();
                }
            }
        });

        assert_eq!(
            agent.run(default_input()).await.unwrap(),
            DoneReason::Cancelled
        );
        drop(agent);
        pump.await.unwrap();

        assert_ends_with_cancel_marker(&history);
        assert!(
            history.as_slice().iter().all(|m| !m
                .content
                .iter()
                .any(|b| matches!(b, ContentBlock::Text { text } if text.contains(PARTIAL)))),
            "failed attempt's text must not reach history"
        );
    }

    const UNAUTHORIZED: u16 = 401;

    /// A run nobody can answer never asks, and one that is told to give up asks no
    /// second time. Either way the user reads why.
    #[test_case(None, 0 ; "without_a_channel")]
    #[test_case(Some(LOGIN_GIVE_UP), 1 ; "told_to_give_up")]
    #[tokio::test]
    async fn a_login_nobody_renews_fails_the_run_at_once(answer: Option<&str>, auth_asks: usize) {
        let provider = StubStreamProvider {
            fail_status: Some(UNAUTHORIZED),
            ..Default::default()
        };
        let mut history = History::new(Vec::new());
        let (mut agent, mut event_rx) = make_agent(provider, &mut history);
        if let Some(answer) = answer {
            let (answer_tx, answer_rx) = unbounded_channel::<String>();
            answer_tx.send(answer.to_owned()).unwrap();
            agent = agent.with_user_response_rx(Arc::new(AsyncMutex::new(answer_rx)));
        }

        let failed = agent.run(default_input()).await;

        assert!(failed.is_err_and(|error| error.is_auth_error()));
        let asked = iter::from_fn(|| event_rx.try_recv().ok())
            .filter(|e| matches!(e.event, AgentEvent::AuthRequired))
            .count();
        assert_eq!(asked, auth_asks);
    }

    const WITHDRAWN_ASK: &str = "toolu_withdrawn";
    const STRAY_ANSWER_LOGGED_IN: &str =
        "a permission answer stood in for the login the run waited on";

    /// The deny of an ask withdrawn meanwhile lands on the channel a login
    /// waits on too. Only the login's own answer retries the request.
    #[test_case(&[], 1 ; "a_stray_deny_alone_retries_nothing")]
    #[test_case(&[LOGIN_RETRY], 2 ; "the_login_after_it_retries")]
    #[tokio::test]
    async fn a_reauth_waits_past_permission_answers(logins: &[&str], auth_asks: usize) {
        let provider = StubStreamProvider {
            fail_status: Some(UNAUTHORIZED),
            ..Default::default()
        };
        let mut history = History::new(Vec::new());
        let (agent, mut event_rx) = make_agent(provider, &mut history);
        let (answer_tx, answer_rx) = unbounded_channel::<String>();
        let stray = TaggedAnswer::new(WITHDRAWN_ASK, PermissionAnswer::Deny);
        answer_tx.send(stray.encode()).unwrap();
        for login in logins {
            answer_tx.send((*login).to_owned()).unwrap();
        }
        drop(answer_tx);
        let mut agent = agent.with_user_response_rx(Arc::new(AsyncMutex::new(answer_rx)));

        let _ = agent.run(default_input()).await;
        let asked = iter::from_fn(|| event_rx.try_recv().ok())
            .filter(|e| matches!(e.event, AgentEvent::AuthRequired))
            .count();
        assert_eq!(asked, auth_asks, "{STRAY_ANSWER_LOGGED_IN}");
    }

    #[test_case(
        vec![tool_call_response("nonexistent_tool_xyz", "t1"), text_response(StopReason::EndTurn)],
        "t1"
        ; "parse_error"
    )]
    #[test_case(
        vec![tool_call_response("glob", "t1"), tool_call_response("glob", "t2"), tool_call_response("glob", "t3"), text_response(StopReason::EndTurn)],
        "t3"
        ; "doom_loop"
    )]
    #[tokio::test]
    async fn error_emits_tool_done_event(responses: Vec<StreamResponse>, expected_error_id: &str) {
        let mut history = History::new(Vec::new());
        let (mut agent, mut event_rx) = make_agent(MockProvider::new(responses), &mut history);
        let _ = agent.run(default_input()).await;
        drop(agent);
        let events = drain_events(&mut event_rx);

        assert!(has_event(&events, |e| matches!(
            e,
            AgentEvent::ToolDone(done) if done.is_error && done.id == expected_error_id
        )));
    }

    #[test_case(
        vec![
            tool_call_response("glob", "t1"),
            empty_response(),
            text_response(StopReason::EndTurn),
        ],
        3, 1
        ; "nudge_on_empty_after_tools"
    )]
    #[test_case(
        [tool_call_response("glob", "t1"), thinking_response()]
            .into_iter()
            .chain((0..MAX_NUDGES).map(|_| empty_response()))
            .collect(),
        MAX_NUDGES + 2, MAX_NUDGES as usize
        ; "gives_up_after_max_nudges"
    )]
    #[test_case(
        vec![
            tool_call_response("glob", "t1"),
            text_response(StopReason::EndTurn),
        ],
        2, 0
        ; "no_nudge_when_text_after_tools"
    )]
    #[test_case(
        vec![
            empty_response(),
            text_response(StopReason::EndTurn),
        ],
        1, 0
        ; "no_nudge_without_recent_tools"
    )]
    #[tokio::test]
    async fn nudge_behavior(
        responses: Vec<StreamResponse>,
        expected_turns: u32,
        expected_nudges: usize,
    ) {
        let mut history = History::new(Vec::new());
        let (mut agent, mut event_rx) = make_agent(MockProvider::new(responses), &mut history);
        let _ = agent.run(default_input()).await;
        drop(agent);
        let events = drain_events(&mut event_rx);

        let nudges = events
            .iter()
            .filter(|e| matches!(e.event, AgentEvent::Nudge))
            .count();
        assert_eq!(nudges, expected_nudges);

        let done = events
            .iter()
            .find_map(|e| match &e.event {
                AgentEvent::Done { num_turns, .. } => Some(*num_turns),
                _ => None,
            })
            .expect("expected Done event");
        assert_eq!(done, expected_turns);

        assert!(
            history
                .as_slice()
                .iter()
                .all(|m| m.content.iter().any(|b| !b.is_thinking())),
            "history holds a message no provider will accept: {:?}",
            history.as_slice()
        );
    }

    #[test_case(empty_response()                   ; "empty")]
    #[test_case(text_response(StopReason::EndTurn) ; "partial_text")]
    #[test_case(tool_call_response("glob", "t2")   ; "tool_call")]
    #[tokio::test]
    async fn refusal_after_tools_ends_the_run_and_drops_the_reply(partial: StreamResponse) {
        let refusal = StreamResponse {
            stop_reason: Some(StopReason::Refusal),
            ..partial
        };
        let mut history = History::new(Vec::new());
        let (mut agent, mut event_rx) = make_agent(
            MockProvider::new(vec![tool_call_response("glob", "t1"), refusal]),
            &mut history,
        );
        let _ = agent.run(default_input()).await;
        drop(agent);
        let events = drain_events(&mut event_rx);

        assert!(!has_event(&events, |e| matches!(e, AgentEvent::Nudge)));
        assert!(!has_event(
            &events,
            |e| matches!(e, AgentEvent::ToolDone(done) if done.id == "t2")
        ));
        assert!(has_event(
            &events,
            |e| matches!(e, AgentEvent::Notice { text } if text == REFUSAL_NOTICE)
        ));
        assert!(has_event(&events, |e| matches!(
            e,
            AgentEvent::Done {
                num_turns: 2,
                reason: DoneReason::EndTurn,
                ..
            }
        )));
        assert_eq!(
            history.as_slice().last().unwrap().content,
            Message::empty_marker().content
        );
        let started = events.iter().rev().find_map(|e| match &e.event {
            AgentEvent::ReplyStarted { id } => Some(id),
            _ => None,
        });
        let marker = history.as_slice().last().unwrap().message_id.as_ref();
        assert_eq!(marker, started, "{MARKER_REPLACES_MSG}");
    }

    /// Pins the regression where a stale nudge counter made a follow-up
    /// "continue" end instantly: the budget lives in the history tail, and
    /// the new user message breaks the streak.
    #[tokio::test]
    async fn nudge_budget_resets_on_new_run() {
        let responses = [tool_call_response("glob", "t1")]
            .into_iter()
            .chain((0..=MAX_NUDGES).map(|_| empty_response()))
            .chain([empty_response(), text_response(StopReason::EndTurn)])
            .collect();
        let mut history = History::new(Vec::new());
        let (mut agent, mut event_rx) = make_agent(MockProvider::new(responses), &mut history);
        let _ = agent.run(default_input()).await;
        let _ = agent.run(default_input()).await;
        drop(agent);
        let events = drain_events(&mut event_rx);

        let nudges = events
            .iter()
            .filter(|e| matches!(e.event, AgentEvent::Nudge))
            .count();
        assert_eq!(nudges, MAX_NUDGES as usize + 1);
    }

    /// Answers every call with a receipt, as `bash(background = true)` does.
    struct MovingTool;

    struct MovingInvocation;

    impl ToolInvocation for MovingInvocation {
        fn start_header(&self) -> HeaderFuture {
            HeaderFuture::Ready(HeaderResult::plain(MOVING_TOOL.into()))
        }
        fn execute<'a>(self: Box<Self>, _ctx: &'a ToolContext) -> ExecFuture<'a> {
            Box::pin(async {
                ToolExecResult {
                    moved: Some(MovedCall {
                        result: Box::pin(async { None }),
                        land: Box::new(drop),
                    }),
                    ..Ok(ToolOutput::Plain(MOVING_RECEIPT.into())).into()
                }
            })
        }
    }

    impl Tool for MovingTool {
        fn name(&self) -> &str {
            MOVING_TOOL
        }
        fn description(&self, _ctx: &DescriptionContext) -> Cow<'_, str> {
            MOVING_TOOL.into()
        }
        fn schema(&self) -> Value {
            json!({ "type": "object" })
        }
        fn parse(&self, _input: &Value) -> Result<Box<dyn ToolInvocation>, ParseError> {
            Ok(Box::new(MovingInvocation))
        }
    }

    /// Streams the start of each call before the reply is done, and breaks
    /// off once before it answers request number `breaks_at`.
    struct StreamingProvider {
        inner: MockProvider,
        breaks_at: Mutex<Option<usize>>,
    }

    impl Provider for StreamingProvider {
        fn stream_message<'a>(
            &'a self,
            model: &'a Model,
            messages: &'a [Message],
            system: &'a str,
            tools: &'a Value,
            ptx: &'a UnboundedSender<ProviderEvent>,
            opts: RequestOptions,
            session_id: Option<&'a SessionRef>,
        ) -> BoxFuture<'a, Result<StreamResponse, AgentError>> {
            let reply = self.inner.responses.lock().unwrap()[0].message.clone();
            for (id, name, _) in reply.tool_uses() {
                ptx.send(ProviderEvent::ToolUseStart {
                    id: id.into(),
                    name: name.into(),
                })
                .unwrap();
            }
            let answered = self.inner.requests.lock().unwrap().len();
            let breaks = self
                .breaks_at
                .lock()
                .unwrap()
                .take_if(|at| *at == answered)
                .is_some();
            if breaks {
                return Box::pin(ready(Err(AgentError::api(OVERLOADED, "stub"))));
            }
            self.inner
                .stream_message(model, messages, system, tools, ptx, opts, session_id)
        }

        fn list_models(&self) -> BoxFuture<'_, Result<Vec<maki_providers::ModelInfo>, AgentError>> {
            Box::pin(async { unimplemented!() })
        }
    }

    /// `turns` holds the call ids of each turn. A final answer follows.
    fn calling_provider(turns: &[&[&str]], breaks_at: Option<usize>) -> StreamingProvider {
        let responses = turns
            .iter()
            .map(|ids| {
                let calls = ids
                    .iter()
                    .map(|id| ContentBlock::tool_use(*id, MOVING_TOOL, json!({})));
                assistant_response(calls.collect())
            })
            .chain([text_response(StopReason::EndTurn)])
            .collect();
        StreamingProvider {
            inner: MockProvider::new(responses),
            breaks_at: Mutex::new(breaks_at),
        }
    }

    fn moving_registry() -> Arc<ToolRegistry> {
        let registry = ToolRegistry::new();
        registry
            .register(
                Arc::new(MovingTool),
                ToolSource {
                    plugin: MOVING_TOOL.into(),
                },
            )
            .unwrap();
        Arc::new(registry)
    }

    fn pending_ids(events: &[Envelope]) -> Vec<&str> {
        events
            .iter()
            .filter_map(|envelope| match &envelope.event {
                AgentEvent::ToolPending { id, .. } => Some(id.as_str()),
                _ => None,
            })
            .collect()
    }

    fn call_ids(messages: &[Message]) -> Vec<&str> {
        messages
            .iter()
            .flat_map(Message::tool_uses)
            .map(|(id, ..)| id)
            .collect()
    }

    fn result_ids(messages: &[Message]) -> Vec<&str> {
        messages
            .iter()
            .flat_map(|m| m.content.iter())
            .filter_map(|block| match block {
                ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.as_str()),
                _ => None,
            })
            .collect()
    }

    /// Every call here moves to the background, so the first one still runs
    /// when its id comes back.
    #[test_case(&[&[REPEATED_ID], &[OTHER_ID]], None, &[REPEATED_ID, OTHER_ID], &[REPEATED_ID, OTHER_ID] ; "unique_ids_stay")]
    #[test_case(&[&[REPEATED_ID], &[REPEATED_ID]], None, &[REPEATED_ID, FRESH_ID], &[REPEATED_ID, FRESH_ID] ; "repeated_on_the_next_turn")]
    #[test_case(&[&[REPEATED_ID, REPEATED_ID]], None, &[REPEATED_ID, FRESH_ID], &[REPEATED_ID, FRESH_ID] ; "twice_in_one_reply")]
    #[test_case(&[&[REPEATED_ID]], Some(0), &[REPEATED_ID, REPEATED_ID], &[REPEATED_ID] ; "a_retry_keeps_a_unique_id")]
    #[test_case(&[&[REPEATED_ID], &[REPEATED_ID]], Some(1), &[REPEATED_ID, FRESH_ID, FRESH_ID], &[REPEATED_ID, FRESH_ID] ; "a_retry_announces_the_same_new_id")]
    #[tokio::test]
    async fn an_id_names_one_call(
        turns: &[&[&str]],
        breaks_at: Option<usize>,
        announced: &[&str],
        called: &[&str],
    ) {
        let provider = calling_provider(turns, breaks_at);
        let requests = Arc::clone(&provider.inner.requests);
        let mut history = History::new(Vec::new());
        let (mut agent, mut event_rx) = make_agent(provider, &mut history);
        agent.registry = moving_registry();
        agent.timeouts.retry.base_delay = Duration::ZERO;

        agent.run(default_input()).await.unwrap();
        drop(agent);

        let events = drain_events(&mut event_rx);
        assert_eq!(pending_ids(&events), announced, "{ONE_ID_PER_CALL_MSG}");
        let mut moved: Vec<&str> = events
            .iter()
            .filter_map(|envelope| match &envelope.event {
                AgentEvent::ToolDone(done) if done.backgrounded => Some(done.id.as_str()),
                _ => None,
            })
            .collect();
        moved.sort_unstable();
        assert_eq!(moved, called, "{ONE_ID_PER_CALL_MSG}");
        assert_eq!(call_ids(history.as_slice()), called);
        assert_eq!(result_ids(history.as_slice()), called);
        let requests = requests.lock().unwrap();
        for pair in requests.windows(2) {
            assert_append_only(&pair[0], &pair[1]);
        }
        let sent: Vec<Message> = requests
            .last()
            .unwrap()
            .messages
            .iter()
            .map(|m| serde_json::from_value(m.clone()).unwrap())
            .collect();
        assert_eq!(call_ids(&sent), called, "{ONE_ID_PER_CALL_MSG}");
    }

    /// The reply ends as the cancel comes, so it counts, but its calls end
    /// without running.
    #[tokio::test]
    async fn a_reply_that_ties_with_a_cancel_starts_none_of_its_calls() {
        let ids = [REPEATED_ID, OTHER_ID];
        let calls = ids.map(|id| ContentBlock::tool_use(id, MOVING_TOOL, json!({})));
        let (trigger, cancel) = CancelToken::new();
        let provider = StubStreamProvider {
            cancel_after_delta: Mutex::new(Some(trigger)),
            reply: Mutex::new(Some(assistant_response(calls.to_vec()))),
            ..Default::default()
        };
        let mut history = History::new(Vec::new());
        let (mut agent, mut event_rx) = make_agent(provider, &mut history);
        agent.registry = moving_registry();
        let mut agent = agent.with_cancel(cancel);

        let reason = agent.run(default_input()).await.unwrap();
        drop(agent);

        assert_eq!(reason, DoneReason::Cancelled);
        assert_eq!(call_ids(history.as_slice()), ids);
        assert_eq!(result_ids(history.as_slice()), ids);
        let events = drain_events(&mut event_rx);
        let ran = events.iter().filter(
            |envelope| matches!(&envelope.event, AgentEvent::ToolDone(done) if !done.is_error),
        );
        assert_eq!(ran.count(), 0);
    }

    /// The compaction takes the call out of the history, not out of the
    /// background.
    #[tokio::test]
    async fn an_id_a_compaction_removed_is_not_used_again() {
        let provider = calling_provider(&[&[REPEATED_ID]], None);
        provider.inner.responses.lock().unwrap().extend([
            text_response(StopReason::EndTurn),
            assistant_response(vec![ContentBlock::tool_use(
                REPEATED_ID,
                MOVING_TOOL,
                json!({}),
            )]),
            text_response(StopReason::EndTurn),
        ]);
        let mut history = History::new(Vec::new());
        let (mut agent, _event_rx) = make_agent(provider, &mut history);
        agent.registry = moving_registry();

        agent.run(default_input()).await.unwrap();
        agent.compact_now(CompactTrigger::Overflow).await.unwrap();
        assert!(call_ids(agent.history.as_slice()).is_empty());
        agent.run(default_input()).await.unwrap();
        drop(agent);

        assert_eq!(call_ids(history.as_slice()), [FRESH_ID]);
    }

    /// A tail the summary left as it was keeps its messages and its calls under
    /// their ids, and no later call gets one of them, nor one the summary took.
    #[tokio::test]
    async fn a_kept_tail_keeps_its_ids_to_itself() {
        let ids = [REPEATED_ID, OTHER_ID];
        let provider = calling_provider(&[&[REPEATED_ID], &[OTHER_ID]], None);
        provider.inner.responses.lock().unwrap().extend([
            summary_response(),
            assistant_response(
                ids.map(|id| ContentBlock::tool_use(id, MOVING_TOOL, json!({})))
                    .to_vec(),
            ),
            text_response(StopReason::EndTurn),
        ]);
        let (reports, mut told) = unbounded_channel();
        let mut history = History::new(Vec::new()).reporting_to(EventSender::new(reports, 0));
        let (mut agent, _event_rx) = make_agent(provider, &mut history);
        agent.registry = moving_registry();
        agent.run(default_input()).await.unwrap();

        let before = agent.history.as_slice();
        let from = before.iter().rposition(Message::has_tool_calls).unwrap();
        let tail = before[from..].to_vec();
        // The cut rounds each message on its own.
        agent.config.compaction_keep_recent = tail.chunks(1).map(estimate_message_tokens).sum();
        while told.try_recv().is_ok() {}
        agent
            .compact_now(CompactTrigger::Manual(None))
            .await
            .unwrap();
        let landed = agent.history.as_slice();
        assert_eq!(call_ids(landed), [OTHER_ID]);
        let kept = landed.iter().filter(|message| tail.contains(message));
        assert_eq!(kept.count(), tail.len());
        let mut names = HashSet::new();
        assert!(
            landed
                .iter()
                .all(|message| names.insert(message.message_id.clone().unwrap()))
        );
        let AgentEvent::HistoryReplaced { messages } = told.try_recv().unwrap().event else {
            panic!("{REPLACED_MSG}");
        };
        assert_eq!(messages, landed);

        agent.run(default_input()).await.unwrap();
        drop(agent);
        let called = call_ids(history.as_slice());
        assert_eq!(called[0], OTHER_ID);
        assert_eq!(called.len(), 3);
        assert!(called[1..].iter().all(|id| !ids.contains(id)), "{called:?}");
        assert_eq!(result_ids(history.as_slice()), called);
    }

    /// Runs one prompt whose model calls [`REPEATED_ID`], and hands back the
    /// ids a subagent opened under a call of that run gets.
    async fn run_repeated_call(history: &mut History) -> CallIds {
        let provider = calling_provider(&[&[REPEATED_ID]], None);
        let (mut agent, _event_rx) = make_agent(provider, history);
        agent.registry = moving_registry();
        agent.run(default_input()).await.unwrap();
        agent.tool_context(Arc::default()).call_ids
    }

    #[tokio::test]
    async fn a_session_and_its_subagents_share_their_call_ids() {
        let mut root = History::new(Vec::new());
        let ids = run_repeated_call(&mut root).await;
        let mut child = History::new(Vec::new()).with_call_ids(ids);
        let ids = run_repeated_call(&mut child).await;
        let mut nested = History::new(Vec::new()).with_call_ids(ids);
        run_repeated_call(&mut nested).await;
        run_repeated_call(&mut root).await;

        assert_eq!(call_ids(child.as_slice()), [FRESH_ID]);
        assert_eq!(call_ids(nested.as_slice()), ["call_0_2"]);
        assert_eq!(call_ids(root.as_slice()), [REPEATED_ID, "call_0_3"]);
    }

    /// An older build stored the id of the provider as it came.
    #[tokio::test]
    async fn a_session_stored_with_an_id_twice_runs_on() {
        let turn = || {
            let call = ContentBlock::tool_use(REPEATED_ID, MOVING_TOOL, json!({}));
            let result = Message {
                role: Role::User,
                content: vec![ContentBlock::tool_result(
                    REPEATED_ID,
                    MOVING_RECEIPT,
                    false,
                )]
                .into(),
                ..Default::default()
            };
            [assistant_response(vec![call]).message, result]
        };
        let mut messages = vec![Message::user(QUEUED_MESSAGES[0].into())];
        messages.extend(turn().into_iter().chain(turn()));
        messages.push(text_response(StopReason::EndTurn).message);
        let stored: Vec<Value> = messages
            .iter()
            .map(|m| serde_json::to_value(m).unwrap())
            .collect();
        let tmp = TempDir::new().unwrap();
        let dir = StateDir::from_path(tmp.path().to_path_buf());
        let mut session = StoredSession::new(&default_model().spec(), HERE_CWD);
        session.replace_messages(messages);
        let id = store_new(session, &dir).unwrap();

        let loaded = StoredSession::load(id, &dir).unwrap();
        let resumed = Resumed::stored(SessionRef::from(id), loaded);
        let mut history = History::restored(resumed.history).with_call_ids(resumed.call_ids);
        let provider = calling_provider(&[&[REPEATED_ID]], None);
        let requests = Arc::clone(&provider.inner.requests);
        let (mut agent, _event_rx) = make_agent(provider, &mut history);
        agent.registry = moving_registry();
        agent.run(default_input()).await.unwrap();
        drop(agent);

        for request in requests.lock().unwrap().iter() {
            assert!(request.messages.starts_with(&stored), "{STORED_AS_IT_WAS}");
        }
        assert_eq!(
            call_ids(history.as_slice()),
            [REPEATED_ID, REPEATED_ID, FRESH_ID]
        );
    }

    /// The receipt tells the model to end its turn, so a reply with only
    /// thinking after it is the answer asked for, not a stall to nudge.
    #[test_case(MOVING_TOOL, 0 ; "no_nudge_after_a_moved_call")]
    #[test_case("glob", 1 ; "nudge_after_a_call_that_stayed")]
    #[tokio::test]
    async fn nudge_after_a_tool_round(tool: &str, expected_nudges: usize) {
        let responses = vec![
            tool_call_response(tool, "t1"),
            thinking_response(),
            text_response(StopReason::EndTurn),
        ];
        let mut history = History::new(Vec::new());
        let (mut agent, mut event_rx) = make_agent(MockProvider::new(responses), &mut history);
        agent.registry = moving_registry();
        let _ = agent.run(default_input()).await;
        drop(agent);

        let nudges = drain_events(&mut event_rx)
            .iter()
            .filter(|e| matches!(e.event, AgentEvent::Nudge))
            .count();
        assert_eq!(nudges, expected_nudges);
    }

    /// Wiring this to `None` to make the struct literal compile would
    /// silently reintroduce the bug the field exists to fix.
    #[test]
    fn tool_context_carries_the_session() {
        let mut history = History::new(Vec::new());
        let (mut agent, _event_rx) = make_agent(MockProvider::new(Vec::new()), &mut history);
        assert_eq!(agent.tool_context(Arc::default()).session_id, None);

        let session: SessionRef = "01965087-4c71-7f00-8000-000000000000"
            .parse()
            .expect("valid session id");
        agent.session_id = Some(session.clone());
        assert_eq!(agent.tool_context(Arc::default()).session_id, Some(session));
    }

    /// The dispatch hands the run's own gauge to the tool ctx, so a tool
    /// reports its agent's room: a subagent never reads the parent's.
    #[test]
    fn tool_context_carries_the_gauge() {
        const USED: u32 = 12_345;
        let mut history = History::new(Vec::new());
        let (agent, _event_rx) = make_agent(MockProvider::new(Vec::new()), &mut history);
        // No prompt bytes, so the record sizes the gauge without teaching a ratio.
        agent.gauge.record(USED, 0, 0);
        assert_eq!(agent.tool_context(Arc::default()).context_size, USED);
    }

    fn answer_only(
        slot: AgentSlot,
        value: Value,
    ) -> impl Fn(AgentSlot, &Value) -> Verdict + Send + Sync + 'static {
        move |fired, _| {
            if fired == slot {
                Verdict::Replaced(value.clone())
            } else {
                Verdict::Unchanged
            }
        }
    }

    fn steers(events: &[Envelope]) -> Vec<(SteerKind, String)> {
        events
            .iter()
            .filter_map(|e| match &e.event {
                AgentEvent::Steered { kind, text, .. } => Some((*kind, text.clone())),
                _ => None,
            })
            .collect()
    }

    const TYPED: &str = "hello";
    const REWRITTEN: &str = "hello, with the CI log attached";
    const PREFIXED: &str = "Memories: the user prefers short answers.\n\nhello";
    const REDACTED: &str = "h[REDACTED]";
    const DROP_REASON: &str = "that prompt is on the blocklist";
    const KEEP_GOING: &str = "The todo list still has open items.";
    const BLOCKED: &str = "blocked";
    const LEFT_TO_THE_NEXT: &str = "what waits after a cancel is for the next run";
    const SHELL_RESULT: &str = "shell result";

    fn drop_blocked(slot: AgentSlot, value: &Value) -> Verdict {
        match slot {
            AgentSlot::UserMessage if value[FIELD_TEXT] == BLOCKED => {
                Verdict::Denied(DROP_REASON.into())
            }
            AgentSlot::CompactBefore => Verdict::Replaced(json!({ compaction::FIELD_SKIP: true })),
            _ => Verdict::Unchanged,
        }
    }

    #[tokio::test]
    async fn user_message_rewrite_is_what_the_model_sees() {
        let mut history = History::new(Vec::new());
        let (mut agent, mut event_rx) = make_agent(
            MockProvider::new(vec![text_response(StopReason::EndTurn)]),
            &mut history,
        );
        let seen = script(
            &agent.registry,
            answer_only(AgentSlot::UserMessage, json!({ FIELD_TEXT: REWRITTEN })),
        );

        agent.run(default_input()).await.unwrap();
        drop(agent);

        assert_eq!(history.as_slice()[0].user_text(), Some(REWRITTEN));
        let (slot, value) = seen.lock().unwrap()[0].clone();
        assert_eq!(slot, AgentSlot::UserMessage);
        assert_eq!(value["source"], InputSource::Tui.as_str());
        assert_eq!(
            steers(&drain_events(&mut event_rx)),
            [(SteerKind::MessageRewritten, REWRITTEN.to_owned())]
        );
    }

    /// Context a layer wraps around the prompt must not name the session, but
    /// a prompt it redacted or dropped offers nothing, so the secret it kept
    /// out can never become the title.
    #[test_case(|_, _| Verdict::Unchanged, Some(TYPED) ; "unchanged")]
    #[test_case(|_, _| Verdict::Replaced(json!({ FIELD_TEXT: PREFIXED })), Some(TYPED) ; "prefixed")]
    #[test_case(|_, _| Verdict::Replaced(json!({ FIELD_TEXT: REWRITTEN })), Some(TYPED) ; "suffixed")]
    #[test_case(|_, _| Verdict::Replaced(json!({ FIELD_TEXT: REDACTED })), None ; "redacted")]
    #[test_case(|_, _| Verdict::Denied(DROP_REASON.into()), None ; "denied")]
    #[tokio::test]
    async fn title_source_is_the_typed_text_only_when_the_layer_kept_it(
        answer: fn(AgentSlot, &Value) -> Verdict,
        expected: Option<&str>,
    ) {
        let mut history = History::new(Vec::new());
        let (mut agent, _event_rx) = make_agent(
            MockProvider::new(vec![text_response(StopReason::EndTurn)]),
            &mut history,
        );
        script(&agent.registry, answer);

        agent.run(default_input()).await.unwrap();
        drop(agent);

        assert_eq!(history.snapshot().title_source.as_deref(), expected);
    }

    /// A cut turn ends on its marker, so a dropped interrupt still leaves
    /// work to go on with. After a finished answer it leaves nothing, and a
    /// request then would end on the model's own reply. The mock panics on a
    /// request it has no reply for, so the second case proves none went out.
    #[test_case(Message::synthetic(USER_CANCEL_MARKER.into()), vec![text_response(StopReason::EndTurn)], DoneReason::EndTurn ; "after_a_cut_turn_the_work_goes_on")]
    #[test_case(text_response(StopReason::EndTurn).message, Vec::new(), DoneReason::Dropped ; "after_a_finished_answer_nothing_is_sent")]
    #[tokio::test]
    async fn resume_with_a_dropped_interrupt(
        last: Message,
        replies: Vec<StreamResponse>,
        expected: DoneReason,
    ) {
        let mut history = History::new(vec![Message::user("go".into()), last]);
        let (agent, _event_rx) = make_agent(MockProvider::new(replies), &mut history);
        let mut agent = agent.with_interrupt_source(MockInterruptSource::new(vec![
            queued_interrupt(vec![AgentInput {
                message: BLOCKED.into(),
                ..default_input()
            }]),
        ]));
        script(&agent.registry, drop_blocked);

        let reason = agent
            .resume(Vec::new(), RequestOptions::default())
            .await
            .unwrap();
        drop(agent);

        assert_eq!(reason, expected);
        assert!(matches!(
            history.as_slice().last().unwrap().role,
            Role::Assistant
        ));
    }

    /// The mock has no responses and panics on any request, so passing proves
    /// the model never heard the message.
    #[test_case(|_, _| Verdict::Denied(DROP_REASON.into()), DROP_REASON ; "denied")]
    #[test_case(|_, _| Verdict::Replaced(json!({ FIELD_TEXT: " " })), EMPTIED_MESSAGE ; "rewritten_to_nothing")]
    #[tokio::test]
    async fn user_message_drop_ends_the_run_before_any_request(
        answer: fn(AgentSlot, &Value) -> Verdict,
        reason: &str,
    ) {
        let mut history = History::new(Vec::new());
        let (mut agent, mut event_rx) = make_agent(MockProvider::new(Vec::new()), &mut history);
        script(&agent.registry, answer);

        let done = agent.run(default_input()).await.unwrap();
        drop(agent);

        assert_eq!(done, DoneReason::Dropped);
        assert!(history.is_empty());
        assert_eq!(
            steers(&drain_events(&mut event_rx)),
            [(SteerKind::MessageDropped, reason.to_owned())]
        );
    }

    /// The mock holds one response, so a run that went on anyway would panic
    /// on its second request.
    #[test_case(queued_interrupt(vec![AgentInput { message: BLOCKED.into(), ..default_input() }]) ; "dropped_interrupt")]
    #[test_case(ExtractedCommand::Compact(CompactTrigger::Manual(None)) ; "skipped_compact")]
    #[tokio::test]
    async fn queued_command_that_lands_nothing_ends_the_run(cmd: ExtractedCommand) {
        let mut history = History::new(Vec::new());
        let (agent, _event_rx) = make_agent(
            MockProvider::new(vec![text_response(StopReason::EndTurn)]),
            &mut history,
        );
        let mut agent = agent.with_interrupt_source(MockInterruptSource::new(vec![cmd]));
        script(&agent.registry, drop_blocked);

        let reason = agent.run(default_input()).await.unwrap();
        drop(agent);

        assert_eq!(reason, DoneReason::EndTurn);
        assert!(matches!(
            history.as_slice().last().unwrap().role,
            Role::Assistant
        ));
    }

    /// The shell result lands in every case, even when every message around
    /// it is dropped. The user already ran that command, so it is not a layer's
    /// call to make.
    #[test_case(BLOCKED, "hello", &[SHELL_RESULT, "hello"], DoneReason::EndTurn ; "earlier_dropped")]
    #[test_case("first", BLOCKED, &[SHELL_RESULT, "first"], DoneReason::EndTurn ; "last_dropped")]
    #[test_case(BLOCKED, BLOCKED, &[SHELL_RESULT], DoneReason::Dropped ; "all_dropped")]
    #[tokio::test]
    async fn burst_filters_every_message(
        first: &str,
        last: &str,
        expected: &[&str],
        expected_reason: DoneReason,
    ) {
        let mut history = History::new(Vec::new());
        let (mut agent, _event_rx) = make_agent(
            MockProvider::new(vec![text_response(StopReason::EndTurn)]),
            &mut history,
        );
        script(&agent.registry, drop_blocked);
        let input = AgentInput {
            message: last.into(),
            earlier: vec![EarlierInput {
                message: first.into(),
                images: Vec::new(),
                preamble: vec![Message::observation(SHELL_RESULT.into())],
                key: None,
            }],
            ..default_input()
        };

        let reason = agent.run(input).await.unwrap();
        drop(agent);

        assert_eq!(reason, expected_reason);
        let users: Vec<_> = history
            .as_slice()
            .iter()
            .filter(|m| matches!(m.role, Role::User))
            .filter_map(Message::user_text)
            .collect();
        assert_eq!(users, expected);
    }

    /// A layer that always says "continue" is exactly what both bounds are
    /// for. The mock holds one turn past what the bound allows, so a missing
    /// bound panics instead of looping.
    #[test_case(None, MAX_STOP_CONTINUATIONS ; "capped_in_a_row")]
    #[test_case(Some(1), 0 ; "not_asked_on_the_last_turn")]
    #[tokio::test]
    async fn stop_continuations_are_bounded(max_turns: Option<u32>, allowed: u32) {
        let allowed = allowed as usize;
        let mut history = History::new(Vec::new());
        let (mut agent, mut event_rx) = make_agent(
            MockProvider::new(
                (0..=allowed)
                    .map(|_| text_response(StopReason::EndTurn))
                    .collect(),
            ),
            &mut history,
        );
        agent.config.max_turns = max_turns;
        script(
            &agent.registry,
            answer_only(AgentSlot::Stop, json!({ FIELD_CONTINUE: KEEP_GOING })),
        );

        let reason = agent.run(default_input()).await.unwrap();
        drop(agent);

        assert_eq!(reason, DoneReason::EndTurn);
        assert_continued(&drain_events(&mut event_rx), &history, allowed);
    }

    /// The user is told about every continuation and the model reads each one.
    fn assert_continued(events: &[Envelope], history: &History, expected: usize) {
        assert_eq!(steers(events).len(), expected);
        let continued = history
            .as_slice()
            .iter()
            .filter(|m| m.first_text_content() == Some(KEEP_GOING))
            .count();
        assert_eq!(continued, expected);
    }

    /// A slow stop layer is the widest window a cancel can land in after the
    /// answer is done, and the frontend must still hear it was cancelled.
    #[tokio::test]
    async fn cancel_during_stop_layer_reports_cancelled() {
        let (trigger, cancel) = CancelToken::new();
        let trigger = Mutex::new(Some(trigger));
        let mut history = History::new(Vec::new());
        let (agent, _event_rx) = make_agent(
            MockProvider::new(vec![text_response(StopReason::EndTurn)]),
            &mut history,
        );
        let mut agent = agent.with_cancel(cancel);
        script(&agent.registry, move |slot, _| {
            if slot == AgentSlot::Stop
                && let Some(trigger) = trigger.lock().unwrap().take()
            {
                trigger.cancel();
            }
            Verdict::Unchanged
        });

        let reason = agent.run(default_input()).await.unwrap();
        drop(agent);

        assert_eq!(reason, DoneReason::Cancelled);
        assert_ends_with_cancel_marker(&history);
    }

    /// The mock has no responses, so a message that got through would panic
    /// on the request.
    #[tokio::test]
    async fn cancel_during_user_message_layer_keeps_the_message_out() {
        let (trigger, cancel) = CancelToken::new();
        let trigger = Mutex::new(Some(trigger));
        let mut history = History::new(Vec::new());
        let (agent, _event_rx) = make_agent(MockProvider::new(Vec::new()), &mut history);
        let mut agent = agent.with_cancel(cancel);
        script(&agent.registry, move |_, _| {
            if let Some(trigger) = trigger.lock().unwrap().take() {
                trigger.cancel();
            }
            Verdict::Unchanged
        });

        let reason = agent.run(default_input()).await.unwrap();
        drop(agent);

        assert_eq!(reason, DoneReason::Cancelled);
        assert!(history.is_empty());
    }

    /// As the calls of a turn wind down after an Esc, and the user sends the next prompt.
    #[test_case(queued_interrupt(vec![default_input()]) ; "a_prompt")]
    #[test_case(ExtractedCommand::Compact(CompactTrigger::Manual(None)) ; "a_compaction")]
    #[tokio::test]
    async fn a_cut_run_takes_nothing_off_the_queue(queued: ExtractedCommand) {
        let (trigger, cancel) = CancelToken::new();
        trigger.cancel();
        let source = MockInterruptSource::new(vec![queued]);
        let mut history = History::new(Vec::new());
        let (agent, _event_rx) = make_agent(MockProvider::new(Vec::new()), &mut history);
        let mut agent = agent
            .with_cancel(cancel)
            .with_interrupt_source(source.clone());

        assert!(!agent.handle_queued_command().await.unwrap());
        drop(agent);

        assert!(source.poll().is_some(), "{LEFT_TO_THE_NEXT}");
        assert!(history.is_empty());
    }

    /// The run never had it, so whoever queued it must not hear that it was read.
    #[tokio::test]
    async fn cancel_as_a_layer_judges_a_queued_message_leaves_it_queued() {
        let (trigger, cancel) = CancelToken::new();
        let trigger = Mutex::new(Some(trigger));
        let mut history = History::new(Vec::new());
        let responses = vec![text_response(StopReason::EndTurn)];
        let (agent, mut event_rx) = make_agent(MockProvider::new(responses), &mut history);
        let queued = queued_interrupt(vec![AgentInput {
            message: BLOCKED.into(),
            ..default_input()
        }]);
        let mut agent = agent
            .with_cancel(cancel)
            .with_interrupt_source(MockInterruptSource::new(vec![queued]));
        script(&agent.registry, move |slot, value| {
            let is_queued = slot == AgentSlot::UserMessage && value[FIELD_TEXT] == BLOCKED;
            if is_queued && let Some(trigger) = trigger.lock().unwrap().take() {
                trigger.cancel();
            }
            Verdict::Unchanged
        });

        let reason = agent.run(default_input()).await.unwrap();
        drop(agent);

        assert_eq!(reason, DoneReason::Cancelled);
        assert!(!has_event(&drain_events(&mut event_rx), |event| matches!(
            event,
            AgentEvent::QueueItemConsumed { .. }
        )));
        let mut said = history.as_slice().iter().filter_map(Message::user_text);
        assert!(said.all(|text| !text.contains(BLOCKED)));
    }

    #[tokio::test]
    async fn stop_sees_the_last_answer() {
        let mut history = History::new(Vec::new());
        let (mut agent, _event_rx) = make_agent(
            MockProvider::new(vec![text_response(StopReason::EndTurn)]),
            &mut history,
        );
        let seen = script(&agent.registry, |_, _| Verdict::Unchanged);

        agent.run(default_input()).await.unwrap();

        let seen = seen.lock().unwrap();
        let (_, stop) = seen.iter().find(|(s, _)| *s == AgentSlot::Stop).unwrap();
        assert_eq!(stop["reason"], STOP_FINISHED);
        assert_eq!(stop["last_message"], RESPONSE_TEXT);
        assert_eq!(stop["num_turns"], 1);
    }

    #[test_case(drop_blocked, CompactTrigger::Auto, false ; "auto_is_skipped")]
    #[test_case(drop_blocked, CompactTrigger::Overflow, true ; "overflow_ignores_the_skip")]
    #[test_case(|_, _| Verdict::Denied(DROP_REASON.into()), CompactTrigger::Auto, false ; "denied_auto_is_skipped")]
    #[test_case(|_, _| Verdict::Denied(DROP_REASON.into()), CompactTrigger::Overflow, true ; "denied_overflow_still_compacts")]
    #[tokio::test]
    async fn compact_before_skip(
        answer: fn(AgentSlot, &Value) -> Verdict,
        trigger: CompactTrigger,
        compacts: bool,
    ) {
        let mut history = History::new(vec![Message::user("go".into())]);
        let (mut agent, mut event_rx) = make_agent(
            MockProvider::new(vec![text_response(StopReason::EndTurn)]),
            &mut history,
        );
        script(&agent.registry, answer);

        agent.compact_now(trigger).await.unwrap();
        drop(agent);

        let events = drain_events(&mut event_rx);
        assert_eq!(
            matches!(
                compaction_events(&events).as_slice(),
                [
                    AgentEvent::AutoCompacting { .. },
                    AgentEvent::CompactionStarted,
                    AgentEvent::CompactionDone { .. }
                ]
            ),
            compacts
        );
        if !compacts {
            assert!(compaction_events(&events).is_empty());
        }
    }

    const POST_COMPACTION: &str = "Re-read plan.md";

    const DEFER_NUDGE: &str = "save your session state before this compaction";
    const DEFER_SKIPPED_MSG: &str = "a deferred compaction must not compact or announce one";
    const SETTLED_MSG: &str = "a landed compaction answers the pending request";
    const CHILD_NO_DEFER_MSG: &str = "a task child must compact a request instead of deferring it";

    fn nudges(messages: &[Message]) -> usize {
        messages
            .iter()
            .filter(|m| m.first_text_content() == Some(DEFER_NUDGE))
            .count()
    }

    #[tokio::test]
    async fn defer_skips_one_ask_and_renews_after_the_compaction() {
        let mut history = History::new(vec![Message::user("go".into())]);
        let (mut agent, mut event_rx) = make_agent(
            MockProvider::new(vec![text_response(StopReason::EndTurn)]),
            &mut history,
        );
        script(
            &agent.registry,
            answer_only(
                AgentSlot::CompactBefore,
                json!({ compaction::FIELD_DEFER: DEFER_NUDGE }),
            ),
        );

        agent.compact_now(CompactTrigger::Auto).await.unwrap();
        assert!(agent.gauge.defer_used(), "the one defer is spent");
        assert_eq!(
            nudges(agent.history.as_slice()),
            1,
            "the nudge lands as a message"
        );
        let events = drain_events(&mut event_rx);
        assert!(
            !has_event(&events, |e| matches!(e, AgentEvent::AutoCompacting { .. })),
            "{DEFER_SKIPPED_MSG}"
        );
        assert_nudge_shown(&events);

        agent.compact_now(CompactTrigger::Auto).await.unwrap();
        assert!(
            has_event(&drain_events(&mut event_rx), |e| matches!(
                e,
                AgentEvent::CompactionDone { .. }
            )),
            "the next ask compacts, whatever the hook still says"
        );
        assert!(
            !agent.gauge.defer_used(),
            "the compaction renews the one defer"
        );

        agent.compact_now(CompactTrigger::Auto).await.unwrap();
        assert_eq!(
            nudges(agent.history.as_slice()),
            2,
            "a new crossing buys a new turn"
        );
        drop(agent);
    }

    #[test_case(CompactTrigger::Manual(None) ; "manual_is_not_deferred")]
    #[test_case(CompactTrigger::Overflow ; "overflow_is_not_deferred")]
    #[tokio::test]
    async fn defer_only_licenses_auto(trigger: CompactTrigger) {
        let mut history = History::new(vec![Message::user("go".into())]);
        let (mut agent, mut event_rx) = make_agent(
            MockProvider::new(vec![text_response(StopReason::EndTurn)]),
            &mut history,
        );
        script(
            &agent.registry,
            answer_only(
                AgentSlot::CompactBefore,
                json!({ compaction::FIELD_DEFER: DEFER_NUDGE }),
            ),
        );

        let reason = trigger.reason();
        agent.compact_now(trigger).await.unwrap();
        let events = drain_events(&mut event_rx);

        assert!(
            has_event(&events, |e| matches!(e, AgentEvent::CompactionDone { .. })),
            "a {reason:?} compaction does not wait on a defer"
        );
        assert_eq!(
            nudges(agent.history.as_slice()),
            0,
            "the ignored nudge stays out"
        );
        assert!(!agent.gauge.defer_used(), "an ignored defer is not spent");
        drop(agent);
    }

    /// The nudge buys one model turn, not a final answer. When that turn
    /// saves with a tool, the gate asks again at the top of the loop and
    /// lands the compaction without asking the model to wrap up first. The
    /// prompt that triggered the defer stays carried verbatim.
    #[tokio::test]
    async fn defer_compacts_after_the_save_turn() {
        let prior = (0..OVERFLOW_CHUNKS)
            .map(|i| Message::user(format!("{OVERFLOW_CHUNK}{i}")))
            .collect();
        let mut history = History::new(prior);
        // The save turn, the summary, and the model's turn on the carried save.
        let (mut agent, mut event_rx) = make_agent(
            MockProvider::new(vec![
                tool_call_response("glob", "t1"),
                summary_response(),
                text_response(StopReason::EndTurn),
            ]),
            &mut history,
        );
        agent.model = Arc::new(small_context_model(DEFER_CONTEXT_WINDOW, DEFER_MAX_OUTPUT));
        *agent.gauge = ContextGauge::restored(DEFER_GAUGE);
        agent.auto_compact = true;
        script(
            &agent.registry,
            answer_only(
                AgentSlot::CompactBefore,
                json!({ compaction::FIELD_DEFER: DEFER_NUDGE }),
            ),
        );

        assert_eq!(
            agent
                .run(AgentInput {
                    message: PENDING_PROMPT.into(),
                    ..default_input()
                })
                .await
                .unwrap(),
            DoneReason::EndTurn
        );

        let events = drain_events(&mut event_rx);
        assert_nudge_shown(&events);
        assert!(
            has_event(&events, |e| matches!(e, AgentEvent::CompactionDone { .. })),
            "the save turn is followed by the compaction"
        );
        assert!(
            !agent.gauge.defer_used(),
            "the compaction renews the one defer"
        );
        let messages = agent.history.as_slice();
        let summary_at = messages
            .iter()
            .position(|m| m.first_text_content() == Some(SUMMARY))
            .expect("the compaction wrote its summary");
        let prompt_at = messages
            .iter()
            .position(|m| m.first_text_content() == Some(PENDING_PROMPT))
            .expect(PROMPT_KEPT_MSG);
        assert!(
            summary_at < prompt_at,
            "the prompt that triggered the defer stays carried past the summary"
        );
        assert!(
            messages
                .last()
                .is_some_and(|m| matches!(m.role, Role::Assistant)),
            "the model answered the carried save turn"
        );
    }

    /// A run that ends on the nudge's answer has nothing left to save, so it
    /// ends like any other run: the next request compacts first.
    #[tokio::test]
    async fn a_defer_waits_for_the_next_request_when_the_model_answers() {
        let prior = (0..OVERFLOW_CHUNKS)
            .map(|i| Message::user(format!("{OVERFLOW_CHUNK}{i}")))
            .collect();
        let mut history = History::new(prior);
        let (mut agent, mut event_rx) = make_agent(
            MockProvider::new(vec![text_response(StopReason::EndTurn), summary_response()]),
            &mut history,
        );
        agent.model = Arc::new(small_context_model(DEFER_CONTEXT_WINDOW, DEFER_MAX_OUTPUT));
        *agent.gauge = ContextGauge::restored(DEFER_GAUGE);
        agent.auto_compact = true;
        script(
            &agent.registry,
            answer_only(
                AgentSlot::CompactBefore,
                json!({ compaction::FIELD_DEFER: DEFER_NUDGE }),
            ),
        );

        assert_eq!(
            agent
                .run(AgentInput {
                    message: PENDING_PROMPT.into(),
                    ..default_input()
                })
                .await
                .unwrap(),
            DoneReason::EndTurn
        );

        let events = drain_events(&mut event_rx);
        assert_nudge_shown(&events);
        assert!(
            !has_event(&events, |e| matches!(e, AgentEvent::CompactionDone { .. })),
            "the run does not compact after its own answer"
        );
        assert!(agent.gauge.defer_used(), "the defer is still owed");

        agent.try_auto_compact().await.unwrap();
        assert!(
            has_event(&drain_events(&mut event_rx), |e| matches!(
                e,
                AgentEvent::CompactionDone { .. }
            )),
            "the next request compacts first"
        );
    }

    /// The gauge is an estimate, so it can read back under the threshold right
    /// after a defer. The owed compaction must still land, or the save turn it
    /// bought was wasted and the transcript is left over the provider's limit.
    #[tokio::test]
    async fn an_owed_defer_compacts_when_the_gauge_is_under_the_threshold() {
        let prior = (0..OVERFLOW_CHUNKS)
            .map(|i| Message::user(format!("{OVERFLOW_CHUNK}{i}")))
            .collect();
        let mut history = History::new(prior);
        let (mut agent, mut event_rx) =
            make_agent(MockProvider::new(vec![summary_response()]), &mut history);
        agent.model = Arc::new(small_context_model(DEFER_CONTEXT_WINDOW, DEFER_MAX_OUTPUT));
        // Under the threshold, but a defer is still owed from a previous gate.
        *agent.gauge = ContextGauge::restored(DEFER_UNDER_THRESHOLD);
        agent
            .gauge
            .mark_deferred(compaction::usable(&agent.model, &agent.config));
        agent.auto_compact = true;
        script(
            &agent.registry,
            answer_only(
                AgentSlot::CompactBefore,
                json!({ compaction::FIELD_DEFER: DEFER_NUDGE }),
            ),
        );

        agent.try_auto_compact().await.unwrap();

        let events = drain_events(&mut event_rx);
        assert!(
            has_event(&events, |e| matches!(e, AgentEvent::CompactionDone { .. })),
            "the owed compaction lands even though the gauge reads under the threshold"
        );
        assert!(
            !agent.gauge.defer_used(),
            "the compaction renews the one defer"
        );
    }

    /// The owed compaction is a promise made under the window the defer was
    /// spent under. Once the session moves to a bigger window, that window has
    /// the room the promise protected, so the gate leaves it alone.
    #[tokio::test]
    async fn an_owed_defer_is_dropped_when_the_window_grows() {
        let mut history = History::new(Vec::new());
        let (mut agent, mut event_rx) = make_agent(MockProvider::new(vec![]), &mut history);
        agent.auto_compact = true;
        // The defer is spent under the 200k model, whose usable is 160k.
        agent.model = Arc::new(small_context_model(DEFER_CONTEXT_WINDOW, DEFER_MAX_OUTPUT));
        *agent.gauge = ContextGauge::restored(DEFER_GAUGE);
        agent
            .gauge
            .mark_deferred(compaction::usable(&agent.model, &agent.config));
        // The same session now runs on a 1M window: 170k is plenty of room.
        agent.model = Arc::new(small_context_model(GROWN_CONTEXT_WINDOW, DEFER_MAX_OUTPUT));

        agent.try_auto_compact().await.unwrap();

        let events = drain_events(&mut event_rx);
        assert!(
            !has_event(&events, |e| matches!(e, AgentEvent::CompactionDone { .. })),
            "the owed compaction is dropped once the window grew"
        );
    }

    /// A defer owed from a finished run lands on the next run's first request.
    /// That run already answered its prompt, so the compaction summarizes the
    /// transcript instead of carrying all of it.
    #[tokio::test]
    async fn a_defer_owed_from_a_finished_run_lands_without_carrying_it() {
        let prior = (0..OVERFLOW_CHUNKS)
            .map(|i| Message::user(format!("{OVERFLOW_CHUNK}{i}")))
            .collect();
        let mut history = History::new(prior);
        let mut gauge = ContextGauge::restored(DEFER_GAUGE);
        let provider: Arc<dyn Provider> = Arc::new(MockProvider::new(vec![
            text_response(StopReason::EndTurn),
            summary_response(),
            text_response(StopReason::EndTurn),
        ]));
        let model = small_context_model(DEFER_CONTEXT_WINDOW, DEFER_MAX_OUTPUT);

        let (mut agent, _event_rx) = make_agent_with_gauge(
            Arc::clone(&provider),
            model.clone(),
            &mut history,
            &mut gauge,
        );
        agent.auto_compact = true;
        script(
            &agent.registry,
            answer_only(
                AgentSlot::CompactBefore,
                json!({ compaction::FIELD_DEFER: DEFER_NUDGE }),
            ),
        );
        agent
            .run(AgentInput {
                message: PENDING_PROMPT.into(),
                ..default_input()
            })
            .await
            .unwrap();
        assert!(agent.gauge.defer_used(), "the defer is still owed");
        drop(agent);

        let (mut agent, mut event_rx) =
            make_agent_with_gauge(provider, model, &mut history, &mut gauge);
        agent.auto_compact = true;
        script(
            &agent.registry,
            answer_only(
                AgentSlot::CompactBefore,
                json!({ compaction::FIELD_DEFER: DEFER_NUDGE }),
            ),
        );
        agent
            .run(AgentInput {
                message: NEXT_PROMPT.into(),
                ..default_input()
            })
            .await
            .unwrap();
        drop(agent);

        let events = drain_events(&mut event_rx);
        assert!(
            has_event(&events, |e| matches!(e, AgentEvent::CompactionDone { .. })),
            "the owed defer lands on the next run"
        );
        let messages = history.as_slice();
        assert!(
            messages
                .iter()
                .any(|m| m.first_text_content() == Some(SUMMARY)),
            "the finished run's transcript is summarized"
        );
        assert!(
            !messages
                .iter()
                .any(|m| m.first_text_content() == Some(PENDING_PROMPT)),
            "a finished run already answered its prompt, so it is not carried"
        );
        assert!(
            messages
                .iter()
                .any(|m| m.first_text_content() == Some(NEXT_PROMPT)),
            "the new run's prompt is carried"
        );
    }

    /// A defer mid-run has no unanswered input to protect, so the save turn
    /// counts as answered and the compaction still tells the model to go on.
    #[tokio::test]
    async fn a_mid_run_defer_compacts_with_the_continue_message() {
        let mut crossing = tool_call_response("glob", "t1");
        crossing.usage.input = u64::from(DEFER_GAUGE);
        let mut history = History::new(Vec::new());
        let (mut agent, mut event_rx) = make_agent(
            MockProvider::new(vec![
                crossing,
                tool_call_response("glob", "t2"),
                summary_response(),
                text_response(StopReason::EndTurn),
            ]),
            &mut history,
        );
        agent.model = Arc::new(small_context_model(DEFER_CONTEXT_WINDOW, DEFER_MAX_OUTPUT));
        agent.auto_compact = true;
        script(
            &agent.registry,
            answer_only(
                AgentSlot::CompactBefore,
                json!({ compaction::FIELD_DEFER: DEFER_NUDGE }),
            ),
        );

        agent
            .run(AgentInput {
                message: PENDING_PROMPT.into(),
                ..default_input()
            })
            .await
            .unwrap();

        let events = drain_events(&mut event_rx);
        assert_nudge_shown(&events);
        assert!(
            has_event(&events, |e| matches!(e, AgentEvent::CompactionDone { .. })),
            "the save turn is followed by the compaction"
        );
        assert_eq!(
            nudges(agent.history.as_slice()),
            0,
            "nothing pins the nudge past the save turn"
        );
        let continue_text = compaction::continue_message(compaction::FALLBACK_RESUME, None);
        assert!(
            agent
                .history
                .as_slice()
                .iter()
                .any(|m| m.first_text_content() == Some(continue_text.as_str())),
            "the model is told to go on after the compaction"
        );
    }

    /// A skip on the ask after the save turn must not keep the pin for the
    /// rest of the run, or an overflow compaction frees nothing.
    #[tokio::test]
    async fn a_skip_after_the_save_turn_releases_the_pin() {
        let prior = (0..OVERFLOW_CHUNKS)
            .map(|i| Message::user(format!("{OVERFLOW_CHUNK}{i}")))
            .collect();
        let mut history = History::new(prior);
        let (mut agent, mut event_rx) = make_agent(
            MockProvider::new(vec![
                tool_call_response("glob", "t1"),
                tool_call_response("glob", "t2"),
                summary_response(),
                text_response(StopReason::EndTurn),
            ]),
            &mut history,
        );
        agent.model = Arc::new(small_context_model(DEFER_CONTEXT_WINDOW, DEFER_MAX_OUTPUT));
        *agent.gauge = ContextGauge::restored(DEFER_GAUGE);
        agent.auto_compact = true;
        let asks = AtomicU32::new(0);
        script(&agent.registry, move |slot, _| {
            if slot != AgentSlot::CompactBefore {
                return Verdict::Unchanged;
            }
            match asks.fetch_add(1, Ordering::SeqCst) {
                0 => Verdict::Replaced(json!({ compaction::FIELD_DEFER: DEFER_NUDGE })),
                1 => Verdict::Replaced(json!({ compaction::FIELD_SKIP: true })),
                _ => Verdict::Unchanged,
            }
        });

        agent
            .run(AgentInput {
                message: PENDING_PROMPT.into(),
                ..default_input()
            })
            .await
            .unwrap();

        let events = drain_events(&mut event_rx);
        assert_nudge_shown(&events);
        assert!(
            has_event(&events, |e| matches!(e, AgentEvent::CompactionDone { .. })),
            "the ask after the skip compacts"
        );
        assert!(
            !agent
                .history
                .as_slice()
                .iter()
                .any(|m| m.first_text_content() == Some(PENDING_PROMPT)),
            "the skip releases the pin, so the prompt is summarized"
        );
        let continue_text = compaction::continue_message(compaction::FALLBACK_RESUME, None);
        assert!(
            agent
                .history
                .as_slice()
                .iter()
                .any(|m| m.first_text_content() == Some(continue_text.as_str())),
            "the compaction tells the model to go on"
        );
    }

    /// A defer needs room for the turn that saves before it: past
    /// `context_window - min_output` it is refused and the compaction lands.
    #[tokio::test]
    async fn a_defer_with_no_room_for_the_turn_is_refused() {
        let mut history = History::new(vec![Message::user("go".into())]);
        let (mut agent, mut event_rx) =
            make_agent(MockProvider::new(vec![summary_response()]), &mut history);
        agent.model = Arc::new(small_context_model(TINY_CONTEXT_WINDOW, TINY_MAX_OUTPUT));
        *agent.gauge = ContextGauge::restored(TINY_CONTEXT_WINDOW);
        script(
            &agent.registry,
            answer_only(
                AgentSlot::CompactBefore,
                json!({ compaction::FIELD_DEFER: DEFER_NUDGE }),
            ),
        );

        agent.compact_now(CompactTrigger::Auto).await.unwrap();

        assert_eq!(nudges(agent.history.as_slice()), 0, "no room, no nudge");
        assert!(!agent.gauge.defer_used(), "the refused defer is not spent");
        assert!(
            has_event(&drain_events(&mut event_rx), |e| matches!(
                e,
                AgentEvent::CompactionDone { .. }
            )),
            "the compaction lands at once"
        );
    }

    /// A task child runs the same gate, so a defer works there too.
    #[tokio::test]
    async fn a_subagent_run_can_defer() {
        let mut history = History::new(vec![Message::user("go".into())]);
        let (mut agent, _event_rx) = make_agent(
            MockProvider::new(vec![text_response(StopReason::EndTurn)]),
            &mut history,
        );
        *agent.gauge = ContextGauge::restored(DEFER_GAUGE);
        agent.model = Arc::new(small_context_model(DEFER_CONTEXT_WINDOW, DEFER_MAX_OUTPUT));
        agent.task_id = Some(Arc::from("toolu_sub"));
        script(
            &agent.registry,
            answer_only(
                AgentSlot::CompactBefore,
                json!({ compaction::FIELD_DEFER: DEFER_NUDGE }),
            ),
        );

        agent.try_auto_compact().await.unwrap();
        assert!(agent.gauge.defer_used());
        assert_eq!(nudges(agent.history.as_slice()), 1);
        drop(agent);
    }

    /// Above whatever `usable` the tiny model computes: the provider's own
    /// count is what pushes a gauge over the threshold after a final answer;
    /// a byte estimate of a mock response never reaches it.
    const CLOSING_CROSSING_TOKENS: u64 = 2_000;

    /// The provider's own count can cross the threshold only after the
    /// final answer. With no plugin installed the run must end right
    /// there: no reply nobody asked for, and the compaction waits for the
    /// next request.
    #[tokio::test]
    async fn a_closing_crossing_waits_for_the_next_request() {
        let mut history = History::new(vec![Message::user("go".into())]);
        let mut crossing = text_response(StopReason::EndTurn);
        crossing.usage.input = CLOSING_CROSSING_TOKENS;
        // The answer crosses the threshold; the summary is for the next
        // request only.
        let (mut agent, mut event_rx) = make_agent(
            MockProvider::new(vec![crossing, text_response(StopReason::EndTurn)]),
            &mut history,
        );
        agent.model = Arc::new(small_context_model(TINY_CONTEXT_WINDOW, TINY_MAX_OUTPUT));
        agent.auto_compact = true;

        assert_eq!(
            agent
                .run(AgentInput {
                    message: PENDING_PROMPT.into(),
                    ..default_input()
                })
                .await
                .unwrap(),
            DoneReason::EndTurn
        );

        let events = drain_events(&mut event_rx);
        assert!(
            steers(&events).is_empty(),
            "a plugin-less run announces nothing"
        );
        assert!(
            !has_event(&events, |e| matches!(e, AgentEvent::CompactionDone { .. })),
            "the run does not compact after its own answer"
        );
        let messages = agent.history.as_slice();
        assert!(
            matches!(messages[messages.len() - 1].role, Role::Assistant),
            "the real answer is the last message"
        );

        agent.try_auto_compact().await.unwrap();
        let events = drain_events(&mut event_rx);
        assert!(
            has_event(&events, |e| matches!(e, AgentEvent::CompactionDone { .. })),
            "the next request compacts first"
        );
    }

    fn assert_nudge_shown(events: &[Envelope]) {
        assert_eq!(
            steers(events),
            [(SteerKind::CompactDeferred, DEFER_NUDGE.to_owned())],
            "the nudge shows as it lands"
        );
    }

    fn assert_words_shown(events: &[Envelope]) {
        assert_eq!(
            steers(events),
            [(SteerKind::CompactContinued, KEEP_GOING.to_owned())],
            "the layer's words show apart from the host's own nudge"
        );
    }

    #[tokio::test]
    async fn compact_before_continue_follows_the_configured_instructions() {
        let mut history = History::new(vec![Message::user("go".into())]);
        let (mut agent, mut event_rx) = make_agent(
            MockProvider::new(vec![text_response(StopReason::EndTurn)]),
            &mut history,
        );
        agent.config.post_compaction_instructions = Some(POST_COMPACTION.into());
        agent.carry_from = agent.history.len();
        script(
            &agent.registry,
            answer_only(
                AgentSlot::CompactBefore,
                json!({ FIELD_CONTINUE: KEEP_GOING }),
            ),
        );

        agent.compact_now(CompactTrigger::Auto).await.unwrap();
        assert_words_shown(&drain_events(&mut event_rx));
        drop(agent);

        let last = history
            .as_slice()
            .last()
            .unwrap()
            .first_text_content()
            .unwrap();
        assert_eq!(
            history.as_slice()[2].first_text_content(),
            Some(POST_COMPACTION)
        );
        assert_eq!(
            last,
            compaction::continue_message(compaction::FALLBACK_RESUME, Some(KEEP_GOING))
        );
    }

    const CARRIED: &str = "answer this next";
    /// maki's own summary writes its question and the answer.
    const OWN_SUMMARY_LEN: usize = 2;
    const SUMMARY: &str = "We fixed the flaky test in run.rs";

    /// The carried prompt already says what to do next, so the layer's words
    /// follow it and the generic nudge stays out.
    #[tokio::test]
    async fn compact_before_continue_follows_carried_input() {
        let mut history = History::new(vec![
            Message::user("go".into()),
            Message::user(CARRIED.into()),
        ]);
        let (mut agent, mut event_rx) = make_agent(
            MockProvider::new(vec![text_response(StopReason::EndTurn)]),
            &mut history,
        );
        agent.carry_from = 1;
        script(
            &agent.registry,
            answer_only(
                AgentSlot::CompactBefore,
                json!({ FIELD_CONTINUE: KEEP_GOING }),
            ),
        );

        agent.compact_now(CompactTrigger::Auto).await.unwrap();
        assert_words_shown(&drain_events(&mut event_rx));
        drop(agent);

        let tail: Vec<_> = history.as_slice()[2..]
            .iter()
            .map(Message::first_text_content)
            .collect();
        assert_eq!(tail, [Some(CARRIED), Some(KEEP_GOING)]);
    }

    fn summary_response() -> StreamResponse {
        assistant_response(vec![ContentBlock::Text {
            text: SUMMARY.into(),
        }])
    }

    /// The continuation lands after the summary, so measuring before it would
    /// report a context short by that message.
    #[tokio::test]
    async fn compaction_done_describes_the_final_history() {
        let mut history = History::new(vec![Message::user("go".into())]);
        let (mut agent, mut event_rx) =
            make_agent(MockProvider::new(vec![summary_response()]), &mut history);
        agent.carry_from = agent.history.len();

        agent
            .do_compact(CompactSteer {
                continue_text: Some(KEEP_GOING.into()),
                ..CompactSteer::manual()
            })
            .await
            .unwrap();

        let mut expected_gauge = ContextGauge::default();
        let (system, tools) = agent.history.request_prefix().unwrap();
        expected_gauge.reset(agent.history.as_slice(), system, tools);
        assert_eq!(agent.gauge.size(), expected_gauge.size());
        let completions: Vec<_> = drain_events(&mut event_rx)
            .into_iter()
            .filter_map(|e| match e.event {
                AgentEvent::CompactionDone {
                    summary,
                    context_size_after,
                    ..
                } => Some((summary, context_size_after)),
                _ => None,
            })
            .collect();
        assert_eq!(completions, [(SUMMARY.into(), expected_gauge.size())]);
    }

    const LAYER_PLUGIN: &str = "condenser";
    const LAYER_RESUME: &str = "Pick up the failing test first.";

    /// The mock holds no responses, so a summary request would fail the run.
    #[test_case(Some(LAYER_RESUME), LAYER_RESUME ; "layer_resume")]
    #[test_case(None, compaction::FALLBACK_RESUME ; "fallback_resume")]
    #[tokio::test]
    async fn resume_follows_the_result(resume: Option<&'static str>, expected: &str) {
        let mut history = History::new(vec![Message::user("go".into())]);
        let (mut agent, _event_rx) = make_agent(MockProvider::new(Vec::new()), &mut history);
        agent.carry_from = agent.history.len();
        let result = CompactResult {
            messages: vec![Message::user(SUMMARY.into())],
            summary: SUMMARY.into(),
            resume: resume.map(str::to_owned),
        };
        let lead = result.messages.len();
        script_compact(&agent.registry, move |_| {
            Box::pin(ready(Some(CompactAnswer {
                result: result.clone(),
                plugin: Some(LAYER_PLUGIN.into()),
                author: Some(LAYER_PLUGIN.into()),
            })))
        });

        agent.do_compact(CompactSteer::manual()).await.unwrap();

        assert_eq!(
            agent.history.previous(),
            Some(CompactionMark {
                len: lead,
                plugin: Some(LAYER_PLUGIN.into()),
            })
        );
        assert_eq!(
            agent
                .history
                .as_slice()
                .last()
                .unwrap()
                .first_text_content(),
            Some(compaction::continue_message(expected, None).as_str())
        );
    }

    const RESUMED_TAIL: &str = "the tail question";

    /// A kept tail is no longer carried input, so a mid-run compaction that
    /// keeps one still continues with the resume message.
    #[tokio::test]
    async fn resume_follows_a_kept_tail() {
        let mut history = History::new(vec![
            Message::user("o".repeat(40)),
            Message::user(RESUMED_TAIL.into()),
        ]);
        let (mut agent, _event_rx) =
            make_agent(MockProvider::new(vec![summary_response()]), &mut history);
        agent.config.compaction_keep_recent = 4;
        agent.carry_from = agent.history.len();

        agent.do_compact(CompactSteer::manual()).await.unwrap();

        let messages = agent.history.as_slice();
        // The head, the kept tail and the resume, last so the model answers it.
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[2].first_text_content(), Some(RESUMED_TAIL));
        assert_eq!(
            messages.last().unwrap().first_text_content(),
            Some(compaction::FALLBACK_RESUME)
        );
    }

    const FRAMED_MSG: &str = "the landing installs the frame with the transcript";

    /// The events go out only after the landing, so a closed channel cannot
    /// leave a session with its new transcript but no frame.
    #[tokio::test]
    async fn landing_installs_transcript_and_frame_at_once() {
        let mut history = History::new(vec![Message::user("go".into())]);
        let (mut agent, event_rx) = make_agent(MockProvider::new(Vec::new()), &mut history);
        agent.carry_from = agent.history.len();
        let result = CompactResult {
            messages: vec![Message::user(SUMMARY.into())],
            summary: SUMMARY.into(),
            resume: None,
        };
        let receiver = Mutex::new(Some(event_rx));
        script_compact(&agent.registry, move |_| {
            drop(receiver.lock().unwrap().take());
            Box::pin(ready(Some(CompactAnswer {
                result: result.clone(),
                plugin: Some(LAYER_PLUGIN.into()),
                author: Some(LAYER_PLUGIN.into()),
            })))
        });

        let err = agent.do_compact(CompactSteer::manual()).await.unwrap_err();
        drop(agent);

        assert!(matches!(err, AgentError::Channel));
        assert!(history.previous().is_some(), "{FRAMED_MSG}");
        assert!(
            history.frame().is_some() && history.live_frame().is_some(),
            "{FRAMED_MSG}"
        );
    }

    /// Messages are compared by content and order here; the append paths stamp
    /// `created_at` and mint `message_id`, and pinning those is compaction.rs,
    /// history.rs and streaming.rs's job.
    fn without_stamps(msgs: &[Message]) -> Vec<Message> {
        msgs.iter()
            .map(|m| Message {
                created_at: None,
                message_id: None,
                ..m.clone()
            })
            .collect()
    }

    /// The configured instructions close the summary block, ahead of the
    /// carried input. A truncated answer stays last so it can be continued, and
    /// the next compaction summarizes the old copy instead of carrying it.
    #[test_case(Vec::new(), 1 ; "not_carried")]
    #[test_case(vec![Message::user(CARRIED.into())], 1 ; "carried")]
    #[test_case(vec![Message::user(CARRIED.into())], 2 ; "repeated_compaction")]
    #[test_case(
        vec![Message::user(PENDING_PROMPT.into()), text_response(StopReason::MaxTokens).message], 1
        ; "truncated_answer"
    )]
    #[tokio::test]
    async fn post_compaction_instructions_close_the_summary(
        carried: Vec<Message>,
        compactions: usize,
    ) {
        let mut history = History::new(
            [Message::user("go".into())]
                .into_iter()
                .chain(carried.iter().cloned())
                .collect(),
        );
        let (mut agent, _event_rx) = make_agent(
            MockProvider::new((0..compactions).map(|_| summary_response()).collect()),
            &mut history,
        );
        agent.config.post_compaction_instructions = Some(POST_COMPACTION.into());
        agent.carry_from = 1;

        for _ in 0..compactions {
            agent.do_compact(CompactSteer::manual()).await.unwrap();
        }

        let messages = agent.history.as_slice();
        assert_eq!(
            without_stamps(&messages[1..agent.carry_from]),
            without_stamps(&[
                Message {
                    compaction: Some(CompactionMark {
                        len: OWN_SUMMARY_LEN,
                        plugin: None,
                    }),
                    ..summary_response().message
                },
                Message::synthetic(POST_COMPACTION.into()),
            ])
        );
        let expected_tail = if carried.is_empty() {
            vec![Message::synthetic(compaction::continue_message(
                compaction::FALLBACK_RESUME,
                None,
            ))]
        } else {
            carried
        };
        assert_eq!(
            without_stamps(&messages[agent.carry_from..]),
            without_stamps(&expected_tail)
        );
    }

    /// Lands its command once the stop layer has spent the allowance, keyed on
    /// what the layer was asked rather than on how often the loop polls.
    struct InterruptWhenSpent {
        seen: Seen,
        cmd: Mutex<Option<ExtractedCommand>>,
    }

    impl InterruptSource for InterruptWhenSpent {
        fn poll(&self) -> Option<ExtractedCommand> {
            let stops = self
                .seen
                .lock()
                .unwrap()
                .iter()
                .filter(|(slot, _)| *slot == AgentSlot::Stop)
                .count();
            (stops >= MAX_STOP_CONTINUATIONS as usize)
                .then(|| self.cmd.lock().unwrap().take())
                .flatten()
        }
    }

    /// The mock holds exactly two allowances' worth of turns plus the one the
    /// interrupt adds, so a missing reset ends the run early and a missing
    /// bound panics on the request after.
    #[tokio::test]
    async fn interrupt_restores_the_stop_allowance() {
        let allowed = 2 * MAX_STOP_CONTINUATIONS as usize;
        let mut history = History::new(Vec::new());
        let (agent, mut event_rx) = make_agent(
            MockProvider::new(
                (0..allowed + 2)
                    .map(|_| text_response(StopReason::EndTurn))
                    .collect(),
            ),
            &mut history,
        );
        let seen = script(
            &agent.registry,
            answer_only(AgentSlot::Stop, json!({ FIELD_CONTINUE: KEEP_GOING })),
        );
        let mut agent = agent.with_interrupt_source(Arc::new(InterruptWhenSpent {
            seen,
            cmd: Mutex::new(Some(queued_interrupt(vec![AgentInput {
                message: QUEUED_INPUT.into(),
                ..default_input()
            }]))),
        }));

        let reason = agent.run(default_input()).await.unwrap();
        drop(agent);

        assert_eq!(reason, DoneReason::EndTurn);
        assert_continued(&drain_events(&mut event_rx), &history, allowed);
    }
}
