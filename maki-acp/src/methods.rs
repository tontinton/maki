use agent_client_protocol_schema::ProtocolVersion;
use agent_client_protocol_schema::v1::{
    AgentCapabilities, Implementation, InitializeResponse, LoadSessionResponse, McpCapabilities,
    NewSessionResponse, PromptCapabilities, SessionCapabilities, SessionCloseCapabilities,
    SessionConfigOption, SessionConfigOptionCategory, SessionConfigSelectOption,
    SessionListCapabilities, SessionMode, SessionModeId, SessionModeState,
};
use maki_protocol::{Mode, ModelInfo};

const VERSION: &str = env!("CARGO_PKG_VERSION");

pub(crate) const MODE_BUILD: &str = "build";
pub(crate) const MODE_PLAN: &str = "plan";

pub const MODEL_CONFIG_ID: &str = "model";

pub fn initialize_response() -> InitializeResponse {
    InitializeResponse::new(ProtocolVersion::V1)
        .agent_capabilities(
            AgentCapabilities::new()
                .load_session(true)
                .prompt_capabilities(PromptCapabilities::new().image(true).embedded_context(true))
                .mcp_capabilities(McpCapabilities::new().http(true))
                .session_capabilities(
                    SessionCapabilities::new()
                        .list(SessionListCapabilities::new())
                        .close(SessionCloseCapabilities::new()),
                ),
        )
        .auth_methods(vec![])
        .agent_info(Implementation::new("maki", VERSION))
}

pub fn mode_state(current: &str) -> SessionModeState {
    SessionModeState::new(
        SessionModeId::from(current.to_string()),
        vec![
            SessionMode::new(SessionModeId::from(MODE_BUILD.to_string()), "Build"),
            SessionMode::new(SessionModeId::from(MODE_PLAN.to_string()), "Plan"),
        ],
    )
}

pub fn new_session_response(session_id: &str, mode_id: &str) -> NewSessionResponse {
    NewSessionResponse::new(session_id.to_string()).modes(mode_state(mode_id))
}

pub fn load_session_response(mode_id: &str) -> LoadSessionResponse {
    LoadSessionResponse::new().modes(mode_state(mode_id))
}

/// `None` reads as build, the mode a session starts in.
pub fn mode_id(mode: Option<&Mode>) -> &'static str {
    match mode {
        Some(Mode::Plan { .. }) => MODE_PLAN,
        _ => MODE_BUILD,
    }
}

pub fn model_config_option(current: &str, models: &[ModelInfo]) -> SessionConfigOption {
    let mut options: Vec<SessionConfigSelectOption> = models
        .iter()
        .map(|model| SessionConfigSelectOption::new(model.spec.clone(), model.spec.clone()))
        .collect();
    if !models.iter().any(|model| model.spec == current) {
        options.insert(
            0,
            SessionConfigSelectOption::new(current.to_string(), current.to_string()),
        );
    }
    SessionConfigOption::select(MODEL_CONFIG_ID, "Model", current.to_string(), options)
        .category(SessionConfigOptionCategory::Model)
}

/// Plan mode names no file, so the host starts a fresh one. `None` for a
/// mode we do not offer.
pub fn mode(mode_id: &str) -> Option<Mode> {
    match mode_id {
        MODE_BUILD => Some(Mode::Build),
        MODE_PLAN => Some(Mode::Plan { path: None }),
        _ => None,
    }
}
