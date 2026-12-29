//! Who answers a session's asks. Each one follows the attendance of the
//! subscribers that gave the asking work, which may outlive the run it
//! started in (decision 5), is answered only by subscribers that render its
//! kind (decision 6), and waits per `unattended_asks` while nobody attached
//! does (decision 7). The first answer reaches whoever waits on it: the main
//! agent, a subagent or a `question` call. A subagent's ask goes to the
//! root's subscribers, named by its `origin`.

use std::io::ErrorKind;
use std::mem;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use maki_agent::permissions::{
    LOGIN_GIVE_UP, LOGIN_RETRY, PermissionAnswer as AgentAnswer, TaggedAnswer,
};
use maki_agent::tools::{
    LocalTool, LocalToolResult, QUESTION_TOOL_NAME, ToolAudience, ToolContext,
};
use maki_agent::{CallScope, SubagentInfo, TextOutput};
use maki_config::UnattendedAsks;
use maki_lua::{RestoreItem, RestoreReason};
use maki_protocol::{
    ApiError, AskAnswer, AskId, AskKinds, Attendance, FileContext, Origin, PermissionAnswer,
    Question, RejectCode, SessionView, Subscriber, SubscriptionId, ToolCallId, ToolStatus, feature,
};
use serde_json::Value;
use tokio::fs;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;
use tokio::time::{Instant, timeout};
use tracing::warn;

use crate::lua::LuaHost;
use crate::services::question;

/// The tools whose permission names one file the call would change.
const FILE_CONTEXT_TOOLS: &[&str] = &["write", "edit"];
/// The text goes into the log and to every client, so a giant one stays out.
const MAX_FILE_CONTEXT_BYTES: u64 = 256 * 1024;
/// How long the disk gets to answer about a path somebody named. A mount that is
/// gone never does.
pub(crate) const DISK_LIMIT: Duration = Duration::from_secs(2);
/// What the user is told instead of the change.
pub(crate) const UNREAD_FILE: &str =
    "maki could not read the whole file, so what is in it now is not shown";
const INPUT_PATH_FIELDS: &[&str] = &["path", "file_path"];
const HOME: &str = "~";
const HOME_PREFIX: &str = "~/";
const ALREADY_RESOLVED: &str = "the ask was resolved before this answer arrived";

/// A `question` call waiting on its answer.
pub(crate) struct RaisedQuestion {
    pub(crate) questions: Vec<Question>,
    pub(crate) call: Option<ToolCallId>,
    /// The agent's name of the run its call started in, which a moved call
    /// outlives.
    pub(crate) run_id: u64,
    /// The model's call it was asked in, like the `batch` around it.
    pub(crate) scope: Option<Arc<CallScope>>,
    pub(crate) reply: oneshot::Sender<AskAnswer>,
}

/// Shadows the Lua `question` tool, with its audience, so a session's
/// questions reach the router. That tool still draws the row, through `lua`.
/// A send fails once the session's driver is gone, which dismisses the call.
/// A call nobody answers, or one cancelled while it waited, reads as
/// dismissed.
pub(crate) fn question_tool(
    raise: UnboundedSender<RaisedQuestion>,
    lua: Option<LuaHost>,
) -> LocalTool {
    let handler = move |input: Value, ctx: ToolContext| -> LocalToolResult {
        let (raise, lua) = (raise.clone(), lua.clone());
        Box::pin(async move {
            let questions = question::parse_questions(&input)?;
            let (reply, answered) = oneshot::channel();
            // Batch and code_execution children dispatch with an empty id.
            let call = ctx.tool_use_id.clone().filter(|id| !id.is_empty());
            let raised = RaisedQuestion {
                questions: questions.clone(),
                call: call.clone().map(ToolCallId),
                run_id: ctx.event_tx.run_id(),
                scope: ctx.call.clone(),
                reply,
            };
            let answer = match raise.send(raised) {
                Ok(()) => ctx
                    .cancel
                    .race(answered)
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .unwrap_or(AskAnswer::Dismissed),
                Err(_) => AskAnswer::Dismissed,
            };
            let output = TextOutput {
                state: Some(question::answer_state(&questions, &answer)),
                ..TextOutput::from(question::format_answer(&questions, &answer))
            };
            if let (Some(lua), Some(call)) = (lua, call) {
                let row = lua.draw(answered_call(call, input, &output, &ctx), &ctx.event_tx);
                let _ = ctx.cancel.race(row).await;
            }
            Ok(output)
        })
    };
    LocalTool {
        handler: Arc::new(handler),
        audience: ToolAudience::MAIN,
    }
}

fn answered_call(
    call: String,
    input: Value,
    output: &TextOutput,
    ctx: &ToolContext,
) -> RestoreItem {
    RestoreItem {
        tool: Arc::from(QUESTION_TOOL_NAME),
        tool_use_id: call,
        output: output.text.clone(),
        input,
        is_error: false,
        tool_output_lines: ctx.tool_output_lines,
        theme_gen: None,
        clicks: Vec::new(),
        state: output.state.clone(),
        session_id: ctx.session_id.clone(),
        task_id: ctx.task_id.clone(),
        reason: RestoreReason::Rerender,
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum AskKind {
    Permission,
    Question,
    Auth,
}

impl AskKind {
    fn rendered_by(self, kinds: &AskKinds) -> bool {
        match self {
            Self::Permission => kinds.permission,
            Self::Question => kinds.question,
            Self::Auth => kinds.auth,
        }
    }
}

/// Who may answer an ask.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Audience {
    pub(crate) kind: AskKind,
    /// Every subscription that gave the asking work. Empty when any of it
    /// came from no subscription (a wake, a plugin), which follows the
    /// session default.
    pub(crate) given_by: Vec<SubscriptionId>,
}

/// Whether the host settles an ask in its subscribers' place: a permission
/// of work that only `AutoAllow` ones gave. `attendance` knows none for a
/// subscription that left, so its work waits. Every other ask is raised for
/// whoever answers it (decision 5).
pub(crate) fn allowed_once<'a>(
    audience: &Audience,
    attendance: impl Fn(&SubscriptionId) -> Option<&'a Attendance>,
) -> bool {
    audience.kind == AskKind::Permission
        && !audience.given_by.is_empty()
        && audience
            .given_by
            .iter()
            .all(|by| matches!(attendance(by), Some(Attendance::AutoAllow)))
}

