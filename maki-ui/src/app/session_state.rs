use std::path::{Path, PathBuf};

use maki_protocol::{Mode as SessionMode, SessionConfig};
use maki_providers::{Model, RequestOptions, ThinkingConfig};
use maki_storage::id::MakiId;
use maki_storage::sessions::StoredThinking;

use super::host::OwnHost;
use super::mode::{Mode, unknown_model};

/// What the tab knows of its session beside [`App::view`](super::App::view), which has all
/// that the host told.
pub(crate) struct SessionState {
    pub id: MakiId,
    /// The folder it runs in. The fold names one only once the session moved.
    pub cwd: PathBuf,
    /// The settings of the host under what the tab changed since, whether the model can do
    /// them or not.
    pub(crate) config: SessionConfig,
    /// What somebody set for this session. `None` while it only follows `--yolo` and the
    /// config.
    pub(super) own_yolo: Option<bool>,
    pub model: Model,
    pub context_size: u32,
    /// The model as the catalog has it, under any cap, which the host
    /// connects and caps itself.
    catalog_model: Model,
    /// What the model makes of the level in `config`.
    pub thinking: ThinkingConfig,
    /// What we actually bill and send.
    pub fast: bool,
}

pub(crate) fn blank_config(model: String) -> SessionConfig {
    SessionConfig {
        model,
        mode: SessionMode::Build,
        thinking: None,
        thinking_picked: false,
        fast: false,
        yolo: false,
        workflow: false,
        context_window: None,
    }
}

impl SessionState {
    /// Blank until the host told its settings.
    pub(super) fn blank(id: MakiId, cwd: &Path, own_host: Option<&OwnHost>) -> Self {
        let model = unknown_model("");
        Self {
            id,
            cwd: cwd.to_path_buf(),
            config: SessionConfig {
                yolo: own_host.is_some_and(|own| own.yolo),
                ..blank_config(String::new())
            },
            // Nobody here knows the flags of another host, and the next session would go by
            // those if this one did not say that its yolo is off.
            own_yolo: own_host.is_none().then_some(false),
            catalog_model: model.clone(),
            model,
            context_size: 0,
            thinking: ThinkingConfig::default(),
            fast: false,
        }
    }

    pub(crate) fn mode(&self) -> Mode {
        match self.config.mode {
            SessionMode::Build => Mode::Build,
            SessionMode::Plan { .. } => Mode::Plan,
        }
    }

    /// The user asked for fast mode, and the model list that says whether the model has it
    /// is still loading.
    pub fn pending_fast(&self) -> bool {
        self.config.fast && self.model.fast_pending()
    }

    /// What a session that starts from this one gets, whether or not the model can honour
    /// it yet.
    pub fn fast_intent(&self) -> bool {
        self.fast || self.pending_fast()
    }

    /// The model's own window, before any session cap.
    pub fn catalog_context_window(&self) -> u32 {
        self.catalog_model.context_window
    }

    pub fn catalog_model(&self) -> &Model {
        &self.catalog_model
    }

    /// The badge, the cost line and the request all read the same gate, so none of
    /// them can advertise a mode this model lacks, or miss one it demands.
    pub(super) fn settle(&mut self) {
        let setting = self.config.thinking.as_deref();
        // A level this build cannot read is none.
        let level = setting.and_then(|setting| StoredThinking::parse_setting(setting).ok());
        let options = RequestOptions {
            thinking: level.into(),
            fast: self.config.fast,
            ..Default::default()
        };
        let RequestOptions { thinking, fast, .. } = options.clamped(&self.model);
        self.thinking = thinking;
        self.fast = fast;
    }

    /// Also for the model the session has, once more is known of it.
    pub fn update_model(&mut self, model: &Model) {
        self.catalog_model = model.clone();
        self.model = model
            .capped_context(self.config.context_window)
            .unwrap_or_else(|| model.clone());
        self.settle();
    }

    /// What the host of the session measures against. Under a cap that says nothing of
    /// the model's own.
    pub fn take_window(&mut self, window: u32) {
        self.model.context_window = window;
        if self.config.context_window.is_none_or(|cap| window < cap) {
            self.catalog_model.context_window = window;
        }
    }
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
    const CWD: &str = "/tmp";
    const THINKING_NOT_LIFTED: &str =
        "a model that requires thinking must not show, or send, thinking off";

