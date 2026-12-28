#[cfg(all(feature = "sandbox", target_os = "linux"))]
use std::path::Path;
use std::sync::Arc;
#[cfg(all(feature = "sandbox", target_os = "linux"))]
use std::sync::atomic::Ordering;

use maki_agent::agent::{self, AgentHooks};
use maki_agent::mcp::McpHandle;
use maki_agent::mcp::config::McpServerStatus;
use maki_agent::prompt::ResolvedPrompts;
use maki_agent::session::Resumed;
use maki_agent::template;
use maki_agent::template::Vars;
use maki_agent::tools::{BackgroundFor, RequestTools, ToolAudience, ToolRegistry};
use maki_agent::{
    Agent, AgentEvent, AgentInput, AgentParams, AgentRunParams, AgentSeed, CancelMap, CancelToken,
    DoneReason, Envelope, EventSender, History, HostPrompt, Instructions, McpCommand,
    RunContextBuilder, RunLedger, RunTotals, SessionMailbox, SharedMessages,
};
use maki_lua::EventHandle;
use maki_providers::{AgentError, ContextGauge};
use maki_storage::blocking;
use maki_storage::usage::UsageLog;
use tokio::sync::Mutex;
use tokio::sync::mpsc::{Receiver, UnboundedReceiver, UnboundedSender};
use tracing::error;

use super::run_cancels::RunCancels;
use super::shared_queue::{self, Compaction, QueueReceiver, QueueRun};

/// The loop's side of everything it shares with its `AgentHandles`.
pub(super) struct LoopEnds {
    pub(super) shared_history: SharedMessages,
    pub(super) agent_tx: UnboundedSender<Envelope>,
    pub(super) answer_rx: UnboundedReceiver<String>,
    pub(super) queue: Arc<QueueReceiver>,
    pub(super) notify_rx: Receiver<()>,
    pub(super) cancels: Arc<RunCancels>,
    pub(super) mailbox: SessionMailbox,
    pub(super) subagent_cancels: Arc<CancelMap<String>>,
}

pub(super) struct AgentLoop {
    /// The registry only holds the seed weakly, so plugins can reach it for
    /// exactly as long as this loop lives.
    seed: Arc<AgentSeed>,
    vars: Vars,
    instructions: Instructions,
    history: History,
    /// Owned beside `history` because it describes that transcript and outlives
    /// every run over it, so the provider's own counts pile up between turns.
    gauge: ContextGauge,
    cancels: Arc<RunCancels>,
    agent_tx: UnboundedSender<Envelope>,
    answer_rx: Arc<Mutex<UnboundedReceiver<String>>>,
    queue: Arc<QueueReceiver>,
    notify_rx: Receiver<()>,
    mailbox: SessionMailbox,
    lua_handle: EventHandle,
    subagent_cancels: Arc<CancelMap<String>>,
    host_prompt: Arc<HostPrompt>,
    usage: Option<Arc<UsageLog>>,
}

impl AgentLoop {
    pub(super) fn new(
        seed: AgentSeed,
        resumed: Resumed,
        LoopEnds {
            shared_history,
            agent_tx,
            answer_rx,
            queue,
            notify_rx,
            cancels,
            mailbox,
            subagent_cancels,
        }: LoopEnds,
        lua_handle: EventHandle,
        host_prompt: Arc<HostPrompt>,
        usage: Option<Arc<UsageLog>>,
    ) -> Self {
        let seed = mailbox.publish_seed(seed);
        Self {
            seed,
            vars: Vars::default(),
            instructions: Instructions::default(),
            history: History::restored(resumed.history)
                .with_frame(resumed.frame)
                .with_mirror(shared_history),
            gauge: ContextGauge::restored(resumed.context_size),
            cancels,
            agent_tx,
            answer_rx: Arc::new(Mutex::new(answer_rx)),
            queue,
            notify_rx,
            mailbox,
            lua_handle,
            subagent_cancels,
            host_prompt,
            usage,
        }
    }

