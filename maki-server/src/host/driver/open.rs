//! How a session starts: what its file, its opener and the setup of the host say is settled
//! once, its log tells it, and its driver goes on from there.

use std::collections::HashMap;
use std::mem;
use std::path::PathBuf;
use std::sync::Arc;

use arc_swap::ArcSwap;
use maki_agent::session::{Resumed, StoredSession};
use maki_agent::tools::{LocalTool, LocalTools, QUESTION_TOOL_NAME};
use maki_lua::sanitize_message;
use maki_protocol::{
    ApiError, MessageId, Mode, QuestionMode, SessionConfig, SessionEvent, SessionId, SessionInfo,
    SessionTotals, ToolInfo,
};
use maki_providers::model::Model;
use maki_storage::StateDir;
use maki_storage::id::MakiId;
use maki_storage::sessions::{SESSIONS_DIR, SessionClaim, StoredTokenUsage};
use maki_storage::usage::UsageLog;
use tokio::sync::mpsc::unbounded_channel;

use super::commands::offered;
use super::events::tell_spend;
use super::queue::InHand;
use super::wake::LastRuns;
use super::{Driver, Lifecycle, Plan, Pricing};
use crate::asks::{AskRouter, question_tool};
use crate::host::acks::Acks;
use crate::host::btws::Btws;
use crate::host::hosted::Hosted;
use crate::host::inboxes::Inboxes;
use crate::host::lists::Lists;
use crate::host::log::EventLog;
use crate::host::moves::Moves;
use crate::host::news::News;
use crate::host::opening::Start;
use crate::host::place::Place;
use crate::host::registry::Registration;
use crate::host::rows::Rows;
use crate::host::rules::Rules;
use crate::host::shell::Shells;
use crate::host::{
    LocalHost, SetupRequest, agent_mode, blocking, earlier, mint, opened_history, stored,
    with_plan_file,
};
use crate::persist::{Recorder, Recording, Unpriced, rules_from_stored};
use crate::projection::{Projected, Projection};
use crate::runtime::{RuntimeParams, SessionRuntime};
use crate::services::commands::SessionCommands;
use crate::services::quota::Quotas;
use crate::services::trust;

