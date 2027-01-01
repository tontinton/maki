use std::ops::Not;
use std::path::PathBuf;

use maki_providers::{ImageMediaType as ProviderImageMediaType, ImageSource};
use serde::{Deserialize, Serialize};

use crate::ask::AskAnswer;
use crate::event::PermissionRule;
use crate::ids::{AskId, BtwId, MessageId, QueueItemId, RunId, SessionId, ShellId, ToolCallId};
use crate::ui::UiInput;

/// An intent. The host answers with events, never by mutating client state.
/// The events a command causes carry its sender in `Sequenced::by`. A host
/// that cannot do one by its nature answers `ApiError::Unsupported`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Command {
    /// Queued under the command's key. The item keeps the session's mode
    /// and workflow from when it was queued. Text led by one of the
    /// session's `Commands`, like `/review src`, is expanded by the host when
    /// the item runs, and a `/compact` queues as a compaction. A plugin's
    /// command (`CommandInfo::plugin`) goes out as `UiInput::Run` instead, as
    /// a prompt it is plain text for the model. A command
    /// that cannot run as typed is rejected with `RejectCode::CommandUsage`.
    /// Queued behind a run, it may join that run at a turn boundary
    /// (`Steered`). The item ends with its run's `RunEnded`, or
    /// `ItemDropped` when it leaves the queue without running.
    Prompt {
        input: PromptInput,
    },
    /// Takes back a queued item, or a message that waits for a subagent, by its
    /// `Unread::id`. Rejected with `RejectCode::ItemNotQueued` once it left the
    /// queue or was read. It never cuts a run. An item the run in flight took at a turn
    /// boundary is rejected as already taken, and drops as removed only if
    /// the run is cut before it lands. To cut the run use
    /// `CancelTarget::Item`.
    QueueRemove {
        item: QueueItemId,
    },
    /// Like `Prompt`, and it reaches the model now: the item queues behind
    /// earlier steers and ahead of the rest (`QueueItem::steer`), and joins
    /// the run in flight at its next turn boundary (`Steered`), even under
    /// another mode, workflow or sender. With no run in flight it runs next.
    /// It never cancels a run.
    Steer {
        input: PromptInput,
    },
    /// No more prompts are coming. The session ends once idle and the
    /// background policy lets it.
    EndInput,
    Cancel {
        target: CancelTarget,
    },
    Answer {
        ask: AskId,
        answer: AskAnswer,
    },
    Config {
        change: ConfigChange,
    },
    /// Replaces the unsent text the session keeps, whoever set the last one.
    SetDraft {
        text: String,
        /// Who else wrote `text`, `None` when only the user did.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        writers: Option<DraftWriters>,
    },
    /// The host keeps `title` on one line and cuts a long one, without control
    /// characters and marks nobody sees. One with nothing left to show is
    /// `RejectCode::InvalidValue`.
    SetTitle {
        title: String,
    },
    /// Makes another folder of the host the session's. One that is not
    /// absolute, or names no folder, is `RejectCode::InvalidValue`. The project
    /// config, plugins and trust stay those the session opened with. So does the
    /// root of its permissions, and a write to the new folder still asks. A host
    /// that runs one process per folder refuses it as `feature::SET_CWD`.
    ///
    /// Tools run in the cwd of the host's process, which the host leaves alone.
    /// The TUI shares that process, so it changes the cwd itself, for all its
    /// tabs, and only once the host accepted the command.
    SetCwd {
        cwd: PathBuf,
    },
    /// The plan file the session keeps, `None` once there is none, like after
    /// it was implemented. `SessionEvent::PlanFile` tells every client. It
    /// switches no mode. In plan mode the path of `Mode::Plan` leads, so
    /// another one, or none, is `RejectCode::InvalidValue` until the mode
    /// changed.
    SetPlanFile {
        /// On the host. The agent may write this file without asking in plan
        /// mode, so the host takes only the one the session was stored with, or
        /// one inside the folder it keeps plans in, once links and `..` are
        /// followed. Any other is `RejectCode::InvalidValue`. It need not exist,
        /// since the agent writes it later.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<PathBuf>,
        /// The user was shown the finished plan. Means nothing without `path`.
        #[serde(default, skip_serializing_if = "Not::not")]
        shown: bool,
    },
    /// What the user does about the plan of the session. `SessionEvent::PlanOffer` tells
    /// every client what came of it.
    Plan {
        act: PlanAct,
    },
    /// The host answers with a `HistoryReset` that carries no messages, once
    /// a run still open was cut, or with a `Notice` to the sender when the
    /// history changed before the cut landed (decision 17).
    Rewind {
        to: Cursor,
    },
    /// Queued like a prompt, so the run that compacts names this item.
    Compact {
        instructions: Option<String>,
    },
    /// Moves a running call off its turn.
    Background {
        call: ToolCallId,
    },
    TaskStop {
        call: ToolCallId,
    },
    /// Has the plugin of a finished call draw its row. A client asks once the row of a call
    /// without a body comes on its screen, and any time it wants it drawn anew. What the plugin
    /// draws comes as a `SessionEvent::ToolBody` that replaces the body and a header of the
    /// `ToolCall`, for every client. Nothing comes for a row that stays as it is, like one
    /// of a tool no plugin draws or of a call the session does not have.
    DrawCall {
        call: ToolCallId,
        /// The subagent that made the call, by its `Origin::child`. `None` for the session.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        child: Option<SessionId>,
        /// The user clicked this line of the body, 1-based, or 0 for its header. Most plugins
        /// unfold the row or fold it again, and the host draws it like that from then on. A call
        /// that still runs hears of the click too.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        click: Option<u32>,
    },
    /// Drops a finished task from the task list and from storage, by the call
    /// that opened it. `TaskForgotten` tells every client. One that still
    /// runs, or that a plugin keeps open, is `RejectCode::StillRunning`. One
    /// the session does not have is accepted, as it is gone already.
    TaskForget {
        call: ToolCallId,
        /// The `ToolPart::id` of one piece of a moved call. Then only that
        /// piece goes, and only it has to be finished.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        part: Option<String>,
    },
    /// With `on`, no background result starts a run and no compaction a
    /// plugin asked for runs, like while the sender's user has a form open.
    /// Results still ride a prompt. They start runs again once no subscription
    /// holds them. A hold is the sender's own and is not counted. It goes with
    /// its subscription, after the rebind grace if only the stream dropped.
    /// It keeps no session up.
    HoldWakes {
        on: bool,
    },
    /// The message waits in the subagent's `SessionEvent::Inbox`, under the
    /// command's key, until its next turn boundary.
    SubagentSend {
        child: SessionId,
        input: PromptInput,
    },
    /// A side question answered outside the transcript, streamed as
    /// `SessionEvent::Btw` under `id`.
    Btw {
        id: BtwId,
        question: String,
    },
    /// Runs a command line in the session's folder on the host and asks
    /// nobody. It is told as `SessionEvent::Shell` under this command's key. No
    /// run holds it, and it goes on once its sender left.
    /// [`CancelTarget::Shell`] and the end of the session stop it.
    Shell {
        command: String,
        /// The model never hears of it. Else its result goes to the model with
        /// the session's next prompt. Every client is told of it either way.
        #[serde(default, skip_serializing_if = "Not::not")]
        hide_from_model: bool,
    },
    /// Asks the providers the session used what is left of the user's quota.
    /// Every client is told, as `SessionEvent::Quota`.
    ReadQuota,
    /// Asks the providers of the host for their models again, like after a login. What
    /// each says is told to every client, as `SessionEvent::Models`. The ack comes ahead
    /// of it, also from a host that looks for none.
    ReadModels,
    /// Lists the rules the session goes by, for `/permissions`. Every client is told, as
    /// `SessionEvent::PermissionRules`, and told again when they change. It changes none,
    /// whatever the files say by now.
    ReadPermissionRules,
    /// Removes the rule that equals `rule` in every field, as the last
    /// `PermissionRules` listed it. A saved one leaves its file, for every
    /// session. One that is gone, or in a project file the host may not write,
    /// is `RejectCode::InvalidValue`.
    RemovePermissionRule {
        rule: Box<PermissionRule>,
    },
    /// The ack comes ahead of what it does, since a server can take long to
    /// start. `SessionEvent::Mcp` tells every client.
    McpToggle {
        server: String,
        enabled: bool,
    },
    /// What the user does in the UI of a plugin. Refused as `feature::UI` by a
    /// host whose plugins have none.
    Ui(UiInput),
}

