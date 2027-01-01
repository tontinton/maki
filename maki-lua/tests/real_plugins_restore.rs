//! Exercises real plugins (bash, grep, batch) through `request_restore`.
//! A broken restore silently falls back to raw LLM output, so we assert
//! things only the real views produce (gutters, command headers, truncation).

#![allow(clippy::disallowed_methods)]

use std::env::current_dir;
use std::iter;
use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use arc_swap::ArcSwap;
use maki_agent::agent::publish_live_session;
use maki_agent::session::{SessionHeader, StoredSession, store_new};
use maki_agent::tools::{MAIN_TASK_ID, ToolRegistry};
use maki_agent::{
    AgentEvent, BufferSnapshot, EventSender, HistorySnapshot, SharedBuf, SharedMessages, SpanStyle,
};
use maki_config::ToolOutputLines;
use maki_highlight::highlight_code;
use maki_lua::test_support::{
    BundledLoad, fire_autocmd, load_source_as_bundled, runtime, wait_next,
};
use maki_lua::{
    Documents, InputMode, InputSnapshot, Key, PluginHost, RestoreReason, SessionRequest, Split,
    UiAction, WinCommand,
};
use maki_providers::test_support::isolated_home;
use maki_providers::{ContentBlock, Message, Role};
use maki_storage::StateDir;
use maki_storage::id::{MakiId, SessionRef};
use maki_storage::sessions::SessionClaim;
use serde_json::{Value, json};
use test_case::test_case;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

const BASH_SRC: &str = include_str!("../../plugins/bash/init.lua");
const FILE_TOOL_NOTE: &str = "[Use dedicated tools for files, not bash: the read tool instead of cat. The command still ran.]";
const GREP_SRC: &str = include_str!("../../plugins/grep/init.lua");
/// The bash restore cases all run `echo`, and their output `hi` does not contain it.
const COMMAND_WORD: &str = "echo";
const SCREEN_COLS: u16 = 80;
/// Wider than the screen, but short: highlighting one long word is slow enough
/// in a debug build to miss the restore deadline on CI.
const LONG_COMMAND_COLS: usize = 500;
const ANNOTATION: &str = "2m timeout";
const BATCH_SRC: &str = include_str!("../../plugins/batch/init.lua");
const TODO_SRC: &str = include_str!("../../plugins/todo_write/init.lua");
const READ_SRC: &str = include_str!("../../plugins/read/init.lua");
/// Deeper than the 200 lines of context the read plugin highlights.
const READ_PADDING_LINES: usize = 300;
/// Kept short, so the context stays far below the highlighter's 16 KiB
/// prefix cut, which `maki-highlight` tests on its own. Long lines made a
/// loaded CI runner miss the 10 s restore deadline and lose the colors.
const READ_PADDING_BYTES: usize = 8;
const READ_COMMENT: &str = "/* comment";
const READ_EXCERPT: &str = "let value = 1;";
const READ_LANG: &str = "rust";

/// Only the real ToolView emits this when collapsed.
const EXPAND_HINT: &str = "click to expand";
/// Fixed caps so truncation tests don't depend on the product defaults. The
/// index and read caps differ so a body rendered through the wrong view is
/// visibly different.
const VIEW_CAP: usize = 3;
const INDEX_VIEW_CAP: usize = 2;
const READ_VIEW_CAP: usize = 5;
const TODO_TOOL: &str = "todo_write";
const TODO_ITEM: &str = "wire the panel";
const OLD_TODO_ITEM: &str = "draw the panel";
const TODO_SHOWN: &str = "[•] wire the panel";
const OLD_TODO_SHOWN: &str = "[•] draw the panel";
const OPEN: &str = "in_progress";
const TODO_KEY: &str = "<C-t>";
const FOCUSED: &str = "TaskFocusChanged";
const REWOUND: &str = "SessionRewound";
const NEXT_PROMPT: &str = "go on";
const SUMMARY: &str = "what happened so far";
const KEY_TIMEOUT: Duration = Duration::from_secs(10);
const LEFT_SHOWN: &str = "panel was left shown";
const KEY_NEVER_DONE: &str = "the handler of the key never returned";
/// What a user's `init.lua` does with the action while a panel is shown: call
/// it by name, and expect the `true` that says the key was consumed, with no
/// error and no permission prompt.
const TODO_TOGGLE_CALLER_SHOWN: &str = r#"
maki.async.run(function()
  local ok, err = maki.ui.action('todo_write.toggle')
  assert(err == nil, err)
  assert(ok == true, tostring(ok))
end)
"#;
const SUBAGENT_TASK_ID: &str = "toolu_sub";
const SESSION_ID: &str = "01965087-4c71-7f00-8000-000000000000";

fn session_ref() -> SessionRef {
    SESSION_ID.parse().expect("valid session id")
}

fn view_lines() -> ToolOutputLines {
    ToolOutputLines {
        other: VIEW_CAP,
        index: INDEX_VIEW_CAP,
        read: READ_VIEW_CAP,
        ..ToolOutputLines::DEFAULT
    }
}

const GREP_OUT: &str =
    "src/a.rs:\n  1: fn main() {}\n  2: fn helper() {}\n\nsrc/b.rs:\n  10: fn other() {}";

const BATCH_INPUT_GREP_BASH: &str = r#"{ "tool_calls": [
    { "tool": "grep", "parameters": { "pattern": "fn" } },
    { "tool": "bash", "parameters": { "command": "echo hello-from-bash" } }
]}"#;

fn load_host() -> PluginHost {
    let reg = Arc::new(ToolRegistry::new());
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    load_source_as_bundled(&host, "bash", BASH_SRC, BundledLoad::default()).unwrap();
    load_source_as_bundled(&host, "grep", GREP_SRC, BundledLoad::default()).unwrap();
    load_source_as_bundled(&host, "batch", BATCH_SRC, BundledLoad::default()).unwrap();
    host
}

fn batch_state() -> Value {
    json!({ "children": [
        { "tool": "grep", "status": "success", "output": GREP_OUT },
        { "tool": "bash", "status": "success", "output": "hello-from-bash" },
    ]})
}

struct Restored {
    body: String,
    /// The rows of the body on a client [`SCREEN_COLS`] wide, when it has a layout.
    drawn: Vec<String>,
    header: String,
}

