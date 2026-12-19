//! ATIF v2.0 export: the portable trajectory document outside consumers read.
//!
//! One `trajectories` NDJSON document holds the root trajectory as steps, and
//! subagent transcripts become sibling trajectories linked by lineage. Only
//! what the session already stores is written: no per-step usage (maki has
//! none), no guessed canonical actions, and the `sh.maki` namespace for
//! everything the spec does not model.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use jiff::Timestamp;
use maki_providers::{
    ContentBlock, IMAGE_PLACEHOLDER, ImageSource, Message, MessageKind, Role, TaskAnswer,
};
use maki_storage::sessions::{LOG_FORMAT_VERSION, StoredSubagent, StoredTokenUsage};
use maki_storage::version;
use serde::Serialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::session::StoredSession;

pub const ATIF_VERSION: &str = "ATIF-v2.0";

const EXTENSION_NAMESPACE: &str = "sh.maki";
const TRAJECTORY_DOCUMENT: &str = "trajectory.atif.jsonl";
const TRAJECTORY_STEM: &str = "trajectory.atif";
const DOCUMENT_TYPE: &str = "trajectories";
const AGENT_NAME: &str = "maki";
const TASK_TOOL: &str = "task";
const MILLIS_PER_SECOND: f64 = 1000.0;
const SERIALIZE_FAILED: &str = "ATIF records are plain JSON";

type Extensions = BTreeMap<String, Value>;

/// What the export leaves in or out. The defaults keep the document small:
/// no system prompt, no host bookkeeping, no image bytes, subagents inline.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AtifOptions {
    pub include_system_prompt: bool,
    pub include_host_messages: bool,
    pub extract_media: bool,
    pub subagents: SubagentMode,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SubagentMode {
    /// Every trajectory in one file, as the spec models them.
    #[default]
    Inline,
    /// One file per agent, the root first.
    Split,
    /// The root trajectory only.
    Off,
}

/// The export: one NDJSON body per named document, plus the image files
/// `extract_media` pulled out of them.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct AtifExport {
    pub documents: Vec<(String, String)>,
    pub media: Vec<AtifMedia>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AtifMedia {
    /// Archive-relative, so a `MediaSource.uri` in the document resolves it.
    pub path: String,
    pub media_type: String,
    /// Base64, exactly as the session stored it.
    pub data: String,
}

pub fn to_atif(session: &StoredSession, options: &AtifOptions) -> AtifExport {
    let subagents = session
        .subagents()
        .iter()
        .map(|subagent| (subagent.tool_use_id.as_str(), subagent))
        .collect();
    Exporter {
        session,
        options,
        subagents,
        media: Vec::new(),
    }
    .export()
}

struct Exporter<'a> {
    session: &'a StoredSession,
    options: &'a AtifOptions,
    subagents: HashMap<&'a str, &'a StoredSubagent>,
    media: Vec<AtifMedia>,
}

