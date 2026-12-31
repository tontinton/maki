//! What the bundled tools send of highlighted code when the process serves
//! clients that have themes of their own. Naming scopes is for good, so these
//! tests have a process to themselves.

#![allow(clippy::disallowed_methods)]

use std::iter;
use std::sync::Arc;

use maki_agent::tools::ToolRegistry;
use maki_agent::{AgentEvent, EventSender, SpanStyle, parse_syntax};
use maki_config::ToolOutputLines;
use maki_lua::{PluginHost, RestoreItem, RestoreReason};
use serde_json::{Value, json};
use test_case::test_case;
use tokio::sync::mpsc::unbounded_channel;

const CONTEXT_OUT: &str = "src/a.rs:\n  1: fn main() {\n  2  let a = 1;";

#[test_case("bash", json!({ "command": "echo hi" }), "hi", None ; "command")]
#[test_case("grep", json!({ "pattern": "main" }), CONTEXT_OUT, Some("dim") ; "context_of_a_match")]
#[test_case(
    "edit",
    json!({ "path": "/nonexistent/f.rs", "old_string": "let a = 1;", "new_string": "let a = 2;" }),
    "edited",
    Some("diff_old")
    ; "diff"
)]
fn a_tool_names_its_code(tool: &str, input: Value, output: &str, look: Option<&str>) {
    maki_highlight::name_scopes(Vec::new());
    let host = PluginHost::with_all_builtins(Arc::new(ToolRegistry::new())).unwrap();
    let handle = host.event_handle();
    let (tx, mut rx) = unbounded_channel();
    let item = RestoreItem {
        tool: Arc::from(tool),
        tool_use_id: "restore_id".to_owned(),
        output: output.to_owned(),
        input,
        is_error: false,
        tool_output_lines: ToolOutputLines::DEFAULT,
        theme_gen: None,
        clicks: Vec::new(),
        state: None,
        session_id: None,
        task_id: None,
        reason: RestoreReason::default(),
    };
    handle.request_restore(item, EventSender::new(tx, 0));
    handle.wait_restore_complete_for_test();
    // Drains the async gate, so the highlight tasks are done.
    host.load_source("barrier", "").unwrap();

    let body = iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|envelope| match envelope.event {
            AgentEvent::ToolSnapshot { snapshot, .. } => Some(snapshot),
            _ => None,
        })
        .last()
        .expect("the tool drew its call");
    let styles: Vec<&SpanStyle> = body
        .lines
        .iter()
        .flat_map(|line| &line.spans)
        .map(|span| &span.style)
        .collect();
    assert!(
        !styles
            .iter()
            .any(|style| matches!(style, SpanStyle::Inline(_))),
        "{styles:?}"
    );
    let named = styles.iter().any(|style| match style {
        SpanStyle::Named(name) => {
            parse_syntax(name).is_some_and(|(scopes, shown)| !scopes.is_empty() && shown == look)
        }
        _ => false,
    });
    assert!(named, "{styles:?}");
}