fn drawn(snapshot: &BufferSnapshot) -> Vec<String> {
    let mut documents = Documents::default();
    let Some(drawn) = documents.lay_out(&snapshot.lines, SCREEN_COLS) else {
        return Vec::new();
    };
    let spans = drawn.lines.iter().map(|line| line.spans.iter());
    spans
        .map(|spans| spans.map(|span| span.text.as_str()).collect())
        .collect()
}

fn restore_item(
    tool: &str,
    input: Value,
    output: &str,
    state: Option<Value>,
    clicks: Vec<usize>,
) -> maki_lua::RestoreItem {
    maki_lua::RestoreItem {
        tool: Arc::from(tool),
        tool_use_id: "restore_id".to_owned(),
        output: output.to_owned(),
        input,
        is_error: false,
        tool_output_lines: view_lines(),
        theme_gen: None,
        clicks,
        state,
        session_id: None,
        task_id: None,
        reason: RestoreReason::default(),
    }
}

/// Stamped the way the UI stamps a subagent chat's calls while its session loads.
fn in_subagent_load(mut item: maki_lua::RestoreItem) -> maki_lua::RestoreItem {
    item.session_id = Some(session_ref());
    item.task_id = Some(Arc::from(SUBAGENT_TASK_ID));
    item.reason = RestoreReason::Load;
    item
}

fn restore(
    host: &PluginHost,
    tool: &str,
    input: Value,
    output: &str,
    state: Option<Value>,
    clicks: Vec<usize>,
) -> Restored {
    run_restore(host, restore_item(tool, input, output, state, clicks))
}

fn run_restore(host: &PluginHost, item: maki_lua::RestoreItem) -> Restored {
    let handle = host.event_handle();
    let (tx, mut rx) = unbounded_channel();
    handle.request_restore(item, maki_agent::EventSender::new(tx, 0));
    handle.wait_restore_complete_for_test();
    // The empty LoadSource drains the async gate, so spawned highlight tasks
    // finish before we inspect the buffers.
    host.load_source("barrier", "").unwrap();
    let mut out = Restored {
        body: String::new(),
        drawn: Vec::new(),
        header: String::new(),
    };
    for env in iter::from_fn(|| rx.try_recv().ok()) {
        match env.event {
            AgentEvent::ToolSnapshot { snapshot, .. } => {
                out.body = snapshot.text();
                out.drawn = drawn(&snapshot);
            }
            AgentEvent::ToolHeaderSnapshot { snapshot, .. } => out.header = snapshot.text(),
            _ => {}
        }
    }
    out
}

#[test_case::test_case("\n"; "lf")]
#[test_case::test_case("\r\n"; "crlf")]
fn read_restore_keeps_nearby_comment_colors_with_large_context(ending: &str) {
    let dir = tempfile::TempDir::new().unwrap();
    let shallow = dir.path().join("shallow.rs");
    let deep = dir.path().join("deep.rs");
    let source = format!("{READ_COMMENT}{ending}{READ_EXCERPT}{ending}");
    let padding = format!("// {}{ending}", "x".repeat(READ_PADDING_BYTES));
    let deep_source = format!("{}{source}", padding.repeat(READ_PADDING_LINES));
    std::fs::write(&shallow, &source).unwrap();
    std::fs::write(&deep, &deep_source).unwrap();
    // Restore tasks get 10s, and compiling rust regexes in a cold debug build can take longer.
    highlight_code(READ_LANG, &deep_source, "");

    let host = PluginHost::new(Arc::new(ToolRegistry::new())).unwrap();
    load_source_as_bundled(&host, "read", READ_SRC, BundledLoad::default()).unwrap();
    let render = |path: &Path, offset: usize| {
        let handle = host.event_handle();
        let (tx, mut rx) = unbounded_channel();
        handle.request_restore(
            restore_item(
                "read",
                json!({ "path": path, "offset": offset, "limit": 1 }),
                &format!("{offset}: {READ_EXCERPT}"),
                None,
                Vec::new(),
            ),
            EventSender::new(tx, 0),
        );
        handle.wait_restore_complete_for_test();
        host.load_source("barrier", "").unwrap();
        let snapshot = iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|env| match env.event {
                AgentEvent::ToolSnapshot { snapshot, .. } => Some(snapshot),
                _ => None,
            })
            .last()
            .expect("no restored read snapshot");
        assert_eq!(snapshot.text(), format!("{offset} {READ_EXCERPT}"));
        let spans = snapshot.lines[0].spans[1..].to_vec();
        assert!(
            spans
                .iter()
                .any(|span| matches!(span.style, SpanStyle::Inline(_)))
        );
        spans
    };
    assert_eq!(render(&deep, READ_PADDING_LINES + 2), render(&shallow, 2));
}

/// The body shows the highlighted command, so the title only carries what
/// the model says the command does. A description that is blank or just the
/// command says nothing. The directory of a leading `cd` stays, since the
/// body leaves the `cd` out.
#[test_case(Some("print hi"), "echo hi", "print hi" ; "described")]
#[test_case(None, "echo hi", "" ; "undescribed")]
#[test_case(Some("echo hi"), "echo hi", "" ; "described_by_its_command")]
#[test_case(Some(" "), "echo hi", "" ; "blank_description")]
#[test_case(None, "cd src && echo hi", "in src" ; "undescribed_past_a_cd")]
#[test_case(Some("print hi"), "cd src && echo hi", "print hi in src" ; "described_past_a_cd")]
#[test_case(Some("echo hi"), "cd src && echo hi", "in src" ; "described_by_its_command_past_a_cd")]
#[test_case(Some("print hi"), "cd src 2>/dev/null && echo hi", "print hi" ; "no_dir_for_a_refused_cd_hint")]
#[test_case(Some("print hi"), r"cd C:\src && echo hi", "print hi in C:\\src" ; "windows_drive_cd_keeps_its_dir")]
fn bash_restore_titles_a_call_and_shows_its_command(
    description: Option<&str>,
    command: &str,
    header: &str,
) {
    let host = load_host();
    let r = restore(
        &host,
        "bash",
        json!({ "command": command, "description": description }),
        "hi",
        None,
        Vec::new(),
    );
    assert_eq!(r.header, header);
    assert!(r.body.contains(COMMAND_WORD), "{}", r.body);
}