    pub(super) async fn run(mut self) {
        if !self.initialize().await {
            return;
        }

        while self.notify_rx.recv().await.is_some() {
            let mut last_run_id = None;
            while let Some(mut run) = self.queue.pop_run() {
                let Some(run_id) = run.drop_cancelled(self.cancels.min_run_id()) else {
                    continue;
                };
                last_run_id = Some(run_id);
                self.process_run(run, run_id).await;
            }
            if let Some(run_id) = last_run_id {
                let event_tx = EventSender::new(self.agent_tx.clone(), run_id);
                self.queue
                    .publish_if_empty(|| event_tx.try_send(AgentEvent::QueueDrained));
            }
        }
    }

    async fn process_run(&mut self, run: QueueRun, run_id: u64) {
        let live = self.cancels.start(run_id);
        let ledger = Arc::new(RunLedger::default().with_usage(self.usage.clone()));
        let result = self.dispatch_run(run, run_id, live.token(), &ledger).await;
        // A `tool_use_id` only names work inside the run that issued the call,
        // so the run ending is what stops whatever still hangs off one, rather
        // than a group emptying out.
        self.subagent_cancels.cancel_all();

        // A cancel arrives here as `Ok`, since esc is what the user asked for.
        // As an error it would draw a second "Cancelled." bubble under the one
        // the app already drew, leave the status bar red and fail the exit
        // under `--exit-on-done`.
        if let Err(e) = result {
            self.emit_error(run_id, e, ledger.totals());
        }
    }

    async fn dispatch_run(
        &mut self,
        run: QueueRun,
        run_id: u64,
        cancel: &CancelToken,
        ledger: &Arc<RunLedger>,
    ) -> Result<(), AgentError> {
        let event_tx = EventSender::new(self.agent_tx.clone(), run_id);
        let _ = event_tx.send(AgentEvent::RunStarted {
            origin: run.origin(run_id),
        });
        match run {
            QueueRun::Compact(compaction) => {
                self.do_compact(&event_tx, compaction, cancel, ledger)
                    .await?;
            }
            QueueRun::Messages(messages) => {
                let inputs = messages
                    .into_iter()
                    .map(|queued| {
                        if !queued.displayed {
                            let _ = event_tx.send(AgentEvent::QueueItemConsumed {
                                text: queued.text,
                                images: queued.input.images.clone(),
                            });
                        }
                        queued.input
                    })
                    .collect();
                if let Some(input) = shared_queue::merge_inputs(inputs) {
                    self.do_agent_run(input, event_tx, cancel, ledger).await?;
                }
            }
        }
        Ok(())
    }

    /// Startup belongs to the loop, not to any run, so it watches teardown. Esc
    /// only means the user gave up on a prompt, and ending the loop over that
    /// would leave the session on screen with nothing to serve it.
    async fn initialize(&mut self) -> bool {
        let teardown = self.cancels.teardown().clone();
        self.vars = template::env_vars();
        self.reload_instructions().await;
        if teardown.is_cancelled() {
            return false;
        }

        if let Some(ref mcp) = self.seed.mcp {
            // The queue is drained right after this, and a prompt typed during
            // startup must still carry the MCP tools.
            if teardown.race(mcp.ready()).await.is_err() {
                return false;
            }
            spawn_oauth_for_needs_auth(mcp);
        }
        !teardown.is_cancelled()
    }

