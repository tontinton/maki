use serde_json::Value;

use crate::agent::tool_dispatch;

use super::{CallOrigin, ToolContext};

pub const IMAGE_NOT_VISIBLE_NOTE: &str =
    "image pixels are not visible from here; call the tool directly to see them";

pub async fn dispatch(ctx: &ToolContext, name: &str, input: &Value) -> Result<String, String> {
    ctx.deadline.check()?;
    let done = tool_dispatch::run(String::new(), name, input, ctx, CallOrigin::Nested).await;
    flatten(&done)
}

/// The one place a `ToolDoneEvent` becomes text a caller can read.
/// Both the interpreter and `maki.agent.call_tool` come through here,
/// so the two can never drift apart.
pub fn flatten(done: &crate::ToolDoneEvent) -> Result<String, String> {
    let mut text = done.output.as_text();
    // The pixels are dropped here; say so instead of implying they were seen.
    if !done.is_error && !done.output.images().is_empty() {
        text = format!("{text} ({IMAGE_NOT_VISIBLE_NOTE})");
    }
    if done.is_error { Err(text) } else { Ok(text) }
}

pub fn build_tool_input(args: &[Value], kwargs: &[(String, Value)]) -> Result<Value, String> {
    if let Some(first) = args.first()
        && first.is_object()
    {
        return Ok(first.clone());
    }

    if !kwargs.is_empty() {
        let mut obj = serde_json::Map::new();
        for (k, v) in kwargs {
            obj.insert(k.clone(), v.clone());
        }
        return Ok(Value::Object(obj));
    }

    if args.is_empty() {
        return Ok(serde_json::json!({}));
    }

    Err("pass arguments as keyword arguments (e.g. read(path='/file'))".into())
}

#[cfg(test)]
mod tests {
    use maki_providers::{ImageMediaType, ImageSource};
    use serde_json::json;
    use test_case::test_case;

    use super::*;
    use crate::types::TextOutput;
    use crate::{ToolDoneEvent, ToolOutput};

    const SHOT_TEXT: &str = "shot";
    const SHOT_TOOL: &str = "srv__shot";
    const PIXELS: &str = "aGVsbG8=";

    #[test_case(false, Ok(format!("{SHOT_TEXT} ({IMAGE_NOT_VISIBLE_NOTE})")) ; "success_says_the_pixels_were_dropped")]
    #[test_case(true, Err(SHOT_TEXT.into()) ; "error_stays_as_it_is")]
    fn flatten_output_with_images(is_error: bool, expected: Result<String, String>) {
        let output = TextOutput {
            images: vec![ImageSource::new(ImageMediaType::Png, PIXELS.into())],
            ..SHOT_TEXT.into()
        };
        let done = ToolDoneEvent::new(
            String::new(),
            SHOT_TOOL.into(),
            ToolOutput::Plain(output),
            is_error,
        );
        assert_eq!(flatten(&done), expected);
    }

    const EXPECTED_ERR: &str = "pass arguments as keyword arguments (e.g. read(path='/file'))";

    #[test_case(&[], &[("path".into(), json!("/foo"))],                              json!({"path": "/foo"})          ; "kwargs")]
    #[test_case(&[json!({"path": "/foo"})], &[],                                     json!({"path": "/foo"})          ; "dict_passthrough")]
    #[test_case(&[], &[],                                                            json!({})                        ; "no_args")]
    #[test_case(&[json!({"a": 1}), json!({"b": 2})], &[],                           json!({"a": 1})                  ; "first_object_ignores_rest")]
    #[test_case(&[json!({"a": 1})], &[("b".into(), json!(2))],                      json!({"a": 1})                  ; "first_object_ignores_kwargs")]
    #[test_case(&[], &[("a".into(), json!(1)), ("b".into(), json!(2))],              json!({"a": 1, "b": 2})         ; "multiple_kwargs_all_included")]
    fn build_tool_input_cases(args: &[Value], kwargs: &[(String, Value)], expected: Value) {
        assert_eq!(build_tool_input(args, kwargs).unwrap(), expected);
    }

    #[test_case(&[json!("hello")], &[]          ; "positional_string")]
    #[test_case(&[json!(1), json!(2)], &[]      ; "multiple_positional_non_objects")]
    fn build_tool_input_rejects_positional_non_objects(args: &[Value], kwargs: &[(String, Value)]) {
        assert_eq!(build_tool_input(args, kwargs).unwrap_err(), EXPECTED_ERR);
    }
}