#[test_case("hi", "hi" ; "with_output")]
#[test_case("Exit code: 0", "No output" ; "without_output")]
fn bash_restore_shows_the_file_tool_note_below_the_output(reply: &str, shown: &str) {
    let host = load_host();
    let r = restore(
        &host,
        "bash",
        json!({ "command": "cat hi.txt" }),
        &format!("{FILE_TOOL_NOTE}\n{reply}"),
        None,
        Vec::new(),
    );
    let (output, note) = r.body.split_once(FILE_TOOL_NOTE).expect(&r.body);
    assert!(output.contains(shown), "{}", r.body);
    assert_eq!(note.trim(), "", "{}", r.body);
}

/// The session's own directory tells the reader nothing.
#[test]
fn bash_title_leaves_out_the_session_directory() {
    let cwd = current_dir().unwrap();
    let host = load_host();
    let r = restore(
        &host,
        "bash",
        json!({ "command": "echo hi", "description": "print hi", "workdir": cwd }),
        "hi",
        None,
        Vec::new(),
    );
    assert_eq!(r.header, "print hi");
}

/// Phase 1: children render through their own real views (grep gutter,
/// bash command header), not the raw-llm fallback. Phase 2: a replayed
/// click inside grep's range reaches its real toggle and expands only it.
#[test]
fn batch_restore_renders_real_children_and_click_expands_grep() {
    let host = load_host();
    let input: Value = serde_json::from_str(BATCH_INPUT_GREP_BASH).unwrap();
    let collapsed = restore(
        &host,
        "batch",
        input.clone(),
        "whatever",
        Some(batch_state()),
        Vec::new(),
    );
    let text = &collapsed.body;
    assert!(text.contains("grep> "), "grep child header: {text}");
    assert!(text.contains("bash>"), "bash child header: {text}");
    // grep's real view reformats `nr:` into gutter lines.
    assert!(text.contains(" 1 fn main() {}"), "grep gutter: {text}");
    assert!(
        !text.contains("1: fn main"),
        "raw llm text means the child restore degraded to fallback: {text}"
    );
    assert!(
        text.contains(EXPAND_HINT),
        "grep view collapsed past its cap: {text}"
    );
    assert!(
        text.contains("echo hello-from-bash"),
        "bash child rendered its real view (command header): {text}"
    );
    assert!(
        text.lines().any(|l| l.trim() == "hello-from-bash"),
        "bash output line: {text}"
    );

    // Rows are 1-based (row 0 = header), so snapshot line i = row i+1.
    let notice_row = 1 + collapsed
        .body
        .lines()
        .position(|l| l.contains(EXPAND_HINT))
        .expect("grep truncation notice in collapsed render");
    let clicked = restore(
        &host,
        "batch",
        input,
        "whatever",
        Some(batch_state()),
        vec![notice_row],
    );
    let text = &clicked.body;
    assert!(
        text.contains("10 fn other() {}"),
        "expanded grep tail visible: {text}"
    );
    assert!(
        !text.contains(EXPAND_HINT),
        "grep no longer collapsed: {text}"
    );
    assert!(
        text.contains("hello-from-bash"),
        "bash child untouched: {text}"
    );
}

/// A moved batch cuts its children's bodies, and with them the command bash
/// shows there, so the child's header has to name it until a click opens it.
#[test_case(None, false, "● bash> echo hi" ; "folded_undescribed")]
#[test_case(Some("print hi"), false, "● bash> echo hi" ; "folded_described")]
#[test_case(Some("print hi"), true, "● bash> print hi" ; "opened_described")]
fn a_bash_child_of_a_moved_batch_always_shows_its_command(
    description: Option<&str>,
    open: bool,
    header: &str,
) {
    let host = load_host();
    let input = json!({ "tool_calls": [
        { "tool": "bash", "parameters": { "command": "echo hi", "description": description } }
    ]});
    let state = json!({ "moved": true, "children": [
        { "tool": "bash", "status": "success", "output": "hi", "open": open }
    ]});
    let r = restore(&host, "batch", input, "whatever", Some(state), Vec::new());
    assert_eq!(r.body.lines().next(), Some(header), "{}", r.body);
    assert_eq!(r.body.matches(COMMAND_WORD).count(), 1, "{}", r.body);
}

/// The rule between two children is as wide as a row may get.
#[test]
fn a_long_command_is_cut_to_leave_room_for_the_annotation() {
    let host = load_host();
    let call =
        json!({ "tool": "bash", "parameters": { "command": "x".repeat(LONG_COMMAND_COLS) } });
    let child = json!({
        "tool": "bash", "status": "success", "output": "hi", "annotation": ANNOTATION
    });
    let r = restore(
        &host,
        "batch",
        json!({ "tool_calls": [call, call] }),
        "whatever",
        Some(json!({ "moved": true, "children": [child, child] })),
        Vec::new(),
    );
    let [row, rule, _] = r.drawn.as_slice() else {
        panic!("one line per child and a rule: {}", r.body);
    };
    assert!(row.ends_with(&format!("x… ({ANNOTATION})")), "{row}");
    assert_eq!(row.chars().count(), rule.chars().count());
}

/// Header fn that yields (e.g. highlight) must work, not fall back.
#[test]
fn restore_header_fn_may_await_async_apis() {
    let host = PluginHost::new(Arc::new(ToolRegistry::new())).unwrap();
    host.load_source(
        "hdr",
        r#"maki.api.register_tool({
            name = "hdr_await",
            description = "t",
            schema = { type = "object", properties = {} },
            handler = function() return "ok" end,
            header = function(input)
                local hl = maki.ui.highlight("echo marker", "bash") or { { { "echo marker" } } }
                local buf = maki.ui.buf()
                buf:set_lines(hl)
                return buf
            end,
            restore = function(input, output)
                local buf = maki.ui.buf()
                buf:line("body")
                return buf
            end,
        })"#,
    )
    .unwrap();
    let r = restore(&host, "hdr_await", json!({}), "ok", None, Vec::new());
    assert_eq!(r.body.trim(), "body");
    assert!(
        r.header.contains("echo marker"),
        "awaiting header fn must survive: {}",
        r.header
    );
}

