use std::path::{Path, PathBuf};
use std::sync::Arc;

use maki_config::Effect;
use maki_providers::{Model, RequestOptions, ThinkingConfig, TokenUsage, settle_session};
use maki_storage::StateDir;
use maki_storage::sessions::{StoredEffect, StoredMode, StoredRule, StoredThinking};

use crate::AppSession;

use super::mode::{Mode, PlanState};

/// What the session asks for, spelled as its host does, whether the model can do it or not.
#[derive(Clone)]
pub(crate) struct Asked {
    pub(crate) model: String,
    pub(crate) thinking: Option<String>,
    pub(crate) fast: bool,
}

pub(crate) struct SessionState {
    /// The session as its host stores it, see [`App::refresh`](super::App::refresh).
    /// Before a host has it, as it was opened.
    pub session: Arc<AppSession>,
    pub model: Model,
    pub token_usage: TokenUsage,
    /// What the session has billed so far: the restored total plus every turn
    /// since. Kept running, because re-deriving it from the counters would
    /// re-price history at today's rates. `None` while nothing was priced.
    pub cost: Option<f64>,
    /// Sum of what subsidised turns in this session would have cost at the
    /// provider's published list price: the total restored from the session
    /// file plus every subsidised turn since. `None` until a subsidised turn
    /// lands; unaffected by ordinary, per-token-billed turns.
    pub subsidised_list_cost: Option<f64>,
    pub context_size: u32,
    /// This session's context window cap. `None` means the model's own
    /// window applies.
    pub context_window: Option<u32>,
    /// The model as the catalog has it, under any cap, which the host
    /// connects and caps itself.
    catalog_model: Model,
    pub mode: Mode,
    pub plan: PlanState,
    pub warnings: Vec<String>,
    /// The word of the host, under what the tab changed since.
    pub(crate) asked: Asked,
    /// What the model makes of the level in `asked`.
    pub thinking: ThinkingConfig,
    /// Somebody picked the level, so in a session that starts from this one it follows no
    /// config either.
    pub thinking_explicit: bool,
    /// What we actually bill and send.
    pub fast: bool,
    pub workflow: bool,
    #[cfg(test)]
    is_touched: bool,
}

const PLAN_FILE_MISSING_WARNING: &str = "Plan file was deleted \u{2014} started a new plan";

impl Asked {
    /// A level this build cannot read is none.
    fn level(&self) -> ThinkingConfig {
        let setting = self.thinking.as_deref();
        let level = setting.and_then(|setting| StoredThinking::parse_setting(setting).ok());
        level.into()
    }

    fn on(&self, model: &Model) -> RequestOptions {
        let options = RequestOptions {
            thinking: self.level(),
            fast: self.fast,
            ..Default::default()
        };
        options.clamped(model)
    }
}

