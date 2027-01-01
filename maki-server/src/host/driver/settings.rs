//! The settings a session runs on. The fold has them and nobody else, so what the agent, its
//! background work and plugins go by is read off the config the clients were told.

use maki_agent::{SessionDefaults, chat_options};
use maki_protocol::{
    ApiError, CommandAck, ConfigChange, Mode, SessionConfig, SessionEvent, SubscriptionId,
};
use maki_providers::model::Model;
use maki_storage::sessions::StoredThinking;

use super::Driver;
use crate::host::paths::Found;
use crate::host::{agent_mode, ended, internal, parse_thinking, runnable_mode, with_plan_file};

pub(super) const NO_CONFIG: &str = "the session announced no config";
const UNRESOLVED_MODEL: &str = "the host did not resolve the model";

fn defaults_of(config: &SessionConfig) -> SessionDefaults {
    let level = config.thinking.as_deref();
    SessionDefaults {
        fast: config.fast,
        workflow: config.workflow,
        thinking: level.and_then(|level| StoredThinking::parse_setting(level).ok()),
    }
}

impl Driver {
    /// For work that starts now.
    pub(super) fn mode(&self) -> Mode {
        let config = self.log.view.config.as_ref();
        config.map_or(Mode::Build, |config| config.mode.clone())
    }

    /// The same.
    pub(super) fn defaults(&self) -> SessionDefaults {
        let config = self.log.view.config.as_ref();
        config.map(defaults_of).unwrap_or_default()
    }

    /// Every change reaches the runtime before the host announces it.
    pub(super) fn configure(
        &mut self,
        change: ConfigChange,
        model: Option<Model>,
        path: Option<Found>,
        by: &SubscriptionId,
    ) -> Result<CommandAck, ApiError> {
        let runtime = self.runtime().ok_or_else(|| ended(&self.session))?;
        let config = self.log.view.config.clone();
        let mut config = config.ok_or_else(|| internal(&NO_CONFIG))?;
        match change {
            ConfigChange::Model { model: spec } => {
                let switched = model.ok_or_else(|| internal(&UNRESOLVED_MODEL))?;
                // Or it would come back by itself on a later switch, at its price.
                config.fast &= switched.may_have_fast() || spec == config.model;
                runtime
                    .switch_model(switched)
                    .map_err(|_| ended(&self.session))?;
                config.thinking = self.level_on(&config, &spec);
                config.model = spec;
            }
            ConfigChange::Mode { mode } => {
                let mode = runnable_mode(mode, path)?;
                let mode = with_plan_file(mode, &self.storage)?;
                runtime.switch_mode(&agent_mode(&mode)?);
                config.mode = mode;
            }
            // A session toggle, like `/yolo`, never `--yolo` or a saved rule.
            ConfigChange::Yolo { on } => {
                runtime.permissions().set_session_yolo(Some(on));
                config.yolo = on;
            }
            ConfigChange::Thinking { thinking } => {
                let picked = thinking.as_deref().map(parse_thinking).transpose()?;
                let level = picked.or_else(|| self.configured.thinking_for(&config.model));
                config.thinking = level.map(|level| level.to_string());
                config.thinking_picked = picked.is_some();
            }
            ConfigChange::Fast { on } => config.fast = on,
            ConfigChange::Workflow { on } => config.workflow = on,
            ConfigChange::ContextWindow { tokens } => {
                runtime.cap_context(tokens);
                config.context_window = tokens;
            }
        }
        self.recorder.client_set();
        self.go_by(config, Some(by));
        Ok(CommandAck::Accepted)
    }

    /// Background work reads the chat's thinking and fast from the seed, so a change made
    /// while idle holds for the next wake too.
    fn go_by(&mut self, config: SessionConfig, by: Option<&SubscriptionId>) {
        if let Some(runtime) = self.runtime() {
            runtime.set_chat_opts(chat_options(&defaults_of(&config)));
        }
        let told = SessionEvent::Config { config };
        self.log.publish(None, by.cloned(), told);
    }

    /// The thinking level of `config` on `model`: what the process asks for there, unless
    /// somebody picked one. If it names none, the session keeps the one it has.
    fn level_on(&self, config: &SessionConfig, model: &str) -> Option<String> {
        let configured = self.configured.thinking_for(model);
        let configured = configured.filter(|_| !config.thinking_picked);
        let configured = configured.map(|level| level.to_string());
        configured.or_else(|| config.thinking.clone())
    }

    /// A switch the session could not connect leaves it on the model it
    /// had, so the host takes back what it announced. Nobody asked for
    /// this, so it names no sender, and the session's notice says why.
    pub(super) fn on_model_kept(&mut self) {
        let kept = self.kept_model.borrow_and_update().clone();
        let config = self.log.view.config.as_ref();
        let Some(config) = config.filter(|config| config.model != kept) else {
            return;
        };
        let config = SessionConfig {
            thinking: self.level_on(config, &kept),
            model: kept,
            ..config.clone()
        };
        self.go_by(config, None);
    }
}