impl Exporter<'_> {
    fn export(&mut self) -> AtifExport {
        let create_time = Timestamp::now().to_string();
        let session_id = self.session.id.to_string();
        let messages = Arc::clone(self.session.shared_messages());
        let root_steps = self.steps(&messages);
        let mut root = vec![
            meta_record(&create_time, LOG_FORMAT_VERSION),
            AtifRecord::Session {
                session_id: session_id.clone(),
                session: self.session_record(),
            },
            AtifRecord::Trajectory {
                session_id: Some(session_id.clone()),
                trajectory_id: session_id.clone(),
                trajectory: Box::new(self.root_trajectory(&root_steps)),
            },
        ];
        root.extend(step_records(&session_id, &session_id, root_steps));

        let mut documents = Vec::new();
        if self.options.subagents != SubagentMode::Off {
            let mut children: Vec<(String, Arc<Vec<Message>>)> = self
                .session
                .subagent_messages()
                .iter()
                .map(|(id, messages)| (id.clone(), Arc::clone(messages)))
                .collect();
            children.sort_by(|(a_id, _), (b_id, _)| {
                let a = self.subagents.get(a_id.as_str()).and_then(|s| s.started_at);
                let b = self.subagents.get(b_id.as_str()).and_then(|s| s.started_at);
                a.cmp(&b).then_with(|| a_id.cmp(b_id))
            });
            for (id, messages) in children {
                let (trajectory, steps) = self.child(&id, &messages);
                let mut records = vec![AtifRecord::Trajectory {
                    session_id: Some(session_id.clone()),
                    trajectory_id: id.clone(),
                    trajectory: Box::new(trajectory),
                }];
                records.extend(step_records(&session_id, &id, steps));
                match self.options.subagents {
                    SubagentMode::Inline => root.extend(records),
                    SubagentMode::Split => {
                        let mut document = vec![meta_record(&create_time, LOG_FORMAT_VERSION)];
                        document.extend(records);
                        documents.push((subagent_document(&id), render(&document)));
                    }
                    SubagentMode::Off => {}
                }
            }
        }
        documents.insert(0, (TRAJECTORY_DOCUMENT.to_owned(), render(&root)));

        AtifExport {
            documents,
            media: std::mem::take(&mut self.media),
        }
    }

    fn session_record(&self) -> SessionInfo {
        SessionInfo {
            title: (!self.session.title.is_empty()).then(|| self.session.title.clone()),
            start_time: rfc3339_secs(self.session.created_at),
            end_time: rfc3339_secs(self.session.updated_at),
        }
    }

    fn root_trajectory(&self, steps: &[Step]) -> Trajectory {
        Trajectory {
            parent_trajectory_id: None,
            parent_reason: None,
            parent_action_id: None,
            status: None,
            start_time: rfc3339_secs(self.session.created_at),
            end_time: rfc3339_secs(self.session.updated_at),
            agent: AgentMetadata {
                name: AGENT_NAME,
                version: Some(version::CURRENT),
                model: model_metadata(&self.session.model),
                system_instructions: self.system_instructions(),
            },
            environments: self.environments(),
            step_count: steps.len() as u64,
            first_step_id: (!steps.is_empty()).then_some(1),
            final_metrics: Some(self.root_metrics(steps)),
            extensions: self.model_usage(),
        }
    }

    fn child(&mut self, id: &str, messages: &[Message]) -> (Trajectory, Vec<Step>) {
        let stored = self.subagents.get(id).copied();
        let steps = self.steps(messages);
        let trajectory = Trajectory {
            parent_trajectory_id: Some(self.session.id.to_string()),
            parent_reason: Some("subagent"),
            parent_action_id: Some(id.to_owned()),
            status: None,
            start_time: stored.and_then(|s| s.started_at).and_then(rfc3339_secs),
            end_time: stored.and_then(|s| s.ended_at).and_then(rfc3339_secs),
            agent: AgentMetadata {
                name: AGENT_NAME,
                version: Some(version::CURRENT),
                model: stored
                    .and_then(|s| s.model.as_deref())
                    .and_then(model_metadata),
                system_instructions: None,
            },
            environments: self.environments(),
            step_count: steps.len() as u64,
            first_step_id: (!steps.is_empty()).then_some(1),
            final_metrics: stored.and_then(|s| s.cost).map(|cost| FinalMetrics {
                total_cost_usd: Some(cost),
                ..FinalMetrics::default()
            }),
            extensions: None,
        };
        (trajectory, steps)
    }

    fn system_instructions(&self) -> Option<String> {
        if !self.options.include_system_prompt {
            return None;
        }
        self.session
            .frame()
            .and_then(|frame| frame.prefix())
            .map(str::to_owned)
    }

    fn environments(&self) -> Vec<EnvironmentDefinition> {
        if self.session.cwd.is_empty() {
            return Vec::new();
        }
        vec![EnvironmentDefinition {
            cwd: Some(self.session.cwd.clone()),
        }]
    }

    fn root_metrics(&self, steps: &[Step]) -> FinalMetrics {
        let usage = self.session.token_usage;
        let mut extensions = Map::new();
        extensions.insert("usage_scope".into(), Value::from("session_and_descendants"));
        FinalMetrics {
            total_input_tokens: Some(
                usage
                    .input
                    .saturating_add(usage.cache_creation)
                    .saturating_add(usage.cache_read),
            ),
            total_output_tokens: Some(usage.output),
            total_cache_read_tokens: Some(usage.cache_read),
            total_cache_write_tokens: Some(usage.cache_creation),
            total_cost_usd: total_cost(self.session.usage_by_spec()),
            total_steps: Some(steps.len() as u64),
            total_llm_calls: Some(
                steps
                    .iter()
                    .filter(|step| step.source == StepSource::Agent)
                    .count() as u64,
            ),
            total_duration_ms: Some(duration_ms(
                self.session.created_at,
                self.session.updated_at,
            )),
            extensions: extension(extensions),
        }
    }

    fn model_usage(&self) -> Option<Extensions> {
        let usage = self.session.usage_by_spec();
        if usage.is_empty() {
            return None;
        }
        // `serde_json::Map` is sorted or insertion-ordered depending on whether
        // another crate in the build enabled `preserve_order`, so the order
        // must not come from the HashMap's iteration.
        let mut specs: Vec<(&String, &StoredTokenUsage)> = usage.iter().collect();
        specs.sort_by_key(|(spec, _)| spec.as_str());
        let model_usage: Map<String, Value> = specs
            .into_iter()
            .map(|(spec, entry)| {
                (
                    spec.clone(),
                    serde_json::to_value(entry).expect(SERIALIZE_FAILED),
                )
            })
            .collect();
        Some(Extensions::from([(
            EXTENSION_NAMESPACE.to_owned(),
            json!({ "model_usage": model_usage }),
        )]))
    }

    fn steps(&mut self, messages: &[Message]) -> Vec<Step> {
        let mut list = StepList::default();
        for (index, message) in messages.iter().enumerate() {
            list.steps_before.push(list.steps.len());
            let mapped = if message.compaction.is_some() {
                StepContent::default()
            } else {
                self.map_blocks(&message.content)
            };
            fold_results(message, &mut list);
            self.push_step(message, index, mapped, &mut list);
        }
        list.finish()
    }

    fn map_blocks(&mut self, blocks: &[ContentBlock]) -> StepContent {
        let mut mapped = StepContent::default();
        for block in blocks {
            match block {
                ContentBlock::Text { text } => {
                    mapped
                        .content
                        .push(ContentPart::Text { text: text.clone() });
                }
                ContentBlock::Thinking {
                    thinking,
                    signature,
                    ..
                } => mapped.content.push(ContentPart::Reasoning {
                    reasoning: Reasoning {
                        text: Some(thinking.clone()),
                        signature: signature.clone(),
                    },
                }),
                ContentBlock::RedactedThinking { .. } => mapped.redacted_thinking += 1,
                ContentBlock::EncryptedReasoning { .. } => mapped.encrypted_reasoning += 1,
                ContentBlock::ToolUse {
                    id, name, input, ..
                } => {
                    mapped.content.push(ContentPart::Action {
                        action_id: id.clone(),
                    });
                    mapped.actions.push(self.action(id, name, input));
                }
                ContentBlock::ToolResult { .. } => {}
                ContentBlock::Image { source } => {
                    let part = self.image(source, &mut mapped.images_dropped);
                    mapped.content.push(part);
                }
                ContentBlock::Unknown(raw) => mapped.content.push(ContentPart::Data {
                    data: json_object(raw),
                }),
            }
        }
        mapped
    }

    fn push_step(&self, message: &Message, index: usize, mapped: StepContent, list: &mut StepList) {
        if message.is_from_host() && !self.options.include_host_messages {
            return;
        }
        let mut extensions = Map::new();
        if mapped.redacted_thinking > 0 {
            extensions.insert(
                "redacted_thinking".into(),
                Value::from(mapped.redacted_thinking),
            );
        }
        if mapped.encrypted_reasoning > 0 {
            extensions.insert(
                "encrypted_reasoning".into(),
                Value::from(mapped.encrypted_reasoning),
            );
        }
        if mapped.images_dropped > 0 {
            extensions.insert("images_dropped".into(), Value::from(mapped.images_dropped));
        }
        if message.is_from_host() {
            extensions.insert("message_kind".into(), Value::from(kind_name(&message.kind)));
            if !message.receipts.is_empty() {
                extensions.insert("receipts".into(), json!(&message.receipts));
            }
            if let Some(answers) = &message.answers {
                extensions.insert(
                    "answers".into(),
                    match answers {
                        TaskAnswer::Settles(settled) => json!({ "settles": settled }),
                        TaskAnswer::Part(settled) => json!({ "partial": settled }),
                    },
                );
            }
        }
        let compaction = message.compaction.as_ref().map(|mark| {
            if let Some(plugin) = &mark.plugin {
                extensions.insert("compaction".into(), json!({ "plugin": plugin }));
            }
            CompactionInfo {
                boundary: "replace",
                step_id_start: None,
                step_id_end: None,
                summary: summary_text(&message.content),
            }
        });
        let head_start = message
            .compaction
            .as_ref()
            .map(|mark| (index + 1).saturating_sub(mark.len.max(1)));
        if mapped.content.is_empty()
            && mapped.actions.is_empty()
            && compaction.is_none()
            && extensions.is_empty()
        {
            return;
        }
        let source = if compaction.is_some() || message.is_from_host() {
            StepSource::System
        } else if message.role == Role::Assistant {
            StepSource::Agent
        } else {
            StepSource::User
        };
        let stamp = message.created_at.and_then(rfc3339_millis);
        let stop_reason = if source == StepSource::Agent {
            Some(if mapped.actions.is_empty() {
                "completed"
            } else {
                "tools"
            })
        } else {
            None
        };
        let step_index = list.steps.len();
        for (action_index, action) in mapped.actions.iter().enumerate() {
            list.actions
                .insert(action.action_id.clone(), (step_index, action_index));
        }
        list.steps.push(Step {
            step_id: step_index as u64 + 1,
            source,
            start_time: stamp.clone(),
            end_time: stamp,
            compaction,
            content: mapped.content,
            actions: mapped.actions,
            stop_reason,
            extensions: extension(extensions),
        });
        if let Some(head_start) = head_start {
            list.compactions.push((step_index, head_start));
        }
    }

    fn action(&self, id: &str, name: &str, input: &Value) -> Action {
        Action {
            action_id: id.to_owned(),
            action_type: "tool",
            executor: Some(if name == TASK_TOOL {
                "client"
            } else {
                "environment"
            }),
            name: name.to_owned(),
            arguments: input.is_object().then(|| input.clone()),
            output: Vec::new(),
            errored: None,
            end_time: None,
            canonical: self.canonical(id, name, input),
        }
    }

    fn canonical(&self, id: &str, name: &str, input: &Value) -> Option<CanonicalAction> {
        match name {
            "bash" => Some(CanonicalAction::ShellCommand {
                shell_command: ShellCommand {
                    command: arg(input, "command")?,
                    cwd: arg(input, "workdir").or_else(|| arg(input, "cwd")),
                },
            }),
            "read" => Some(CanonicalAction::FileRead {
                file_read: FileRead {
                    path: path_arg(input)?,
                },
            }),
            "write" => Some(CanonicalAction::FileWrite {
                file_write: FileWrite {
                    path: path_arg(input)?,
                    operation: Some(
                        if input
                            .get("append")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                        {
                            "append"
                        } else {
                            "create"
                        },
                    ),
                },
            }),
            "edit" => Some(CanonicalAction::FileWrite {
                file_write: FileWrite {
                    path: path_arg(input)?,
                    operation: Some("edit"),
                },
            }),
            "glob" => Some(CanonicalAction::FileSearch {
                file_search: FileSearch {
                    query: arg(input, "pattern")?,
                    directory: arg(input, "path"),
                },
            }),
            "list" => Some(CanonicalAction::FileList {
                file_list: FileList {
                    directory: arg(input, "path")?,
                },
            }),
            "webfetch" => Some(CanonicalAction::WebFetch {
                web_fetch: WebFetch {
                    url: arg(input, "url")?,
                },
            }),
            "task" => Some(CanonicalAction::Subagent {
                subagent: Subagent {
                    trajectory_id: self.subagent_trajectory(id),
                    agent_name: self
                        .subagents
                        .get(id)
                        .map(|stored| stored.name.clone())
                        .or_else(|| arg(input, "subagent_type")),
                },
            }),
            "code_execution" => Some(CanonicalAction::ScriptExec {
                script_exec: ScriptExec {
                    language: Some("python"),
                    source: arg(input, "code"),
                },
            }),
            "question" => Some(CanonicalAction::Elicitation {
                elicitation: Elicitation {
                    question: input
                        .get("questions")?
                        .as_array()?
                        .first()?
                        .get("question")?
                        .as_str()?
                        .to_owned(),
                    choices: question_choices(input),
                },
            }),
            "skill" => Some(CanonicalAction::SkillActivate {
                skill_activate: SkillActivate {
                    skill_name: arg(input, "name")?,
                },
            }),
            _ => None,
        }
    }

    fn subagent_trajectory(&self, id: &str) -> Option<String> {
        (self.options.subagents != SubagentMode::Off
            && self.session.subagent_messages().contains_key(id))
        .then(|| id.to_owned())
    }

    fn image(&mut self, source: &ImageSource, dropped: &mut usize) -> ContentPart {
        if !self.options.extract_media {
            *dropped += 1;
            return ContentPart::Text {
                text: IMAGE_PLACEHOLDER.to_owned(),
            };
        }
        let digest = Sha256::digest(source.data.as_bytes());
        let hash: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        let extension = source.media_type.mime().rsplit('/').next().unwrap_or("bin");
        let path = format!("images/{hash}.{extension}");
        if !self.media.iter().any(|media| media.path == path) {
            self.media.push(AtifMedia {
                path: path.clone(),
                media_type: source.media_type.mime().to_owned(),
                data: source.data.to_string(),
            });
        }
        ContentPart::Image {
            source: MediaSource {
                media_type: source.media_type.mime().to_owned(),
                uri: path,
            },
        }
    }
}

