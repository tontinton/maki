//! Maps `Ask::Question` onto ACP form elicitation (`elicitation/create`), so
//! Zed and friends render native forms.

use std::collections::BTreeMap;

use agent_client_protocol_schema::v1::{
    ClientCapabilities, CreateElicitationRequest, ElicitationContentValue, ElicitationFormMode,
    ElicitationPropertySchema, ElicitationSchema, ElicitationSessionScope, EnumOption,
    MultiSelectPropertySchema, SessionId, StringPropertySchema, ToolCallId,
};
use maki_protocol::{AskAnswer, Question, QuestionOption};
use serde_json::Value;

const ACCEPT_ACTION: &str = "accept";
/// A choice question gets a free-text companion field so clients that support
/// an "other" answer (mcode, etc.) can fold it into the form. The `_other`
/// suffix is the pairing convention those clients parse by key. The
/// description carries the same prompt for clients that match by text.
const OTHER_SUFFIX: &str = "_other";
const OTHER_TITLE: &str = "Other";

pub fn supports_form(caps: &ClientCapabilities) -> bool {
    caps.elicitation.as_ref().is_some_and(|e| e.form.is_some())
}

fn enum_options(options: &[QuestionOption]) -> Vec<EnumOption> {
    options
        .iter()
        .map(|opt| {
            let title = if opt.description.is_empty() {
                opt.label.clone()
            } else {
                format!("{} - {}", opt.label, opt.description)
            };
            EnumOption::new(opt.label.clone(), title)
        })
        .collect()
}

fn property(q: &Question) -> ElicitationPropertySchema {
    let title = q.question.clone();
    if q.options.is_empty() {
        ElicitationPropertySchema::String(StringPropertySchema::new().title(title))
    } else if q.multi_select {
        ElicitationPropertySchema::Array(
            MultiSelectPropertySchema::titled(enum_options(&q.options)).title(title),
        )
    } else {
        ElicitationPropertySchema::String(
            StringPropertySchema::new()
                .title(title)
                .one_of(enum_options(&q.options)),
        )
    }
}

/// Property keys are positional (`q1`, `q2`, ...) so answers map back to
/// questions even when headers repeat or are missing.
fn key(index: usize) -> String {
    format!("q{}", index + 1)
}

fn other_key(index: usize) -> String {
    format!("{}{OTHER_SUFFIX}", key(index))
}

fn other_property(q: &Question) -> ElicitationPropertySchema {
    ElicitationPropertySchema::String(
        StringPropertySchema::new()
            .title(OTHER_TITLE)
            .description(format!("Optional free-form answer to: {}", q.question)),
    )
}

pub fn form_request(
    session_id: &str,
    tool_call_id: Option<String>,
    questions: &[Question],
) -> CreateElicitationRequest {
    let mut properties = BTreeMap::new();
    for (i, q) in questions.iter().enumerate() {
        properties.insert(key(i), property(q));
        // A question without options is already a free-text field on every
        // client, and a companion there would surface as a second question.
        if !q.options.is_empty() {
            properties.insert(other_key(i), other_property(q));
        }
    }
    let mut schema = ElicitationSchema::new();
    schema.properties = properties;

    let scope = ElicitationSessionScope::new(SessionId::from(session_id.to_owned()))
        .tool_call_id(tool_call_id.map(ToolCallId::from));
    let message = match questions {
        [only] => only.question.clone(),
        many => format!("{} questions", many.len()),
    };
    CreateElicitationRequest::new(ElicitationFormMode::new(scope, schema), message)
}

/// Whether the user went to a sign-in page. That answers nothing: the
/// provider tells the host once the login went through, or the user pastes
/// a code back through `_sh.maki/auth/code` (decision 9).
pub fn accepted(result: Option<Value>) -> bool {
    result.is_some_and(|response| response["action"] == ACCEPT_ACTION)
}

fn answer_values(value: Option<ElicitationContentValue>) -> Vec<String> {
    match value {
        Some(ElicitationContentValue::String(s)) if !s.trim().is_empty() => {
            vec![s.trim().to_owned()]
        }
        Some(ElicitationContentValue::StringArray(items)) => items,
        Some(ElicitationContentValue::Integer(n)) => vec![n.to_string()],
        Some(ElicitationContentValue::Number(n)) => vec![n.to_string()],
        Some(ElicitationContentValue::Boolean(b)) => vec![b.to_string()],
        _ => Vec::new(),
    }
}

/// Reads the client's `elicitation/create` result for `count` questions.
/// Anything but an accept dismisses the form, and so does an error response,
/// which has no result.
pub fn answer(result: Option<Value>, count: usize) -> AskAnswer {
    let Some(response) = result.filter(|response| response["action"] == ACCEPT_ACTION) else {
        return AskAnswer::Dismissed;
    };
    // Values parse per key: nothing in the schema is `required`, so clients
    // may null out skipped fields, and one unreadable value should cost one
    // answer, not the whole form.
    let content = &response["content"];
    let answers = (0..count)
        .map(|i| {
            // Both fields stay filled in on the client's form, so both are sent.
            let fields = [key(i), other_key(i)].map(|key| {
                let value = content.get(key)?;
                serde_json::from_value(value.clone()).ok()
            });
            fields.into_iter().flat_map(answer_values).collect()
        })
        .collect();
    AskAnswer::Question { answers }
}