/// See `Command::Plan`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanAct {
    /// Offers the plan as its file has it now, also one that was dismissed or that no run
    /// finished. Without such a file it is `RejectCode::InvalidValue`.
    Offer,
    /// The user keeps planning, so nobody is asked any more.
    Dismiss,
    /// The user has it carried out. The host leaves plan mode and lets go of the file, and
    /// the prompt for it is the sender's to send, here or in a new session. If the file
    /// changed since, the host offers its text ahead of that. Of several clients the first
    /// one gets the plan. The others are told `RejectCode::AlreadyResolved`.
    Take,
    /// Has the sender edit the file, as a `UiAsk::Edit` to it.
    Edit,
}

/// What the plugins that wrote part of a draft were allowed to do. Their names
/// and exact grants do not outlive the client that saw them write, so this says
/// only what still holds. Enter weighs it before it runs or sends the draft.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DraftWriters {
    /// Each of them could send a prompt. Enter may send the text or run a
    /// command that starts turns, and never a shell line.
    Agent,
    /// At least one could not, or nobody knows. Enter does nothing with the
    /// text until the user typed it anew.
    Unvouched,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PromptInput {
    /// Plain text, a leading slash command included.
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<Image>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Image {
    pub media_type: ImageMediaType,
    /// Base64.
    pub data: String,
}

impl From<&ImageSource> for Image {
    fn from(source: &ImageSource) -> Self {
        Self {
            media_type: source.media_type.into(),
            data: source.data.to_string(),
        }
    }
}

impl From<Image> for ImageSource {
    fn from(image: Image) -> Self {
        let media_type = match image.media_type {
            ImageMediaType::Png => ProviderImageMediaType::Png,
            ImageMediaType::Jpeg => ProviderImageMediaType::Jpeg,
            ImageMediaType::Gif => ProviderImageMediaType::Gif,
            ImageMediaType::Webp => ProviderImageMediaType::Webp,
        };
        Self::new(media_type, image.data.into())
    }
}

/// Spelled as MIME types, like `Message` images and ACP.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageMediaType {
    #[serde(rename = "image/png")]
    Png,
    #[serde(rename = "image/jpeg")]
    Jpeg,
    #[serde(rename = "image/gif")]
    Gif,
    #[serde(rename = "image/webp")]
    Webp,
}

