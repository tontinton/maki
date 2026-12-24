use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use strum::VariantNames;

use crate::ids::ToolCallId;
use crate::open_enum::open_enum;

/// A question the session needs a person to answer. The host builds the
/// whole context, so a frontend never keeps a tool input cache or reads
/// the disk to render one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", tag = "type", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum Ask {
    Permission(Box<PermissionAsk>),
    /// The `question` tool. The host formats the answer for the model.
    Question {
        questions: Vec<Question>,
        /// The call that asked. `None` for one inside a `batch` or
        /// `code_execution`, which the user never saw as a call.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_call: Option<ToolCallId>,
    },
    Auth {
        provider: String,
        url: String,
        /// The code a device flow shows the user, if the flow has one.
        code: Option<String>,
    },
    /// Whether to trust the project at `path` before its config loads.
    Trust {
        path: PathBuf,
        /// The gated files the project ships, as the trust store names them.
        present: Vec<String>,
        /// Those gained since a previous yes. Empty when there is none yet.
        added: Vec<String>,
    },
    Plugin {
        plugin: String,
        payload: Value,
    },
    #[serde(skip)]
    Unknown(Value),
}

/// Boxed in [`Ask`] because it is several times larger than the other asks.
/// The wire shape stays flat. The subagent that asked is the `origin` of
/// the `Sequenced` it came in.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PermissionAsk {
    pub tool_call: ToolCallId,
    pub tool: String,
    pub raw_input: Value,
    pub scopes: Vec<String>,
    /// What the user should know before the answer: why a plugin escalated the
    /// call, and that the host could not read the file it would change.
    pub reason: Option<String>,
    /// `None` for a call that names no file, and for a file the host could not
    /// read, which `reason` then says.
    pub file_context: Option<FileContext>,
    /// Where an always-answer lands, which decides the options offered.
    pub project_answers: ProjectAnswers,
}

/// Where a permission's project-wide answers land.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum ProjectAnswers {
    /// Written to the project's permissions file.
    Saved,
    /// Kept for the session until the folder is trusted. It ships no gated
    /// files, so trusting it loads nothing new and lets these answers be
    /// saved. Only here may a frontend suggest trusting.
    SessionUntilTrusted,
    /// Kept for the session, and trusting is not offered.
    SessionOnly,
    #[serde(skip)]
    Unknown(Value),
}

/// The file a permission would change, as it is now. `old_text` is `None`
/// when the file does not exist yet.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileContext {
    pub path: PathBuf,
    pub old_text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Question {
    pub question: String,
    pub header: String,
    pub options: Vec<QuestionOption>,
    pub multi_select: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuestionOption {
    pub label: String,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", tag = "type", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum AskAnswer {
    Permission {
        answer: PermissionAnswer,
    },
    /// Per question, the labels picked or the text typed.
    Question {
        answers: Vec<Vec<String>>,
    },
    /// `code` is a pasted authorization code, `None` once the browser flow
    /// finished on its own.
    Auth {
        code: Option<String>,
    },
    Trust {
        answer: TrustAnswer,
    },
    Plugin {
        value: Value,
    },
    Dismissed,
    #[serde(skip)]
    Unknown(Value),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", tag = "type", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum PermissionAnswer {
    AllowOnce,
    AllowSession,
    AllowAlwaysProject,
    AllowAlwaysGlobal,
    Deny,
    DenyWithGuidance {
        guidance: String,
    },
    DenyAlwaysProject,
    DenyAlwaysGlobal,
    #[serde(skip)]
    Unknown(Value),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum TrustAnswer {
    Trust,
    /// No, and nothing is recorded, so the question comes back.
    NotNow,
    Never,
    #[serde(skip)]
    Unknown(Value),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", tag = "type", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum AskResolver {
    /// By the subscriber in `Sequenced::by`. The first answer wins, so every
    /// other subscriber drops the ask, and a later answer is rejected with
    /// `RejectCode::AlreadyResolved`.
    Answered,
    /// `unattended_asks = { deny_after }` ran out.
    Timeout,
    /// The ask no longer stands, like when its run was cancelled.
    Withdrawn,
    #[serde(skip)]
    Unknown(Value),
}

/// The ask kinds a subscriber can render. An ask goes only to subscribers
/// that advertise its kind.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AskKinds {
    pub permission: bool,
    pub question: bool,
    pub auth: bool,
    pub trust: bool,
    pub plugin: bool,
}

open_enum!(
    Ask,
    ProjectAnswers,
    AskAnswer,
    TrustAnswer,
    PermissionAnswer,
    AskResolver
);