/// Whether subscription `id` answers an ask: it renders the kind
/// (decision 6) and someone sits behind it. An `AutoAllow` script attends
/// only the work it alone gave, whose permissions the host already allowed,
/// so the asks of a TUI's run or a wake still count as unattended while
/// only scripts are attached. `Unattended` answers nothing.
pub(crate) fn answers(id: &SubscriptionId, subscriber: &Subscriber, audience: &Audience) -> bool {
    let attends = match subscriber.attendance {
        Attendance::Interactive => true,
        Attendance::AutoAllow => {
            !audience.given_by.is_empty() && audience.given_by.iter().all(|by| by == id)
        }
        Attendance::Unattended | Attendance::Unknown(_) => false,
    };
    attends && audience.kind.rendered_by(&subscriber.asks)
}

/// Whoever is parked on an ask.
pub(crate) enum Waiter {
    /// The agent that sent `PermissionRequest { id: request }`, listening on
    /// `answers` for an answer tagged with it.
    Permission {
        request: String,
        answers: UnboundedSender<String>,
    },
    Question {
        reply: oneshot::Sender<AskAnswer>,
        scope: Option<Arc<CallScope>>,
    },
    /// The agent that sent `AuthRequired`, listening on `answers` for
    /// [`LOGIN_RETRY`] or [`LOGIN_GIVE_UP`].
    Login { answers: UnboundedSender<String> },
}

impl Waiter {
    /// `false` when `answer` is not one this waiter can take.
    fn takes(&self, answer: &AskAnswer) -> bool {
        match self {
            Self::Permission { .. } => agent_answer(answer).is_some(),
            Self::Question { .. } => {
                matches!(answer, AskAnswer::Question { .. } | AskAnswer::Dismissed)
            }
            Self::Login { .. } => *answer == AskAnswer::Auth,
        }
    }

    pub(crate) fn settle(self, answer: AskAnswer) {
        match self {
            Self::Permission { request, answers } => {
                let answer = agent_answer(&answer).unwrap_or(AgentAnswer::Deny);
                let _ = answers.send(TaggedAnswer::new(request, answer).encode());
            }
            Self::Question { reply, .. } => {
                let _ = reply.send(answer);
            }
            Self::Login { answers } => {
                // Whoever withdraws it stopped the run, and any word would be
                // left for the next login that lapses.
                if answer == AskAnswer::Auth {
                    let _ = answers.send(LOGIN_RETRY.to_owned());
                }
            }
        }
    }

    /// The agent denies an unattended permission with its own reason, and an
    /// unattended login fails its run with the login error.
    pub(crate) fn unanswered(self) {
        match self {
            Self::Permission { request, answers } => {
                let _ = answers.send(TaggedAnswer::new(request, AgentAnswer::Unattended).encode());
            }
            Self::Question { reply, .. } => {
                let _ = reply.send(AskAnswer::Dismissed);
            }
            Self::Login { answers } => {
                let _ = answers.send(LOGIN_GIVE_UP.to_owned());
            }
        }
    }

    fn gone(&self) -> bool {
        match self {
            Self::Permission { answers, .. } | Self::Login { answers } => answers.is_closed(),
            Self::Question { reply, .. } => reply.is_closed(),
        }
    }

    /// The call it waits in, once that moved to the background. Never a
    /// permission's: the agent denies those of a moved call.
    fn moved_call(&self) -> Option<&str> {
        match self {
            Self::Question {
                scope: Some(scope), ..
            } => scope.home().map(|_| scope.id()),
            _ => None,
        }
    }
}

/// An ask raised as an event and not answered yet.
struct Pending {
    id: AskId,
    origin: Option<Origin>,
    /// The call parked on it, when one is known.
    call: Option<ToolCallId>,
    audience: Audience,
    waiter: Waiter,
    /// Whether an attached subscriber answers its kind.
    attended: bool,
    /// When `unattended_asks = { deny_after }` denies it, while nobody
    /// attends it.
    deadline: Option<Instant>,
}

impl Pending {
    /// Whether the end of the run open in the session of `origin` ends its
    /// wait. A call that did not move ends within its run, so such an ask is
    /// always that run's.
    fn ends_with_run(&self, origin: Option<&Origin>) -> bool {
        self.waiter.moved_call().is_none()
            && self.origin.as_ref().map(|origin| &origin.child)
                == origin.map(|origin| &origin.child)
    }

    /// A call stops waiting on its ask once it settled or moved, since a
    /// moved call withdraws its ask. A question inside a moved call waits
    /// until that call ends.
    fn stands(&self, view: &SessionView) -> bool {
        if self.waiter.gone() {
            return false;
        }
        if let Some(moved) = self.waiter.moved_call() {
            let state = view.root.calls.get(&ToolCallId(moved.to_owned()));
            return state.is_some_and(|state| state.call.ended_at.is_none());
        }
        let Some(call) = &self.call else {
            return true;
        };
        view.thread(self.origin.as_ref())
            .and_then(|thread| thread.calls.get(call))
            .is_none_or(|state| {
                matches!(state.call.status, ToolStatus::Pending | ToolStatus::Running)
                    && !state.call.backgrounded
            })
    }
}

/// The asks of one session tree, oldest first. Answers go by `AskId` only,
/// and the first one wins. An ask nobody attends waits per
/// `unattended_asks` (decision 7).
pub(crate) struct AskRouter {
    /// Where the main agent waits for answers.
    root: UnboundedSender<String>,
    unattended: UnattendedAsks,
    pending: Vec<Pending>,
}

impl AskRouter {
    pub(crate) fn new(root: UnboundedSender<String>, unattended: UnattendedAsks) -> Self {
        Self {
            root,
            unattended,
            pending: Vec::new(),
        }
    }

    /// Who waits on `request`: the main agent, or the subagent that sent it.
    pub(crate) fn permission_waiter(
        &self,
        request: &str,
        subagent: Option<&SubagentInfo>,
    ) -> Option<Waiter> {
        Some(Waiter::Permission {
            request: request.to_owned(),
            answers: self.channel_of(subagent)?,
        })
    }