/// Standalone edit diffs never truncate (Rust hardcodes it), so batch
/// children must match: whole diff, `-` lines numbered by finding the new
/// text in the edited file, `+` lines with a blank gutter.
#[test]
fn multiedit_batch_child_shows_full_numbered_diff() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f.rs");
    std::fs::write(&path, "top\nzzz\nn1\nn2\nn3\nn4\nn5\nbottom\n").unwrap();

    let host = PluginHost::with_all_builtins(Arc::new(ToolRegistry::new())).unwrap();
    let input = json!({ "tool_calls": [{ "tool": "multiedit", "parameters": {
        "path": path.to_str().unwrap(),
        "edits": [{ "old_string": "old1\nold2\nold3\nold4\nold5", "new_string": "n1\nn2\nn3\nn4\nn5" }],
    }}]});
    let state = json!({ "children": [
        { "tool": "multiedit", "status": "success", "output": "applied 1 edit" },
    ]});
    let r = restore(&host, "batch", input, "whatever", Some(state), Vec::new());

    let text = &r.body;
    // keep = "head" truncation would cut the tail, so the last added line
    // present plus no collapse notice proves the 10-line diff is whole.
    assert!(
        text.contains("+ n5") && !text.contains(EXPAND_HINT),
        "edit diffs must never truncate: {text}"
    );
    assert!(
        text.contains("3 - old1") && text.contains("7 - old5"),
        "removed lines numbered from the new text's file position: {text}"
    );
    assert!(
        !text.contains("3 + n1"),
        "added lines get a blank gutter: {text}"
    );
}

const INDEX_TOOL: &str = "index";
const LIVE_TOOL_USE_ID: &str = "live_id";
/// More than the index view cap, exactly the read view cap, so a listing
/// rendered through the index view is visibly truncated.
const DIR_ENTRIES: [&str; READ_VIEW_CAP] = ["a.txt", "b.txt", "c.txt", "d.txt", "e.txt"];
const ENTRIES_SUFFIX: &str = " entries";

struct Live {
    body: String,
    output: String,
    annotation: Option<String>,
}

fn exec_live(host: &PluginHost, reg: &ToolRegistry, tool: &str, input: Value) -> Live {
    let (tx, mut rx) = unbounded_channel();
    let event_tx = maki_agent::EventSender::new(tx, 0);
    let mut ctx = maki_agent::tools::test_support::stub_ctx_with(
        &maki_agent::AgentMode::Build,
        Some(&event_tx),
        Some(LIVE_TOOL_USE_ID),
    );
    ctx.tool_output_lines = view_lines();
    let inv = reg
        .get(tool)
        .unwrap_or_else(|| panic!("tool {tool} not registered"))
        .tool
        .parse(&input)
        .expect("parse failed");
    let result = runtime().block_on(inv.execute(&ctx));
    host.load_source("live_barrier", "").unwrap();
    let mut body = String::new();
    for env in iter::from_fn(|| rx.try_recv().ok()) {
        if let AgentEvent::ToolSnapshot { snapshot, .. } = env.event {
            body = snapshot.text();
        }
    }
    let output = match result.output.expect("tool failed") {
        maki_agent::ToolOutput::Plain(s) | maki_agent::ToolOutput::Markdown(s) => s.text,
        other => panic!("unexpected output: {other:?}"),
    };
    Live {
        body,
        output,
        annotation: result.annotation,
    }
}

const SKILL_TOOL: &str = "skill";
const SKILL_NAME: &str = "release";
/// Outside any home or cwd, so `shorten_path` leaves it alone. Not `.md`:
/// compiling the markdown syntax costs ~5s of CPU in a debug build, and the
/// assertions only read plain text.
const SKILL_LOCATION: &str = "/srv/skills/release/SKILL.txt";
const SKILL_BODY: &str = "1 # Release\n2 Tag it.";

/// Restore (session reload, batch child) must draw the skill like the live
/// call did: content behind a line-number gutter, with the location in
/// the header, not the llm's numbered text with the location on top.
#[test]
fn skill_restore_renders_content_not_llm_text() {
    let reg = Arc::new(ToolRegistry::new());
    let host = PluginHost::with_all_builtins(Arc::clone(&reg)).unwrap();
    let output = format!("{SKILL_LOCATION}\n   1 | # Release\n   2 | Tag it.");
    let r = restore(
        &host,
        SKILL_TOOL,
        json!({ "name": SKILL_NAME }),
        &output,
        None,
        Vec::new(),
    );
    assert_eq!(r.body, SKILL_BODY);
    assert_eq!(r.header, SKILL_LOCATION);
}

/// A directory has no skeleton, so index shows the plain listing. Restore must
/// rebuild that same listing view instead of the index skeleton view, which
/// would truncate to the index cap and highlight the entries as code.
#[test]
fn index_dir_renders_identically_live_and_restored() {
    let dir = tempfile::tempdir().unwrap();
    for name in DIR_ENTRIES {
        std::fs::write(dir.path().join(name), "").unwrap();
    }
    let reg = Arc::new(ToolRegistry::new());
    let host = PluginHost::with_all_builtins(Arc::clone(&reg)).unwrap();
    let input = json!({ "path": dir.path().to_str().unwrap() });

    let live = exec_live(&host, &reg, INDEX_TOOL, input.clone());
    let restored = restore(&host, INDEX_TOOL, input, &live.output, None, Vec::new());

    let expected_annotation = format!("{}{ENTRIES_SUFFIX}", DIR_ENTRIES.len());
    assert_eq!(
        live.annotation.as_deref(),
        Some(expected_annotation.as_str()),
        "live dir listing is annotated with entry count"
    );
    for name in DIR_ENTRIES {
        assert!(
            live.body.contains(name),
            "entry {name} missing: {}",
            live.body
        );
    }
    assert!(
        !live.body.contains(EXPAND_HINT),
        "listing fits the read view cap: {}",
        live.body
    );
    assert_eq!(
        restored.body, live.body,
        "restored dir listing must match the live one"
    );
}

const READ_TOOL: &str = "read";
const LIST_TOOL: &str = "list";
const MISSING_PATH: &str = "/missing";
const MISSING_PATH_ERROR: &str = "error: path not found: /missing";

/// A failed read, index or list call publishes no body, so the host draws the
/// error text. Restore has to do the same. Their own views follow a limit that
/// is often 0, and that would hide the error. The header still comes from the
/// tool, as it does live.
#[test_case(READ_TOOL ; "read")]
#[test_case(INDEX_TOOL ; "index")]
#[test_case(LIST_TOOL ; "list")]
fn failed_call_restores_without_a_body(tool: &str) {
    let host = PluginHost::with_all_builtins(Arc::new(ToolRegistry::new())).unwrap();
    let mut item = restore_item(
        tool,
        json!({ "path": MISSING_PATH }),
        MISSING_PATH_ERROR,
        None,
        Vec::new(),
    );
    item.is_error = true;
    let r = run_restore(&host, item);
    assert_eq!(r.body, "");
    assert!(r.header.starts_with(MISSING_PATH), "header: {}", r.header);
}