impl SessionState {
    /// The caller already resolved this model against the policy and the
    /// provider. Deciding again here is exactly how the app and the agent used
    /// to drift apart, so this adopts what it is handed, and the host is told the
    /// same.
    pub fn from_session(mut session: AppSession, model: &Model, storage: &StateDir) -> Self {
        let catalog_model = model.clone();
        let context_window = session.meta.context_window;
        let model = model
            .capped_context(context_window)
            .unwrap_or_else(|| model.clone());

        let mode = match session.meta.mode {
            Some(StoredMode::Plan) => Mode::Plan,
            _ => Mode::Build,
        };

        let mut warnings = Vec::new();

        let mut plan = match &session.meta.plan_path {
            Some(p) if Path::new(p).exists() => {
                if session.meta.plan_written {
                    PlanState::Ready {
                        path: PathBuf::from(p),
                        revision: None,
                    }
                } else {
                    PlanState::Drafting(PathBuf::from(p))
                }
            }
            Some(_) => {
                warnings.push(PLAN_FILE_MISSING_WARNING.into());
                PlanState::None
            }
            None => PlanState::None,
        };

        if mode == Mode::Plan {
            plan.allocate_path(storage);
        }
        // The host goes on from the plan file the session names, which can be gone.
        session.meta.plan_path = plan.path().map(|path| path.to_string_lossy().into_owned());
        session.meta.plan_written = plan.is_ready();

        // Saved model may differ from the live one (updated, removed, etc), so
        // reconcile before anyone reads the toggles or prices history with them.
        let asked = Asked {
            model: model.spec(),
            thinking: session.meta.thinking.map(|level| level.to_string()),
            fast: session.meta.fast && model.may_have_fast(),
        };
        let RequestOptions { thinking, fast, .. } = asked.on(&model);
        let token_usage = session.token_usage;
        // The host settles the rows it stores.
        let mut rows = session.usage_by_spec().clone();
        let cost = settle_session(&token_usage, &mut rows, &model, fast);
        // Unlike `cost` there is nothing to settle: the list price was
        // recorded per turn and never moves, so resuming just adds the rows
        // back up. Without it a resumed subsidised session reads `$0.000`
        // with no reference figure until the next turn lands.
        let subsidised_list_cost = session
            .usage_by_spec()
            .values()
            .filter_map(|usage| usage.subsidised_list_cost)
            .reduce(|total, cost| total + cost);
        let context_size = session.meta.context_size;

        Self {
            asked,
            thinking,
            thinking_explicit: session.meta.thinking_explicit,
            fast,
            workflow: session.meta.workflow,
            session: Arc::new(session),
            model,
            context_window,
            catalog_model,
            token_usage,
            cost,
            subsidised_list_cost,
            context_size,
            mode,
            plan,
            warnings,
            #[cfg(test)]
            is_touched: false,
        }
    }

    /// For a test that has no host. In production only that changes the session.
    #[cfg(test)]
    pub fn session_mut(&mut self) -> &mut AppSession {
        self.is_touched = true;
        Arc::make_mut(&mut self.session)
    }

    #[cfg(test)]
    pub(super) fn take_touched(&mut self) -> bool {
        std::mem::take(&mut self.is_touched)
    }

    /// The user asked for fast mode, and the model list that says whether the model has it
    /// is still loading.
    pub fn pending_fast(&self) -> bool {
        self.asked.fast && self.model.fast_pending()
    }

    /// What a session that starts from this one gets, whether or not the model can honour
    /// it yet.
    pub fn fast_intent(&self) -> bool {
        self.fast || self.pending_fast()
    }

    /// The same for the level.
    pub fn thinking_intent(&self) -> ThinkingConfig {
        match self.model.supports_thinking() {
            true => self.thinking,
            false => self.asked.level(),
        }
    }

    /// The model's own window, before any session cap.
    pub fn catalog_context_window(&self) -> u32 {
        self.catalog_model.context_window
    }

    pub fn catalog_model(&self) -> &Model {
        &self.catalog_model
    }

    pub(crate) fn ask(&mut self, asked: Asked) {
        self.asked = asked;
        self.settle();
    }

    /// The badge, the cost line and the request all read the same gate, so none of
    /// them can advertise a mode this model lacks, or miss one it demands.
    fn settle(&mut self) {
        let RequestOptions { thinking, fast, .. } = self.asked.on(&self.model);
        self.thinking = thinking;
        self.fast = fast;
    }

    /// Also for the model the session has, once more is known of it.
    pub fn update_model(&mut self, model: &Model) {
        if model.spec() != self.model.spec() {
            self.asked.model = model.spec();
        }
        self.catalog_model = model.clone();
        self.model = model
            .capped_context(self.context_window)
            .unwrap_or_else(|| model.clone());
        self.settle();
    }

    /// What the host of the session measures against. Under a cap that says nothing of
    /// the model's own.
    pub fn take_window(&mut self, window: u32) {
        self.model.context_window = window;
        if self.context_window.is_none_or(|cap| window < cap) {
            self.catalog_model.context_window = window;
        }
    }
}

impl From<Mode> for StoredMode {
    fn from(mode: Mode) -> Self {
        match mode {
            Mode::Build => StoredMode::Build,
            Mode::Plan => StoredMode::Plan,
        }
    }
}

