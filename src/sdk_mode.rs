//! SDK streaming mode: `maki --print --input-format stream-json`.
//!
//! Wire protocol matches Claude Code's SDK interface so tools like Conductor, Windsurf, and custom
//! orchestrators work without adaptation. The stdin decoder turns each message into a command on
//! the session, and the shared Claude stream encoder writes what the session does.

use std::collections::HashMap;
use std::env;
use std::io::{self, Write as _};
use std::mem;
use std::path::Path;
use std::time::Instant;

use color_eyre::Result;
use color_eyre::eyre::{Context, bail, eyre};
use maki_protocol::{
    ApiError, Ask, AskAnswer, AskId, AskKinds, CancelTarget, ClientKind, Command, CommandInfo,
    ConfigChange, Encoder, Image, Mode, PermissionAnswer, PermissionAsk, PromptInput, QueueItemId,
    RejectCode, RunCause, Sequenced, SessionEvent, SessionId, SessionTotals, SessionView,
    StartConfig, TokenUsage,
};
use maki_providers::{ImageSource, plugin};
use maki_storage::{eprintln, stdin};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt, stdout};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tracing::warn;

use crate::bootstrap::Bootstrap;
use crate::claude_stream::{
    ClaudeStream, Frontend, HeadlessSession, INIT_SUBTYPE, MODEL_SPEC_SEPARATOR, Output, RunResult,
    WireUsage, add, claude_tool_name, model_id, since, system, wire_uuid,
};

const CLIENT: &str = "maki-sdk";
const BACKGROUND_USAGE_SUBTYPE: &str = "background_usage";
const CAN_USE_TOOL: &str = "can_use_tool";
const REQUEST_PREFIX: &str = "req_";
const ANTHROPIC_PROVIDER: &str = "anthropic";
const CLAUDE_MODEL_PREFIX: &str = "claude-";
/// Claude Code's `apiKeySource` names the env var a key came from.
const ANTHROPIC_KEY_VAR: &str = "ANTHROPIC_API_KEY";
const NO_API_KEY_SOURCE: &str = "none";
const DISALLOWED_MODEL: &str = "invalid or disallowed model";
const WRITER_CLOSED: &str = "stdout writer closed";

#[derive(Clone, Copy, PartialEq, Debug)]
enum PermissionMode {
    Default,
    AcceptEdits,
    Plan,
    BypassPermissions,
}

impl PermissionMode {
    const ALL: [Self; 4] = [
        Self::Default,
        Self::AcceptEdits,
        Self::Plan,
        Self::BypassPermissions,
    ];

    fn resolve(flag: Option<&str>, yolo: bool) -> Self {
        match flag {
            Some(s) => Self::parse(s).unwrap_or_else(|| {
                eprintln!("warning: unknown permission mode '{s}', using default");
                Self::Default
            }),
            None if yolo => Self::BypassPermissions,
            None => Self::Default,
        }
    }

    fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|mode| mode.as_str() == s)
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::AcceptEdits => "acceptEdits",
            Self::Plan => "plan",
            Self::BypassPermissions => "bypassPermissions",
        }
    }

    /// The host starts the plan file, where it keeps them.
    fn mode(self) -> Mode {
        match self {
            Self::Plan => Mode::Plan { path: None },
            _ => Mode::Build,
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Inbound {
    User {
        message: UserMessage,
    },
    ControlRequest {
        request_id: String,
        request: ControlRequest,
    },
    ControlResponse {
        response: ControlReply,
    },
    ControlCancelRequest {
        request_id: String,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize)]
struct UserMessage {
    content: Value,
}

#[derive(Deserialize)]
struct ControlRequest {
    subtype: String,
    #[serde(flatten)]
    extra: Value,
}

#[derive(Deserialize)]
#[serde(tag = "subtype", rename_all = "snake_case")]
enum ControlReply {
    Success {
        request_id: String,
        #[serde(default)]
        response: PermissionDecision,
    },
    Error {
        request_id: String,
        #[serde(default)]
        error: String,
    },
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct PermissionDecision {
    behavior: Option<String>,
    updated_permissions: Option<Value>,
    message: Option<String>,
}

/// Every line goes out stamped with the session and a wire id. A task writes
/// them, so a slow reader never holds up the session.
struct Writer {
    session_id: SessionId,
    lines: UnboundedSender<String>,
}

impl Writer {
    fn emit(&self, mut line: Value) -> Result<()> {
        line["session_id"] = json!(self.session_id);
        line["uuid"] = wire_uuid().into();
        self.lines
            .send(line.to_string())
            .map_err(|_| eyre!(WRITER_CLOSED))
    }

    fn control_response(&self, request_id: &str, outcome: Result<Value, String>) -> Result<()> {
        let response = match outcome {
            Ok(response) => {
                json!({"subtype": "success", "request_id": request_id, "response": response})
            }
            Err(error) => json!({"subtype": "error", "request_id": request_id, "error": error}),
        };
        self.emit(json!({"type": "control_response", "response": response}))
    }
}

async fn write_lines(mut lines: UnboundedReceiver<String>) -> io::Result<()> {
    let mut out = stdout();
    while let Some(mut line) = lines.recv().await {
        line.push('\n');
        out.write_all(line.as_bytes()).await?;
        out.flush().await?;
    }
    Ok(())
}

struct Sdk {
    session: HeadlessSession,
    writer: Writer,
    stream: ClaudeStream,
    /// What `set_model` with no model returns to.
    startup_model: String,
    mode: PermissionMode,
    /// When each prompt still unanswered was sent.
    sent: HashMap<QueueItemId, Instant>,
    /// When the run nobody prompted started.
    woken: Option<Instant>,
    /// Wire request id to the ask it stands for.
    requests: HashMap<String, AskId>,
    request_counter: u64,
    /// What every result so far reported.
    reported: SessionTotals,
    input_open: bool,
}

/// `false` when the stream ended before the session did, which the process
/// exits with. A client that is gone, or whose input cannot be read, ends the
/// session, and that is an error.
pub async fn run(boot: &Bootstrap) -> Result<bool> {
    let cli = &boot.launch.cli;
    cli.warn_ignored_flags();
    let mode = PermissionMode::resolve(cli.permission_mode.as_deref(), cli.yolo);
    let session = HeadlessSession::start(boot, frontend(mode)).await?;
    let (lines, unwritten) = unbounded_channel();
    let writer_task = tokio::spawn(write_lines(unwritten));
    let mut sdk = Sdk::new(session, lines, mode, cli.include_partial_messages);

    let served = serve(&mut sdk, boot).await;
    sdk.session.end().await;
    let unwritten = sdk.session.unwritten();
    drop(sdk);
    // First, as `served` only knows that the lines went nowhere, not why.
    writer_task.await?.context(unwritten)?;
    served
}

async fn serve(sdk: &mut Sdk, boot: &Bootstrap) -> Result<bool> {
    let opening = init(
        sdk.session.view(),
        &boot.launch.cwd,
        &sdk.startup_model,
        sdk.mode,
    );
    sdk.writer.emit(opening)?;
    let stop = boot.stop();
    let failure = loop {
        tokio::select! {
            // Raced with the stop, so a signal does not wait for the next line.
            next = stop.race(stdin::read_line()), if sdk.input_open => match next {
                Ok(Ok(Some(line))) => sdk.on_line(&line).await?,
                Ok(Ok(None)) | Err(_) => sdk.close_input().await,
                Ok(Err(e)) => return Err(e).context("read stdin"),
            },
            event = sdk.session.next() => match event {
                Some(event) => sdk.on_event(&event).await?,
                None => break sdk.session.cut_off(),
            },
            // A run that waits for an answer has no next line that would fail.
            () = sdk.writer.lines.closed() => bail!(WRITER_CLOSED),
        }
    };
    if let Some(message) = &failure {
        sdk.emit_result(RunResult::unrun(Vec::new(), message.clone(), None))?;
    }
    Ok(failure.is_none())
}

/// It answers permissions in every mode and after stdin closed, see
/// [`Sdk::on_permission`]. The host never answers for it.
fn frontend(mode: PermissionMode) -> Frontend {
    Frontend {
        name: CLIENT,
        kind: ClientKind::Sdk,
        asks: AskKinds {
            permission: true,
            ..AskKinds::default()
        },
        config: StartConfig {
            mode: Some(mode.mode()),
            ..StartConfig::default()
        },
        unattended_asks: None,
    }
}

fn init(view: &SessionView, cwd: &Path, model: &str, mode: PermissionMode) -> Value {
    let tools: Vec<&str> = view
        .tools
        .iter()
        .map(|tool| claude_tool_name(&tool.name))
        .collect();
    let commands: Vec<&str> = commands(view)
        .map(|command| command.name.as_str())
        .collect();
    system(
        INIT_SUBTYPE,
        json!({
            "cwd": cwd.to_string_lossy(),
            "tools": tools,
            "model": model_id(model),
            "permissionMode": mode.as_str(),
            "apiKeySource": api_key_source(model),
            "mcp_servers": [],
            "slash_commands": commands,
            "output_style": "default",
        }),
    )
}

/// Those of plugins open windows, which nobody draws here.
fn commands(view: &SessionView) -> impl Iterator<Item = &CommandInfo> {
    view.commands.iter().filter(|command| !command.plugin)
}

/// The same commands as the init message's `slash_commands`, in Claude Code's
/// `initialize` shape.
fn initialize_commands(view: &SessionView) -> Vec<Value> {
    commands(view)
        .map(|command| {
            json!({
                "name": command.name,
                "description": command.description,
                "argumentHint": command.hint.as_deref().unwrap_or_default(),
            })
        })
        .collect()
}

fn config(change: ConfigChange) -> Command {
    Command::Config { change }
}

impl Sdk {
    fn new(
        session: HeadlessSession,
        lines: UnboundedSender<String>,
        mode: PermissionMode,
        partial: bool,
    ) -> Self {
        let startup_model = session
            .view()
            .config
            .as_ref()
            .map(|config| config.model.clone())
            .unwrap_or_default();
        Self {
            writer: Writer {
                session_id: session.id().clone(),
                lines,
            },
            session,
            stream: ClaudeStream::new(partial, claude_tool_name),
            startup_model,
            mode,
            sent: HashMap::new(),
            woken: None,
            requests: HashMap::new(),
            request_counter: 0,
            reported: SessionTotals::default(),
            input_open: true,
        }
    }

    async fn on_line(&mut self, line: &str) -> Result<()> {
        if line.is_empty() {
            return Ok(());
        }
        let inbound = match serde_json::from_str(line) {
            Ok(inbound) => inbound,
            Err(e) => {
                let _ = writeln!(io::stderr(), "warning: ignoring malformed input line: {e}");
                return Ok(());
            }
        };
        match inbound {
            Inbound::User { message } => return self.prompt(message.content).await,
            Inbound::ControlRequest {
                request_id,
                request,
            } => return self.control_request(&request_id, request).await,
            Inbound::ControlResponse { response } => {
                let (request_id, answer) = permission_answer(response);
                self.answer(&request_id, answer).await;
            }
            Inbound::ControlCancelRequest { request_id } => {
                self.answer(&request_id, PermissionAnswer::Deny).await;
            }
            Inbound::Unknown => warn!(line, "ignoring an inbound message of unknown type"),
        }
        Ok(())
    }

    /// The text goes as typed: the host reads a leading slash command.
    async fn prompt(&mut self, content: Value) -> Result<()> {
        let text = content_text(&content).unwrap_or_else(|| content.to_string());
        let images = content_images(&content).iter().map(Image::from).collect();
        let input = PromptInput { text, images };
        let sent = self.session.send(Command::Prompt { input }).await;
        if let Some(item) = self.stream.prompted(sent) {
            self.sent.insert(item, Instant::now());
        }
        self.emit_outputs()
    }

    /// A request that was withdrawn is no longer here.
    async fn answer(&mut self, request_id: &str, answer: PermissionAnswer) {
        if let Some(ask) = self.requests.remove(request_id) {
            self.send_answer(ask, answer).await;
        }
    }

    async fn send_answer(&mut self, ask: AskId, answer: PermissionAnswer) {
        let answer = AskAnswer::Permission { answer };
        if let Err(e) = self.session.send(Command::Answer { ask, answer }).await {
            warn!(error = %e, "the session took no permission answer");
        }
    }

    async fn deny_unread(&mut self, ask: AskId) {
        warn!(ask = %ask.0, "denying tool permission: stdin closed");
        self.send_answer(ask, PermissionAnswer::Deny).await;
    }

    async fn command(&mut self, command: Command) -> Result<Value, String> {
        match self.session.send(command).await {
            Ok(_) => Ok(json!({})),
            Err(ApiError::Rejected {
                code: RejectCode::UnknownModel,
                ..
            }) => Err(DISALLOWED_MODEL.into()),
            Err(e) => Err(e.describe(&self.session.host_info())),
        }
    }

    async fn control_request(&mut self, request_id: &str, request: ControlRequest) -> Result<()> {
        let outcome = match request.subtype.as_str() {
            "initialize" => {
                if let Some(extra) = request.extra.as_object()
                    && (extra.contains_key("hooks") || extra.contains_key("agents"))
                {
                    let _ = writeln!(io::stderr(), "note: hooks/agents payloads are ignored");
                }
                Ok(json!({"commands": initialize_commands(self.session.view())}))
            }
            "interrupt" => {
                let target = CancelTarget::All;
                self.command(Command::Cancel { target }).await
            }
            "set_permission_mode" => {
                let mode = request.extra.get("mode").and_then(Value::as_str);
                match mode.and_then(PermissionMode::parse) {
                    Some(mode) => self.set_mode(mode).await,
                    None => Err(format!(
                        "invalid permission mode: {}",
                        mode.unwrap_or("<missing>")
                    )),
                }
            }
            "set_model" => match requested_model(request.extra.get("model"), &self.startup_model) {
                Some(model) => self.command(config(ConfigChange::Model { model })).await,
                None => Err(DISALLOWED_MODEL.into()),
            },
            other => Err(format!("unsupported: {other}")),
        };
        self.writer.control_response(request_id, outcome)
    }

    /// Leaving bypass turns off a yolo the flags turned on, so the client is
    /// asked again. Entering it allows what the client was asked and has not
    /// answered, since a script that switched may never answer it.
    async fn set_mode(&mut self, mode: PermissionMode) -> Result<Value, String> {
        // Plan again would start another plan file.
        if mode.mode() != self.mode.mode() {
            self.command(config(ConfigChange::Mode { mode: mode.mode() }))
                .await?;
        }
        let view = self.session.view();
        let yolo = view.config.as_ref().is_some_and(|config| config.yolo);
        if yolo && mode != PermissionMode::BypassPermissions {
            self.command(config(ConfigChange::Yolo { on: false }))
                .await?;
        }
        self.mode = mode;
        if mode == PermissionMode::BypassPermissions {
            for ask in mem::take(&mut self.requests).into_values() {
                self.send_answer(ask, PermissionAnswer::AllowOnce).await;
            }
        }
        Ok(json!({}))
    }

    /// stdin was the only source of answers, so the requests still out are
    /// denied, and so are later asks, unless bypass allows them.
    async fn close_input(&mut self) {
        self.input_open = false;
        for ask in mem::take(&mut self.requests).into_values() {
            self.deny_unread(ask).await;
        }
        // An ended session already said why on its stream.
        let _ = self.session.send(Command::EndInput).await;
    }

    async fn on_event(&mut self, event: &Sequenced) -> Result<()> {
        match &event.event {
            SessionEvent::RunStarted {
                cause: RunCause::Wake,
                ..
            } if event.origin.is_none() => self.woken = Some(Instant::now()),
            SessionEvent::Ask {
                id,
                ask: Ask::Permission(permission),
            } => self.on_permission(id, permission).await?,
            SessionEvent::AskResolved { id, .. } => self.requests.retain(|_, ask| ask != id),
            _ => {}
        }
        self.stream.on_event(self.session.view(), event);
        self.emit_outputs()?;
        if let SessionEvent::SessionEnded { totals, .. } = &event.event {
            self.report_unreported(&self.session.spent(totals))?;
        }
        Ok(())
    }

    fn emit_outputs(&mut self) -> Result<()> {
        let outputs: Vec<Output> = self.stream.drain().collect();
        outputs.into_iter().try_for_each(|output| self.emit(output))
    }

    /// Every permission gets an answer or goes to the caller, else its run
    /// waits forever. Bypass comes first, since the runs that background work
    /// wakes ask after stdin closed. It allows this one call: a session rule or
    /// yolo would still allow once the caller left bypass.
    async fn on_permission(&mut self, ask: &AskId, permission: &PermissionAsk) -> Result<()> {
        if self.mode == PermissionMode::BypassPermissions {
            self.send_answer(ask.clone(), PermissionAnswer::AllowOnce)
                .await;
        } else if self.input_open {
            self.can_use_tool(ask, permission)?;
        } else {
            self.deny_unread(ask.clone()).await;
        }
        Ok(())
    }

    fn can_use_tool(&mut self, ask: &AskId, permission: &PermissionAsk) -> Result<()> {
        self.request_counter += 1;
        let request_id = format!("{REQUEST_PREFIX}{}", self.request_counter);
        self.requests.insert(request_id.clone(), ask.clone());
        self.writer.emit(json!({
            "type": "control_request",
            "request_id": request_id,
            "request": {
                "subtype": CAN_USE_TOOL,
                "tool_name": claude_tool_name(&permission.tool),
                "input": permission.raw_input,
                "tool_use_id": permission.tool_call,
            },
        }))
    }

    fn emit(&mut self, output: Output) -> Result<()> {
        let (mut line, parent) = match output {
            Output::Assistant {
                content,
                model,
                usage,
                parent,
            } => (
                json!({
                    "type": "assistant",
                    "message": {
                        "id": wire_uuid(),
                        "model": model,
                        "role": "assistant",
                        "content": content,
                        "stop_reason": null,
                        "usage": WireUsage::from(&usage),
                    },
                }),
                parent,
            ),
            Output::User { content, parent } => (
                json!({"type": "user", "message": {"role": "user", "content": content}}),
                parent,
            ),
            Output::System { subtype, fields } => (system(subtype, fields), None),
            Output::Partial { event, parent } => {
                (json!({"type": "stream_event", "event": event}), parent)
            }
            Output::Result(run) => return self.emit_result(run),
        };
        if let Some(parent) = parent {
            line["parent_tool_use_id"] = parent.into();
        }
        self.writer.emit(line)
    }

    /// Timed from when its first prompt was sent, or its run woke.
    fn emit_result(&mut self, run: RunResult) -> Result<()> {
        let started = match &run.items[..] {
            [] => self.woken.take(),
            items => items.iter().filter_map(|item| self.sent.remove(item)).min(),
        };
        let duration_ms = started.map_or(0, |start| start.elapsed().as_millis());
        add(&mut self.reported, &run.totals);
        self.writer.emit(json!({
            "type": "result",
            "subtype": run.subtype,
            "is_error": run.is_error(),
            "duration_ms": duration_ms,
            "duration_api_ms": duration_ms,
            "num_turns": run.num_turns,
            "result": run.result,
            // Zero on an unpriced model, which is what its turns reported too.
            "total_cost_usd": run.totals.cost.unwrap_or_default(),
            "usage": WireUsage::from(&run.totals.usage),
        }))
    }

    /// Background work can spend after the last result. Results keep their
    /// shape, so that spend gets a message of its own.
    fn report_unreported(&self, spent: &SessionTotals) -> Result<()> {
        let unreported = since(spent, &self.reported);
        if unreported.usage == TokenUsage::default() {
            return Ok(());
        }
        self.writer.emit(system(
            BACKGROUND_USAGE_SUBTYPE,
            json!({
                "total_cost_usd": unreported.cost.unwrap_or_default(),
                "usage": WireUsage::from(&unreported.usage),
            }),
        ))
    }
}

/// Maki's anthropic provider reads `ANTHROPIC_API_KEY` unless a plugin took
/// the provider over.
fn api_key_source(spec: &str) -> &'static str {
    let anthropic = spec
        .split_once(MODEL_SPEC_SEPARATOR)
        .is_some_and(|(provider, _)| provider == ANTHROPIC_PROVIDER);
    let from_env = anthropic
        && !plugin::is_registered(ANTHROPIC_PROVIDER)
        && env::var_os(ANTHROPIC_KEY_VAR).is_some_and(|key| !key.is_empty());
    if from_env {
        ANTHROPIC_KEY_VAR
    } else {
        NO_API_KEY_SOURCE
    }
}

fn content_text(content: &Value) -> Option<String> {
    match content {
        Value::String(s) => Some(s.clone()),
        Value::Array(blocks) => Some(
            blocks
                .iter()
                .filter_map(|b| {
                    (b.get("type").and_then(Value::as_str) == Some("text"))
                        .then(|| b.get("text").and_then(Value::as_str))
                        .flatten()
                })
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        _ => None,
    }
}

/// Claude Code's image block is
/// `{"type":"image","source":{"type":"base64","media_type":"image/png","data":"..."}}`.
/// A block whose `source` is no `ImageSource` is skipped.
fn content_images(content: &Value) -> Vec<ImageSource> {
    let Value::Array(blocks) = content else {
        return Vec::new();
    };
    blocks
        .iter()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("image"))
        .filter_map(|b| serde_json::from_value::<ImageSource>(b.get("source")?.clone()).ok())
        .collect()
}

/// `None` with no model. A null model returns to the startup one, and a bare
/// Claude id runs on the anthropic provider. The host checks the rest against
/// its model policy.
fn requested_model(model: Option<&Value>, startup_model: &str) -> Option<String> {
    match model? {
        Value::Null => Some(startup_model.to_owned()),
        Value::String(id)
            if id.starts_with(CLAUDE_MODEL_PREFIX) && !id.contains(MODEL_SPEC_SEPARATOR) =>
        {
            Some(format!("{ANTHROPIC_PROVIDER}{MODEL_SPEC_SEPARATOR}{id}"))
        }
        Value::String(spec) => Some(spec.clone()),
        _ => None,
    }
}

fn permission_answer(reply: ControlReply) -> (String, PermissionAnswer) {
    match reply {
        ControlReply::Success {
            request_id,
            response,
        } => {
            let answer = match response.behavior.as_deref() {
                Some("allow") if response.updated_permissions.is_some() => {
                    PermissionAnswer::AllowSession
                }
                Some("allow") => PermissionAnswer::AllowOnce,
                Some("deny") => deny_with(response.message.unwrap_or_default()),
                _ => PermissionAnswer::Deny,
            };
            (request_id, answer)
        }
        ControlReply::Error { request_id, error } => (request_id, deny_with(error)),
    }
}

fn deny_with(guidance: String) -> PermissionAnswer {
    if guidance.is_empty() {
        PermissionAnswer::Deny
    } else {
        PermissionAnswer::DenyWithGuidance { guidance }
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use maki_protocol::{ToolCallId, ToolStatus};
    use maki_server::HostSettings;
    use maki_server::testing::{Turn, guarded_call, scripted_host};
    use maki_storage::StateDir;
    use tempfile::TempDir;
    use test_case::test_case;

    use super::*;
    use crate::cli::Cli;

    const DENY_MESSAGE: &str = "not now";
    const OUTSTANDING_REQ: &str = "req_1";
    const STARTUP_MODEL: &str = "anthropic/claude-sonnet-4-20250514";
    const COMMAND_NAME: &str = "compact";
    const COMMAND_DESCRIPTION: &str = "Summarize the conversation";
    const COMMAND_HINT: &str = "[focus]";
    const PLUGIN_COMMAND: &str = "memory";
    const WAKING_ARGS: [&str; 6] = [
        "maki",
        "-p",
        "--input-format",
        "stream-json",
        "--background-timeout",
        "30",
    ];
    /// The scripted tool that moves to the background, whose result wakes a run.
    const DETACHED_TOOL: &str = "detached";
    const MOVED_CALL: &str = "toolu_moved";
    const GUARDED_CALL: &str = "toolu_guarded";
    const NEXT_GUARDED_CALL: &str = "toolu_guarded_next";
    const PROMPT: &str = "fix the build";
    const REPLY: &str = "fixed";
    const NOT_OPENED: &str = "the session opens";
    const NOT_WRITTEN: &str = "the line is written";
    const NOT_SET: &str = "the session takes the setting";
    const ENDED_EARLY: &str = "the stream ended before the run did";
    const NOT_ASKED: &str = "the run ended without an ask";
    const ASKED: &str = "bypass never asks the caller";
    const STILL_YOLO: &str = "yolo ends with bypass";

    #[test_case("default", PermissionMode::Default)]
    #[test_case("acceptEdits", PermissionMode::AcceptEdits)]
    #[test_case("plan", PermissionMode::Plan)]
    #[test_case("bypassPermissions", PermissionMode::BypassPermissions)]
    fn permission_mode_roundtrip(s: &str, mode: PermissionMode) {
        assert_eq!(PermissionMode::parse(s), Some(mode));
        assert_eq!(mode.as_str(), s);
    }

    #[test_case(None, false, PermissionMode::Default ; "no_flags")]
    #[test_case(None, true, PermissionMode::BypassPermissions ; "yolo_bypasses")]
    #[test_case(Some("plan"), true, PermissionMode::Plan ; "explicit_mode_wins")]
    #[test_case(Some("bogus"), false, PermissionMode::Default ; "unknown_mode_defaults")]
    fn permission_mode_resolve(flag: Option<&str>, yolo: bool, expected: PermissionMode) {
        assert_eq!(PermissionMode::resolve(flag, yolo), expected);
    }

    #[test]
    fn content_text_extracts_from_all_shapes() {
        assert_eq!(content_text(&json!("hi")), Some("hi".into()));
        let blocks = json!([
            {"type": "text", "text": "a"},
            {"type": "image", "source": {}},
            {"type": "text", "text": "b"},
        ]);
        assert_eq!(content_text(&blocks), Some("a\nb".into()));
        assert_eq!(content_text(&json!(42)), None);
    }

    #[test]
    fn content_images_extracts_base64_blocks() {
        let blocks = json!([
            {"type": "text", "text": "look at this"},
            {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}},
            {"type": "image", "source": {"data": "x"}},
            {"type": "image", "source": {"type": "base64", "media_type": "image/jpeg", "data": "BBBB"}},
        ]);
        let data: Vec<String> = content_images(&blocks)
            .iter()
            .map(|image| image.data.to_string())
            .collect();
        assert_eq!(data, ["AAAA", "BBBB"]);
        assert!(content_images(&json!("hi")).is_empty());
    }

    #[test_case(Value::Null, Some(STARTUP_MODEL) ; "null_returns_to_the_startup_model")]
    #[test_case(json!("claude-opus-4-6"), Some("anthropic/claude-opus-4-6") ; "bare_claude_id")]
    #[test_case(json!("openai/gpt-4"), Some("openai/gpt-4") ; "explicit_provider")]
    #[test_case(json!("gpt-4o"), Some("gpt-4o") ; "unknown_passthrough")]
    #[test_case(json!(42), None ; "not_a_model")]
    fn requested_model_cases(requested: Value, expected: Option<&str>) {
        assert_eq!(
            requested_model(Some(&requested), STARTUP_MODEL).as_deref(),
            expected
        );
    }

    #[test_case(Some(COMMAND_HINT), COMMAND_HINT ; "with_hint")]
    #[test_case(None, "" ; "missing_hint_is_empty")]
    fn initialize_lists_the_session_commands(hint: Option<&str>, argument_hint: &str) {
        let view = SessionView {
            commands: vec![
                CommandInfo {
                    name: COMMAND_NAME.into(),
                    description: COMMAND_DESCRIPTION.into(),
                    hint: hint.map(Into::into),
                    ..CommandInfo::default()
                },
                CommandInfo {
                    name: PLUGIN_COMMAND.into(),
                    plugin: true,
                    ..CommandInfo::default()
                },
            ],
            ..SessionView::default()
        };
        assert_eq!(
            initialize_commands(&view),
            [json!({
                "name": COMMAND_NAME,
                "description": COMMAND_DESCRIPTION,
                "argumentHint": argument_hint,
            })]
        );
        let message = init(
            &view,
            Path::new("/"),
            STARTUP_MODEL,
            PermissionMode::Default,
        );
        assert_eq!(message["slash_commands"], json!([COMMAND_NAME]));
    }

    fn deny_with_message() -> PermissionAnswer {
        PermissionAnswer::DenyWithGuidance {
            guidance: DENY_MESSAGE.into(),
        }
    }

    #[test_case(json!({"subtype": "success", "response": {"behavior": "allow", "updatedInput": {}}}), PermissionAnswer::AllowOnce ; "success_allow")]
    #[test_case(json!({"subtype": "success", "response": {"behavior": "allow", "updatedPermissions": []}}), PermissionAnswer::AllowSession ; "success_allow_with_updated_permissions")]
    #[test_case(json!({"subtype": "success", "response": {"behavior": "deny", "message": DENY_MESSAGE}}), deny_with_message() ; "success_deny_with_message")]
    #[test_case(json!({"subtype": "success", "response": {"behavior": "deny", "message": ""}}), PermissionAnswer::Deny ; "success_deny_empty_message")]
    #[test_case(json!({"subtype": "success", "response": {"behavior": "something_else"}}), PermissionAnswer::Deny ; "success_unknown_behavior")]
    #[test_case(json!({"subtype": "success"}), PermissionAnswer::Deny ; "success_without_response")]
    #[test_case(json!({"subtype": "error", "error": DENY_MESSAGE}), deny_with_message() ; "error_with_message")]
    #[test_case(json!({"subtype": "error"}), PermissionAnswer::Deny ; "error_without_message")]
    fn a_control_response_answers_its_request(mut response: Value, expected: PermissionAnswer) {
        response["request_id"] = OUTSTANDING_REQ.into();
        let line = json!({"type": "control_response", "response": response});
        let Ok(Inbound::ControlResponse { response }) = serde_json::from_value::<Inbound>(line)
        else {
            panic!("a control_response line decodes as one");
        };
        assert_eq!(
            permission_answer(response),
            (OUTSTANDING_REQ.to_string(), expected)
        );
    }

    /// The SDK on a scripted session, without the process around it.
    struct Rig {
        sdk: Sdk,
        _lines: UnboundedReceiver<String>,
        _state: TempDir,
        _cwd: TempDir,
    }

    impl Rig {
        async fn open(mode: PermissionMode, script: Vec<Turn>) -> Self {
            let cwd = TempDir::new().unwrap();
            let (host, state) = scripted_host(script, HostSettings::default());
            let cli = Cli::parse_from(WAKING_ARGS);
            let storage = StateDir::from_path(state.path().to_path_buf());
            let session = HeadlessSession::open(host, &cli, cwd.path(), frontend(mode), &storage)
                .await
                .expect(NOT_OPENED);
            let (lines, written) = unbounded_channel();
            Self {
                sdk: Sdk::new(session, lines, mode, false),
                _lines: written,
                _state: state,
                _cwd: cwd,
            }
        }

        async fn prompt(&mut self) {
            self.sdk.prompt(json!(PROMPT)).await.expect(NOT_WRITTEN);
        }

        async fn switch(&mut self, mode: PermissionMode) {
            self.sdk.set_mode(mode).await.expect(NOT_SET);
        }

        async fn hear(&mut self, event: &Sequenced) {
            self.sdk.on_event(event).await.expect(NOT_WRITTEN);
        }

        /// The run's next ask, which the SDK has not heard of yet.
        async fn next_ask(&mut self) -> Sequenced {
            loop {
                let event = self.sdk.session.next().await.expect(ENDED_EARLY);
                if matches!(event.event, SessionEvent::Ask { .. }) {
                    return event;
                }
                let ended = matches!(event.event, SessionEvent::RunEnded { .. });
                assert!(!ended, "{NOT_ASKED}");
                self.hear(&event).await;
            }
        }

        async fn run_unasked(&mut self) {
            loop {
                let event = self.sdk.session.next().await.expect(ENDED_EARLY);
                self.hear(&event).await;
                assert!(self.sdk.requests.is_empty(), "{ASKED}");
                if matches!(event.event, SessionEvent::RunEnded { .. }) {
                    return;
                }
            }
        }

        /// Closes stdin and reads on until the session ended.
        async fn finish(&mut self) {
            self.sdk.close_input().await;
            while let Some(event) = self.sdk.session.next().await {
                self.hear(&event).await;
            }
        }

        fn status(&self, call: &str) -> &ToolStatus {
            let calls = &self.sdk.session.view().root.calls;
            &calls[&ToolCallId(call.into())].call.status
        }
    }

    fn guarded_run(call: &'static str) -> [Turn; 2] {
        [guarded_call(call), Turn::Text(REPLY)]
    }

    #[test_case(PermissionMode::BypassPermissions, None, ToolStatus::Done ; "bypass")]
    #[test_case(PermissionMode::Default, Some(PermissionMode::BypassPermissions), ToolStatus::Done ; "bypass_entered_later")]
    #[test_case(PermissionMode::BypassPermissions, Some(PermissionMode::Default), ToolStatus::Error ; "bypass_left_before")]
    #[test_case(PermissionMode::Default, None, ToolStatus::Error ; "default_mode")]
    #[test_case(PermissionMode::AcceptEdits, None, ToolStatus::Error ; "accept_edits")]
    #[test_case(PermissionMode::Plan, None, ToolStatus::Error ; "plan")]
    #[tokio::test(start_paused = true)]
    async fn only_bypass_allows_the_ask_of_a_woken_run(
        start: PermissionMode,
        switch: Option<PermissionMode>,
        expected: ToolStatus,
    ) {
        let mut script = vec![
            Turn::tool(MOVED_CALL, DETACHED_TOOL, json!({})),
            Turn::Text(REPLY),
        ];
        script.extend(guarded_run(GUARDED_CALL));
        let mut rig = Rig::open(start, script).await;
        rig.prompt().await;
        if let Some(mode) = switch {
            rig.switch(mode).await;
        }

        rig.finish().await;

        assert_eq!(rig.status(GUARDED_CALL), &expected);
    }

    #[test_case(Some(PermissionMode::BypassPermissions), ToolStatus::Done ; "bypass_allows_it")]
    #[test_case(Some(PermissionMode::AcceptEdits), ToolStatus::Error ; "another_mode_does_not")]
    #[test_case(None, ToolStatus::Error ; "a_closed_stdin_denies_it")]
    #[tokio::test(start_paused = true)]
    async fn what_waits_on_the_caller_follows_a_switch(
        switch: Option<PermissionMode>,
        expected: ToolStatus,
    ) {
        let mut rig = Rig::open(PermissionMode::Default, guarded_run(GUARDED_CALL).into()).await;
        rig.prompt().await;
        let ask = rig.next_ask().await;
        rig.hear(&ask).await;
        if let Some(mode) = switch {
            rig.switch(mode).await;
        }

        rig.finish().await;

        assert_eq!(rig.status(GUARDED_CALL), &expected);
    }

    /// The same call asks again, so bypass left no rule and no yolo behind.
    #[test_case(false ; "of_the_mode")]
    #[test_case(true ; "of_the_yolo_flag")]
    #[tokio::test(start_paused = true)]
    async fn leaving_bypass_asks_again(yolo: bool) {
        let mut script = Vec::from(guarded_run(GUARDED_CALL));
        script.extend(guarded_run(NEXT_GUARDED_CALL));
        let mut rig = Rig::open(PermissionMode::BypassPermissions, script).await;
        if yolo {
            let on = config(ConfigChange::Yolo { on: true });
            rig.sdk.command(on).await.expect(NOT_SET);
        }
        rig.prompt().await;
        rig.run_unasked().await;
        assert_eq!(rig.status(GUARDED_CALL), &ToolStatus::Done);

        rig.switch(PermissionMode::Default).await;
        rig.prompt().await;
        let ask = rig.next_ask().await;
        rig.hear(&ask).await;

        assert_eq!(rig.sdk.requests.len(), 1);
        let config = rig.sdk.session.view().config.as_ref();
        assert!(config.is_some_and(|config| !config.yolo), "{STILL_YOLO}");
        rig.finish().await;
        assert_eq!(rig.status(NEXT_GUARDED_CALL), &ToolStatus::Error);
    }

    #[tokio::test(start_paused = true)]
    async fn an_ask_unread_as_bypass_ends_goes_to_the_caller() {
        let script = guarded_run(GUARDED_CALL).into();
        let mut rig = Rig::open(PermissionMode::BypassPermissions, script).await;
        rig.prompt().await;
        let ask = rig.next_ask().await;

        rig.switch(PermissionMode::Default).await;
        rig.hear(&ask).await;

        assert_eq!(rig.sdk.requests.len(), 1);
        rig.finish().await;
        assert_eq!(rig.status(GUARDED_CALL), &ToolStatus::Error);
    }
}