const TASK_TOOL: &str = "task";
const TASK_FAILURE: &str = "sub-agent error: overloaded";
const TASK_RESUME_HINT: &str = "After the problem clears, call task with {\"resume\":\"s1\"}.";
const TASK_FOREGROUND_NOTE: &str =
    "[Could not start in the background (no runtime). Ran in the foreground.]";

/// The host draws a failed reply again under a body that lacks its last line.
/// A task's body leaves out the notes meant for the model, so a reply that
/// ends on the hint, as older builds wrote it, gets no body and the host
/// draws it once.
#[test_case(&format!("{TASK_RESUME_HINT}\n{TASK_FAILURE}"), TASK_FAILURE ; "hint_first_restores_the_reason")]
#[test_case(&format!("{TASK_FOREGROUND_NOTE}\n\n{TASK_RESUME_HINT}\n{TASK_FAILURE}"), TASK_FAILURE ; "a_foreground_note_is_no_reason")]
#[test_case(&format!("{TASK_FAILURE}\n\n{TASK_RESUME_HINT}"), "" ; "hint_last_is_left_to_the_host")]
fn failed_task_restores_without_its_resume_hint(output: &str, body: &str) {
    let host = PluginHost::with_all_builtins(Arc::new(ToolRegistry::new())).unwrap();
    let mut item = restore_item(
        TASK_TOOL,
        json!({ "description": "audit", "prompt": "audit it" }),
        output,
        None,
        Vec::new(),
    );
    item.is_error = true;
    assert_eq!(run_restore(&host, item).body, body);
}

/// The panel shows the live list, so a call's list stays folded under its
/// header in the chat. Each recorded click on the row flips it, and restore
/// replays them, so it builds the list from the input alone and a failed call
/// renders the same.
#[test_case(Vec::new() => false ; "folded_by_default")]
#[test_case(vec![0] => true ; "click_unfolds")]
#[test_case(vec![0, 1] => false ; "second_click_folds")]
fn todo_write_restore_shows_the_list_once_clicked(clicks: Vec<usize>) -> bool {
    let host = PluginHost::new(Arc::new(ToolRegistry::new())).unwrap();
    load_source_as_bundled(&host, TODO_TOOL, TODO_SRC, BundledLoad::default()).unwrap();
    let input = json!({ "todos": [{ "content": TODO_ITEM, "status": "in_progress" }] });
    let item = in_subagent_load(restore_item(TODO_TOOL, input, "", None, clicks));

    run_restore(&host, item).body.contains(TODO_ITEM)
}

#[test]
fn todo_write_live_call_starts_folded() {
    let reg = Arc::new(ToolRegistry::new());
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    load_source_as_bundled(&host, TODO_TOOL, TODO_SRC, BundledLoad::default()).unwrap();
    let input = json!({ "todos": [{ "content": TODO_ITEM, "status": "in_progress" }] });

    let live = exec_live(&host, &reg, TODO_TOOL, input);

    assert!(!live.body.contains(TODO_ITEM), "list shown: {}", live.body);
}

#[test_case(json!({ "todos": [
    { "content": TODO_ITEM, "status": "completed" },
    { "content": "second", "status": "in_progress" },
    { "content": "third", "status": "pending" },
    { "content": "fourth", "status": "cancelled" },
] }), "Todos updated: 1 completed, 1 in progress, 1 pending, 1 cancelled" ; "list")]
#[test_case(json!({ "todos": [] }), "Todos cleared" ; "cleared")]
fn todo_write_live_call_reports_the_result(input: Value, expected: &str) {
    let reg = Arc::new(ToolRegistry::new());
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    load_source_as_bundled(&host, TODO_TOOL, TODO_SRC, BundledLoad::default()).unwrap();

    assert_eq!(exec_live(&host, &reg, TODO_TOOL, input).output, expected);
}

/// This key handles hiding a shown panel when the caller's `init.lua` lacks permissions after a list is focused.
#[test]
fn todo_write_toggle_action_hides_a_shown_panel() {
    let reg = Arc::new(ToolRegistry::new());
    let mut host = PluginHost::new(Arc::clone(&reg)).unwrap();
    load_source_as_bundled(&host, TODO_TOOL, TODO_SRC, BundledLoad::default()).unwrap();
    let input = json!({ "todos": [{ "content": TODO_ITEM, "status": "in_progress" }] });
    let mut ctx = maki_agent::tools::test_support::stub_ctx(&maki_agent::AgentMode::Build);
    ctx.session_id = Some(session_ref());
    let tool = &reg.get(TODO_TOOL).unwrap().tool;
    runtime().block_on(tool.parse(&input).unwrap().execute(&ctx));

    let sid = session_ref().id().to_string();
    fire_autocmd(
        &host.event_handle(),
        "TaskFocusChanged",
        json!({ "session_id": sid, "id": maki_agent::tools::MAIN_TASK_ID }),
    );
    host.load_source("barrier", "").unwrap();

    let mut ui = host.take_ui_action_rx().unwrap();
    let mut cmd_rx = loop {
        match ui.try_recv() {
            Ok(UiAction::OpenWin { config, cmd_rx, .. }) if config.split == Split::Panel => {
                break cmd_rx;
            }
            Ok(_) => {}
            Err(_) => panic!("the toggle never had a panel to hide"),
        }
    };

    // An action hears of no key, so it asks which session is on screen.
    thread::spawn(move || {
        while let Some(action) = ui.blocking_recv() {
            if let UiAction::Session {
                req: SessionRequest::Current,
                reply_tx,
                ..
            } = action
            {
                let _ = reply_tx.send(Ok(json!(sid)));
            }
        }
    });
    host.load_source("global/init.lua", TODO_TOGGLE_CALLER_SHOWN)
        .unwrap();

    while !matches!(
        wait_next(&mut cmd_rx, KEY_TIMEOUT).expect(LEFT_SHOWN),
        WinCommand::SetVisible(false)
    ) {}
}

fn last_visible(commands: &mut UnboundedReceiver<WinCommand>) -> Option<bool> {
    iter::from_fn(|| commands.try_recv().ok())
        .filter_map(|command| match command {
            WinCommand::SetVisible(visible) => Some(visible),
            _ => None,
        })
        .last()
}