    /// What a run would start with now. Every run and `/compact` take it from
    /// here, so the frame a compaction leaves behind is the one the next run
    /// keeps, not a near copy that costs it the cache.
    async fn context_builder(&mut self) -> (RunContextBuilder, Arc<ResolvedPrompts>) {
        let old_cwd = self.vars.apply("{cwd}").into_owned();
        self.vars = template::env_vars();
        if *self.vars.apply("{cwd}") != old_cwd {
            self.reload_instructions().await;
        }
        let prompt_slots = Arc::new(
            self.lua_handle
                .collect_prompt_slots(Some(self.seed.session_id.as_str()))
                .await,
        );
        let has_mcp = self.seed.mcp.is_some();
        let spec = Arc::new((
            self.prompt_vars(),
            self.instructions.text.clone(),
            Arc::clone(&prompt_slots),
            self.seed.config_with_sandbox(),
            Arc::clone(&self.host_prompt),
        ));
        let context: RunContextBuilder = Arc::new(move |model, workflow| {
            let (spec, model) = (Arc::clone(&spec), model.clone());
            Box::pin(async move {
                let (vars, instructions, slots, config, host_prompt) = &*spec;
                let tools = RequestTools::build(
                    ToolRegistry::global(),
                    vars,
                    &model,
                    config,
                    &[],
                    workflow,
                    has_mcp,
                )
                .await;
                host_prompt.context(vars, instructions, slots, &model, tools)
            })
        });
        (context, prompt_slots)
    }

    async fn do_compact(
        &mut self,
        event_tx: &EventSender,
        compaction: Compaction,
        cancel: &CancelToken,
        ledger: &RunLedger,
    ) -> Result<DoneReason, AgentError> {
        let (context, _) = self.context_builder().await;
        let slot = self.seed.model_slot.load();
        let (provider, model) = agent::resolve_compaction_model(
            &slot.provider,
            &slot.model,
            self.seed.timeouts,
            &self.seed.model_policy,
        )
        .await;
        let hooks = AgentHooks {
            registry: ToolRegistry::global(),
            session_id: Some(&self.seed.session_id),
            task_id: None,
            model: &slot.model,
            cancel,
            context_size: self.gauge.size(),
        };
        agent::compact(
            &*provider,
            &model,
            &*slot.provider,
            &mut self.history,
            &mut self.gauge,
            &context,
            compaction.workflow,
            self.seed.mcp.as_ref(),
            event_tx,
            &hooks,
            &self.seed.config_with_sandbox(),
            compaction.trigger,
            Some(&self.mailbox),
            self.seed.timeouts.retry,
            ledger,
        )
        .await
    }