#[cfg(test)]
mod tests {
    use agent_client_protocol_schema::v1::ElicitationScope;
    use maki_server::services::question;
    use test_case::test_case;

    use super::*;

    const QUESTION_COUNT: usize = 3;

    fn questions() -> Vec<Question> {
        question::parse_questions(&serde_json::json!({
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
                    "multiSelect": true,
                    "options": [{ "label": "auth" }, { "label": "uploads" }]
                },
                { "question": "Anything else?" }
            ]
        }))
        .unwrap()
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
    fn form_request_maps_questions_to_schema() {
        let req = form_request("sess_1", Some("tool_1".to_owned()), &questions());
        assert_eq!(req.message, "3 questions");

        let ElicitationScope::Session(scope) = req.scope() else {
            panic!("expected session scope");
        };
        assert_eq!(scope.session_id.0.as_ref(), "sess_1");
        assert_eq!(
            scope.tool_call_id.as_ref().map(|t| t.0.as_ref()),
            Some("tool_1")
        );

        let json = serde_json::to_value(&req).unwrap();
        assert_eq!(json["mode"], "form");
        let props = &json["requestedSchema"]["properties"];
        assert_eq!(props["q1"]["type"], "string");
        assert_eq!(props["q1"]["oneOf"][0]["const"], "axum");
        assert_eq!(props["q2"]["type"], "array");
        assert_eq!(props["q3"]["type"], "string");
        assert!(props["q3"].get("oneOf").is_none());
        assert_eq!(props["q1_other"]["type"], "string");
        assert_eq!(props["q1_other"]["title"], OTHER_TITLE);
        assert!(props["q1_other"].get("oneOf").is_none());
        assert_eq!(
            props["q1_other"]["description"],
            "Optional free-form answer to: Pick a framework"
        );
        assert!(props["q2_other"].is_object());
        assert!(props.get("q3_other").is_none());
    }

    #[test]
    fn single_question_is_the_message() {
        let req = form_request("sess_1", None, &questions()[..1]);
        assert_eq!(req.message, "Pick a framework");
    }

    #[test_case(serde_json::json!({ "q1": "axum", "q2": ["auth", "uploads"] }), picked(&[&["axum"], &["auth", "uploads"], &[]]) ; "accept_reads_answers_by_position")]
    #[test_case(serde_json::json!({ "q1": "axum", "q2": null }), picked(&[&["axum"], &[], &[]]) ; "nulled_out_field_costs_one_answer_not_the_form")]
    #[test_case(serde_json::json!({ "q1": "", "q2": 3, "q3": true }), picked(&[&[], &["3"], &["true"]]) ; "empty_text_is_no_answer_and_scalars_are_text")]
    fn accepted_form_is_answered(content: Value, expected: AskAnswer) {
        let result = serde_json::json!({ "action": "accept", "content": content });
        assert_eq!(answer(Some(result), QUESTION_COUNT), expected);
    }

    #[test_case(Some(serde_json::json!({ "action": "decline" })) ; "decline")]
    #[test_case(Some(serde_json::json!({ "action": "cancel" })) ; "cancel")]
    #[test_case(Some(Value::Null) ; "null_result")]
    #[test_case(None ; "error_response")]
    fn non_accept_is_dismissed(result: Option<Value>) {
        assert_eq!(answer(result, QUESTION_COUNT), AskAnswer::Dismissed);
    }

    #[test_case(serde_json::json!({ "q1": "actix", "q1_other": "keep tower" }), picked(&[&["actix", "keep tower"], &[], &[]]) ; "pick_plus_text")]
    #[test_case(serde_json::json!({ "q1_other": " svelte " }), picked(&[&["svelte"], &[], &[]]) ; "text_only")]
    #[test_case(serde_json::json!({ "q1": "actix", "q1_other": "  " }), picked(&[&["actix"], &[], &[]]) ; "pick_plus_spaces_only")]
    #[test_case(serde_json::json!({ "q2": ["auth", "uploads"], "q2_other": "search" }), picked(&[&[], &["auth", "uploads", "search"], &[]]) ; "multi_plus_text")]
    fn typed_text_is_sent_along_with_the_pick(content: Value, expected: AskAnswer) {
        let result = serde_json::json!({ "action": "accept", "content": content });
        assert_eq!(answer(Some(result), QUESTION_COUNT), expected);
    }

    #[test_case(Some(serde_json::json!({ "action": "accept" })), true ; "went_to_the_page")]
    #[test_case(Some(serde_json::json!({ "action": "decline" })), false ; "decline")]
    #[test_case(None, false ; "error_response")]
    fn only_an_accept_says_the_user_went_to_the_page(result: Option<Value>, expected: bool) {
        assert_eq!(accepted(result), expected);
    }

    #[test]
    fn supports_form_requires_form_capability() {
        assert!(!supports_form(&ClientCapabilities::default()));
        let caps: ClientCapabilities = serde_json::from_value(serde_json::json!({
            "elicitation": { "form": {} }
        }))
        .unwrap();
        assert!(supports_form(&caps));
        let url_only: ClientCapabilities = serde_json::from_value(serde_json::json!({
            "elicitation": { "url": {} }
        }))
        .unwrap();
        assert!(!supports_form(&url_only));
    }
}