impl LocalHost {
    /// Starts the session of `resumed`, whatever opened it. `is_on_disk` if the file has it as
    /// it is.
    pub(in crate::host) async fn spawn(
        &self,
        cwd: PathBuf,
        mut resumed: Resumed,
        claim: SessionClaim,
        is_on_disk: bool,
        start: Start,
    ) -> Result<SessionInfo, ApiError> {
        let session = SessionId(resumed.id.to_string());
        let chat = resumed.id.id();
        resumed.history = opened_history(mem::take(&mut resumed.history), chat);
        let mut history_cwd = None;
        let mut lost_plan = None;
        if let Some(stored) = resumed.session.as_mut().map(Arc::make_mut) {
            let ran_in = PathBuf::from(&stored.cwd);
            history_cwd = ran_in.is_absolute().then_some(ran_in);
            stored.set_cwd(cwd.to_string_lossy().into_owned());
            lost_plan = stored::drop_lost_plan(&mut stored.meta);
        }
        let stored = resumed.session.clone();
        let context_cap = start
            .context_window
            .or_else(|| stored.as_ref()?.meta.context_window);
        let picked = start.thinking.or_else(|| {
            let meta = &stored.as_ref()?.meta;
            meta.thinking.filter(|_| meta.thinking_explicit)
        });
        let usage_cwd = Arc::new(ArcSwap::from_pointee(cwd.to_string_lossy().into_owned()));
        let usage = usage_log(&self.params.storage, chat, Arc::clone(&usage_cwd));
        let history = resumed.history.clone();
        let mut setup = self
            .params
            .factory
            .setup(SetupRequest {
                cwd: cwd.clone(),
                resumed,
                mcp_servers: start.mcp_servers,
            })
            .await?;
        setup.model_policy = Arc::clone(&start.model_policy);
        let mut notices = Vec::new();
        if self.params.settings.tells_open_trust {
            let faults = setup.permissions_config.faults.iter();
            notices.extend(faults.map(|fault| sanitize_message(fault)));
        }
        notices.extend(lost_plan);
        match (start.model, &stored) {
            (Some(model), _) => setup.model = model,
            (None, Some(stored)) => {
                let (model, can_wait) = (&mut setup.model, !self.params.is_tui);
                let kept = stored::keep_model(model, stored, &start.model_policy, can_wait);
                notices.extend(kept.await);
            }
            (None, None) => {}
        }
        let configured = setup.defaults;
        setup.defaults.thinking =
            picked.or_else(|| setup.defaults.thinking_for(&setup.model.spec()));
        let meta = stored.as_ref().map(|stored| &stored.meta);
        if let Some(fast) = start.fast.or_else(|| meta.map(|meta| meta.fast)) {
            setup.defaults.fast = fast;
        }
        if let Some(workflow) = start.workflow.or_else(|| meta.map(|meta| meta.workflow)) {
            setup.defaults.workflow = workflow;
        }
        let mode = start
            .mode
            .unwrap_or_else(|| meta.map_or(Mode::Build, stored::mode));
        let mode = with_plan_file(mode, &self.params.storage)?;
        let start_mode = agent_mode(&mode)?;
        let (trust, mut place) = {
            let project = setup.project_config.clone();
            let cwd = cwd.clone();
            let storage = self.params.storage.clone();
            let look = move || (trust::state(&project, &cwd, &storage), Place::at(&cwd));
            blocking(look).await?
        };
        let project_answers = trust::project_answers(&trust);
        if self.params.settings.tells_open_trust {
            notices.extend(trust.open_notice());
        }
        let (raise, raised) = unbounded_channel();
        // With the plugin off no session has the tool, whoever calls it.
        let has_question = setup.registry.has(QUESTION_TOOL_NAME);
        if has_question && matches!(start.policy.questions, QuestionMode::Ask) {
            let tool = question_tool(raise, self.params.lua.clone());
            setup.local_tools = with_tool(&setup.local_tools, QUESTION_TOOL_NAME, tool);
        }
        let commands = SessionCommands::discover(
            self.params.settings.custom_commands,
            cwd.clone(),
            setup.mcp_handle.as_deref(),
        )
        .await;
        let model = setup.model.clone();
        let (defaults, mcp) = (setup.defaults, setup.mcp_handle.as_deref().cloned());
        let models = self.params.models.clone();
        let mut lists = Lists::new(models, mcp, setup.mcp_error.take());
        let settings = &self.params.settings;
        let shells = Shells::new(setup.config.clone(), settings.retained_bytes);
        let quotas = Quotas::new(setup.timeouts);
        let window = setup.model.context_window;
        let context_window = context_cap.map_or(window, |cap| cap.min(window));
        let background = start.policy.background.clone();
        let registry = Arc::clone(&setup.registry);
        let tool_output_lines = setup.tool_output_lines;
        let is_stored = stored.is_some();
        let is_served = settings.folder.is_some();
        // Nobody over a wire gets the rights that somebody else gave the session.
        let restores_rights = self.params.is_tui && !is_served;
        // All of it ahead of the start, or a plugin that hears of the session could work with
        // rights it does not have.
        let permissions = setup.take_up_permissions();
        if let Some(stored) = stored.as_ref().filter(|_| restores_rights) {
            permissions.load_session_rules(rules_from_stored(&stored.meta.session_rules));
            permissions.set_session_yolo(stored.meta.yolo);
        }
        if let Some(on) = start.yolo {
            permissions.set_session_yolo(Some(on));
        }
        let (runtime, events) = SessionRuntime::spawn(RuntimeParams {
            setup,
            policy: start.policy,
            mode: start_mode,
            lua: self.params.lua.clone(),
            connector: self.params.factory.connector(),
            usage: Some(usage),
            ends_without_model: settings.ends_without_model,
        })
        .await;
        // The agent reads the cap of a stored session itself, and no other.
        runtime.cap_context(context_cap);
        let (recorder, unpriced) = Recorder::open(Recording {
            is_lasting: self.params.is_tui || is_served,
            restores_rights,
            claim,
            stored,
            is_on_disk,
            cwd: cwd.clone(),
            model: model.clone(),
            transcript: Arc::clone(runtime.transcript()),
            mailbox: runtime.mailbox().clone(),
            permissions: Arc::clone(&permissions),
            spend: runtime.spend().clone(),
            writer: Arc::clone(&self.writer),
        });
        if self.registry.blanks().remove(&chat) {
            recorder.delete_emptied();
        }
        let settled = recorder.session().filter(|_| is_stored);
        let earlier = match &settled {
            Some(settled) => {
                let mailbox = runtime.mailbox().clone();
                let queued_end = move |call: &str| mailbox.queued_end(call);
                let budget = (!self.params.is_tui).then_some(settings.earlier_bytes);
                earlier::told(settled, &history, &registry, queued_end, budget)
            }
            None => Vec::new(),
        };
        let mut rows = Rows::new(self.params.lua.clone(), registry, tool_output_lines);
        let ui = self.params.lua.clone();
        let ui = ui.and_then(|lua| self.windows(lua, chat));

        let mut log = EventLog::opening(settings);
        let tools = runtime.tool_names().iter();
        let tools = tools.map(|name| ToolInfo { name: name.clone() }).collect();
        log.publish(None, None, SessionEvent::Tools { tools });
        let told_at_open = recorder.told_at_open(&mode);
        let config = SessionConfig {
            model: model.spec(),
            mode,
            thinking: defaults.thinking.map(|thinking| thinking.to_string()),
            thinking_picked: picked.is_some(),
            fast: defaults.fast,
            yolo: permissions.is_yolo(),
            workflow: defaults.workflow,
            context_window: context_cap,
        };
        log.publish(None, None, SessionEvent::Config { config });
        // Ahead of the commands, so a server whose prompts they miss is heard of again.
        lists.tell(&mut log);
        let offered = offered(&commands, ui.as_ref());
        log.publish(None, None, SessionEvent::Commands { commands: offered });
        place.tell(&mut log);
        let messages = earlier::committed(history);
        let last_message = messages.last().map(|committed| committed.id.clone());
        if !messages.is_empty() {
            let reset = SessionEvent::HistoryReset {
                keep_through: None,
                messages,
            };
            log.publish(None, None, reset);
        }
        rows.ask_moved(&earlier);
        for Projected { origin, event } in earlier {
            log.publish(origin, None, event);
        }
        for event in told_at_open {
            log.publish(None, None, event);
        }
        let mut spent = SessionTotals::default();
        let mut pricing = None;
        // Let go of behind this, or the first change of the session would copy it.
        if let Some(stored) = settled {
            spent = spent_before(&stored);
            pricing = price_later(&stored, unpriced);
            // Spent before, so it rides a `Usage` whose turn spent nothing, and the view
            // shows it from the first event.
            let usage = SessionEvent::Usage {
                message: last_message.unwrap_or_else(|| MessageId(mint())),
                model: stored.model.clone(),
                turn: SessionTotals::default(),
                totals: spent.clone(),
                // A session that never measured its context stores 0.
                context_size: Some(stored.meta.context_size).filter(|&size| size > 0),
                context_window,
                stop_reason: None,
            };
            log.publish(None, None, usage);
        }

        let (requests, inbox) = unbounded_channel();
        let registration = Registration {
            registry: Arc::downgrade(&self.registry),
            requests: requests.downgrade(),
        };
        let hosted = Hosted {
            name: session.clone(),
            cwd: cwd.clone(),
            history_cwd,
            requests,
            model_policy: start.model_policy,
            plans: start.plans,
            trust: Arc::new(trust),
            sends: Arc::default(),
            recorder: recorder.downgrade(),
            passing: runtime.passing(),
        };
        let info = self.session_info(session.clone(), &hosted);
        // Before the driver runs, so even one that ends at once finds its
        // entry to remove.
        self.registry.sessions().insert(chat, hosted);
        let mut driver = Driver {
            session,
            cwd,
            place,
            log,
            lua: self.params.lua.clone(),
            ui,
            news: News::default(),
            projection: Projection::new(mint as fn() -> String, spent.clone()),
            rows,
            router: AskRouter::new(runtime.answer_tx().clone(), settings.unattended_asks),
            canceller: runtime.canceller(),
            hand: InHand::new(runtime.steering()),
            kept_model: runtime.kept_model(),
            connection: runtime.connection(),
            spend: runtime.spend().clone(),
            lifecycle: Lifecycle::Running(Box::new(runtime)),
            events,
            events_ended: false,
            settled: spent,
            pricing,
            configured,
            notices: Some(notices),
            commands,
            lists,
            btws: Btws::default(),
            moves: Moves::default(),
            rules: Rules::new(permissions, registration.saved_rules()),
            shells,
            quotas,
            plan: Plan::new(!is_served),
            storage: self.params.storage.clone(),
            usage_cwd: self.params.is_tui.then_some(usage_cwd),
            project_answers,
            saves: recorder.hear_writer(),
            recorder,
            raised,
            requests: inbox,
            requests_ended: false,
            registration,
            acks: Acks::default(),
            draft_acks: Acks::default(),
            inboxes: Inboxes::default(),
            background,
            input_ended: false,
            last: LastRuns::default(),
            ends_left: settings.ends_left,
            is_left: false,
            end_reason: None,
            closers: Vec::new(),
        };
        // A result can wait from before, as over a reload. The first catch-up says so, or
        // a client would take the session for idle until the next event.
        driver.tell_wakes();
        tell_spend(&driver.recorder, &mut driver.log);
        if let Some(ui) = &driver.ui {
            ui.tell_lists(&mut driver.log);
            // As it opens the session is no news for plugins.
            let mut news = News::default();
            news.tell(&driver, true, |_| {});
            driver.news = news;
        }
        driver.recorder.opened(&driver.log.view);
        driver.log.opened();
        tokio::spawn(driver.run());
        Ok(info)
    }
}