    /// Its host told `config`, and the session runs on `model`.
    fn told(config: SessionConfig, model: &Model) -> SessionState {
        let mut state = SessionState::blank(MakiId::generate(), Path::new(CWD), None);
        state.config = config;
        state.update_model(model);
        state
    }

    #[test_case(FastSupport::Pending, false, true ; "pending_preserves_saved_intent")]
    #[test_case(FastSupport::Supported, true, false ; "supported_restores_fast")]
    #[test_case(FastSupport::Unsupported, false, false ; "unsupported_clears_saved_intent")]
    fn resume_fast_support(support: FastSupport, fast: bool, pending: bool) {
        let mut config = blank_config(String::new());
        config.fast = true;
        let mut model = test_model();
        model.supports_fast_override = Some(support);
        model.pricing.fast = Some(FastPricing {
            input: FAST_INPUT_RATE,
            output: test_pricing().output,
        });
        let state = told(config, &model);
        assert_eq!((state.fast, state.pending_fast()), (fast, pending));
    }

    #[test_case(FastSupport::Supported, false, true, false ; "discovery_enables_fast")]
    #[test_case(FastSupport::Unsupported, false, false, false ; "discovery_rejects_fast")]
    #[test_case(FastSupport::Pending, false, false, true ; "still_pending_keeps_intent")]
    #[test_case(FastSupport::Supported, true, true, false ; "switch_keeps_pending_intent")]
    fn pending_fast_model_update(support: FastSupport, switch: bool, fast: bool, pending: bool) {
        let mut config = blank_config(String::new());
        config.fast = true;
        let mut model = test_model();
        model.supports_fast_override = Some(FastSupport::Pending);
        let mut state = told(config, &model);
        assert_eq!((state.fast, state.pending_fast()), (false, true));
        if switch {
            model.id = UNRESOLVABLE_MODEL.into();
        }
        model.supports_fast_override = Some(support);
        state.update_model(&model);
        assert_eq!((state.fast, state.pending_fast()), (fast, pending));
    }

    /// The level `clamped` picks is its own business. All this layer promises
    /// is that it asks, instead of keeping its own rule that only knew how to
    /// turn thinking off.
    #[test]
    fn update_model_lifts_thinking_for_a_model_that_requires_it() {
        let mut state = told(blank_config(String::new()), &test_model());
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
        let mut config = blank_config(String::new());
        config.context_window = Some(CAP);
        let mut state = told(config, &test_model());
        assert_eq!(state.model.context_window, CAP);
        assert_eq!(state.catalog_context_window(), TEST_CONTEXT_WINDOW);

        let mut small = test_model();
        small.context_window = SMALL_WINDOW;
        state.update_model(&small);
        assert_eq!(state.model.context_window, SMALL_WINDOW);

        state.update_model(&test_model());
        assert_eq!(state.model.context_window, CAP);

        state.config.context_window = None;
        state.update_model(&test_model());
        assert_eq!(state.model.context_window, TEST_CONTEXT_WINDOW);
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
        let mut config = blank_config(String::new());
        config.thinking = Some(stored.to_string());
        let model = Model {
            thinking_override: Some(support),
            ..test_model()
        };

        told(config, &model).thinking
    }

    #[test_case(StoredThinking::Off)]
    #[test_case(StoredThinking::Adaptive)]
    #[test_case(StoredThinking::Effort { level: Effort::High })]
    #[test_case(StoredThinking::Budget { tokens: 8192 })]
    fn discovery_restores_thinking_after_startup_clamps_it(stored: StoredThinking) {
        let mut config = blank_config(String::new());
        config.thinking = Some(stored.to_string());
        let mut model = test_model();
        model.thinking_override = Some(ThinkingSupport::No);
        let mut state = told(config, &model);
        assert_eq!(state.thinking, ThinkingConfig::Off);

        state.settle();
        model.thinking_override = Some(ThinkingSupport::Yes);
        state.update_model(&model);

        assert_eq!(state.thinking, ThinkingConfig::from(stored));
    }
}