impl From<ProviderImageMediaType> for ImageMediaType {
    fn from(media_type: ProviderImageMediaType) -> Self {
        match media_type {
            ProviderImageMediaType::Png => Self::Png,
            ProviderImageMediaType::Jpeg => Self::Jpeg,
            ProviderImageMediaType::Gif => Self::Gif,
            ProviderImageMediaType::Webp => Self::Webp,
        }
    }
}

/// A position next to a committed message. Every message has one on each
/// side, so no event has to announce a cursor. One the host cannot cut at is
/// rejected with `RejectCode::CursorNotCuttable`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Cursor {
    pub message: MessageId,
    pub side: CursorSide,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CursorSide {
    /// The history before the message, like rewinding to retype a prompt.
    Before,
    /// The history up to and including the message.
    After,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CancelTarget {
    /// Names the run, so a cancel sent before a newer run started misses it.
    Run {
        run: RunId,
    },
    /// One running subagent, by the `Origin::child` it was announced under.
    /// Its parent run goes on with whatever the subagent's call answers.
    /// One that is unknown or already ended is `RejectCode::NotRunning`.
    Subagent {
        child: SessionId,
    },
    /// One running tool call of the root session, a call moved to the
    /// background too. The run goes on with the call's cancelled result.
    /// One that is unknown or already done is `RejectCode::NotRunning`.
    Tool {
        call: ToolCallId,
    },
    /// The work behind the item: the run holding it if one does, else the
    /// item itself leaves the queue. Nothing once it has finished, so Esc
    /// right after Enter never stops a later run. A queued item leaves as
    /// `ItemDropped` with `DropReason::Cancelled`.
    Item {
        item: QueueItemId,
    },
    Btw {
        id: BtwId,
    },
    /// One that is unknown or already ended is `RejectCode::NotRunning`.
    Shell {
        id: ShellId,
    },
    /// The run in flight, and every queued item as `DropReason::Cancelled`. With
    /// no run open also the one that `SessionEvent::Background` said would start
    /// by itself, and its result waits for the next prompt. No run holds a side
    /// question or a command line, so those go on.
    All,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ConfigChange {
    /// `provider/model`. One the host's model policy does not allow, or that
    /// no provider serves, is rejected with `RejectCode::UnknownModel`.
    Model {
        model: String,
    },
    Mode {
        mode: Mode,
    },
    /// Spelled as the `thinking` setting is, like `off`, `adaptive`, `high` or
    /// `8192`, as `SessionConfig::thinking` is. `None` takes the choice
    /// back, and the level follows the host's config again.
    Thinking {
        thinking: Option<String>,
    },
    Fast {
        on: bool,
    },
    Yolo {
        on: bool,
    },
    /// Picks the tool catalog, so a queued item keeps the one it was sent under.
    Workflow {
        on: bool,
    },
    /// Caps the model's context window for this session, `None` lifts the cap.
    ContextWindow {
        tokens: Option<u32>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Mode {
    Build,
    /// `path` is the plan file, on the host. A client asks for plan mode
    /// with `None` and the host starts a fresh plan file. One it names is held
    /// to what `Command::SetPlanFile` takes. What the host reports always names
    /// it, and that makes it the session's plan file
    /// (`SessionEvent::PlanFile`).
    Plan {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<PathBuf>,
    },
}