/// What `stored`, as its recorder settled it, spent before this open.
fn spent_before(stored: &StoredSession) -> SessionTotals {
    let sum = |price: fn(&StoredTokenUsage) -> Option<f64>| {
        let rows = stored.usage_by_spec().values();
        rows.filter_map(price).reduce(|a, b| a + b)
    };
    SessionTotals {
        usage: stored.token_usage.into(),
        cost: sum(|row| row.cost),
        list_cost: sum(|row| row.subsidised_list_cost.or(row.cost)),
    }
}

/// The `unpriced` rows of `stored` wait for the catalog, which the open does not. One no
/// provider serves any more is left out: its cost stays unknown rather than priced at another
/// model's rates.
fn price_later(stored: &StoredSession, unpriced: Unpriced) -> Option<Pricing> {
    let (fast, is_due) = (stored.meta.fast, !unpriced.is_empty());
    let cost = async move {
        let mut priced = Vec::new();
        for (spec, usage) in unpriced {
            let recorded = Model::from_spec_or_warm_catalog(&spec).await.ok();
            let cost = recorded.and_then(|model| model.list_cost(&usage, fast));
            priced.extend(cost.map(|cost| (spec, cost)));
        }
        priced
    };
    is_due.then(|| Pricing {
        model: stored.model.clone(),
        cost: Box::pin(cost),
    })
}