fn fold_results(message: &Message, list: &mut StepList) {
    for block in &message.content {
        let ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
            ..
        } = block
        else {
            continue;
        };
        let Some(&(step, action)) = list.actions.get(tool_use_id) else {
            continue;
        };
        let action = &mut list.steps[step].actions[action];
        action.output.push(ContentPart::Text {
            text: content.clone(),
        });
        if *is_error {
            action.errored = Some(true);
        }
        if let Some(stamp) = message.created_at.and_then(rfc3339_millis) {
            action.end_time = Some(stamp.clone());
            list.steps[step].end_time = Some(stamp);
        }
    }
}

fn summary_text(blocks: &[ContentBlock]) -> Option<String> {
    let text: Vec<&str> = blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    (!text.is_empty()).then(|| text.join("\n"))
}

fn kind_name(kind: &MessageKind) -> &'static str {
    match kind {
        MessageKind::Turn => "turn",
        MessageKind::Observation => "observation",
        MessageKind::ContextUpdate(_) => "context_update",
    }
}

fn arg(input: &Value, key: &str) -> Option<String> {
    input.get(key)?.as_str().map(str::to_owned)
}

fn path_arg(input: &Value) -> Option<String> {
    arg(input, "path").or_else(|| arg(input, "file_path"))
}

