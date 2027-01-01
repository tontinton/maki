//! What the user has to hear of a session: that it waits on him, and how its last run went.

use maki_providers::{ContentBlock, EMPTY_RESPONSE_MARKER, Message};

use super::App;
use crate::components::Overlay;

const NOTIFICATION_PREVIEW_CHARS: usize = 200;

/// What a session waits on the user for. The one list of prompts: the
/// `needs_input` status, the notifier, the OSC 7501 report and the `attention`
/// plugins read all come from [`App::attention`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Attention {
    Permission { tool: Option<String> },
    Authentication,
    PackReview,
    PlanReady,
    Question,
}

impl Attention {
    pub(crate) fn reason(&self) -> &'static str {
        match self {
            Self::Permission { .. } => "Permission requested",
            Self::Authentication => "Authentication required",
            Self::PackReview => "Package review",
            Self::PlanReady => "Plan ready",
            Self::Question => "Question requested",
        }
    }

    pub(crate) fn message(&self) -> String {
        match self {
            Self::Permission { tool: Some(tool) } => format!("Permission requested: {tool}"),
            Self::Permission { tool: None } => "Permission requested".into(),
            Self::Authentication => "Authentication required".into(),
            Self::PackReview => "Package changes to review".into(),
            Self::PlanReady => "Plan ready".into(),
            Self::Question => "Question requested".into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Notification {
    TurnComplete { response: Option<String> },
    Attention(Attention),
    AgentError { message: String },
}

impl Notification {
    /// Prompts blocking the agent outrank turn completions.
    pub(crate) fn is_urgent(&self) -> bool {
        matches!(self, Self::Attention(_))
    }

    pub(crate) fn reason(&self) -> &'static str {
        match self {
            Self::TurnComplete { .. } => "Turn complete",
            Self::Attention(attention) => attention.reason(),
            Self::AgentError { .. } => "Agent error",
        }
    }

    pub(crate) fn message(&self) -> String {
        match self {
            Self::TurnComplete { response } => response
                .clone()
                .unwrap_or_else(|| "Agent turn complete".into()),
            Self::Attention(attention) => attention.message(),
            Self::AgentError { message } => message.clone(),
        }
    }

    pub(crate) fn error_completion() -> Self {
        Self::AgentError {
            message: "Agent stopped with an error".into(),
        }
    }
}

/// Lazy, so a huge response only costs the first `NOTIFICATION_PREVIEW_CHARS`
/// characters.
fn notification_preview<'a>(chunks: impl Iterator<Item = &'a str>) -> Option<String> {
    let mut preview: String = chunks
        .flat_map(str::split_whitespace)
        .enumerate()
        .flat_map(|(i, word)| (i > 0).then_some(' ').into_iter().chain(word.chars()))
        .take(NOTIFICATION_PREVIEW_CHARS)
        .collect();
    if preview.ends_with(' ') {
        preview.pop();
    }
    (!preview.is_empty()).then_some(preview)
}

pub(crate) fn normalize_preview(text: &str) -> Option<String> {
    notification_preview(std::iter::once(text))
}

/// The marker history keeps for a reply without text is nothing to quote.
pub(crate) fn turn_response(message: &Message) -> Option<String> {
    if message.has_tool_calls() {
        return None;
    }

    notification_preview(message.content.iter().filter_map(|block| match block {
        ContentBlock::Text { text } if text != EMPTY_RESPONSE_MARKER => Some(text.as_str()),
        _ => None,
    }))
}

impl App {
    /// The most pressing prompt first. A permission prompt has a tool blocked
    /// on it, and a plan form only waits once its turn is over, while the
    /// package review takes the keys as soon as it opens.
    pub(crate) fn attention(&self) -> Option<Attention> {
        if let Some(tool) = self.permission_prompt.tool() {
            let tool = (!matches!(tool, maki_config::ToolKey::Wildcard))
                .then(|| normalize_preview(&tool.to_string()))
                .flatten();
            return Some(Attention::Permission { tool });
        }
        if !self.host_forms.is_empty() {
            return Some(Attention::Question);
        }
        if self.turn_awaits_auth() {
            return Some(Attention::Authentication);
        }
        if self.pack_review.is_open() {
            return Some(Attention::PackReview);
        }
        if self.plan_form_open() {
            return Some(Attention::PlanReady);
        }
        self.float_mgr.needs_input().then_some(Attention::Question)
    }

    pub(crate) fn awaiting_input(&self) -> bool {
        self.attention().is_some()
    }
}
