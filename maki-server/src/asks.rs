//! Who answers a session's asks. Each one follows the attendance of the
//! subscriber whose item started the run (decision 5), goes only to a
//! subscriber that renders its kind (decision 6), and its answer reaches
//! whoever waits on it: the main agent, a subagent or a `question` call.
//! A subagent's ask goes to the root's subscriber, named by its `origin`.

use std::io::ErrorKind;
use std::mem;
use std::path::{Path, PathBuf};

use maki_agent::SubagentInfo;
use maki_agent::permissions::{PermissionAnswer as AgentAnswer, TaggedAnswer};
use maki_agent::tools::{LocalTool, ToolAudience, local_tool};
use maki_protocol::{
    ApiError, AskAnswer, AskId, AskKinds, Attendance, FileContext, Origin, PermissionAnswer,
    Question, RejectCode, SessionView, ToolCallId, ToolStatus, feature,
};
use serde_json::Value;
use tokio::fs;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;
use tracing::warn;

use crate::services::question;

/// The tools whose permission names one file the call would change.
const FILE_CONTEXT_TOOLS: &[&str] = &["write", "edit"];
/// The driver reads the file inline, so a giant one would stall the stream.
const MAX_FILE_CONTEXT_BYTES: u64 = 256 * 1024;
const INPUT_PATH_FIELDS: &[&str] = &["path", "file_path"];
const HOME: &str = "~";
const HOME_PREFIX: &str = "~/";
const ALREADY_RESOLVED: &str = "the ask was resolved before this answer arrived";

/// A `question` call waiting on its answer.
pub(crate) struct RaisedQuestion {
    pub(crate) questions: Vec<Question>,
    pub(crate) call: Option<ToolCallId>,
    pub(crate) reply: oneshot::Sender<AskAnswer>,
}

