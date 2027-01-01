use std::path::{Path, PathBuf};
use std::sync::Arc;

use maki_config::Effect;
use maki_providers::{Model, RequestOptions, ThinkingConfig};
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
        // reconcile before anyone reads the toggles.
        let asked = Asked {
            model: model.spec(),
            thinking: session.meta.thinking.map(|level| level.to_string()),
            fast: session.meta.fast && model.may_have_fast(),
        };
        let RequestOptions { thinking, fast, .. } = asked.on(&model);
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
    use maki_providers::{FastPricing, ThinkingSupport};
    use maki_storage::sessions::Effort;
    use test_case::test_case;

    const FAST_INPUT_RATE: f64 = 6.0;
    const UNRESOLVABLE_MODEL: &str = "a-model-no-table-has-ever-heard-of";
    const THINKING_NOT_LIFTED: &str =
        "a model that requires thinking must not show, or send, thinking off";

    fn resumed(session: AppSession, model: &Model) -> SessionState {
        let tmp = tempfile::tempdir().unwrap();
        let storage = StateDir::from_path(tmp.path().to_path_buf());
        SessionState::from_session(session, model, &storage)
    }

    fn make_plan_session(mode: Option<StoredMode>, plan_path: Option<String>) -> AppSession {
        let mut session = AppSession::new("test-model", "/tmp");
        session.meta.mode = mode;
        session.meta.plan_path = plan_path;
        session
    }

    #[test_case(FastSupport::Pending, false, true ; "pending_preserves_saved_intent")]
    #[test_case(FastSupport::Supported, true, false ; "supported_restores_fast")]
    #[test_case(FastSupport::Unsupported, false, false ; "unsupported_clears_saved_intent")]
    fn resume_fast_support(support: FastSupport, fast: bool, pending: bool) {
        let mut session = AppSession::new("test-model", "/tmp");
        session.meta.fast = true;
        let mut model = test_model();
        model.supports_fast_override = Some(support);
        model.pricing.fast = Some(FastPricing {
            input: FAST_INPUT_RATE,
            output: test_pricing().output,
        });
        let state = resumed(session, &model);
        assert_eq!((state.fast, state.pending_fast()), (fast, pending));
    }

    #[test_case(FastSupport::Supported, false, true, false ; "discovery_enables_fast")]
    #[test_case(FastSupport::Unsupported, false, false, false ; "discovery_rejects_fast")]
    #[test_case(FastSupport::Pending, false, false, true ; "still_pending_keeps_intent")]
    #[test_case(FastSupport::Supported, true, true, false ; "switch_keeps_pending_intent")]
    fn pending_fast_model_update(support: FastSupport, switch: bool, fast: bool, pending: bool) {
        let mut session = AppSession::new("test-model", "/tmp");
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
}