/// The usage ledger of the session `id`, beside its file. It names each round's
/// project by what `cwd` holds then.
fn usage_log(storage: &StateDir, id: MakiId, cwd: Arc<ArcSwap<String>>) -> Arc<UsageLog> {
    Arc::new(UsageLog::new(storage.path().join(SESSIONS_DIR), id, cwd))
}

fn with_tool(tools: &LocalTools, name: &str, tool: LocalTool) -> LocalTools {
    let mut tools = HashMap::clone(tools);
    tools.insert(name.to_owned(), tool);
    Arc::new(tools)
}

#[cfg(test)]
mod tests {
    use test_case::test_case;

    use super::*;

    const RESTORED_INPUT: u64 = 1234;
    const RESTORED_COST: f64 = 0.5;
    const CURATED_MODEL: &str = "anthropic/claude-sonnet-4-5";
    const OTHER_MODEL: &str = "scripted/recorded-model";
    const FOLDER: &str = "/project";

    /// The open never waits on the catalog. What it could not price opens
    /// unpriced, and its price follows if a provider still serves the model.
    #[test_case(true ; "priced")]
    #[test_case(false ; "unknown_until_the_catalog_is_warm")]
    fn carried_spend_is_priced_at_once_only_where_it_can_be(is_priced: bool) {
        let mut stored = StoredSession::new(OTHER_MODEL, FOLDER);
        stored.token_usage.input = RESTORED_INPUT;
        let cost = is_priced.then_some(RESTORED_COST);
        let row = stored.token_usage.billed(cost);
        stored.usage_by_spec_mut().insert(OTHER_MODEL.into(), row);
        let unpriced = match is_priced {
            true => Vec::new(),
            false => vec![(OTHER_MODEL.into(), stored.token_usage)],
        };

        let spent = spent_before(&stored);

        assert_eq!(price_later(&stored, unpriced).is_none(), is_priced);
        assert_eq!(spent.usage.input, RESTORED_INPUT);
        assert_eq!(spent.cost, cost);
    }

    /// A flat subscription bills nothing, and a client shows what it saved.
    #[test]
    fn carried_spend_keeps_the_list_price_of_a_subscription() {
        let mut stored = StoredSession::new(OTHER_MODEL, FOLDER);
        for (model, cost, list) in [
            (OTHER_MODEL, 0.0, Some(RESTORED_COST)),
            (CURATED_MODEL, RESTORED_COST, None),
        ] {
            let row = StoredTokenUsage {
                cost: Some(cost),
                subsidised_list_cost: list,
                ..StoredTokenUsage::default()
            };
            stored.usage_by_spec_mut().insert(model.into(), row);
        }

        let totals = spent_before(&stored);

        assert_eq!(totals.cost, Some(RESTORED_COST));
        assert_eq!(totals.list_cost, Some(2.0 * RESTORED_COST));
    }
}