/// A host serves the sessions of several clients, so the one that took focus last need not
/// be the one a key was pressed in.
#[test]
fn todo_key_hides_the_panel_of_the_session_it_was_pressed_in() {
    let reg = Arc::new(ToolRegistry::new());
    let mut host = PluginHost::new(Arc::clone(&reg)).unwrap();
    load_source_as_bundled(&host, TODO_TOOL, TODO_SRC, BundledLoad::default()).unwrap();
    let input = json!({ "todos": [{ "content": TODO_ITEM, "status": "in_progress" }] });
    let tool = &reg.get(TODO_TOOL).unwrap().tool;
    let sessions = [MakiId::generate(), MakiId::generate()];
    let handle = host.event_handle();
    for session in sessions {
        let mut ctx = maki_agent::tools::test_support::stub_ctx(&maki_agent::AgentMode::Build);
        ctx.session_id = Some(SessionRef::from_id(session));
        runtime().block_on(tool.parse(&input).unwrap().execute(&ctx));
        fire_autocmd(
            &handle,
            "TaskFocusChanged",
            json!({ "session_id": session.to_string(), "id": maki_agent::tools::MAIN_TASK_ID }),
        );
    }
    runtime().block_on(handle.dispatched());
    let mut ui = host.take_ui_action_rx().unwrap();
    let mut panels: Vec<_> = iter::from_fn(|| ui.try_recv().ok())
        .filter_map(|action| match action {
            UiAction::OpenWin { config, cmd_rx, .. } if config.split == Split::Panel => {
                Some(cmd_rx)
            }
            _ => None,
        })
        .collect();

    let key = Key::parse(TODO_KEY).unwrap();
    let keys = host.keymap_reader();
    let taken = keys.dispatch(key, InputMode::Insert, None, |ticket| {
        handle.run_keybind_callback(ticket.with_input(InputSnapshot {
            session_id: sessions[0].to_string(),
            text: String::new(),
            cursor: 0,
            anchor: None,
            version: 0,
        }))
    });
    assert!(taken);
    while !matches!(
        wait_next(&mut ui, KEY_TIMEOUT).expect(KEY_NEVER_DONE),
        UiAction::KeybindDone(_)
    ) {}

    let shown: Vec<_> = panels.iter_mut().map(last_visible).collect();
    assert_eq!(shown, [Some(false), Some(true)]);
}

/// A turn ending does not retire the list by itself. The list is cleared only
/// when the turn ended normally and nothing is left to do on it. Anything else
/// keeps the panel up.
#[test_case("finished", json!([{ "content": TODO_ITEM, "status": "completed" }]), true ; "finished_all_done")]
#[test_case("finished", json!([
    { "content": TODO_ITEM, "status": "completed" },
    { "content": "second", "status": "cancelled" },
]), true ; "finished_no_open_items")]
#[test_case("finished", json!([{ "content": TODO_ITEM, "status": "in_progress" }]), false ; "finished_in_progress")]
#[test_case("cancelled", json!([{ "content": TODO_ITEM, "status": "completed" }]), false ; "cancelled")]
#[test_case("max_tokens", json!([{ "content": TODO_ITEM, "status": "completed" }]), false ; "max_tokens")]
fn todo_turn_end_retires_only_finished_lists(reason: &str, todos: Value, expected_cleared: bool) {
    let reg = Arc::new(ToolRegistry::new());
    let mut host = PluginHost::new(Arc::clone(&reg)).unwrap();
    load_source_as_bundled(&host, TODO_TOOL, TODO_SRC, BundledLoad::default()).unwrap();
    let input = json!({ "todos": todos });
    let mut ctx = maki_agent::tools::test_support::stub_ctx(&maki_agent::AgentMode::Build);
    ctx.session_id = Some(session_ref());
    let tool = &reg.get(TODO_TOOL).unwrap().tool;
    runtime().block_on(tool.parse(&input).unwrap().execute(&ctx));

    let sid = session_ref().id().to_string();
    let focus = json!({ "session_id": sid, "id": maki_agent::tools::MAIN_TASK_ID });
    fire_autocmd(&host.event_handle(), "TaskFocusChanged", focus.clone());
    host.load_source("barrier", "").unwrap();

    let mut ui = host.take_ui_action_rx().unwrap();
    let mut cmd_rx = loop {
        match ui.try_recv() {
            Ok(UiAction::OpenWin { config, cmd_rx, .. }) if config.split == Split::Panel => {
                break cmd_rx;
            }
            Ok(_) => {}
            Err(_) => panic!("no todo panel was opened"),
        }
    };

    fire_autocmd(
        &host.event_handle(),
        "TurnEnd",
        json!({ "session_id": sid, "reason": reason }),
    );
    host.load_source("barrier", "").unwrap();
    fire_autocmd(&host.event_handle(), "TaskFocusChanged", focus);
    host.load_source("barrier", "").unwrap();

    let last_visible = iter::from_fn(|| cmd_rx.try_recv().ok())
        .filter(|cmd| matches!(cmd, WinCommand::SetVisible(_)))
        .last();
    if expected_cleared {
        assert!(
            matches!(last_visible, Some(WinCommand::SetVisible(false))),
            "the finished list was not retired, the panel was left shown",
        );
    } else {
        assert!(
            matches!(last_visible, Some(WinCommand::SetVisible(true))),
            "the list did not survive the turn end, the panel was left hidden",
        );
    }
}