    /// The main agent waits on a login, or `subagent` does.
    pub(crate) fn login_waiter(&self, subagent: Option<&SubagentInfo>) -> Option<Waiter> {
        let answers = self.channel_of(subagent)?;
        Some(Waiter::Login { answers })
    }

    /// Where the agent that asks listens. A session nested in a subagent has no
    /// channel and denies its own asks (82baf5d), so one that reaches here
    /// anyway is dropped, never parked.
    fn channel_of(&self, subagent: Option<&SubagentInfo>) -> Option<UnboundedSender<String>> {
        let Some(info) = subagent else {
            return Some(self.root.clone());
        };
        if info.answer_tx.is_none() {
            warn!(
                subagent = info.name,
                parent_tool_use_id = info.parent_tool_use_id,
                "dropping an ask of a subagent with no answer channel"
            );
        }
        info.answer_tx.clone()
    }

    /// A zero `deny_after` denies an ask nobody attends before anyone sees
    /// it, so it never waits and plugins never hear of it.
    fn denies_at_once(&self) -> bool {
        matches!(self.unattended, UnattendedAsks::DenyAfter(after) if after.is_zero())
    }

    /// Whether an ask that nobody attends ends before anyone sees it: any with a
    /// zero `deny_after`, and a login whatever `unattended_asks` says. Editors, `-p`
    /// and the SDK cannot show a login, and would hang on it for good.
    fn never_waits(&self, waiter: &Waiter) -> bool {
        self.denies_at_once() || matches!(waiter, Waiter::Login { .. })
    }

    /// Settles what nobody has to see: a permission [`allowed_once`], or an
    /// unattended ask that [`Self::never_waits`]. Hands the waiter back to be
    /// parked otherwise.
    pub(crate) fn admit(&self, allowed: bool, attended: bool, waiter: Waiter) -> Option<Waiter> {
        if allowed {
            waiter.settle(AskAnswer::Permission {
                answer: PermissionAnswer::AllowOnce,
            });
            return None;
        }
        if !attended && self.never_waits(&waiter) {
            waiter.unanswered();
            return None;
        }
        Some(waiter)
    }

    pub(crate) fn park(
        &mut self,
        id: AskId,
        origin: Option<Origin>,
        call: Option<ToolCallId>,
        audience: Audience,
        waiter: Waiter,
        attended: bool,
    ) {
        self.pending.push(Pending {
            id,
            origin,
            call,
            audience,
            waiter,
            attended,
            deadline: deadline(self.unattended, attended),
        });
    }

    /// Whether anybody attends a parked ask now that clients hear of it, which is
    /// when `deny_after` starts to count. `None` once it was settled, which one that
    /// [`Self::never_waits`] is here if its clients left before they heard of it.
    pub(crate) fn raise(&mut self, id: &AskId) -> Option<bool> {
        let at = self.pending.iter().position(|pending| pending.id == *id)?;
        let attended = self.pending[at].attended;
        if !attended && self.never_waits(&self.pending[at].waiter) {
            self.pending.remove(at).waiter.unanswered();
            return None;
        }
        self.pending[at].deadline = deadline(self.unattended, attended);
        Some(attended)
    }

    /// Delivers `answer` and returns the origin of the ask it resolved.
    pub(crate) fn answer(
        &mut self,
        id: &AskId,
        answer: AskAnswer,
    ) -> Result<Option<Origin>, ApiError> {
        let index = self
            .pending
            .iter()
            .position(|pending| pending.id == *id)
            .ok_or_else(|| ApiError::Rejected {
                code: RejectCode::AlreadyResolved,
                message: ALREADY_RESOLVED.into(),
            })?;
        if !self.pending[index].waiter.takes(&answer) {
            return Err(ApiError::Unsupported {
                feature: refused(&answer),
            });
        }
        let pending = self.pending.remove(index);
        pending.waiter.settle(answer);
        Ok(pending.origin)
    }

    /// Follows a change of who is attached: `attends` says whether anyone
    /// answers an ask now. Returns the asks that start to wait with nobody
    /// attending them. With a zero `deny_after` none waits, and the next
    /// deadline denies them.
    pub(crate) fn reattend(&mut self, attends: impl Fn(&Audience) -> bool) -> Vec<AskId> {
        let waits = !self.denies_at_once();
        let mut deserted = Vec::new();
        for pending in &mut self.pending {
            let attended = attends(&pending.audience);
            if attended == pending.attended {
                continue;
            }
            pending.attended = attended;
            pending.deadline = deadline(self.unattended, attended);
            if !attended && waits {
                deserted.push(pending.id.clone());
            }
        }
        deserted
    }

    /// An ask is waiting and nobody attached answers it.
    pub(crate) fn needs_input(&self) -> bool {
        self.pending.iter().any(|pending| !pending.attended)
    }

    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        self.pending
            .iter()
            .filter_map(|pending| pending.deadline)
            .min()
    }

    /// The asks whose `deny_after` ran out, for `AskResolved::Timeout`. Each
    /// is denied or dismissed as unattended.
    pub(crate) fn expire(&mut self) -> Vec<(AskId, Option<Origin>)> {
        let now = Instant::now();
        let (expired, kept): (Vec<Pending>, Vec<Pending>) = mem::take(&mut self.pending)
            .into_iter()
            .partition(|pending| pending.deadline.is_some_and(|deadline| deadline <= now));
        self.pending = kept;
        expired
            .into_iter()
            .map(|pending| {
                pending.waiter.unanswered();
                (pending.id, pending.origin)
            })
            .collect()
    }

    /// The asks whose call stopped waiting, for `AskResolved::Withdrawn`.
    /// Withdrawing denies or dismisses each, so nothing waits on an ask
    /// nobody can answer any more.
    pub(crate) fn withdraw_settled(&mut self, view: &SessionView) -> Vec<(AskId, Option<Origin>)> {
        self.take(|pending| !pending.stands(view), &AskAnswer::Dismissed)
    }

    /// The pending asks that are `allowed` once now that a subscriber attends
    /// as `AutoAllow`.
    pub(crate) fn allow_once(
        &mut self,
        allowed: impl Fn(&Audience) -> bool,
    ) -> Vec<(AskId, Option<Origin>)> {
        let allow = AskAnswer::Permission {
            answer: PermissionAnswer::AllowOnce,
        };
        self.take(|pending| allowed(&pending.audience), &allow)
    }

    /// A run's end stops the waits of its session, but none of a call that
    /// moved to the background: that work goes on, whoever's run ends.
    pub(crate) fn withdraw_thread(
        &mut self,
        origin: Option<&Origin>,
    ) -> Vec<(AskId, Option<Origin>)> {
        self.take(
            |pending| pending.ends_with_run(origin),
            &AskAnswer::Dismissed,
        )
    }

    fn take(
        &mut self,
        leaves: impl Fn(&Pending) -> bool,
        answer: &AskAnswer,
    ) -> Vec<(AskId, Option<Origin>)> {
        let (taken, kept): (Vec<Pending>, Vec<Pending>) =
            mem::take(&mut self.pending).into_iter().partition(leaves);
        self.pending = kept;
        taken
            .into_iter()
            .map(|pending| {
                pending.waiter.settle(answer.clone());
                (pending.id, pending.origin)
            })
            .collect()
    }
}

