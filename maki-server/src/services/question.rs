//! The `question` tool's form: what the host reads from a call and what it
//! hands the model back. The host's own tool raises it as `Ask::Question`.

use maki_protocol::{AskAnswer, Question, QuestionOption};
use serde::Deserialize;
use serde_json::{Value, json};

/// The card of the `question` plugin knows a dismissed form by it.
const DISMISSED: &str = "(question dismissed by user)";
const NO_ANSWER: &str = "(no answer)";
const NO_QUESTIONS: &str = "at least one question is required";
const ANSWER_SEPARATOR: &str = ", ";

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

pub fn parse_questions(input: &Value) -> Result<Vec<Question>, String> {
    let questions = input.get("questions").cloned().unwrap_or(Value::Null);
    let questions: Vec<QuestionInput> =
        serde_json::from_value(questions).map_err(|e| format!("invalid questions: {e}"))?;
    if questions.is_empty() {
        return Err(NO_QUESTIONS.to_owned());
    }
    Ok(questions.into_iter().map(Question::from).collect())
}

/// One `header: labels` line per question. The questions sit in the tool input right
/// above, and inputs outlive outputs through compaction, so only the picks are sent.
/// The plugin reads them back, see `parse_answers` in `question_helpers.lua`.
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

/// What the plugin draws the row from, stored beside the answer: the picks of each
/// question in order, or none of that for a form that was dismissed.
pub fn answer_state(questions: &[Question], answer: &AskAnswer) -> Value {
    let AskAnswer::Question { answers } = answer else {
        return json!({ "dismissed": true });
    };
    let picks = (0..questions.len()).map(|at| answers.get(at).map_or(&[][..], Vec::as_slice));
    json!({ "answers": picks.collect::<Vec<_>>() })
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

    #[test_case(picked(&[&["axum"], &["auth", "uploads"]]), json!({ "answers": [["axum"], ["auth", "uploads"], []] }) ; "one_entry_for_each_question")]
    #[test_case(AskAnswer::Dismissed, json!({ "dismissed": true }) ; "dismissed")]
    fn the_answer_is_stored_as_the_plugin_reads_it(answer: AskAnswer, expected: Value) {
        let questions = parse_questions(&questions_input()).unwrap();
        assert_eq!(answer_state(&questions, &answer), expected);
    }
}