fn question_choices(input: &Value) -> Option<Vec<String>> {
    let choices: Vec<String> = input
        .get("questions")?
        .as_array()?
        .first()?
        .get("options")?
        .as_array()?
        .iter()
        .filter_map(|option| option.get("label")?.as_str().map(str::to_owned))
        .collect();
    (!choices.is_empty()).then_some(choices)
}

fn json_object(value: &Value) -> Value {
    match value {
        Value::Object(_) => value.clone(),
        other => json!({ "value": other }),
    }
}

fn model_metadata(spec: &str) -> Option<ModelMetadata> {
    let spec = spec.trim();
    if spec.is_empty() {
        return None;
    }
    let (provider, name) = spec.split_once('/').unwrap_or(("", spec));
    Some(ModelMetadata {
        name: (!name.is_empty()).then(|| name.to_owned()),
        provider: (!provider.is_empty()).then(|| provider.to_owned()),
    })
}

fn total_cost(usage: &HashMap<String, StoredTokenUsage>) -> Option<f64> {
    if usage.is_empty() {
        return None;
    }
    usage.values().map(|entry| entry.cost).sum()
}

fn duration_ms(start: u64, end: u64) -> f64 {
    end.saturating_sub(start) as f64 * MILLIS_PER_SECOND
}

fn rfc3339_secs(epoch: u64) -> Option<String> {
    let secs = i64::try_from(epoch).ok()?;
    Some(Timestamp::from_second(secs).ok()?.to_string())
}

fn rfc3339_millis(epoch: u64) -> Option<String> {
    let millis = i64::try_from(epoch).ok()?;
    Some(Timestamp::from_millisecond(millis).ok()?.to_string())
}

fn extension(data: Map<String, Value>) -> Option<Extensions> {
    (!data.is_empty())
        .then(|| Extensions::from([(EXTENSION_NAMESPACE.to_owned(), Value::Object(data))]))
}

fn meta_record(create_time: &str, log_format: u32) -> AtifRecord {
    AtifRecord::Meta {
        meta: DocumentMeta {
            schema_version: ATIF_VERSION,
            document_type: DOCUMENT_TYPE,
            create_time: create_time.to_owned(),
            extensions: Some(Extensions::from([(
                EXTENSION_NAMESPACE.to_owned(),
                json!({ "log_format": log_format }),
            )])),
        },
    }
}

fn step_records(session_id: &str, trajectory_id: &str, steps: Vec<Step>) -> Vec<AtifRecord> {
    steps
        .into_iter()
        .map(|step| AtifRecord::Step {
            session_id: Some(session_id.to_owned()),
            trajectory_id: trajectory_id.to_owned(),
            step: Box::new(step),
        })
        .collect()
}

fn subagent_document(id: &str) -> String {
    format!("{TRAJECTORY_STEM}.{}.jsonl", file_component(id))
}