/// When `unattended_asks` denies an ask that nobody attends from now on.
/// `None` while someone attends it, or when `deny_after` is too long for
/// the clock.
fn deadline(unattended: UnattendedAsks, attended: bool) -> Option<Instant> {
    match unattended {
        UnattendedAsks::DenyAfter(after) if !attended => Instant::now().checked_add(after),
        _ => None,
    }
}

/// The feature key of an answer the ask cannot take: its kind, or the
/// permission answer this build cannot name.
fn refused(answer: &AskAnswer) -> String {
    match answer {
        AskAnswer::Permission {
            answer: PermissionAnswer::Unknown(raw),
        } => feature::unknown(Some(feature::ANSWER), raw),
        _ => serde_json::to_value(answer)
            .map(|raw| feature::unknown(Some(feature::ANSWER), &raw))
            .unwrap_or_default(),
    }
}

/// `Dismissed` denies. `None` for an answer that is no permission answer.
fn agent_answer(answer: &AskAnswer) -> Option<AgentAnswer> {
    let answer = match answer {
        AskAnswer::Permission { answer } => answer,
        AskAnswer::Dismissed => return Some(AgentAnswer::Deny),
        _ => return None,
    };
    Some(match answer {
        PermissionAnswer::AllowOnce => AgentAnswer::AllowOnce,
        PermissionAnswer::AllowSession => AgentAnswer::AllowSession,
        PermissionAnswer::AllowAlwaysProject => AgentAnswer::AllowAlwaysProject,
        PermissionAnswer::AllowAlwaysGlobal => AgentAnswer::AllowAlwaysGlobal,
        PermissionAnswer::Deny => AgentAnswer::Deny,
        PermissionAnswer::DenyWithGuidance { guidance } => {
            AgentAnswer::DenyWithGuidance(guidance.clone())
        }
        PermissionAnswer::DenyAlwaysProject => AgentAnswer::DenyAlwaysProject,
        PermissionAnswer::DenyAlwaysGlobal => AgentAnswer::DenyAlwaysGlobal,
        PermissionAnswer::Unknown(_) => return None,
    })
}

/// The file a `write` or `edit` permission would change, as it is now, so a
/// frontend never reads the disk. The old text is read at permission time,
/// before the tool takes its write lock. `None` for a call that names no file.
///
/// [`UNREAD_FILE`] when that cannot be said: an oversized file, a disk that does
/// not answer in time, or anything but a regular file, which a FIFO would block
/// the read on. A frontend shows no change then, and must not pass that off as a
/// new file.
pub(crate) async fn file_context(
    tool: &str,
    raw_input: &Value,
    cwd: &Path,
    home: Option<&Path>,
) -> Result<Option<FileContext>, &'static str> {
    let named = input_path(raw_input).filter(|_| FILE_CONTEXT_TOOLS.contains(&tool));
    let Some(named) = named else {
        return Ok(None);
    };
    let read = async { read_context(resolve_path(named, cwd, home)?).await };
    match in_time(read).await.flatten() {
        Some(context) => Ok(Some(context)),
        None => Err(UNREAD_FILE),
    }
}

/// What a disk answers, unless it takes longer than [`DISK_LIMIT`].
pub(crate) async fn in_time<T>(answer: impl Future<Output = T>) -> Option<T> {
    timeout(DISK_LIMIT, answer).await.ok()
}

async fn read_context(path: PathBuf) -> Option<FileContext> {
    let old_text = match fs::metadata(&path).await {
        Ok(meta) if meta.len() > MAX_FILE_CONTEXT_BYTES || !meta.is_file() => return None,
        Ok(_) => Some(fs::read_to_string(&path).await.ok()?),
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(_) => return None,
    };
    Some(FileContext { path, old_text })
}

/// `path`, or its schema alias `file_path`.
fn input_path(raw_input: &Value) -> Option<&str> {
    INPUT_PATH_FIELDS
        .iter()
        .find_map(|field| raw_input.get(field))?
        .as_str()
        .filter(|path| !path.is_empty())
}