/// Migrate old stored tool key formats to `ToolKey`.
/// Handles `"mcp:server__tool"` (pre-PR1 format) -> `McpTool`.
/// All other formats go through `ToolKey::parse` (current format: `server.tool`).
fn migrate_stored_tool_key(s: &str) -> Option<maki_config::ToolKey> {
    // Pre-PR1 format: "mcp:server__tool" — rewrite to new format and parse.
    if let Some(rest) = s.strip_prefix("mcp:")
        && let Some((server, tool)) = rest.split_once("__")
    {
        let new_form = format!("{server}.{tool}");
        return maki_config::ToolKey::parse(&new_form)
            .map_err(|e| tracing::warn!(key = s, error = %e, "malformed stored tool key: skipping"))
            .ok();
    }
    match maki_config::ToolKey::parse(s) {
        Ok(key) => Some(key),
        Err(e) => {
            tracing::error!(key = s, error = %e, "malformed stored tool key: rule DROPPED; a deny rule may have been lost");
            None
        }
    }
}

pub(crate) fn stored_to_rules(stored: &[StoredRule]) -> Vec<maki_config::PermissionRule> {
    stored
        .iter()
        .filter_map(|r| {
            let tool = match migrate_stored_tool_key(&r.tool) {
                Some(t) => t,
                None => {
                    if matches!(r.effect, StoredEffect::Deny) {
                        tracing::error!(
                            key = %r.tool,
                            "SECURITY: stored DENY rule dropped: tool may now be accessible. \
                             Re-add this rule manually in permissions.toml"
                        );
                    }
                    return None;
                }
            };
            let effect = match r.effect {
                StoredEffect::Allow => Effect::Allow,
                StoredEffect::Deny => Effect::Deny,
            };
            Some(maki_config::PermissionRule {
                tool,
                scope: r.scope.clone(),
                effect,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::components::{TEST_CONTEXT_WINDOW, test_model, test_pricing};
    use maki_providers::model::FastSupport;
    use maki_providers::{FastPricing, ModelPricing, ThinkingSupport};
    use maki_storage::sessions::Effort;
    use test_case::test_case;

    const RECORDED_COST: f64 = 0.42;
    /// What a subsidised turn would have billed; the turn itself billed `$0`.
    const RECORDED_LIST_COST: f64 = 1.75;
    /// A round million, so a per-million rate reads straight off the bill.
    const MILLION_INPUT: TokenUsage = TokenUsage {
        input: 1_000_000,
        output: 0,
        cache_creation: 0,
        cache_read: 0,
        cost: None,
    };
    /// [`MILLION_INPUT`] at `test_pricing`'s standard input rate.
    const LIST_PRICE: f64 = 3.0;
    /// Twice the standard rate, so a resume that ignores `fast` bills half.
    const FAST_INPUT_RATE: f64 = 6.0;
    const UNRESOLVABLE_MODEL: &str = "a-model-no-table-has-ever-heard-of";
    const FAST_FLAG_LOST: &str = "the model has fast pricing, so the flag must survive as stored";
    const THINKING_NOT_LIFTED: &str =
        "a model that requires thinking must not show, or send, thinking off";
    const USAGE_REATTRIBUTED: &str =
        "usage earned under another model must stay keyed to it, not move onto the adopted one";

    fn resumed(session: AppSession, model: &Model) -> SessionState {
        let tmp = tempfile::tempdir().unwrap();
        let storage = StateDir::from_path(tmp.path().to_path_buf());
        SessionState::from_session(session, model, &storage)
    }

    /// An old session: counters, no per-model breakdown.
    fn session_with_counters() -> AppSession {
        let mut session = AppSession::new("test-model", "/tmp");
        session.token_usage = MILLION_INPUT;
        session
    }

    fn make_plan_session(mode: Option<StoredMode>, plan_path: Option<String>) -> AppSession {
        let mut session = AppSession::new("test-model", "/tmp");
        session.meta.mode = mode;
        session.meta.plan_path = plan_path;
        session
    }

    /// A resumed session opens on the bill it ran up, not on its counters
    /// re-priced with whatever model is selected now. The model that recorded
    /// this one prices to nothing, so only the recorded cost can answer.
    #[test]
    fn resumed_session_opens_on_the_cost_its_turns_recorded() {
        let mut session = session_with_counters();
        session.add_model_usage(
            UNRESOLVABLE_MODEL,
            "anthropic",
            session.token_usage.billed(Some(RECORDED_COST)),
        );
        let state = resumed(session, &test_model());
        assert_eq!(state.cost, Some(RECORDED_COST));
    }

    /// The list price is written per model and never re-derived, so a resumed
    /// subsidised session has to add the stored rows back up. Dropping it left
    /// the status bar on a bare `$0.000` until the next turn landed.
    #[test]
    fn resumed_session_restores_the_recorded_list_price() {
        let mut session = session_with_counters();
        session.add_model_usage(
            UNRESOLVABLE_MODEL,
            "anthropic",
            session
                .token_usage
                .billed_with_subsidised_list_cost(Some(0.0), Some(RECORDED_LIST_COST)),
        );
        let state = resumed(session, &test_model());
        assert_eq!(state.subsidised_list_cost, Some(RECORDED_LIST_COST));
    }

    /// Nothing subsidised ever ran, so there is no reference figure to show
    /// and the status bar must not invent one.
    #[test]
    fn resumed_metered_session_has_no_list_price() {
        let mut session = session_with_counters();
        session.add_model_usage(
            UNRESOLVABLE_MODEL,
            "anthropic",
            session.token_usage.billed(Some(RECORDED_COST)),
        );
        assert_eq!(resumed(session, &test_model()).subsidised_list_cost, None);
    }

    /// Older sessions kept counters only, and those are priced with the
    /// session's own clamped `fast` flag. A hardcoded `false` would open a
    /// resumed fast session on half its bill.
    #[test_case(false => Some(LIST_PRICE)     ; "standard_rates")]
    #[test_case(true  => Some(FAST_INPUT_RATE) ; "fast_rates")]
    fn resume_without_a_breakdown_prices_the_counters(fast: bool) -> Option<f64> {
        let mut session = session_with_counters();
        session.meta.fast = fast;
        let model = Model {
            pricing: ModelPricing {
                fast: Some(FastPricing {
                    input: FAST_INPUT_RATE,
                    output: test_pricing().output,
                }),
                ..test_pricing()
            },
            ..test_model()
        };

        let state = resumed(session, &model);

        assert_eq!(state.fast, fast, "{FAST_FLAG_LOST}");
        state.cost
    }

    #[test_case(FastSupport::Pending, false, true ; "pending_preserves_saved_intent")]
    #[test_case(FastSupport::Supported, true, false ; "supported_restores_fast")]
    #[test_case(FastSupport::Unsupported, false, false ; "unsupported_clears_saved_intent")]
    fn resume_fast_support(support: FastSupport, fast: bool, pending: bool) {
        let mut session = session_with_counters();
        session.meta.fast = true;
        let mut model = test_model();
        model.supports_fast_override = Some(support);
        model.pricing.fast = Some(FastPricing {
            input: FAST_INPUT_RATE,
            output: test_pricing().output,
        });
        let state = resumed(session, &model);
        assert_eq!((state.fast, state.pending_fast()), (fast, pending));
        assert_eq!(
            state.cost,
            Some(if fast { FAST_INPUT_RATE } else { LIST_PRICE })
        );
    }

    #[test_case(FastSupport::Supported, false, true, false ; "discovery_enables_fast")]
    #[test_case(FastSupport::Unsupported, false, false, false ; "discovery_rejects_fast")]
    #[test_case(FastSupport::Pending, false, false, true ; "still_pending_keeps_intent")]
    #[test_case(FastSupport::Supported, true, true, false ; "switch_keeps_pending_intent")]
    fn pending_fast_model_update(support: FastSupport, switch: bool, fast: bool, pending: bool) {
        let mut session = session_with_counters();
        session.meta.fast = true;
        let mut model = test_model();
        model.supports_fast_override = Some(FastSupport::Pending);
        let mut state = resumed(session, &model);
        assert_eq!((state.fast, state.pending_fast()), (false, true));
        if switch {
            model.id = UNRESOLVABLE_MODEL.into();
        }
        model.supports_fast_override = Some(support);
        state.update_model(&model);
        assert_eq!((state.fast, state.pending_fast()), (fast, pending));
    }

    #[test]
    fn plan_mode_without_path_allocates_path() {
        let tmp = tempfile::tempdir().unwrap();
        let storage = StateDir::from_path(tmp.path().to_path_buf());
        let session = make_plan_session(Some(StoredMode::Plan), None);
        let state = SessionState::from_session(session, &test_model(), &storage);
        assert_eq!(state.mode, Mode::Plan);
        assert!(state.plan.path().is_some(), "plan path should be allocated");
    }

    #[test]
    fn plan_mode_with_missing_file_allocates_new_path_and_warns() {
        let tmp = tempfile::tempdir().unwrap();
        let storage = StateDir::from_path(tmp.path().to_path_buf());
        let session =
            make_plan_session(Some(StoredMode::Plan), Some("/nonexistent/plan.md".into()));
        let state = SessionState::from_session(session, &test_model(), &storage);
        assert_eq!(state.mode, Mode::Plan);
        let path = state.plan.path().expect("plan path should be allocated");
        assert_ne!(path, Path::new("/nonexistent/plan.md"));
        assert_eq!(state.warnings.len(), 1);
        assert_eq!(state.warnings[0], PLAN_FILE_MISSING_WARNING);
    }

    #[test]
    fn plan_mode_with_existing_file_preserves_path() {
        let tmp = tempfile::tempdir().unwrap();
        let storage = StateDir::from_path(tmp.path().to_path_buf());
        let plan_file = tmp.path().join("existing-plan.md");
        std::fs::write(&plan_file, "# Plan").unwrap();
        let session = make_plan_session(
            Some(StoredMode::Plan),
            Some(plan_file.to_string_lossy().into_owned()),
        );
        let state = SessionState::from_session(session, &test_model(), &storage);
        assert_eq!(state.mode, Mode::Plan);
        assert_eq!(state.plan.path(), Some(plan_file.as_path()));
    }

    #[test]
    fn from_session_adopts_the_model_it_is_given() {
        let tmp = tempfile::tempdir().unwrap();
        let storage = StateDir::from_path(tmp.path().to_path_buf());
        let resolved = test_model();
        let mut session = make_plan_session(Some(StoredMode::Build), None);
        session.model = "openai/gpt-5".into();

        let state = SessionState::from_session(session, &resolved, &storage);

        assert_eq!(state.model.spec(), resolved.spec());
    }

    #[test]
    fn build_mode_does_not_allocate_path() {
        let tmp = tempfile::tempdir().unwrap();
        let storage = StateDir::from_path(tmp.path().to_path_buf());
        let session = make_plan_session(Some(StoredMode::Build), None);
        let state = SessionState::from_session(session, &test_model(), &storage);
        assert_eq!(state.mode, Mode::Build);
        assert!(state.plan.path().is_none());
    }

    /// The level `clamped` picks is its own business. All this layer promises
    /// is that it asks, instead of keeping its own rule that only knew how to
    /// turn thinking off.
    #[test]
    fn update_model_lifts_thinking_for_a_model_that_requires_it() {
        let mut state = resumed(AppSession::new("test-model", "/tmp"), &test_model());
        state.thinking = ThinkingConfig::Off;

        let mut required = test_model();
        required.thinking_override = Some(ThinkingSupport::Required);
        state.update_model(&required);

        assert_ne!(state.thinking, ThinkingConfig::Off, "{THINKING_NOT_LIFTED}");
    }

    const CAP: u32 = 50_000;
    const SMALL_WINDOW: u32 = 30_000;

    /// The stored cap holds on resume and across model switches, never raises
    /// a smaller model's window, and lifting it brings the model's own back.
    #[test]
    fn context_window_cap_follows_the_session_across_models() {
        let mut session = AppSession::new("test-model", "/tmp");
        session.meta.context_window = Some(CAP);
        let mut state = resumed(session, &test_model());
        assert_eq!(state.model.context_window, CAP);
        assert_eq!(state.catalog_context_window(), TEST_CONTEXT_WINDOW);

        let mut small = test_model();
        small.context_window = SMALL_WINDOW;
        state.update_model(&small);
        assert_eq!(state.model.context_window, SMALL_WINDOW);

        state.update_model(&test_model());
        assert_eq!(state.model.context_window, CAP);

        state.context_window = None;
        state.update_model(&test_model());
        assert_eq!(state.model.context_window, TEST_CONTEXT_WINDOW);
        assert_eq!(state.context_window, None);
    }

    /// Resume no longer re-derives the model, so the stored toggle now meets
    /// whatever the caller resolved with no `adjust_model` behind it to paper
    /// over a mismatch. A model that cannot think has to silence the toggle,
    /// one that can has to keep it.
    #[test_case(StoredThinking::Adaptive, ThinkingSupport::No => ThinkingConfig::Off ; "unsupported_silences_adaptive")]
    #[test_case(StoredThinking::Effort { level: Effort::High }, ThinkingSupport::No => ThinkingConfig::Off ; "unsupported_silences_effort")]
    #[test_case(StoredThinking::Adaptive, ThinkingSupport::Yes => ThinkingConfig::Adaptive ; "supported_preserves_adaptive")]
    #[test_case(StoredThinking::Effort { level: Effort::High }, ThinkingSupport::Yes => ThinkingConfig::Effort(Effort::High) ; "supported_preserves_effort")]
    #[test_case(StoredThinking::Budget { tokens: 4096 }, ThinkingSupport::Yes => ThinkingConfig::Budget(4096) ; "supported_preserves_budget")]
    fn resume_clamps_stored_thinking_to_the_adopted_model(
        stored: StoredThinking,
        support: ThinkingSupport,
    ) -> ThinkingConfig {
        let mut session = AppSession::new("test-model", "/tmp");
        session.meta.thinking = Some(stored);
        let model = Model {
            thinking_override: Some(support),
            ..test_model()
        };

        resumed(session, &model).thinking
    }

    #[test_case(StoredThinking::Off)]
    #[test_case(StoredThinking::Adaptive)]
    #[test_case(StoredThinking::Effort { level: Effort::High })]
    #[test_case(StoredThinking::Budget { tokens: 8192 })]
    fn discovery_restores_thinking_after_startup_clamps_it(stored: StoredThinking) {
        let mut session = AppSession::new("test-model", "/tmp");
        session.meta.thinking = Some(stored);
        let mut model = test_model();
        model.thinking_override = Some(ThinkingSupport::No);
        let mut state = resumed(session, &model);
        assert_eq!(state.thinking, ThinkingConfig::Off);

        let slow = Asked {
            fast: false,
            ..state.asked.clone()
        };
        state.ask(slow);
        model.thinking_override = Some(ThinkingSupport::Yes);
        state.update_model(&model);

        assert_eq!(state.thinking, ThinkingConfig::from(stored));
    }

    /// The host overwrites `session.model`, so the per-model breakdown is the
    /// only record left of who earned what. Resuming onto a different model
    /// leaves that history where it stands instead of re-keying it.
    #[test]
    fn adopting_a_model_leaves_recorded_usage_with_the_model_that_earned_it() {
        let mut session = session_with_counters();
        session.add_model_usage(
            UNRESOLVABLE_MODEL,
            "anthropic",
            session.token_usage.billed(Some(RECORDED_COST)),
        );

        let state = resumed(session, &test_model());

        let by_model = state.session.usage_by_spec();
        assert!(
            by_model.len() == 1
                && by_model.contains_key(&format!("anthropic/{UNRESOLVABLE_MODEL}")),
            "{USAGE_REATTRIBUTED}"
        );
    }
}