/// Shadows the Lua `question` tool, with its audience, so a session's
/// questions reach the router. A send fails once the session's driver is
/// gone, which dismisses the call. A call nobody answers, or one cancelled
/// while it waited, reads as dismissed.
pub(crate) fn question_tool(raise: UnboundedSender<RaisedQuestion>) -> LocalTool {
    local_tool(ToolAudience::MAIN, move |input, ctx| {
        let raise = raise.clone();
        Box::pin(async move {
            let questions = question::parse_questions(&input)?;
            let (reply, answered) = oneshot::channel();
            let raised = RaisedQuestion {
                questions: questions.clone(),
                // Batch and code_execution children dispatch with an empty id.
                call: ctx.tool_use_id.filter(|id| !id.is_empty()).map(ToolCallId),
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
            Ok(question::format_answer(&questions, &answer))
        })
    })
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum AskKind {
    Permission,
    Question,
}

impl AskKind {
    fn rendered_by(self, kinds: &AskKinds) -> bool {
        match self {
            Self::Permission => kinds.permission,
            Self::Question => kinds.question,
        }
    }
}

#[derive(Debug, PartialEq)]
pub(crate) enum Route {
    /// Raised as an `Ask` for the subscriber to answer.
    Forward,
    /// Allowed once in the subscriber's place, saving nothing.
    AllowOnce,
    /// Nobody will answer it, so it is denied or dismissed at once.
    Unanswered,
}

/// `starter` is the attendance of the subscriber whose item started the
/// run. It is `None` when the host started the run (a wake, a plugin's
/// compaction) or its sender left, and then the session default holds: ask
/// whoever renders the kind. `renderer` is what the attached subscriber
/// renders. An ask nobody can render should wait per `unattended_asks`
/// (decision 7), which lands in WP10. Until then it is denied.
pub(crate) fn route(
    kind: AskKind,
    starter: Option<&Attendance>,
    renderer: Option<&AskKinds>,
) -> Route {
    match starter {
        Some(Attendance::AutoAllow) if kind == AskKind::Permission => Route::AllowOnce,
        Some(Attendance::Unattended | Attendance::Unknown(_)) => Route::Unanswered,
        _ if renderer.is_some_and(|kinds| kind.rendered_by(kinds)) => Route::Forward,
        _ => Route::Unanswered,
    }
}

/// Whoever is parked on an ask.
pub(crate) enum Waiter {
    /// The agent that sent `PermissionRequest { id: request }`, listening on
    /// `answers` for an answer tagged with it.
    Permission {
        request: String,
        answers: UnboundedSender<String>,
    },
    Question(oneshot::Sender<AskAnswer>),
}

impl Waiter {
    /// `false` when `answer` is not one this waiter can take.
    fn takes(&self, answer: &AskAnswer) -> bool {
        match self {
            Self::Permission { .. } => agent_answer(answer).is_some(),
            Self::Question(_) => {
                matches!(answer, AskAnswer::Question { .. } | AskAnswer::Dismissed)
            }
        }
    }

    pub(crate) fn settle(self, answer: AskAnswer) {
        match self {
            Self::Permission { request, answers } => {
                let answer = agent_answer(&answer).unwrap_or(AgentAnswer::Deny);
                let _ = answers.send(TaggedAnswer::new(request, answer).encode());
            }
            Self::Question(reply) => {
                let _ = reply.send(answer);
            }
        }
    }

    /// The agent denies an unattended permission with its own reason.
    pub(crate) fn unanswered(self) {
        match self {
            Self::Permission { request, answers } => {
                let _ = answers.send(TaggedAnswer::new(request, AgentAnswer::Unattended).encode());
            }
            Self::Question(reply) => {
                let _ = reply.send(AskAnswer::Dismissed);
            }
        }
    }

    fn gone(&self) -> bool {
        match self {
            Self::Permission { answers, .. } => answers.is_closed(),
            Self::Question(reply) => reply.is_closed(),
        }
    }
}

/// An ask raised as an event and not answered yet.
struct Pending {
    id: AskId,
    origin: Option<Origin>,
    /// The call parked on it, when one is known.
    call: Option<ToolCallId>,
    waiter: Waiter,
}

impl Pending {
    fn of_thread(&self, origin: Option<&Origin>) -> bool {
        self.origin.as_ref().map(|origin| &origin.child) == origin.map(|origin| &origin.child)
    }

    /// A call stops waiting on its ask once it settled or moved, since a
    /// moved call withdraws its ask.
    fn stands(&self, view: &SessionView) -> bool {
        if self.waiter.gone() {
            return false;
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

/// The asks of one session tree, oldest first. Answers go by `AskId` only.
pub(crate) struct AskRouter {
    /// Where the main agent waits for permission answers.
    root: UnboundedSender<String>,
    pending: Vec<Pending>,
}

impl AskRouter {
    pub(crate) fn new(root: UnboundedSender<String>) -> Self {
        Self {
            root,
            pending: Vec::new(),
        }
    }

    /// Who waits on `request`: the main agent, or the subagent that sent it.
    /// A session nested in a subagent has no channel and denies its own asks
    /// (82baf5d), so one that reaches here anyway is dropped, never parked.
    pub(crate) fn permission_waiter(
        &self,
        request: &str,
        subagent: Option<&SubagentInfo>,
    ) -> Option<Waiter> {
        let answers = match subagent {
            None => self.root.clone(),
            Some(info) => {
                let Some(answers) = info.answer_tx.clone() else {
                    warn!(
                        subagent = info.name,
                        parent_tool_use_id = info.parent_tool_use_id,
                        tool_use_id = request,
                        "dropping a subagent permission with no answer channel"
                    );
                    return None;
                };
                answers
            }
        };
        Some(Waiter::Permission {
            request: request.to_owned(),
            answers,
        })
    }

    pub(crate) fn park(
        &mut self,
        id: AskId,
        origin: Option<Origin>,
        call: Option<ToolCallId>,
        waiter: Waiter,
    ) {
        self.pending.push(Pending {
            id,
            origin,
            call,
            waiter,
        });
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

    /// The asks whose call stopped waiting, for `AskResolved::Withdrawn`.
    /// Withdrawing denies or dismisses each, so nothing waits on an ask
    /// nobody can answer any more.
    pub(crate) fn withdraw_settled(&mut self, view: &SessionView) -> Vec<(AskId, Option<Origin>)> {
        self.take(|pending| !pending.stands(view))
    }

    /// A run's end stops every wait of its session.
    pub(crate) fn withdraw_thread(
        &mut self,
        origin: Option<&Origin>,
    ) -> Vec<(AskId, Option<Origin>)> {
        self.take(|pending| pending.of_thread(origin))
    }

    /// Everything still pending once nobody can answer, like after a detach.
    pub(crate) fn unanswer_all(&mut self) -> Vec<(AskId, Option<Origin>)> {
        self.pending
            .drain(..)
            .map(|pending| {
                pending.waiter.unanswered();
                (pending.id, pending.origin)
            })
            .collect()
    }

    fn take(&mut self, leaves: impl Fn(&Pending) -> bool) -> Vec<(AskId, Option<Origin>)> {
        let (taken, kept): (Vec<Pending>, Vec<Pending>) =
            mem::take(&mut self.pending).into_iter().partition(leaves);
        self.pending = kept;
        taken
            .into_iter()
            .map(|pending| {
                pending.waiter.settle(AskAnswer::Dismissed);
                (pending.id, pending.origin)
            })
            .collect()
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
/// before the tool takes its write lock. `None` when that cannot be said:
/// an oversized file, or anything but a regular file, which a FIFO would
/// block the read on. A frontend shows that as no file context, never as a
/// new file.
pub(crate) async fn file_context(
    tool: &str,
    raw_input: &Value,
    cwd: &Path,
    home: Option<&Path>,
) -> Option<FileContext> {
    if !FILE_CONTEXT_TOOLS.contains(&tool) {
        return None;
    }
    let path = resolve_path(input_path(raw_input)?, cwd, home)?;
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
mod tests {
    use std::fs as std_fs;
    use std::sync::Arc;

    use maki_protocol::SessionId;
    use serde_json::json;
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::sync::mpsc::unbounded_channel;

    use super::*;

    const REQUEST: &str = "toolu_01";
    const FILE: &str = "src/notes.txt";
    const OLD_TEXT: &str = "old notes\n";
    const NEW_TEXT: &str = "new notes\n";
    const ASK: &str = "a-1";
    const OTHER_ASK: &str = "a-2";
    const SUBAGENT: &str = "helper";
    const PARENT_CALL: &str = "toolu_task";

    fn interactive() -> AskKinds {
        AskKinds {
            permission: true,
            question: true,
            ..AskKinds::default()
        }
    }

    #[test_case(AskKind::Permission, Some(Attendance::AutoAllow), Some(interactive()), Route::AllowOnce ; "auto_allow_allows_a_permission_once")]
    #[test_case(AskKind::Question, Some(Attendance::AutoAllow), Some(interactive()), Route::Forward ; "auto_allow_still_asks_a_question")]
    #[test_case(AskKind::Permission, Some(Attendance::Unattended), Some(interactive()), Route::Unanswered ; "unattended_denies")]
    #[test_case(AskKind::Permission, Some(Attendance::Unknown(json!("later"))), Some(interactive()), Route::Unanswered ; "unknown_attendance_denies")]
    #[test_case(AskKind::Permission, Some(Attendance::Interactive), Some(interactive()), Route::Forward ; "interactive_forwards")]
    #[test_case(AskKind::Permission, Some(Attendance::Interactive), Some(AskKinds::default()), Route::Unanswered ; "unrenderable_is_unanswered")]
    #[test_case(AskKind::Permission, None, Some(interactive()), Route::Forward ; "host_run_asks_whoever_renders")]
    #[test_case(AskKind::Permission, None, None, Route::Unanswered ; "nobody_attached")]
    fn an_ask_follows_the_run_starter_and_the_renderer(
        kind: AskKind,
        starter: Option<Attendance>,
        renderer: Option<AskKinds>,
        expected: Route,
    ) {
        assert_eq!(route(kind, starter.as_ref(), renderer.as_ref()), expected);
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
        let mut router = AskRouter::new(root);
        let waiter = router.permission_waiter(REQUEST, None).unwrap();
        router.park(AskId(ASK.into()), None, None, waiter);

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
        let mut router = AskRouter::new(root);
        for (id, origin) in [(ASK, None), (OTHER_ASK, Some(child.clone()))] {
            let waiter = router.permission_waiter(REQUEST, None).unwrap();
            router.park(AskId(id.into()), origin, None, waiter);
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
        let mut router = AskRouter::new(root);
        let info = from_subagent.then(|| subagent(child));
        let waiter = router.permission_waiter(REQUEST, info.as_ref()).unwrap();
        router.park(AskId(ASK.into()), None, None, waiter);

        router.withdraw_thread(None);

        let waiting = if from_subagent {
            &mut child_rx
        } else {
            &mut root_rx
        };
        assert_eq!(waiting.try_recv().ok(), Some(tagged(AgentAnswer::Deny)));
    }

    #[test]
    fn a_question_whose_call_gave_up_is_withdrawn() {
        let mut router = AskRouter::new(unbounded_channel().0);
        let (reply, answered) = oneshot::channel();
        router.park(AskId(ASK.into()), None, None, Waiter::Question(reply));
        drop(answered);

        let withdrawn = router.withdraw_settled(&SessionView::default());

        assert_eq!(withdrawn, [(AskId(ASK.into()), None)]);
    }

    async fn context_of(tool: &str, raw: &str, cwd: &Path) -> Option<FileContext> {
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
            Some(FileContext {
                path,
                old_text: on_disk.map(str::to_owned),
            })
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
            None
        );
    }

    /// A directory stands in for a FIFO, which no test can make on Windows.
    #[tokio::test]
    async fn a_path_that_is_no_regular_file_gives_no_context() {
        let dir = TempDir::new().unwrap();
        std_fs::create_dir_all(dir.path().join(FILE)).unwrap();

        assert_eq!(
            context_of(FILE_CONTEXT_TOOLS[0], FILE, dir.path()).await,
            None
        );
    }

    #[tokio::test]
    async fn a_tool_that_changes_no_file_gives_no_context() {
        let dir = TempDir::new().unwrap();
        assert_eq!(context_of("bash", FILE, dir.path()).await, None);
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
}