/// `~`, `~/x` and relative paths become absolute. Other `~` spellings
/// (`~user`) have no expansion.
fn resolve_path(raw: &str, cwd: &Path, home: Option<&Path>) -> Option<PathBuf> {
    if raw == HOME {
        return home.map(Path::to_path_buf);
    }
    if raw.starts_with(HOME) {
        return home
            .zip(raw.strip_prefix(HOME_PREFIX))
            .map(|(home, rest)| home.join(rest));
    }
    Some(cwd.join(raw))
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::HashMap;
    use std::fs as std_fs;
    use std::iter;
    use std::sync::mpsc as std_mpsc;
    use std::time::Duration;

    use futures::future::join;
    use maki_agent::tools::ToolRegistry;
    use maki_agent::tools::test_support::stub_ctx_with;
    use maki_agent::{AgentEvent, AgentMode, CancelToken, EventSender, TaskHome};
    use maki_config::PluginsConfig;
    use maki_lua::{Interaction, PluginHost};
    use maki_protocol::{ClientInfo, ClientKind, SessionId};
    use maki_storage::id::MakiId;
    use serde_json::json;
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::runtime::Builder;
    use tokio::sync::mpsc::unbounded_channel;
    use tokio::task::spawn_blocking;
    use tokio::time;

    use super::*;

    const REQUEST: &str = "toolu_01";
    const FILE: &str = "src/notes.txt";
    const OLD_TEXT: &str = "old notes\n";
    const NEW_TEXT: &str = "new notes\n";
    const ASK: &str = "a-1";
    const OTHER_ASK: &str = "a-2";
    const SUBAGENT: &str = "helper";
    const PARENT_CALL: &str = "toolu_task";
    const BATCH_CALL: &str = "toolu_batch";
    const PLUGIN: &str = "batch";
    const CLIENT: &str = "asks-tests";
    const ME: &str = "sub-me";
    const OTHER: &str = "sub-other";
    const DENY_AFTER: Duration = Duration::from_secs(600);
    const RUN_ID: u64 = 7;
    const WRONG_RUN: &str = "a question names the run its call started in";
    const QUESTION_CALL: &str = "toolu_question";
    const ASKED: &str = "Which color?";
    const PICKED: &str = "Red";
    /// As the card of the plugin says it.
    const DISMISSED: &str = "Dismissed by user";
    const NOT_DRAWN: &str = "the row shows what the plugin draws";
    const NOT_STORED: &str = "a reload draws the row from the stored state";

    fn interactive() -> AskKinds {
        AskKinds {
            permission: true,
            question: true,
            ..AskKinds::default()
        }
    }

    /// `givers` holds the attendance of each client that gave the work, `None`
    /// for one that left.
    #[test_case(AskKind::Permission, &[Some(Attendance::AutoAllow)], true ; "auto_allow_allows_a_permission_once")]
    #[test_case(AskKind::Permission, &[Some(Attendance::AutoAllow), Some(Attendance::AutoAllow)], true ; "only_auto_allow_clients_allow_together")]
    #[test_case(AskKind::Permission, &[Some(Attendance::AutoAllow), Some(Attendance::Interactive)], false ; "an_interactive_message_is_asked")]
    #[test_case(AskKind::Permission, &[Some(Attendance::Interactive), Some(Attendance::AutoAllow)], false ; "an_auto_allow_message_loosens_nothing")]
    #[test_case(AskKind::Permission, &[Some(Attendance::AutoAllow), None], false ; "a_gone_client_allows_nothing")]
    #[test_case(AskKind::Question, &[Some(Attendance::AutoAllow)], false ; "auto_allow_still_asks_a_question")]
    #[test_case(AskKind::Permission, &[Some(Attendance::Interactive)], false ; "interactive_is_asked")]
    #[test_case(AskKind::Permission, &[Some(Attendance::Unattended)], false ; "unattended_is_raised_to_wait")]
    #[test_case(AskKind::Permission, &[], false ; "host_run_follows_the_session_default")]
    fn only_work_auto_allow_clients_gave_settles_its_permission(
        kind: AskKind,
        givers: &[Option<Attendance>],
        expected: bool,
    ) {
        let given_by: Vec<_> = (0..givers.len())
            .map(|nth| SubscriptionId(nth.to_string()))
            .collect();
        let audience = Audience {
            kind,
            given_by: given_by.clone(),
        };

        let allowed = allowed_once(&audience, |by| {
            let nth = given_by.iter().position(|giver| giver == by)?;
            givers[nth].as_ref()
        });

        assert_eq!(allowed, expected);
    }

    fn subscriber(attendance: Attendance, asks: AskKinds) -> Subscriber {
        Subscriber {
            attendance,
            asks,
            client: ClientInfo {
                name: CLIENT.into(),
                version: CLIENT.into(),
                kind: ClientKind::Tui,
            },
        }
    }

    fn permission_of(given_by: &[&str]) -> Audience {
        Audience {
            kind: AskKind::Permission,
            given_by: given_by
                .iter()
                .map(|id| SubscriptionId((*id).into()))
                .collect(),
        }
    }

    #[test_case(Attendance::Interactive, interactive(), &[OTHER], true ; "interactive_attends_another_run")]
    #[test_case(Attendance::Interactive, interactive(), &[], true ; "interactive_attends_a_wake")]
    #[test_case(Attendance::AutoAllow, interactive(), &[ME], true ; "auto_allow_attends_its_own_run")]
    #[test_case(Attendance::AutoAllow, interactive(), &[OTHER], false ; "auto_allow_leaves_another_run")]
    #[test_case(Attendance::AutoAllow, interactive(), &[ME, OTHER], false ; "auto_allow_leaves_work_another_client_added_to")]
    #[test_case(Attendance::AutoAllow, interactive(), &[], false ; "auto_allow_leaves_a_wake")]
    #[test_case(Attendance::Interactive, AskKinds::default(), &[], false ; "renders_nothing")]
    #[test_case(Attendance::Unattended, interactive(), &[ME], false ; "unattended_answers_nothing")]
    #[test_case(Attendance::Unknown(json!("later")), interactive(), &[ME], false ; "unknown_attendance_answers_nothing")]
    fn who_attends_a_permission(
        attendance: Attendance,
        asks: AskKinds,
        given_by: &[&str],
        expected: bool,
    ) {
        let me = SubscriptionId(ME.into());
        let attends = answers(&me, &subscriber(attendance, asks), &permission_of(given_by));
        assert_eq!(attends, expected);
    }

    /// The run open when the question reaches the driver may be another's.
    #[tokio::test]
    async fn a_question_names_the_run_its_call_started_in() {
        let (raise, mut raised) = unbounded_channel();
        let events = EventSender::new(unbounded_channel().0, RUN_ID);
        let ctx = stub_ctx_with(&AgentMode::Build, Some(&events), None);
        let input = json!({ "questions": [{ "question": ASK }] });

        let called = (question_tool(raise, None).handler)(input, ctx);
        let run = async { raised.recv().await.map(|question| question.run_id) };
        let (_, run) = join(called, run).await;

        assert_eq!(run, Some(RUN_ID), "{WRONG_RUN}");
    }

    /// The row holds the question too, as it does where the plugin asks by itself, and a
    /// reload can draw it again.
    #[test_case(AskAnswer::Question { answers: vec![vec![PICKED.into()]] }, PICKED ; "answered")]
    #[test_case(AskAnswer::Dismissed, DISMISSED ; "dismissed")]
    #[tokio::test]
    async fn the_plugin_draws_the_row_of_a_question(answer: AskAnswer, shown: &str) {
        let registry = Arc::new(ToolRegistry::new());
        let mut plugins = PluginHost::start(registry, Interaction::None, true).unwrap();
        let mut bundled = PluginsConfig::from_plugins(HashMap::new());
        bundled.names.retain(|name| name == QUESTION_TOOL_NAME);
        plugins.load_builtins(&bundled).unwrap();
        let (raise, mut raised) = unbounded_channel();
        let (events, mut heard) = unbounded_channel();
        let events = EventSender::new(events, RUN_ID);
        let ctx = stub_ctx_with(&AgentMode::Build, Some(&events), Some(QUESTION_CALL));
        let input = json!({ "questions": [{ "question": ASKED }] });

        let tool = question_tool(raise, Some(LuaHost::shared(plugins.event_handle())));
        let called = (tool.handler)(input, ctx);
        let answers = async {
            let asked = raised.recv().await.unwrap();
            asked.reply.send(answer).unwrap();
        };
        let (output, ()) = join(called, answers).await;

        let state = output.unwrap().state;
        assert!(state.is_some(), "{NOT_STORED}");
        let body = iter::from_fn(|| heard.try_recv().ok()).find_map(|envelope| {
            let AgentEvent::ToolSnapshot { id, snapshot, .. } = envelope.event else {
                return None;
            };
            (id == QUESTION_CALL).then_some(snapshot)
        });
        let body = body.expect(NOT_DRAWN).text();
        assert!(body.contains(ASKED) && body.contains(shown), "{body}");
    }

    fn router(root: UnboundedSender<String>) -> AskRouter {
        AskRouter::new(root, UnattendedAsks::Wait)
    }

    fn park_permission(router: &mut AskRouter, id: &str, origin: Option<Origin>, attended: bool) {
        let waiter = router.permission_waiter(REQUEST, None).unwrap();
        router.park(
            AskId(id.into()),
            origin,
            None,
            permission_of(&[]),
            waiter,
            attended,
        );
    }

    fn subagent(answer_tx: UnboundedSender<String>) -> SubagentInfo {
        SubagentInfo {
            parent_tool_use_id: PARENT_CALL.into(),
            name: SUBAGENT.into(),
            prompt: None,
            model: None,
            opts: None,
            answer_tx: Some(answer_tx),
            control: Arc::default(),
            parent_call: None,
            plugin: None,
        }
    }

    fn tagged(answer: AgentAnswer) -> String {
        TaggedAnswer::new(REQUEST, answer).encode()
    }

    #[test_case(AskAnswer::Dismissed, Some(AgentAnswer::Deny) ; "dismissed_denies")]
    #[test_case(AskAnswer::Question { answers: Vec::new() }, None ; "another_kind_is_refused")]
    #[test_case(AskAnswer::Permission { answer: PermissionAnswer::Unknown(json!("later")) }, None ; "an_unknown_answer_is_refused")]
    fn a_permission_takes_only_permission_answers(answer: AskAnswer, sent: Option<AgentAnswer>) {
        let (root, mut root_rx) = unbounded_channel();
        let mut router = router(root);
        park_permission(&mut router, ASK, None, true);

        let result = router.answer(&AskId(ASK.into()), answer);

        assert_eq!(result.is_ok(), sent.is_some());
        assert_eq!(root_rx.try_recv().ok(), sent.map(tagged));
    }

    #[test]
    fn a_run_end_withdraws_only_its_own_session_asks() {
        let child = Origin {
            parent_tool_call: ToolCallId(PARENT_CALL.into()),
            child: SessionId(SUBAGENT.into()),
            depth: 1,
        };
        let (root, _root_rx) = unbounded_channel();
        let mut router = router(root);
        for (id, origin) in [(ASK, None), (OTHER_ASK, Some(child.clone()))] {
            park_permission(&mut router, id, origin, true);
        }

        let withdrawn = router.withdraw_thread(Some(&child));

        assert_eq!(withdrawn, [(AskId(OTHER_ASK.into()), Some(child))]);
        assert!(
            router
                .answer(&AskId(ASK.into()), AskAnswer::Dismissed)
                .is_ok()
        );
    }

    #[test_case(false ; "the_root")]
    #[test_case(true ; "a_subagent")]
    fn a_withdrawn_permission_is_denied_to_its_waiter(from_subagent: bool) {
        let (root, mut root_rx) = unbounded_channel();
        let (child, mut child_rx) = unbounded_channel();
        let mut router = router(root);
        let info = from_subagent.then(|| subagent(child));
        let waiter = router.permission_waiter(REQUEST, info.as_ref()).unwrap();
        router.park(
            AskId(ASK.into()),
            None,
            None,
            permission_of(&[]),
            waiter,
            true,
        );

        router.withdraw_thread(None);

        let waiting = if from_subagent {
            &mut child_rx
        } else {
            &mut root_rx
        };
        assert_eq!(waiting.try_recv().ok(), Some(tagged(AgentAnswer::Deny)));
    }

    #[test_case(AskAnswer::Auth, true ; "the_user_signed_in")]
    #[test_case(AskAnswer::Dismissed, false ; "dismissed")]
    #[test_case(AskAnswer::Permission { answer: PermissionAnswer::AllowOnce }, false ; "another_kind")]
    fn a_login_is_tried_again_only_once_somebody_signed_in(answer: AskAnswer, retries: bool) {
        let (root, mut root_rx) = unbounded_channel();
        let mut router = router(root);
        park_login(&mut router, ASK, None, None);

        let result = router.answer(&AskId(ASK.into()), answer);

        assert_eq!(result.is_ok(), retries);
        let sent = retries.then(|| LOGIN_RETRY.to_owned());
        assert_eq!(root_rx.try_recv().ok(), sent);
    }

    /// Whoever waits hears nothing, or a later login of the same agent would take
    /// that for its own answer.
    #[test]
    fn a_withdrawn_login_says_nothing_and_leaves_the_others() {
        let child = Origin {
            parent_tool_call: ToolCallId(PARENT_CALL.into()),
            child: SessionId(SUBAGENT.into()),
            depth: 1,
        };
        let (root, mut root_rx) = unbounded_channel();
        let (sub, mut sub_rx) = unbounded_channel();
        let mut router = router(root);
        park_login(&mut router, ASK, None, None);
        park_login(&mut router, OTHER_ASK, Some(child.clone()), Some(sub));

        let withdrawn = router.withdraw_thread(None);

        assert_eq!(withdrawn, [(AskId(ASK.into()), None)]);
        assert!(root_rx.try_recv().is_err());
        let answered = router.answer(&AskId(OTHER_ASK.into()), AskAnswer::Auth);
        assert_eq!(answered, Ok(Some(child)));
        assert_eq!(sub_rx.try_recv().ok().as_deref(), Some(LOGIN_RETRY));
        assert!(root_rx.try_recv().is_err());
    }

    /// Where a permission waits for somebody to come, a login never does. One whose
    /// client left waits as every ask does.
    #[test]
    fn a_login_waits_only_if_somebody_saw_it() {
        let (root, mut root_rx) = unbounded_channel();
        let mut router = router(root);
        let unseen = router.login_waiter(None).unwrap();
        assert!(router.admit(false, false, unseen).is_none());
        assert_eq!(root_rx.try_recv().ok().as_deref(), Some(LOGIN_GIVE_UP));

        let seen = router.login_waiter(None).unwrap();
        assert!(router.admit(false, true, seen).is_some());
        park_login(&mut router, ASK, None, None);
        assert_eq!(router.reattend(|_| false), [AskId(ASK.into())]);
        assert!(router.needs_input() && root_rx.try_recv().is_err());
    }

    /// It had its client as it was made, and then waited behind an ask whose file was
    /// read.
    #[test_case(true ; "its_client_is_there")]
    #[test_case(false ; "its_client_left_meanwhile")]
    fn a_login_is_raised_only_if_somebody_is_left_to_see_it(attends: bool) {
        let (root, mut root_rx) = unbounded_channel();
        let mut router = router(root);
        park_login(&mut router, ASK, None, None);
        router.reattend(|_| attends);

        let raised = router.raise(&AskId(ASK.into()));

        assert_eq!(raised, attends.then_some(true));
        let told = (!attends).then(|| LOGIN_GIVE_UP.to_owned());
        assert_eq!(root_rx.try_recv().ok(), told);
        assert!(!router.needs_input());
    }

    fn park_login(
        router: &mut AskRouter,
        id: &str,
        origin: Option<Origin>,
        child: Option<UnboundedSender<String>>,
    ) {
        let info = child.map(subagent);
        let waiter = router.login_waiter(info.as_ref()).unwrap();
        let audience = Audience {
            kind: AskKind::Auth,
            given_by: Vec::new(),
        };
        router.park(AskId(id.into()), origin, None, audience, waiter, true);
    }

    fn park_question(
        router: &mut AskRouter,
        scope: Option<Arc<CallScope>>,
    ) -> oneshot::Receiver<AskAnswer> {
        let (reply, answered) = oneshot::channel();
        router.park(
            AskId(ASK.into()),
            None,
            None,
            Audience {
                kind: AskKind::Question,
                given_by: Vec::new(),
            },
            Waiter::Question { reply, scope },
            true,
        );
        answered
    }

    #[test_case(false, 1 ; "its_call_ends_with_the_run")]
    #[test_case(true, 0 ; "its_call_moved")]
    fn a_run_end_withdraws_a_question_unless_its_call_moved(moved: bool, withdrawn: usize) {
        let mut router = router(unbounded_channel().0);
        let scope = Arc::new(CallScope::new(BATCH_CALL.into(), &CancelToken::none()));
        let home = TaskHome {
            chat: MakiId::generate(),
            id: BATCH_CALL.into(),
            plugin: Arc::from(PLUGIN),
        };
        let _trigger = moved.then(|| scope.move_to(home).unwrap());
        let _answered = park_question(&mut router, Some(scope));

        assert_eq!(router.withdraw_thread(None).len(), withdrawn);
    }

    #[test]
    fn a_question_whose_call_gave_up_is_withdrawn() {
        let mut router = router(unbounded_channel().0);
        drop(park_question(&mut router, None));

        let withdrawn = router.withdraw_settled(&SessionView::default());

        assert_eq!(withdrawn, [(AskId(ASK.into()), None)]);
    }

    /// The wait starts when the last subscriber that answers the kind
    /// leaves, and a returning one stops it.
    #[tokio::test(start_paused = true)]
    async fn deny_after_counts_only_while_nobody_attends() {
        let (root, mut root_rx) = unbounded_channel();
        let mut router = AskRouter::new(root, UnattendedAsks::DenyAfter(DENY_AFTER));
        park_permission(&mut router, ASK, None, true);
        assert_eq!(router.next_deadline(), None);
        assert!(!router.needs_input());

        assert_eq!(router.reattend(|_| false), [AskId(ASK.into())]);
        assert!(router.needs_input());
        time::advance(DENY_AFTER / 2).await;
        assert_eq!(router.reattend(|_| true), Vec::<AskId>::new());
        time::advance(DENY_AFTER).await;
        assert!(router.expire().is_empty());

        router.reattend(|_| false);
        time::advance(DENY_AFTER).await;
        assert_eq!(router.expire(), [(AskId(ASK.into()), None)]);
        assert_eq!(
            root_rx.try_recv().ok(),
            Some(tagged(AgentAnswer::Unattended))
        );
        assert!(!router.needs_input());
    }

    /// No `AskPending` for an ask that never waits: it expires at once.
    #[tokio::test(start_paused = true)]
    async fn a_zero_deny_after_never_leaves_an_ask_waiting() {
        let unattended = UnattendedAsks::DenyAfter(Duration::ZERO);
        let mut router = AskRouter::new(unbounded_channel().0, unattended);
        park_permission(&mut router, ASK, None, true);

        assert_eq!(router.reattend(|_| false), Vec::<AskId>::new());
        assert_eq!(router.expire(), [(AskId(ASK.into()), None)]);
    }

    /// A wake follows the session default: an `Unattended` script attends
    /// nothing, so `unattended_asks` decides before anyone sees the ask.
    #[test_case(UnattendedAsks::DenyAfter(Duration::ZERO), Some(AgentAnswer::Unattended) ; "deny_now")]
    #[test_case(UnattendedAsks::Wait, None ; "wait")]
    #[tokio::test(start_paused = true)]
    async fn a_wake_ask_with_only_a_script_attached_follows_unattended_asks(
        unattended: UnattendedAsks,
        denied: Option<AgentAnswer>,
    ) {
        let (root, mut root_rx) = unbounded_channel();
        let mut router = AskRouter::new(root, unattended);
        let script = subscriber(Attendance::Unattended, interactive());
        let wake = permission_of(&[]);
        let attended = answers(&SubscriptionId(ME.into()), &script, &wake);
        let waiter = router.permission_waiter(REQUEST, None).unwrap();

        if let Some(waiter) = router.admit(false, attended, waiter) {
            router.park(AskId(ASK.into()), None, None, wake, waiter, attended);
        }
        time::advance(DENY_AFTER * 1000).await;

        assert!(router.expire().is_empty());
        assert_eq!(router.needs_input(), denied.is_none());
        assert_eq!(root_rx.try_recv().ok(), denied.map(tagged));
    }

    #[test_case(UnattendedAsks::Wait ; "wait")]
    #[test_case(UnattendedAsks::DenyAfter(Duration::MAX) ; "deny_after_past_the_clock")]
    #[tokio::test(start_paused = true)]
    async fn waiting_never_expires(unattended: UnattendedAsks) {
        let mut router = AskRouter::new(unbounded_channel().0, unattended);
        park_permission(&mut router, ASK, None, false);

        time::advance(DENY_AFTER * 1000).await;

        assert_eq!(router.next_deadline(), None);
        assert!(router.expire().is_empty());
        assert!(router.needs_input());
    }

    async fn context_of(
        tool: &str,
        raw: &str,
        cwd: &Path,
    ) -> Result<Option<FileContext>, &'static str> {
        file_context(
            tool,
            &json!({ "path": raw, "content": NEW_TEXT }),
            cwd,
            None,
        )
        .await
    }

    #[test_case(None ; "a_new_file_has_no_old_text")]
    #[test_case(Some(OLD_TEXT) ; "an_existing_file_has_its_text")]
    #[tokio::test]
    async fn a_write_names_the_file_as_it_is_now(on_disk: Option<&str>) {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(FILE);
        if let Some(text) = on_disk {
            std_fs::create_dir_all(path.parent().unwrap()).unwrap();
            std_fs::write(&path, text).unwrap();
        }

        let context = context_of(FILE_CONTEXT_TOOLS[0], FILE, dir.path()).await;

        assert_eq!(
            context,
            Ok(Some(FileContext {
                path,
                old_text: on_disk.map(str::to_owned),
            }))
        );
    }

    #[tokio::test]
    async fn an_oversized_file_gives_no_context() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(FILE);
        std_fs::create_dir_all(path.parent().unwrap()).unwrap();
        std_fs::write(&path, "x".repeat(MAX_FILE_CONTEXT_BYTES as usize + 1)).unwrap();

        assert_eq!(
            context_of(FILE_CONTEXT_TOOLS[0], FILE, dir.path()).await,
            Err(UNREAD_FILE)
        );
    }

    /// A directory stands in for a FIFO, which no test can make on Windows.
    #[tokio::test]
    async fn a_path_that_is_no_regular_file_gives_no_context() {
        let dir = TempDir::new().unwrap();
        std_fs::create_dir_all(dir.path().join(FILE)).unwrap();

        assert_eq!(
            context_of(FILE_CONTEXT_TOOLS[0], FILE, dir.path()).await,
            Err(UNREAD_FILE)
        );
    }

    #[tokio::test]
    async fn a_tool_that_changes_no_file_gives_no_context() {
        let dir = TempDir::new().unwrap();
        assert_eq!(context_of("bash", FILE, dir.path()).await, Ok(None));
    }

    #[test_case("~", Some("/home/me") ; "home")]
    #[test_case("~/notes.txt", Some("/home/me/notes.txt") ; "under_home")]
    #[test_case("~other/notes.txt", None ; "another_users_home")]
    #[test_case("notes.txt", Some("/work/notes.txt") ; "relative")]
    #[test_case("/etc/hosts", Some("/etc/hosts") ; "absolute")]
    fn paths_resolve_against_cwd_and_home(raw: &str, expected: Option<&str>) {
        let resolved = resolve_path(raw, Path::new("/work"), Some(Path::new("/home/me")));
        assert_eq!(resolved, expected.map(PathBuf::from));
    }

    /// Runs `test` on a runtime with one thread for the disk, by a paused clock.
    pub(crate) fn with_one_disk_thread(test: impl Future<Output = ()>) {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .max_blocking_threads(1)
            .build();
        runtime.unwrap().block_on(test);
    }

    /// The one thread hangs until the sender drops, as on a mount that is gone.
    /// The clock stands still meanwhile, unless the test moves it.
    pub(crate) async fn hang_the_disk() -> std_mpsc::Sender<()> {
        let (release, held) = std_mpsc::channel();
        let (began, begun) = oneshot::channel();
        spawn_blocking(move || {
            let _ = began.send(());
            let _ = held.recv();
        });
        begun.await.unwrap();
        release
    }

    /// Its call waits for the ask, and the ask for the file.
    #[test]
    fn a_disk_that_never_answers_gives_no_file_context() {
        with_one_disk_thread(async {
            let dir = TempDir::new().unwrap();
            let _hung = hang_the_disk().await;
            let asked = context_of(FILE_CONTEXT_TOOLS[0], FILE, dir.path());
            let (context, ()) = join(asked, time::advance(DISK_LIMIT)).await;
            assert_eq!(context, Err(UNREAD_FILE));
        });
    }
}
