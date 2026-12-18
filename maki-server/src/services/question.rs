//! The `question` tool on a frontend that can put a form to its user. The
//! tool keeps its Lua-advertised schema. Only its execution moves here, so
//! the user gets a native form instead of a spinner nobody can answer.

use std::collections::HashMap;
use std::sync::Arc;

use maki_agent::tools::{LocalTool, LocalTools, QUESTION_TOOL_NAME, ToolAudience, local_tool};
use maki_protocol::{AskAnswer, Question, QuestionMode, QuestionOption};
use maki_storage::id::SessionRef;
use serde::Deserialize;
use serde_json::Value;

/// Mirrors the Lua question tool's dismiss output so the model sees the same
/// text regardless of frontend.
const DISMISSED: &str = "(question dismissed by user)";
const NO_ANSWER: &str = "(no answer)";
const NO_QUESTIONS: &str = "at least one question is required";
const NO_SESSION: &str = "no session";
const NO_ANSWER_CHANNEL: &str = "no answer channel";
const ANSWER_SEPARATOR: &str = ", ";

/// Where a question was asked from.
pub struct QuestionScope {
    pub session: SessionRef,
    /// The call the user saw. `None` for a batch or code_execution child,
    /// which dispatches with an empty id: a scope naming a call the user
    /// never saw would get the form rejected or dropped.
    pub tool_call: Option<String>,
}

/// How a frontend reaches its user. It lives as long as the session's tools,
/// which a parked Lua call can keep past the frontend, so it must not keep
/// the frontend alive. [`QuestionAsker::link`] takes that hold for one
/// question.
pub trait QuestionAsker: Clone + Send + Sync + 'static {
    type Link: QuestionLink;

    /// `Err` once the frontend can carry no ask.
    fn link(&self) -> Result<Self::Link, String>;
}

/// A frontend held for one question. Its answer arrives on the agent's answer
/// channel, written the way the frontend reads it back.
pub trait QuestionLink: Send + Sync + 'static {
    type Ticket: Send;

    fn ask(&self, scope: &QuestionScope, questions: &[Question]) -> Self::Ticket;

    /// The ask is settled, so no answer to it is awaited any more.
    fn withdraw(&self, ticket: Self::Ticket);

    fn read_answer(&self, raw: &str, questions: &[Question]) -> AskAnswer;
}

/// The tool's input, which leaves out what it does not need.
// The names show up in serde errors the model reads, so they keep the old ones.
#[derive(Deserialize)]
#[serde(rename = "Question")]
struct QuestionInput {
    question: String,
    #[serde(default)]
    header: String,
    #[serde(default)]
    options: Vec<OptionInput>,
    #[serde(default, rename = "multiSelect", alias = "multiple")]
    multi_select: bool,
}

#[derive(Deserialize)]
#[serde(rename = "QuestionOption")]
struct OptionInput {
    label: String,
    #[serde(default)]
    description: String,
}

impl From<QuestionInput> for Question {
    fn from(input: QuestionInput) -> Self {
        Self {
            question: input.question,
            header: input.header,
            options: input
                .options
                .into_iter()
                .map(|option| QuestionOption {
                    label: option.label,
                    description: option.description,
                })
                .collect(),
            multi_select: input.multi_select,
        }
    }
}

/// Without an asker the tool would spin forever waiting for a TUI that does
/// not exist, so it is left out and the model asks in plain text.
pub fn tools(asker: Option<impl QuestionAsker>) -> (QuestionMode, LocalTools) {
    match asker {
        Some(asker) => {
            let tools = HashMap::from([(QUESTION_TOOL_NAME.to_owned(), question_tool(asker))]);
            (QuestionMode::Ask, Arc::new(tools))
        }
        None => (QuestionMode::Excluded, LocalTools::default()),
    }
}

pub fn parse_questions(input: &Value) -> Result<Vec<Question>, String> {
    let questions = input.get("questions").cloned().unwrap_or(Value::Null);
    let questions: Vec<QuestionInput> =
        serde_json::from_value(questions).map_err(|e| format!("invalid questions: {e}"))?;
    if questions.is_empty() {
        return Err(NO_QUESTIONS.to_owned());
    }
    Ok(questions.into_iter().map(Question::from).collect())
}