    async fn do_agent_run(
        &mut self,
        mut input: AgentInput,
        event_tx: EventSender,
        cancel: &CancelToken,
        ledger: &Arc<RunLedger>,
    ) -> Result<DoneReason, AgentError> {
        let (context, prompt_slots) = self.context_builder().await;

        if let Some(ref prompt_ref) = input.prompt {
            let mcp = self.seed.mcp.as_deref();
            input
                .preamble
                .extend(McpHandle::prompt_preamble(mcp, prompt_ref).await?);
        }

        // Read after the awaits above, not before: a switch can land while the
        // run is still starting up, and the frame and the request both have to
        // name the model that is current now.
        let slot = self.seed.model_slot.load();

        #[expect(
            clippy::disallowed_methods,
            reason = "runs on a tokio worker, which has a parker of its own"
        )]
        while self.answer_rx.lock().await.try_recv().is_ok() {}

        let mut agent = Agent::new(
            AgentParams {
                provider: Arc::clone(&slot.provider),
                model: slot.model.clone(),
                config: self.seed.config_with_sandbox(),
                tool_output_lines: self.seed.tool_output_lines,
                permissions: Arc::clone(&self.seed.permissions),
                session_id: Some(self.seed.session_id.clone()),
                background_for: BackgroundFor::None,
                task_id: None,
                mailbox: Some(self.mailbox.clone()),
                timeouts: self.seed.timeouts,
                file_access: Arc::clone(&self.seed.file_access),
                prompt_slots: Arc::clone(&prompt_slots),
                subagent_cancels: Arc::clone(&self.subagent_cancels),
                ledger: Arc::clone(ledger),
                audience: ToolAudience::MAIN,
                model_policy: Arc::clone(&self.seed.model_policy),
            },
            AgentRunParams {
                history: &mut self.history,
                gauge: &mut self.gauge,
                event_tx,
                context,
            },
        )
        .with_loaded_instructions(
            self.instructions.loaded.clone(),
            self.instructions.files.clone(),
        )
        .with_user_response_rx(Arc::clone(&self.answer_rx))
        .with_reauth(true)
        .with_interrupt_source(Arc::clone(&self.queue) as Arc<dyn maki_agent::InterruptSource>)
        .with_cancel(cancel.clone())
        .with_model_sync(Arc::clone(&self.seed.model_slot))
        .with_mcp(self.seed.mcp.clone());

        let result = agent.run(input).await;
        drop(agent);
        result
    }

    async fn reload_instructions(&mut self) {
        let host_cwd = self.vars.apply("{cwd}").into_owned();
        let display_cwd = self.sandbox_cwd();
        let config = self.seed.config.instructions.clone();
        self.instructions = blocking(move || {
            agent::load_instructions_display(&host_cwd, &config, display_cwd.as_deref())
        })
        .await;
        // Background sessions started from the seed read its list, so it has
        // to follow every reload, the startup one included.
        self.seed
            .instruction_files
            .store(Arc::clone(&self.instructions.files));
    }

    /// Vars for prompt assembly: when the sandbox is active, `{cwd}` points at
    /// the workspace path the filesystem tools actually operate on.
    fn prompt_vars(&self) -> template::Vars {
        match self.sandbox_cwd() {
            Some(cwd) => self.vars.clone().set("{cwd}", cwd),
            None => self.vars.clone(),
        }
    }

    #[cfg(all(feature = "sandbox", target_os = "linux"))]
    fn sandbox_cwd(&self) -> Option<String> {
        if !self.seed.sandbox_enabled.load(Ordering::Relaxed) {
            return None;
        }
        let host_cwd = self.vars.apply("{cwd}").into_owned();
        let workspace_name = Path::new(&host_cwd)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        Some(format!("/home/maki/workspace/{workspace_name}"))
    }

    #[cfg(not(all(feature = "sandbox", target_os = "linux")))]
    fn sandbox_cwd(&self) -> Option<String> {
        None
    }

    fn emit_error(&self, run_id: u64, error: AgentError, totals: RunTotals) {
        error!(error = %error, "agent error");
        let event_tx = EventSender::new(self.agent_tx.clone(), run_id);
        let _ = event_tx.send(AgentEvent::error(&error, totals));
    }
}

fn spawn_oauth_for_needs_auth(handle: &McpHandle) {
    let snapshot = handle.reader().load().clone();
    for info in snapshot.infos.iter() {
        let McpServerStatus::NeedsAuth { ref url } = info.status else {
            continue;
        };
        let Some(ref server_url) = info.url else {
            continue;
        };
        let handle = handle.clone();
        let server_name = info.name.clone();
        let server_url = server_url.clone();
        let www_auth = url.clone();
        let oauth = info.oauth.clone();
        let ca_file = info.ca_file.clone();
        tokio::spawn(async move {
            let storage = match maki_storage::StateDir::resolve() {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!(server = %server_name, error = %e, "cannot resolve storage for OAuth");
                    return;
                }
            };
            if let Err(e) = maki_agent::mcp::oauth::authenticate(
                &server_name,
                &server_url,
                www_auth.as_deref(),
                &storage,
                maki_agent::mcp::oauth::Interaction::Background,
                oauth,
                ca_file.as_deref(),
            )
            .await
            {
                tracing::warn!(server = %server_name, error = %e, "background OAuth failed");
                return;
            }
            handle.send(McpCommand::Reconnect {
                server: server_name.clone(),
            });
            tracing::info!(server = %server_name, "MCP server authenticated via OAuth");
        });
    }
}