/// A finished list must be retired even when another chat is on screen, or it
/// pops back up on the next tab switch. Ending the turn on a subagent's chat
/// still sweeps the main list.
#[test]
fn todo_turn_end_sweeps_lists_of_other_chats() {
    let reg = Arc::new(ToolRegistry::new());
    let mut host = PluginHost::new(Arc::clone(&reg)).unwrap();
    load_source_as_bundled(&host, TODO_TOOL, TODO_SRC, BundledLoad::default()).unwrap();
    let tool = &reg.get(TODO_TOOL).unwrap().tool;
    let sid = session_ref().id().to_string();

    let mut main_ctx = maki_agent::tools::test_support::stub_ctx(&maki_agent::AgentMode::Build);
    main_ctx.session_id = Some(session_ref());
    let main_input = json!({ "todos": [{ "content": TODO_ITEM, "status": "completed" }] });
    runtime().block_on(tool.parse(&main_input).unwrap().execute(&main_ctx));

    let mut sub_ctx = maki_agent::tools::test_support::stub_ctx(&maki_agent::AgentMode::Build);
    sub_ctx.session_id = Some(session_ref());
    sub_ctx.task_id = Some(Arc::from("sub-1"));
    let sub_input = json!({ "todos": [{ "content": "sub", "status": "in_progress" }] });
    runtime().block_on(tool.parse(&sub_input).unwrap().execute(&sub_ctx));

    fire_autocmd(
        &host.event_handle(),
        "TaskFocusChanged",
        json!({ "session_id": sid, "id": "sub-1" }),
    );
    host.load_source("barrier", "").unwrap();

    let mut ui = host.take_ui_action_rx().unwrap();
    let mut cmd_rx = loop {
        match ui.try_recv() {
            Ok(UiAction::OpenWin { config, cmd_rx, .. }) if config.split == Split::Panel => {
                break cmd_rx;
            }
            Ok(_) => {}
            Err(_) => panic!("no todo panel was opened"),
        }
    };

    fire_autocmd(
        &host.event_handle(),
        "TurnEnd",
        json!({ "session_id": sid, "reason": "finished" }),
    );
    host.load_source("barrier", "").unwrap();

    fire_autocmd(
        &host.event_handle(),
        "TaskFocusChanged",
        json!({ "session_id": sid, "id": maki_agent::tools::MAIN_TASK_ID }),
    );
    host.load_source("barrier", "").unwrap();

    let last_visible = iter::from_fn(|| cmd_rx.try_recv().ok())
        .filter(|cmd| matches!(cmd, WinCommand::SetVisible(_)))
        .last();
    assert!(
        matches!(last_visible, Some(WinCommand::SetVisible(false))),
        "a finished list in another chat was not swept, it popped back up",
    );
}

/// A session load replays a transcript, so its restores run with the panel
/// closed. Refilling per-session state here would pop the panel open on the
/// next focus change, resurrecting a list the turn already finished.
#[test]
fn todo_load_restore_leaves_the_panel_closed() {
    let mut host = PluginHost::new(Arc::new(ToolRegistry::new())).unwrap();
    load_source_as_bundled(&host, TODO_TOOL, TODO_SRC, BundledLoad::default()).unwrap();
    let input = json!({ "todos": [{ "content": TODO_ITEM, "status": "in_progress" }] });
    run_restore(
        &host,
        in_subagent_load(restore_item(TODO_TOOL, input, "", None, Vec::new())),
    );

    // Focus what a restore-time store would have written: the calling chat's
    // own ids.
    let sid = session_ref().id().to_string();
    fire_autocmd(
        &host.event_handle(),
        "TaskFocusChanged",
        json!({ "session_id": sid, "id": SUBAGENT_TASK_ID }),
    );
    host.load_source("barrier", "").unwrap();

    let mut ui = host.take_ui_action_rx().unwrap();
    let opened = iter::from_fn(|| ui.try_recv().ok()).any(
        |action| matches!(action, UiAction::OpenWin { config, .. } if config.split == Split::Panel),
    );
    assert!(!opened, "a load restore must not refill the panel");
}

/// Each tab gets a panel of its own. The plugin used to share one window, and
/// it stayed in the tab it first opened in, so every other tab's list was
/// drawn there, out of sight.
#[test]
fn todo_panel_opens_in_the_tab_of_each_writing_session() {
    let reg = Arc::new(ToolRegistry::new());
    let mut host = PluginHost::new(Arc::clone(&reg)).unwrap();
    load_source_as_bundled(&host, TODO_TOOL, TODO_SRC, BundledLoad::default()).unwrap();
    let sessions = [MakiId::generate(), MakiId::generate()];
    let input = json!({ "todos": [{ "content": TODO_ITEM, "status": "in_progress" }] });
    let tool = &reg.get(TODO_TOOL).unwrap().tool;

    for session in sessions {
        let mut ctx = maki_agent::tools::test_support::stub_ctx(&maki_agent::AgentMode::Build);
        ctx.session_id = Some(SessionRef::from_id(session));
        runtime().block_on(tool.parse(&input).unwrap().execute(&ctx));
    }

    let mut ui = host.take_ui_action_rx().unwrap();
    let owners: Vec<_> = iter::from_fn(|| ui.try_recv().ok())
        .filter_map(|action| match action {
            UiAction::OpenWin {
                session, config, ..
            } if config.split == Split::Panel => Some(session),
            _ => None,
        })
        .collect();
    assert_eq!(owners, sessions.map(Some));
}

/// The plugin as it starts, which remembers nothing of the session.
struct TodoPanel {
    reg: Arc<ToolRegistry>,
    host: PluginHost,
    ui: UnboundedReceiver<UiAction>,
    session: MakiId,
    window: Option<(Arc<SharedBuf>, UnboundedReceiver<WinCommand>)>,
    is_shown: bool,
}

impl TodoPanel {
    fn of(session: MakiId) -> Self {
        let reg = Arc::new(ToolRegistry::new());
        let mut host = PluginHost::new(Arc::clone(&reg)).unwrap();
        load_source_as_bundled(&host, TODO_TOOL, TODO_SRC, BundledLoad::default()).unwrap();
        let ui = host.take_ui_action_rx().unwrap();
        Self {
            reg,
            host,
            ui,
            session,
            window: None,
            is_shown: false,
        }
    }

    fn write(&self, input: Value) {
        let mut ctx = maki_agent::tools::test_support::stub_ctx(&maki_agent::AgentMode::Build);
        ctx.session_id = Some(SessionRef::from_id(self.session));
        let tool = &self.reg.get(TODO_TOOL).unwrap().tool;
        runtime().block_on(tool.parse(&input).unwrap().execute(&ctx));
    }

    /// What the panel shows once the plugin has handled `event`.
    fn after(&mut self, event: &str) -> Option<String> {
        let handle = self.host.event_handle();
        let data = json!({ "session_id": self.session.to_string(), "id": MAIN_TASK_ID });
        fire_autocmd(&handle, event, data);
        runtime().block_on(handle.dispatched());
        while let Ok(action) = self.ui.try_recv() {
            if let UiAction::OpenWin { buf, cmd_rx, .. } = action {
                self.window = Some((buf, cmd_rx));
            }
        }
        let (buf, commands) = self.window.as_mut()?;
        self.is_shown = last_visible(commands).unwrap_or(self.is_shown);
        self.is_shown.then(|| buf.take().text())
    }
}

/// The session is live for as long as the transcript is held.
fn live_transcript(session: MakiId, messages: Vec<Message>) -> SharedMessages {
    let transcript: SharedMessages =
        Arc::new(ArcSwap::from_pointee(HistorySnapshot::new(messages)));
    let stored = StoredSession::new("", "");
    let header = Arc::new(ArcSwap::from_pointee(SessionHeader::of(&stored)));
    publish_live_session(session, &transcript, &header);
    transcript
}