fn file_component(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn render(records: &[AtifRecord]) -> String {
    records
        .iter()
        .map(|record| {
            let mut line = serde_json::to_string(record).expect(SERIALIZE_FAILED);
            line.push('\n');
            line
        })
        .collect()
}

#[derive(Default)]
struct StepContent {
    content: Vec<ContentPart>,
    actions: Vec<Action>,
    redacted_thinking: usize,
    encrypted_reasoning: usize,
    images_dropped: usize,
}

#[derive(Default)]
struct StepList {
    steps: Vec<Step>,
    /// action id -> (step, action) so a later result can find its call.
    actions: BTreeMap<String, (usize, usize)>,
    /// Steps emitted before each message, for compaction ranges.
    steps_before: Vec<usize>,
    /// (compaction step, first message of the head it replaced).
    compactions: Vec<(usize, usize)>,
}

impl StepList {
    fn finish(self) -> Vec<Step> {
        let Self {
            mut steps,
            compactions,
            steps_before,
            ..
        } = self;
        for (step_index, head_start) in compactions {
            let start = steps_before.get(head_start).copied().unwrap_or_default() as u64 + 1;
            if let Some(compaction) = steps[step_index].compaction.as_mut() {
                compaction.step_id_start = Some(start);
                compaction.step_id_end = Some(step_index as u64 + 1);
            }
        }
        steps
    }
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum AtifRecord {
    Meta {
        meta: DocumentMeta,
    },
    Session {
        session_id: String,
        session: SessionInfo,
    },
    Trajectory {
        #[serde(skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        trajectory_id: String,
        trajectory: Box<Trajectory>,
    },
    Step {
        #[serde(skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        trajectory_id: String,
        step: Box<Step>,
    },
}

#[derive(Serialize)]
struct DocumentMeta {
    schema_version: &'static str,
    document_type: &'static str,
    create_time: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    extensions: Option<Extensions>,
}

#[derive(Serialize)]
struct SessionInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    start_time: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    end_time: Option<String>,
}

#[derive(Serialize)]
struct Trajectory {
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_trajectory_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_reason: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_action_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    start_time: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    end_time: Option<String>,
    agent: AgentMetadata,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    environments: Vec<EnvironmentDefinition>,
    step_count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    first_step_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    final_metrics: Option<FinalMetrics>,
    #[serde(skip_serializing_if = "Option::is_none")]
    extensions: Option<Extensions>,
}

#[derive(Serialize)]
struct AgentMetadata {
    name: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<ModelMetadata>,
    #[serde(skip_serializing_if = "Option::is_none")]
    system_instructions: Option<String>,
}

#[derive(Serialize)]
struct ModelMetadata {
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider: Option<String>,
}

#[derive(Serialize)]
struct EnvironmentDefinition {
    #[serde(skip_serializing_if = "Option::is_none")]
    cwd: Option<String>,
}

#[derive(Serialize, Default)]
struct FinalMetrics {
    #[serde(skip_serializing_if = "Option::is_none")]
    total_input_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    total_output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    total_cache_read_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    total_cache_write_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    total_cost_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    total_steps: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    total_llm_calls: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    total_duration_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    extensions: Option<Extensions>,
}

#[derive(Serialize)]
struct Step {
    step_id: u64,
    source: StepSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    start_time: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    end_time: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    compaction: Option<CompactionInfo>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    content: Vec<ContentPart>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    actions: Vec<Action>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stop_reason: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    extensions: Option<Extensions>,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum StepSource {
    System,
    User,
    Agent,
}

#[derive(Serialize)]
struct CompactionInfo {
    boundary: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    step_id_start: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    step_id_end: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<String>,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ContentPart {
    Text { text: String },
    Reasoning { reasoning: Reasoning },
    Data { data: Value },
    Image { source: MediaSource },
    Action { action_id: String },
}

#[derive(Serialize)]
struct Reasoning {
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    signature: Option<String>,
}

#[derive(Serialize)]
struct MediaSource {
    media_type: String,
    uri: String,
}

#[derive(Serialize)]
struct Action {
    action_id: String,
    #[serde(rename = "type")]
    action_type: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    executor: Option<&'static str>,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    arguments: Option<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    output: Vec<ContentPart>,
    #[serde(skip_serializing_if = "Option::is_none")]
    errored: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    end_time: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    canonical: Option<CanonicalAction>,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum CanonicalAction {
    ShellCommand { shell_command: ShellCommand },
    FileRead { file_read: FileRead },
    FileWrite { file_write: FileWrite },
    FileSearch { file_search: FileSearch },
    FileList { file_list: FileList },
    WebFetch { web_fetch: WebFetch },
    Subagent { subagent: Subagent },
    ScriptExec { script_exec: ScriptExec },
    Elicitation { elicitation: Elicitation },
    SkillActivate { skill_activate: SkillActivate },
}

#[derive(Serialize)]
struct ShellCommand {
    command: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    cwd: Option<String>,
}

#[derive(Serialize)]
struct FileRead {
    path: String,
}

#[derive(Serialize)]
struct FileWrite {
    path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    operation: Option<&'static str>,
}

#[derive(Serialize)]
struct FileSearch {
    query: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    directory: Option<String>,
}

#[derive(Serialize)]
struct FileList {
    directory: String,
}

#[derive(Serialize)]
struct WebFetch {
    url: String,
}

#[derive(Serialize)]
struct Subagent {
    #[serde(skip_serializing_if = "Option::is_none")]
    trajectory_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    agent_name: Option<String>,
}

#[derive(Serialize)]
struct ScriptExec {
    #[serde(skip_serializing_if = "Option::is_none")]
    language: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<String>,
}

#[derive(Serialize)]
struct Elicitation {
    question: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    choices: Option<Vec<String>>,
}

#[derive(Serialize)]
struct SkillActivate {
    skill_name: String,
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use jsonschema::{Retrieve, Uri, Validator};
    use maki_providers::{CompactionMark, ImageMediaType, TokenUsage};
    use maki_storage::frame::{FactsUpdate, PromptFacts, StoredFrame};
    use serde_json::json;
    use test_case::test_case;

    use super::*;

    const SESSION_ID: &str = "01965087-4c71-7f00-8000-000000000000";
    const CWD: &str = "/project";
    const MODEL: &str = "openai/gpt-test";
    const SUB_MODEL: &str = "anthropic/claude-test";
    const TITLE: &str = "synthetic export";
    const SYSTEM: &str = "you are maki";
    const CREATED_AT: u64 = 1_700_000_000;
    const UPDATED_AT: u64 = 1_700_000_100;
    const BASE_MS: u64 = 1_700_000_000_000;
    const PROMPT: &str = "fix the bug";
    const SUMMARY_QUESTION: &str = "summarize the conversation";
    const SUMMARY: &str = "the bug was fixed";
    const SUB_PROMPT: &str = "find the config";
    const SUB_ANSWER: &str = "found it";
    const IMAGE_DATA: &str = "aGk=";
    const THINKING: &str = "weigh the options";
    const SIGNATURE: &str = "sig-1";
    const READ_ID: &str = "t1";
    const BASH_ID: &str = "t2";
    const TASK_ID: &str = "t3";
    const INNER_ID: &str = "t4";
    const ROOT_DOCUMENT: &str = "trajectory.atif.jsonl";
    const SPLIT_DOCUMENT: &str = "trajectory.atif.t3.jsonl";
    const PINNED_TIME: &str = "2000-01-01T00:00:00Z";

    fn at(offset_ms: u64) -> u64 {
        BASE_MS + offset_ms
    }

    fn user(text: &str, created: u64) -> Message {
        Message {
            created_at: Some(created),
            ..Message::user(text.into())
        }
    }

    fn assistant(content: Vec<ContentBlock>, created: u64) -> Message {
        Message {
            role: Role::Assistant,
            content,
            created_at: Some(created),
            ..Message::default()
        }
    }

    fn results(content: Vec<ContentBlock>, created: u64) -> Message {
        Message {
            role: Role::User,
            content,
            created_at: Some(created),
            ..Message::default()
        }
    }

    fn thinking() -> ContentBlock {
        ContentBlock::Thinking {
            thinking: THINKING.into(),
            signature: Some(SIGNATURE.into()),
            reasoning_id: None,
            progress_update: false,
        }
    }

    fn context_update(text: &str, model: &str, created: u64) -> Message {
        Message {
            created_at: Some(created),
            ..Message::context_update(
                text.into(),
                FactsUpdate {
                    model: Some(model.into()),
                    ..FactsUpdate::default()
                },
            )
        }
    }

    fn image_message(created: u64) -> Message {
        Message {
            created_at: Some(created),
            ..Message::user_with_images(
                "look at this".into(),
                vec![ImageSource::new(ImageMediaType::Png, Arc::from(IMAGE_DATA))],
            )
        }
    }

    fn tool_ids(message: &Message) -> Vec<String> {
        message
            .tool_uses()
            .map(|(id, _, _)| id.to_owned())
            .collect()
    }

    fn synthetic_session() -> StoredSession {
        let mut session = StoredSession::new(MODEL, CWD);
        session.id = SESSION_ID.parse().unwrap();
        session.title = TITLE.into();
        session.token_usage = TokenUsage {
            input: 1_000,
            output: 200,
            cache_creation: 300,
            cache_read: 400,
            cost: None,
        };
        session.set_frame(Some(Arc::new(StoredFrame::new(
            SYSTEM.into(),
            "fingerprint".into(),
            Some(PromptFacts {
                cwd: CWD.into(),
                ..PromptFacts::default()
            }),
            Vec::new(),
        ))));

        session.push_message(user(PROMPT, at(1_000)));
        session.push_message(assistant(
            vec![
                thinking(),
                ContentBlock::Text {
                    text: "reading two files".into(),
                },
                ContentBlock::tool_use(READ_ID, "read", json!({ "path": "/project/a.rs" })),
                ContentBlock::tool_use(
                    BASH_ID,
                    "bash",
                    json!({ "command": "cargo test", "workdir": "/project" }),
                ),
            ],
            at(2_000),
        ));
        session.push_message(results(
            vec![
                ContentBlock::tool_result(READ_ID, "fn main() {}", false),
                ContentBlock::tool_result(BASH_ID, "error: test failed", true),
            ],
            at(3_000),
        ));
        session.push_message(context_update(
            "model is now openai/gpt-test",
            MODEL,
            at(4_000),
        ));
        session.push_message(user(SUMMARY_QUESTION, at(5_000)));
        session.push_message(Message {
            compaction: Some(CompactionMark {
                len: 2,
                plugin: Some("compaction".into()),
            }),
            ..assistant(
                vec![ContentBlock::Text {
                    text: SUMMARY.into(),
                }],
                at(6_000),
            )
        });
        session.push_message(image_message(at(7_000)));
        session.push_message(assistant(
            vec![
                ContentBlock::Text {
                    text: "done".into(),
                },
                ContentBlock::RedactedThinking {
                    data: "opaque".into(),
                },
                ContentBlock::Unknown(json!({ "type": "server_tool_use", "id": "srv-1" })),
            ],
            at(8_000),
        ));
        session.push_message(assistant(
            vec![ContentBlock::tool_use(
                TASK_ID,
                "task",
                json!({
                    "description": "explore",
                    "prompt": "find the config",
                    "subagent_type": "explore",
                }),
            )],
            at(9_000),
        ));
        session.push_message(results(
            vec![ContentBlock::tool_result(
                TASK_ID,
                "subagent finished",
                false,
            )],
            at(10_000),
        ));

        session.set_subagent_messages(
            TASK_ID.into(),
            vec![
                user(SUB_PROMPT, at(11_000)),
                assistant(
                    vec![
                        ContentBlock::Text {
                            text: SUB_ANSWER.into(),
                        },
                        ContentBlock::tool_use(
                            INNER_ID,
                            "read",
                            json!({ "path": "/project/config.toml" }),
                        ),
                    ],
                    at(12_000),
                ),
                results(
                    vec![ContentBlock::tool_result(INNER_ID, "key = value", false)],
                    at(13_000),
                ),
            ],
            tool_ids,
        );
        session.set_subagents(vec![StoredSubagent {
            tool_use_id: TASK_ID.into(),
            name: "explore".into(),
            model: Some(SUB_MODEL.into()),
            thinking: None,
            fast: false,
            plugin: None,
            parent_call: None,
            cost: Some(0.5),
            started_at: Some(CREATED_AT + 10),
            ended_at: Some(CREATED_AT + 20),
            error: None,
        }]);
        session.usage_by_spec_mut().insert(
            SUB_MODEL.into(),
            StoredTokenUsage {
                input: 800,
                output: 150,
                cache_creation: 300,
                cache_read: 400,
                cost: Some(0.25),
                subsidised_list_cost: None,
            },
        );
        session.usage_by_spec_mut().insert(
            MODEL.into(),
            StoredTokenUsage {
                input: 200,
                output: 50,
                cache_creation: 0,
                cache_read: 0,
                cost: Some(0.5),
                subsidised_list_cost: None,
            },
        );
        // Every mutation above stamps `updated_at` with the wall clock.
        session.created_at = CREATED_AT;
        session.updated_at = UPDATED_AT;
        session
    }

    fn snapshot_options() -> AtifOptions {
        AtifOptions {
            include_host_messages: true,
            ..AtifOptions::default()
        }
    }

    /// The export time is the one value that cannot repeat, so the snapshot
    /// pins it instead of the document.
    fn records_with_pinned_time(body: &str) -> Vec<Value> {
        let mut records = records(body);
        if let Some(meta) = records
            .first_mut()
            .and_then(|record| record.get_mut("meta"))
        {
            meta["create_time"] = Value::from(PINNED_TIME);
        }
        records
    }

    fn records(body: &str) -> Vec<Value> {
        body.lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn root_trajectory(body: &str) -> Value {
        records(body)
            .into_iter()
            .find(|record| {
                record["type"] == "trajectory"
                    && record["trajectory"]["parent_trajectory_id"].is_null()
            })
            .unwrap()
    }

    #[test]
    fn export_snapshot() {
        let export = to_atif(&synthetic_session(), &snapshot_options());
        insta::with_settings!({sort_maps => true}, {
            insta::assert_json_snapshot!(records_with_pinned_time(&export.documents[0].1));
        });
    }

    #[test_case(SubagentMode::Inline, vec![ROOT_DOCUMENT] ; "inline")]
    #[test_case(SubagentMode::Split, vec![ROOT_DOCUMENT, SPLIT_DOCUMENT] ; "split")]
    #[test_case(SubagentMode::Off, vec![ROOT_DOCUMENT] ; "off")]
    fn subagent_modes_decide_the_documents(mode: SubagentMode, expected: Vec<&str>) {
        let export = to_atif(
            &synthetic_session(),
            &AtifOptions {
                subagents: mode,
                ..AtifOptions::default()
            },
        );
        let names: Vec<&str> = export
            .documents
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        assert_eq!(names, expected);
        let has_child = export
            .documents
            .iter()
            .any(|(_, body)| body.contains("\"parent_reason\":\"subagent\""));
        assert_eq!(has_child, mode != SubagentMode::Off);
    }

    #[test]
    fn host_messages_are_skipped_by_default() {
        let session = synthetic_session();
        let default = to_atif(&session, &AtifOptions::default());
        let with_host = to_atif(&session, &snapshot_options());
        assert!(!default.documents[0].1.contains("context_update"));
        assert!(
            with_host.documents[0]
                .1
                .contains("\"message_kind\":\"context_update\"")
        );
    }

    #[test]
    fn the_system_prompt_is_opt_in() {
        let session = synthetic_session();
        let default = to_atif(&session, &AtifOptions::default());
        let with_prompt = to_atif(
            &session,
            &AtifOptions {
                include_system_prompt: true,
                ..AtifOptions::default()
            },
        );
        assert!(!default.documents[0].1.contains(SYSTEM));
        assert!(with_prompt.documents[0].1.contains(SYSTEM));
    }

    #[test]
    fn images_are_placeholders_by_default() {
        let export = to_atif(&synthetic_session(), &AtifOptions::default());
        assert!(export.media.is_empty());
        assert!(export.documents[0].1.contains(IMAGE_PLACEHOLDER));
        assert!(export.documents[0].1.contains("\"images_dropped\":1"));
    }

    #[test]
    fn extract_media_names_the_images_beside_the_document() {
        let export = to_atif(
            &synthetic_session(),
            &AtifOptions {
                extract_media: true,
                ..AtifOptions::default()
            },
        );
        assert_eq!(export.media.len(), 1);
        let media = &export.media[0];
        assert_eq!(media.media_type, "image/png");
        assert_eq!(media.data, IMAGE_DATA);
        assert!(media.path.starts_with("images/"));
        assert!(
            Path::new(&media.path)
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("png"))
        );
        assert!(
            export.documents[0]
                .1
                .contains(&format!("\"uri\":\"{}\"", media.path))
        );
        assert!(!export.documents[0].1.contains("images_dropped"));
    }

    #[test]
    fn final_metrics_use_the_inclusive_input() {
        let export = to_atif(&synthetic_session(), &AtifOptions::default());
        let root = root_trajectory(&export.documents[0].1);
        let metrics = &root["trajectory"]["final_metrics"];
        assert_eq!(metrics["total_input_tokens"], 1_700);
        assert_eq!(metrics["total_output_tokens"], 200);
        assert_eq!(metrics["total_cache_read_tokens"], 400);
        assert_eq!(metrics["total_cache_write_tokens"], 300);
        assert_eq!(metrics["total_cost_usd"], 0.75);
        assert_eq!(metrics["total_duration_ms"], 100_000.0);
        assert_eq!(
            metrics["extensions"][EXTENSION_NAMESPACE]["usage_scope"],
            "session_and_descendants"
        );
    }

    fn canonical_of(id: &str, name: &str, input: Value) -> Option<Value> {
        let session = synthetic_session();
        let options = AtifOptions::default();
        let subagents = session
            .subagents()
            .iter()
            .map(|subagent| (subagent.tool_use_id.as_str(), subagent))
            .collect();
        let exporter = Exporter {
            session: &session,
            options: &options,
            subagents,
            media: Vec::new(),
        };
        exporter
            .canonical(id, name, &input)
            .map(|canonical| serde_json::to_value(canonical).unwrap())
    }

    #[test_case("bash", json!({ "command": "ls", "workdir": "/tmp" }), Some(json!({ "type": "shell_command", "shell_command": { "command": "ls", "cwd": "/tmp" } })) ; "bash")]
    #[test_case("bash", json!({ "command": "ls" }), Some(json!({ "type": "shell_command", "shell_command": { "command": "ls" } })) ; "bash_without_cwd")]
    #[test_case("bash", json!({}), None ; "bash_without_command")]
    #[test_case("read", json!({ "path": "/a.rs" }), Some(json!({ "type": "file_read", "file_read": { "path": "/a.rs" } })) ; "read")]
    #[test_case("write", json!({ "path": "/a.rs", "content": "x" }), Some(json!({ "type": "file_write", "file_write": { "path": "/a.rs", "operation": "create" } })) ; "write")]
    #[test_case("write", json!({ "path": "/a.rs", "content": "x", "append": true }), Some(json!({ "type": "file_write", "file_write": { "path": "/a.rs", "operation": "append" } })) ; "append")]
    #[test_case("edit", json!({ "path": "/a.rs" }), Some(json!({ "type": "file_write", "file_write": { "path": "/a.rs", "operation": "edit" } })) ; "edit")]
    #[test_case("glob", json!({ "pattern": "**/*.rs", "path": "/src" }), Some(json!({ "type": "file_search", "file_search": { "query": "**/*.rs", "directory": "/src" } })) ; "glob")]
    #[test_case("list", json!({ "path": "/src" }), Some(json!({ "type": "file_list", "file_list": { "directory": "/src" } })) ; "list")]
    #[test_case("webfetch", json!({ "url": "https://example.com" }), Some(json!({ "type": "web_fetch", "web_fetch": { "url": "https://example.com" } })) ; "webfetch")]
    #[test_case("code_execution", json!({ "code": "print(1)" }), Some(json!({ "type": "script_exec", "script_exec": { "language": "python", "source": "print(1)" } })) ; "code_execution")]
    #[test_case("question", json!({ "questions": [{ "question": "pick", "options": [{ "label": "a" }] }] }), Some(json!({ "type": "elicitation", "elicitation": { "question": "pick", "choices": ["a"] } })) ; "question")]
    #[test_case("skill", json!({ "name": "rust" }), Some(json!({ "type": "skill_activate", "skill_activate": { "skill_name": "rust" } })) ; "skill")]
    #[test_case("todo_write", json!({}), None ; "unmapped_tool")]
    fn canonical_overlay(name: &str, input: Value, expected: Option<Value>) {
        assert_eq!(canonical_of("call-1", name, input), expected);
    }

    #[test]
    fn a_task_points_at_the_subagent_trajectory() {
        let canonical = canonical_of(TASK_ID, "task", json!({ "subagent_type": "explore" }));
        assert_eq!(
            canonical,
            Some(json!({
                "type": "subagent",
                "subagent": { "trajectory_id": TASK_ID, "agent_name": "explore" },
            }))
        );
    }

    struct VendoredSchemas(std::path::PathBuf);

    impl Retrieve for VendoredSchemas {
        fn retrieve(
            &self,
            uri: &Uri<String>,
        ) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
            let name = uri.path().as_str().rsplit('/').next().unwrap_or_default();
            let schema = std::fs::read_to_string(self.0.join(name))?;
            Ok(serde_json::from_str(&schema)?)
        }
    }

    fn atif_validator() -> Validator {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/atif");
        let schema: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join("atif-record.schema.json")).unwrap(),
        )
        .unwrap();
        jsonschema::options()
            .with_retriever(VendoredSchemas(dir))
            .build(&schema)
            .expect("the vendored ATIF schema compiles")
    }

    #[test_case(AtifOptions::default() ; "defaults")]
    #[test_case(AtifOptions { include_system_prompt: true, ..AtifOptions::default() } ; "system_prompt")]
    #[test_case(snapshot_options() ; "host_messages")]
    #[test_case(AtifOptions { extract_media: true, ..AtifOptions::default() } ; "media")]
    #[test_case(AtifOptions { subagents: SubagentMode::Split, ..AtifOptions::default() } ; "split")]
    #[test_case(AtifOptions { subagents: SubagentMode::Off, ..AtifOptions::default() } ; "subagents_off")]
    fn every_emitted_record_validates(options: AtifOptions) {
        let validator = atif_validator();
        for (name, body) in to_atif(&synthetic_session(), &options).documents {
            for (number, record) in records(&body).into_iter().enumerate() {
                if let Err(error) = validator.validate(&record) {
                    panic!("{name}:{}: {error}\n{record}", number + 1);
                }
            }
        }
    }
}