/// The same markdown the Lua tool feeds the model: one `header: labels` line
/// per question.
pub fn format_answer(questions: &[Question], answer: &AskAnswer) -> String {
    let AskAnswer::Question { answers } = answer else {
        return DISMISSED.to_owned();
    };
    questions
        .iter()
        .enumerate()
        .map(|(i, q)| {
            let label = if q.header.is_empty() {
                format!("Q{}", i + 1)
            } else {
                q.header.clone()
            };
            let answer = match answers.get(i) {
                Some(picked) if !picked.is_empty() => picked.join(ANSWER_SEPARATOR),
                _ => NO_ANSWER.to_owned(),
            };
            format!("{label}: {answer}")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Blocks the tool call until the form comes back. Serializes on the same
/// answer channel as main-agent permissions.
fn question_tool(asker: impl QuestionAsker) -> LocalTool {
    // The audience the Lua `question` tool carries: shadowing a tool must not
    // widen who may call it.
    local_tool(ToolAudience::MAIN, move |input, ctx| {
        let asker = asker.clone();
        Box::pin(async move {
            let session = ctx.session_id.clone().ok_or(NO_SESSION)?;
            let tool_call = ctx.tool_use_id.filter(|id| !id.is_empty());
            let link = asker.link()?;
            let questions = parse_questions(&input)?;
            let rx = ctx.user_response_rx.as_ref().ok_or(NO_ANSWER_CHANNEL)?;

            let mut guard = rx.lock().await;
            let ticket = link.ask(&QuestionScope { session, tool_call }, &questions);
            let response = ctx.cancel.race(guard.recv()).await;
            // Withdrawn while still holding the channel, so a stale ask cannot
            // clobber whatever ask comes next.
            link.withdraw(ticket);
            drop(guard);

            Ok(match response {
                Ok(Some(raw)) => format_answer(&questions, &link.read_answer(&raw, &questions)),
                _ => DISMISSED.to_owned(),
            })
        })
    })
}

#[cfg(test)]
mod tests {
    use test_case::test_case;

    use super::*;

    fn questions_input() -> Value {
        serde_json::json!({
            "questions": [
                {
                    "question": "Pick a framework",
                    "header": "Framework",
                    "options": [
                        { "label": "axum", "description": "tokio based" },
                        { "label": "actix" }
                    ]
                },
                {
                    "question": "Which features?",
                    "header": "Features",
                    "multiple": true,
                    "options": [{ "label": "auth" }, { "label": "uploads" }]
                },
                { "question": "Anything else?" }
            ]
        })
    }

    fn picked(answers: &[&[&str]]) -> AskAnswer {
        AskAnswer::Question {
            answers: answers
                .iter()
                .map(|labels| labels.iter().map(|&label| label.to_owned()).collect())
                .collect(),
        }
    }

    #[test]
    fn questions_read_the_tool_input() {
        let questions = parse_questions(&questions_input()).unwrap();
        assert_eq!(questions.len(), 3);
        assert_eq!(questions[0].options[0].description, "tokio based");
        assert!(questions[0].options[1].description.is_empty());
        assert!(
            questions[1].multi_select,
            "`multiple` spells multiSelect too"
        );
        assert!(questions[2].header.is_empty() && questions[2].options.is_empty());
    }

    #[test_case(serde_json::json!({}) ; "missing_questions")]
    #[test_case(serde_json::json!({ "questions": [] }) ; "empty_questions")]
    fn questions_reject_bad_input(input: Value) {
        assert!(parse_questions(&input).is_err());
    }

    #[test_case(picked(&[&["axum"], &["auth", "uploads"]]), "Framework: axum\nFeatures: auth, uploads\nQ3: (no answer)" ; "answers_by_position")]
    #[test_case(picked(&[&["axum"], &[]]), "Framework: axum\nFeatures: (no answer)\nQ3: (no answer)" ; "a_skipped_question_costs_one_answer")]
    #[test_case(AskAnswer::Dismissed, DISMISSED ; "dismissed")]
    fn answer_reaches_the_model_as_markdown(answer: AskAnswer, expected: &str) {
        let questions = parse_questions(&questions_input()).unwrap();
        assert_eq!(format_answer(&questions, &answer), expected);
    }
}