fn called(tool: &str, input: Value) -> Message {
    Message {
        role: Role::Assistant,
        content: vec![ContentBlock::tool_use("toolu_1", tool, input)],
        ..Message::default()
    }
}

fn todos(item: &str, status: &str) -> Value {
    json!({ "todos": [{ "content": item, "status": status }] })
}

fn wrote(item: &str, status: &str) -> Message {
    called(TODO_TOOL, todos(item, status))
}

fn prompted() -> Message {
    Message::user(NEXT_PROMPT.into())
}

fn batched(call: Value) -> Message {
    let bash = json!({ "tool": "bash", "parameters": { "command": COMMAND_WORD } });
    called("batch", json!({ "tool_calls": [bash, call] }))
}

/// A restart empties the memory of the plugin, so the last list of the transcript counts.
#[test_case(vec![wrote(TODO_ITEM, OPEN)], Some(TODO_SHOWN) ; "open")]
#[test_case(vec![wrote(TODO_ITEM, OPEN), prompted()], Some(TODO_SHOWN) ; "of_a_turn_before")]
#[test_case(vec![wrote(OLD_TODO_ITEM, OPEN), wrote(TODO_ITEM, OPEN)], Some(TODO_SHOWN) ; "newest")]
#[test_case(vec![wrote(TODO_ITEM, OPEN), wrote(OLD_TODO_ITEM, "nonsense")], Some(TODO_SHOWN) ; "before_a_refused_call")]
#[test_case(vec![wrote(OLD_TODO_ITEM, OPEN), wrote(TODO_ITEM, "done")], None ; "finished")]
#[test_case(vec![wrote(TODO_ITEM, OPEN), called(TODO_TOOL, json!({ "todos": [] }))], None ; "cleared")]
#[test_case(vec![batched(json!({ "tool": TODO_TOOL, "parameters": todos(TODO_ITEM, OPEN) }))], Some(TODO_SHOWN) ; "in_a_batch")]
#[test_case(vec![batched(json!({ "tool": "functions.todo_write", "todos": todos(TODO_ITEM, OPEN)["todos"] }))], Some(TODO_SHOWN) ; "flat_in_a_batch")]
#[test_case(vec![prompted()], None ; "never_written")]
fn todos_come_back_with_their_session(messages: Vec<Message>, expected: Option<&str>) {
    let session = MakiId::generate();
    let _transcript = live_transcript(session, messages);

    let shown = TodoPanel::of(session).after(FOCUSED);

    assert_eq!(shown.as_deref(), expected);
}

/// The transcript is read when a tab first shows the session, which can be long after a
/// call in the background.
#[test]
fn todos_of_a_live_call_beat_the_transcript() {
    let session = MakiId::generate();
    let _transcript = live_transcript(session, vec![wrote(OLD_TODO_ITEM, OPEN)]);
    let mut panel = TodoPanel::of(session);

    panel.write(todos(TODO_ITEM, OPEN));

    assert_eq!(panel.after(FOCUSED).as_deref(), Some(TODO_SHOWN));
}

#[test]
fn a_rewind_leaves_the_todos_of_what_is_left() {
    let session = MakiId::generate();
    let left = vec![wrote(OLD_TODO_ITEM, OPEN), prompted()];
    let transcript = live_transcript(session, left);
    let mut panel = TodoPanel::of(session);
    panel.write(todos(TODO_ITEM, OPEN));
    assert_eq!(panel.after(FOCUSED).as_deref(), Some(TODO_SHOWN));

    assert_eq!(panel.after(REWOUND).as_deref(), Some(OLD_TODO_SHOWN));

    transcript.store(Arc::new(HistorySnapshot::new(Vec::new())));
    assert_eq!(panel.after(REWOUND), None);
}

/// The summary holds no calls, but the panel kept its list through the compaction, so a
/// restart must not lose it either.
#[test]
fn todos_from_before_a_compaction_come_back() {
    let _home = isolated_home();
    let dir = StateDir::resolve().unwrap();
    let mut stored = StoredSession::new("test/model", "/srv");
    stored.replace_messages(vec![prompted(), wrote(TODO_ITEM, OPEN)]);
    let session = store_new(stored, &dir).unwrap();
    let compacted = vec![Message::user(SUMMARY.into())];
    let mut stored = StoredSession::load(session, &dir).unwrap();
    stored.replace_messages(compacted.clone());
    let claim = SessionClaim::acquire(session, &dir).unwrap();
    stored.save(&claim, &dir).unwrap();
    let _transcript = live_transcript(session, compacted);

    let shown = TodoPanel::of(session).after(FOCUSED);

    assert_eq!(shown.as_deref(), Some(TODO_SHOWN));
}

const WHICH_TASK_SRC: &str = r#"
maki.api.register_tool({
    name = "which_task",
    description = "reports the calling task",
    schema = { type = "object", properties = {}, additionalProperties = false },
    handler = function() return "" end,
    restore = function(_input, _output, _is_error, rctx)
        local buf = maki.ui.buf()
        buf:line("task:" .. rctx:task_id())
        buf:line("session:" .. tostring(rctx:session_id()))
        buf:line("reason:" .. tostring(rctx:restore_reason()))
        return buf
    end,
})
"#;

/// Batch drives child restores through a plain table ctx, so the chat and
/// the reason have to travel with it or a batched call would pass for a
/// rerender in the main chat.
#[test]
fn batch_child_restore_sees_the_chat_and_reason() {
    let host = PluginHost::new(Arc::new(ToolRegistry::new())).unwrap();
    host.load_source("which_task", WHICH_TASK_SRC).unwrap();
    load_source_as_bundled(&host, "batch", BATCH_SRC, BundledLoad::default()).unwrap();
    let input = json!({ "tool_calls": [{ "tool": "which_task", "parameters": {} }] });
    let state =
        json!({ "children": [{ "tool": "which_task", "status": "success", "output": "" }] });

    let r = run_restore(
        &host,
        in_subagent_load(restore_item("batch", input, "", Some(state), Vec::new())),
    );

    for expected in [
        format!("task:{SUBAGENT_TASK_ID}"),
        format!("session:{}", session_ref().id()),
        "reason:load".to_owned(),
    ] {
        assert!(
            r.body.contains(&expected),
            "expected {expected:?} in: {}",
            r.body
        );
    }
}
