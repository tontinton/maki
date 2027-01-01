use super::segment::{self, GUTTER_COLS};
use super::*;
use crate::chat::{DONE_TEXT, ERROR_TEXT};
use crate::components::scrollbar::SCROLLBAR_THUMB;
use crate::components::tool_display::{BACKGROUND_INDICATOR, HIDDEN_EDIT_HINT, TOOL_INDICATOR};
use crate::markdown::{EXPAND_HINT, TRUNCATION_PREFIX};
use crate::repaint::expect::{OWED, QUIET};
use crate::selection::{DocPos, Selection, SelectionZone};
use crate::theme::Theme;
use crate::wrap;
use maki_agent::tools::{BASH_TOOL_NAME, GREP_TOOL_NAME, WRITE_TOOL_NAME};
use maki_agent::{
    GrepFileEntry, GrepMatchGroup, SnapshotLine, SnapshotSpan, SpanStyle, ToolInput, ToolOutput,
    reveal_style,
};
use maki_config::DEFAULT_THINKING_LINES;
use maki_markdown::render::CODE_BAR;
use maki_providers::ImageMediaType;
use ratatui::backend::TestBackend;
use ratatui::style::Color;
use std::collections::HashSet;
use std::ops::Range;
use std::time::Duration;
use test_case::test_case;
use tokio::sync::mpsc::unbounded_channel;

const UNDECODABLE_IMAGE: &str = "invalid image";
const VIEW_WIDTH: u16 = 80;
const VIEW_HEIGHT: u16 = 24;

#[test_case(false ; "live")]
#[test_case(true ; "loaded")]
fn tool_images_survive_snapshot_rebuilds(loaded: bool) {
    const TOOL_ID: &str = "image_tool";
    const CAPTION: &str = "image caption";
    const SAME_IMAGE: &str = "a rebuild must reuse the image, not decode it again";
    const NO_FALLBACK_ROW: &str = "the header names the image, so an undrawable one takes no row";

    let source = ImageSource::new(ImageMediaType::Png, Arc::from(UNDECODABLE_IMAGE));
    let mut panel = panel_with_tools(&[(TOOL_ID, BASH_TOOL_NAME)]);
    // No picker, so nothing is ever decoded and the test never touches the
    // decode thread. What it watches is the segment keeping its image across
    // rebuilds, without leaving anything behind in the transcript.
    panel.image_picker = None;
    rebuild(&mut panel);
    panel.tool_done(ToolDoneEvent {
        call: None,
        output: Arc::new(ToolOutput::Image {
            source: source.clone(),
            text: CAPTION.into(),
        }),
        ..done(TOOL_ID)
    });
    if loaded {
        panel.load_messages(panel.messages.clone());
        rebuild(&mut panel);
    }
    panel.tool_snapshot(TOOL_ID, BufferSnapshot::plain_text(CAPTION.into()), None);
    let terminal = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let index = panel.cache.find_by_tool_id(TOOL_ID).unwrap();
    let segment = panel.cache.get(index).unwrap();
    assert_eq!(segment.images.len(), 1);
    assert!(
        Arc::ptr_eq(&segment.images[0].source().data, &source.data),
        "{SAME_IMAGE}"
    );
    assert_eq!(
        image_fallback(segment, &terminal),
        (0, false),
        "{NO_FALLBACK_ROW}"
    );
}

#[test]
fn pasted_image_falls_back_to_text() {
    const PROMPT: &str = "what is in this picture";
    const FALLBACK_ROW: &str = "nothing else names this image, so it must announce itself";

    let mut panel = panel_with_tools(&[]);
    panel.image_picker = None;
    panel.push(DisplayMessage::with_images(
        DisplayRole::User,
        PROMPT.into(),
        vec![ImageSource::new(
            ImageMediaType::Png,
            Arc::from(UNDECODABLE_IMAGE),
        )],
    ));
    let terminal = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let segment = panel.cache.get(0).unwrap();
    assert_eq!(
        image_fallback(segment, &terminal),
        (1, true),
        "{FALLBACK_ROW}"
    );
}

/// Rows the image adds on top of the text, and whether the `[image]` line made
/// it to the screen. The same fallback feeds both, so they have to agree. The
/// panel lays text out one column short of the terminal, the scrollbar owns it.
fn image_fallback(segment: &Segment, terminal: &ratatui::Terminal<TestBackend>) -> (u16, bool) {
    let width = terminal.backend().buffer().area.width - 1;
    (
        segment.height(width) - segment.text_height(width),
        buffer_text(terminal).contains(IMAGE_PLACEHOLDER),
    )
}

fn snap_line(text: &str) -> SnapshotLine {
    SnapshotLine {
        spans: vec![SnapshotSpan {
            text: text.into(),
            style: SpanStyle::Default,
        }],
    }
}

fn start(id: &str, tool: &str) -> ToolStartEvent {
    ToolStartEvent {
        id: id.into(),
        tool: tool.into(),
        summary: id.into(),
        compact_header: None,
        annotation: None,
        input: None,
        raw_input: None,
        output: None,
        render_header: None,
    }
}

fn panel_with_tools(ids: &[(&str, &'static str)]) -> MessagesPanel {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    for &(id, tool) in ids {
        panel.tool_start(start(id, tool));
    }
    panel
}

fn done(id: &str) -> ToolDoneEvent {
    ToolDoneEvent {
        call: None,
        id: id.into(),
        tool: BASH_TOOL_NAME.into(),
        output: Arc::new(ToolOutput::Plain("output".into())),
        is_error: false,
        annotation: None,
        written_path: None,
        backgrounded: false,
    }
}

fn diff_done(id: &str) -> ToolDoneEvent {
    ToolDoneEvent {
        id: id.into(),
        tool: "edit".into(),
        output: Arc::new(ToolOutput::Diff {
            path: "src/main.rs".into(),
            before: "old".into(),
            after: "new".into(),
            summary: "edited src/main.rs".into(),
        }),
        ..done(id)
    }
}

fn finish_with_live_buf(
    panel: &mut MessagesPanel,
    id: &str,
    text: &str,
    is_error: bool,
) -> Arc<maki_agent::SharedBuf> {
    let buf = Arc::new(maki_agent::SharedBuf::new());
    buf.set_lines(vec![snap_line(text)]);
    panel.register_live_buf(id.into(), Arc::clone(&buf));
    let mut ev = start(id, BASH_TOOL_NAME);
    ev.raw_input = Some(serde_json::json!({ "command": "true" }));
    panel.tool_start(ev);
    panel.tool_done(ToolDoneEvent {
        call: None,
        is_error,
        ..done(id)
    });
    buf
}

#[test]
fn hidden_tools_fold_non_edit_calls_and_keep_every_edit_visible() {
    let mut panel = MessagesPanel::new(
        UiConfig {
            show_tools: false,
            ..UiConfig::default()
        },
        EventHandle::disconnected_for_test(),
    );
    panel.push(DisplayMessage::new(DisplayRole::User, "please edit".into()));
    panel.tool_start(start("t1", "read"));
    panel.tool_done(done("t1"));
    panel.tool_start(start("t2", "grep"));
    panel.tool_done(done("t2"));
    panel.tool_start(start("t3", "edit"));
    panel.tool_done(diff_done("t3"));
    panel.tool_start(start("t4", "edit"));
    panel.tool_done(diff_done("t4"));
    panel.push(DisplayMessage::new(DisplayRole::Assistant, "done".into()));
    let terminal = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let text = buffer_text(&terminal);
    assert!(text.contains("please edit"));
    assert!(text.contains("done"));
    assert!(
        text.contains("2 tool calls"),
        "the read/grep before the edits fold: {text}"
    );
    assert!(!text.contains("read>"), "hidden read painted: {text}");
    assert!(!text.contains("grep>"), "hidden grep painted: {text}");
    assert!(text.contains("t3"), "every edit must stay visible: {text}");
    assert!(text.contains("t4"), "every edit must stay visible: {text}");
    assert_eq!(panel.cache.find_by_tool_id("t1"), None);
    assert_eq!(panel.cache.find_by_tool_id("t2"), None);
    assert!(panel.cache.find_by_tool_id("t3").is_some());
    assert!(panel.cache.find_by_tool_id("t4").is_some());

    panel.set_show_tools(true);
    let terminal = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let text = buffer_text(&terminal);
    assert!(panel.show_tools());
    assert!(panel.cache.find_by_tool_id("t1").is_some());
    assert!(text.contains("read>"), "tool header missing: {text}");
    assert!(!text.contains("2 tool calls"), "cluster gone: {text}");
}

#[test]
fn hidden_latest_turn_edit_shows_only_its_header_until_clicked() {
    let mut panel = MessagesPanel::new(
        UiConfig {
            show_tools: false,
            ..UiConfig::default()
        },
        EventHandle::disconnected_for_test(),
    );
    panel.push(DisplayMessage::new(DisplayRole::User, "edit it".into()));
    panel.tool_start(start("ed", "edit"));
    panel.tool_done(diff_done("ed"));
    let terminal = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let text = buffer_text(&terminal);
    assert!(text.contains("edit>"), "edit header stays: {text}");
    assert!(!text.contains("new"), "edit body folds: {text}");
    assert!(
        text.contains(HIDDEN_EDIT_HINT),
        "edit offers the click hint: {text}"
    );

    let area = Rect::new(0, 0, VIEW_WIDTH, VIEW_HEIGHT);
    let row = text
        .lines()
        .position(|l| l.contains("edit>"))
        .expect("edit row") as u16;
    assert_eq!(panel.handle_click(row, 0, area), ClickOutcome::Handled);
    let terminal = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let text = buffer_text(&terminal);
    assert!(text.contains("new"), "clicking opens the diff: {text}");
}

#[test]
fn hidden_next_batch_folds_the_call_that_was_latest() {
    let mut panel = MessagesPanel::new(
        UiConfig {
            show_tools: false,
            ..UiConfig::default()
        },
        EventHandle::disconnected_for_test(),
    );
    panel.push(DisplayMessage::new(DisplayRole::User, "look".into()));
    let ids = ["c0", "c1", "c2", "c3", "c4"];
    let batches: [&[&str]; 3] = [&ids[0..2], &ids[2..4], &ids[4..5]];
    for batch in batches {
        for id in batch {
            panel.tool_pending((*id).into(), BASH_TOOL_NAME);
        }
        let _ = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
        for id in batch {
            panel.tool_start(start(id, BASH_TOOL_NAME));
        }
        let _ = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
        for id in batch {
            panel.tool_done(done(id));
        }
        let _ = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    }
    let text = buffer_text(&render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT));
    assert!(text.contains("4 tool calls"), "earlier calls fold: {text}");
    for id in &ids[..4] {
        assert!(
            panel.cache.find_by_tool_id(id).is_none(),
            "{id} stays: {text}"
        );
    }
    assert!(
        panel.cache.find_by_tool_id(ids[4]).is_some(),
        "last stays: {text}"
    );
}

#[test]
fn hidden_parallel_batches_mark_only_the_final_call_visible() {
    let mut panel = MessagesPanel::new(
        UiConfig {
            show_tools: false,
            ..UiConfig::default()
        },
        EventHandle::disconnected_for_test(),
    );
    panel.push(DisplayMessage::new(DisplayRole::User, "look".into()));
    let mut ids = vec![];
    for batch in 0..3 {
        let a = format!("a{batch}");
        let b = format!("b{batch}");
        panel.tool_start(start(&a, BASH_TOOL_NAME));
        panel.tool_start(start(&b, BASH_TOOL_NAME));
        let _ = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
        panel.tool_done(done(&a));
        panel.tool_done(done(&b));
        let _ = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
        ids.push(a);
        ids.push(b);
    }
    let terminal = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let text = buffer_text(&terminal);
    eprintln!("{text}");
    assert!(text.contains("5 tool calls"), "all but final fold: {text}");
    for id in &ids[..ids.len() - 1] {
        assert_eq!(
            panel.cache.find_by_tool_id(id),
            None,
            "{id} should fold: {text}"
        );
    }
    let last = ids.last().unwrap();
    assert!(
        panel.cache.find_by_tool_id(last).is_some(),
        "last call shows: {text}"
    );
}

#[test]
fn hidden_keeps_only_the_final_call_of_a_parallel_batch_visible() {
    let mut panel = MessagesPanel::new(
        UiConfig {
            show_tools: false,
            ..UiConfig::default()
        },
        EventHandle::disconnected_for_test(),
    );
    panel.push(DisplayMessage::new(DisplayRole::User, "look".into()));
    for id in ["b1", "b2", "b3", "b4", "b5"] {
        panel.tool_start(start(id, BASH_TOOL_NAME));
        panel.tool_done(done(id));
    }
    let terminal = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let text = buffer_text(&terminal);
    assert!(text.contains("4 tool calls"), "earlier batch folds: {text}");
    assert_eq!(panel.cache.find_by_tool_id("b1"), None);
    assert_eq!(panel.cache.find_by_tool_id("b2"), None);
    assert_eq!(panel.cache.find_by_tool_id("b3"), None);
    assert_eq!(panel.cache.find_by_tool_id("b4"), None);
    assert!(panel.cache.find_by_tool_id("b5").is_some());
}

#[test]
fn hidden_latest_turn_call_shows_only_its_header_until_clicked() {
    let mut panel = MessagesPanel::new(
        UiConfig {
            show_tools: false,
            ..UiConfig::default()
        },
        EventHandle::disconnected_for_test(),
    );
    panel.push(DisplayMessage::new(DisplayRole::User, "look".into()));
    let mut ev = start("t1", "read");
    ev.raw_input = Some(serde_json::json!({ "path": "src/lib.rs" }));
    panel.tool_start(ev);
    panel.tool_snapshot(
        "t1",
        BufferSnapshot::from_arc(Arc::new(vec![snap_line("fn main() {}")])),
        None,
    );
    panel.tool_done(done("t1"));
    let terminal = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let text = buffer_text(&terminal);
    assert!(text.contains("read>"), "latest call header stays: {text}");
    assert!(!text.contains("fn main"), "latest call body folds: {text}");
    assert!(
        text.contains(HIDDEN_EDIT_HINT),
        "latest call offers the click hint: {text}"
    );

    let area = Rect::new(0, 0, VIEW_WIDTH, VIEW_HEIGHT);
    let row = text
        .lines()
        .position(|l| l.contains("read>"))
        .expect("read row") as u16;
    assert_eq!(panel.handle_click(row, 0, area), ClickOutcome::Handled);
    let terminal = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let text = buffer_text(&terminal);
    assert!(text.contains("fn main"), "clicking opens the body: {text}");
}

#[test]
fn hidden_running_call_stays_visible_then_folds_on_done() {
    let mut panel = MessagesPanel::new(
        UiConfig {
            show_tools: false,
            ..UiConfig::default()
        },
        EventHandle::disconnected_for_test(),
    );
    panel.tool_start(start("t1", BASH_TOOL_NAME));
    let terminal = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let text = buffer_text(&terminal);
    assert!(
        text.contains("bash>"),
        "running call must stay visible: {text}"
    );
    assert!(
        !text.contains("tool call"),
        "running call must not be summarised: {text}"
    );

    panel.tool_done(done("t1"));
    let terminal = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let text = buffer_text(&terminal);
    assert!(
        text.contains("bash>"),
        "the latest call of the turn stays visible once done: {text}"
    );
    assert!(
        !text.contains("tool call"),
        "a single latest call is no cluster: {text}"
    );
}

#[test]
fn hidden_running_call_folds_only_when_another_call_follows() {
    let mut panel = MessagesPanel::new(
        UiConfig {
            show_tools: false,
            ..UiConfig::default()
        },
        EventHandle::disconnected_for_test(),
    );
    panel.tool_start(start("t1", BASH_TOOL_NAME));
    panel.tool_done(done("t1"));
    panel.tool_start(start("t2", BASH_TOOL_NAME));
    let terminal = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let text = buffer_text(&terminal);
    assert!(
        !text.contains("tool call"),
        "a single finished call takes no row: {text}"
    );
    assert!(text.contains("bash>"), "the running call stays: {text}");
}

#[test]
fn hidden_running_call_shows_only_its_header_until_clicked() {
    let mut panel = MessagesPanel::new(
        UiConfig {
            show_tools: false,
            ..UiConfig::default()
        },
        EventHandle::disconnected_for_test(),
    );
    let mut ev = start("t1", BASH_TOOL_NAME);
    ev.raw_input = Some(serde_json::json!({ "command": "true" }));
    panel.tool_start(ev);
    panel.tool_snapshot(
        "t1",
        BufferSnapshot::from_arc(Arc::new(vec![snap_line("live body")])),
        None,
    );
    let terminal = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let text = buffer_text(&terminal);
    assert!(text.contains("bash>"), "running header stays: {text}");
    assert!(!text.contains("live body"), "body folds: {text}");
    assert!(
        text.contains(HIDDEN_EDIT_HINT),
        "running row offers the click hint: {text}"
    );

    let area = Rect::new(0, 0, VIEW_WIDTH, VIEW_HEIGHT);
    assert_eq!(panel.handle_click(0, 0, area), ClickOutcome::Handled);
    let terminal = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let text = buffer_text(&terminal);
    assert!(
        text.contains("live body"),
        "clicking opens the body: {text}"
    );

    assert_eq!(panel.handle_click(0, 0, area), ClickOutcome::Handled);
    let terminal = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let text = buffer_text(&terminal);
    assert!(
        !text.contains("live body"),
        "clicking folds it back: {text}"
    );
}

#[test]
fn hidden_keeps_user_shell_lines_visible_and_folds_errors() {
    let mut panel = MessagesPanel::new(
        UiConfig {
            show_tools: false,
            ..UiConfig::default()
        },
        EventHandle::disconnected_for_test(),
    );
    panel.tool_start(start("t1", BASH_TOOL_NAME));
    panel.tool_done(ToolDoneEvent {
        is_error: true,
        ..done("t1")
    });
    panel.tool_start(start("t2", BASH_TOOL_NAME));
    panel.tool_done(ToolDoneEvent {
        is_error: true,
        ..done("t2")
    });
    panel.tool_start(start("shell-0", BASH_TOOL_NAME));
    panel.tool_done(done("shell-0"));
    panel.tool_start(start("shell-1", BASH_TOOL_NAME));
    panel.tool_done(ToolDoneEvent {
        is_error: true,
        ..done("shell-1")
    });
    let terminal = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let text = buffer_text(&terminal);
    assert!(
        panel.cache.find_by_tool_id("shell-0").is_some()
            && panel.cache.find_by_tool_id("shell-1").is_some(),
        "every user shell line must stay visible: {text}"
    );
    assert_eq!(
        panel.cache.find_by_tool_id("t1"),
        None,
        "an error call folds like any other: {text}"
    );
    assert_eq!(panel.cache.find_by_tool_id("t2"), None);
    assert!(!text.contains("t1"), "folded error painted: {text}");
    assert!(
        text.contains("2 tool calls"),
        "both errors fold into one summary: {text}"
    );
}

const TOOL_BG_THEME: &str = r##"
[palette]
background = "#000000"
surface = "#1d2021"
[ui]
tool_bg = { bg = "surface" }
"##;

#[test]
fn tool_cluster_summary_uses_the_theme_background_not_tool_bg() {
    crate::theme::set(Theme::from_toml(TOOL_BG_THEME).unwrap());
    let mut panel = MessagesPanel::new(
        UiConfig {
            show_tools: false,
            ..UiConfig::default()
        },
        EventHandle::disconnected_for_test(),
    );
    panel.push(DisplayMessage::new(DisplayRole::Assistant, "hi".into()));
    panel.tool_start(start("t1", "read"));
    panel.tool_done(done("t1"));
    panel.tool_start(start("t2", "read"));
    panel.tool_done(done("t2"));
    panel.tool_start(start("t3", "read"));
    panel.tool_done(done("t3"));
    let terminal = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let buf = terminal.backend().buffer();
    let summary = row_of(&terminal, "2 tool calls");
    let prose = row_of(&terminal, "hi");
    assert_eq!(
        buf.cell((VIEW_WIDTH - 2, summary)).unwrap().bg,
        buf.cell((VIEW_WIDTH - 2, prose)).unwrap().bg,
        "the summary row must keep the plain theme background"
    );
}

#[test]
fn tool_cluster_rewraps_after_resize() {
    let mut panel = MessagesPanel::new(
        UiConfig {
            show_tools: false,
            ..UiConfig::default()
        },
        EventHandle::disconnected_for_test(),
    );
    for id in ["t1", "t2", "t3", "t4"] {
        panel.tool_start(start(id, "read"));
        panel.tool_done(done(id));
    }
    let wide = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    assert!(buffer_text(&wide).contains("3 tool calls"));
    let narrow = render(&mut panel, 24, VIEW_HEIGHT);
    assert!(buffer_text(&narrow).contains("3 tool calls"));
}

#[test]
fn clicking_a_tool_cluster_expands_its_calls() {
    let mut panel = MessagesPanel::new(
        UiConfig {
            show_tools: false,
            ..UiConfig::default()
        },
        EventHandle::disconnected_for_test(),
    );
    for id in ["t1", "t2", "t3", "t4"] {
        panel.tool_start(start(id, "read"));
        panel.tool_done(done(id));
    }
    let panel_txt = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let text = buffer_text(&panel_txt);
    assert!(text.contains("3 tool calls"), "summary missing: {text}");
    assert!(text.contains("t4"), "the latest call stays visible: {text}");
    assert!(!text.contains("t1"), "folded calls hidden: {text}");
    let area = Rect::new(0, 0, VIEW_WIDTH, VIEW_HEIGHT);
    assert_eq!(panel.handle_click(0, 0, area), ClickOutcome::Handled);
    let terminal = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let text = buffer_text(&terminal);
    assert!(text.contains("3 tool calls"), "summary stays: {text}");
    assert!(text.contains("t1"), "expanded call missing: {text}");
    assert_eq!(panel.handle_click(0, 0, area), ClickOutcome::Handled);
    let terminal = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    assert!(!buffer_text(&terminal).contains("t1"));
}

#[test]
fn expanding_a_cluster_near_the_bottom_stays_pinned_and_expands_downward() {
    let mut panel = MessagesPanel::new(
        UiConfig {
            show_tools: false,
            ..UiConfig::default()
        },
        EventHandle::disconnected_for_test(),
    );
    for i in 0..40 {
        panel.push(DisplayMessage::new(
            DisplayRole::Assistant,
            format!("msg {i:02}"),
        ));
    }
    for id in ["t1", "t2", "t3", "t4"] {
        panel.tool_start(start(id, "read"));
        panel.tool_done(done(id));
    }
    panel.push(DisplayMessage::new(DisplayRole::Assistant, "tail".into()));
    let terminal = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let text = buffer_text(&terminal);
    assert!(text.contains("3 tool calls"), "summary missing: {text}");
    assert!(panel.auto_scroll(), "should be pinned at the bottom");

    let cluster_row = text
        .lines()
        .position(|l| l.contains("3 tool calls"))
        .expect("cluster summary row") as u16;
    let area = Rect::new(0, 0, VIEW_WIDTH, VIEW_HEIGHT);
    assert_eq!(
        panel.handle_click(cluster_row, 0, area),
        ClickOutcome::Handled
    );
    let terminal = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let text = buffer_text(&terminal);
    assert!(text.contains("read>"), "expanded calls missing: {text}");
    let expanded_row = text
        .lines()
        .position(|l| l.contains("3 tool calls"))
        .expect("cluster summary row");
    assert_eq!(
        expanded_row,
        usize::from(cluster_row.saturating_sub(CLUSTER_SCROLL_UP_ROWS)),
        "the summary row must scroll up so the expansion is visible: {text}"
    );
    assert!(
        text.lines()
            .skip(expanded_row + 1)
            .any(|l| l.contains("read>")),
        "expanded calls must show below the summary: {text}"
    );
}

#[test]
fn expanding_an_earlier_cluster_does_not_scroll() {
    let mut panel = MessagesPanel::new(
        UiConfig {
            show_tools: false,
            ..UiConfig::default()
        },
        EventHandle::disconnected_for_test(),
    );
    panel.push(DisplayMessage::new(DisplayRole::User, "first".into()));
    for id in ["a1", "a2", "a3"] {
        panel.tool_start(start(id, "read"));
        panel.tool_done(done(id));
    }
    panel.push(DisplayMessage::new(DisplayRole::User, "second".into()));
    for id in ["b1", "b2", "b3"] {
        panel.tool_start(start(id, "read"));
        panel.tool_done(done(id));
    }
    let terminal = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let text = buffer_text(&terminal);
    let earlier = text
        .lines()
        .position(|l| l.contains("2 tool calls"))
        .expect("earlier cluster") as u16;
    let area = Rect::new(0, 0, VIEW_WIDTH, VIEW_HEIGHT);
    assert_eq!(
        panel.handle_click(earlier, 0, area),
        ClickOutcome::Handled
    );
    let terminal = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let text = buffer_text(&terminal);
    assert_eq!(
        text.lines().position(|l| l.contains("2 tool calls")),
        Some(usize::from(earlier)),
        "an earlier cluster must stay where it was clicked: {text}"
    );
}

#[test_case(false, ToolStatus::Success ; "success_updates_start_to_success")]
#[test_case(true,  ToolStatus::Error   ; "error_updates_start_to_error")]
fn tool_done_updates_start_status(is_error: bool, expected: ToolStatus) {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.tool_start(start("t1", "bash"));
    panel.tool_done(ToolDoneEvent {
        call: None,
        id: "t1".into(),
        tool: "bash".into(),
        output: Arc::new(ToolOutput::Plain("output".into())),
        is_error,
        annotation: None,
        written_path: None,
        backgrounded: false,
    });

    assert_eq!(panel.messages.len(), 1);
    assert!(matches!(&panel.messages[0].role, DisplayRole::Tool(t) if t.status == expected));
    assert!(panel.messages[0].text.contains("output"));
}

#[test_case(
    WRITE_TOOL_NAME,
    ToolOutput::WriteCode { path: "src/main.rs".into(), byte_count: 42, lines: vec!["fn main() {}".into()] },
    Some("42 bytes")
    ; "write_bytes"
)]
#[test_case(
    "grep",
    grep_output(2),
    Some("2 matches in 2 files")
    ; "grep_files"
)]
fn tool_done_sets_annotation(tool: &'static str, output: ToolOutput, expected: Option<&str>) {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.tool_start(start("t1", tool));
    panel.tool_done(ToolDoneEvent {
        call: None,
        id: "t1".into(),
        tool: tool.into(),
        output: Arc::new(output),
        is_error: false,
        annotation: None,
        written_path: None,
        backgrounded: false,
    });
    assert_eq!(panel.messages[0].annotation.as_deref(), expected);
}

#[test_case("line\n".repeat(200).as_str(), Some("2m timeout · 200 lines") ; "merges_start_and_output_annotations")]
#[test_case("ok",                           Some("2m timeout · 1 line") ; "merges_start_and_short_output")]
fn tool_done_annotation_merge(output: &str, expected: Option<&str>) {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    let mut event = start("t1", BASH_TOOL_NAME);
    event.annotation = Some("2m timeout".into());
    panel.tool_start(event);
    panel.tool_done(ToolDoneEvent {
        call: None,
        id: "t1".into(),
        tool: BASH_TOOL_NAME.into(),
        output: Arc::new(ToolOutput::Plain(output.into())),
        is_error: false,
        annotation: None,
        written_path: None,
        backgrounded: false,
    });
    assert_eq!(panel.messages[0].annotation.as_deref(), expected);
}

fn grep_output(n_files: usize) -> ToolOutput {
    ToolOutput::GrepResult {
        entries: (0..n_files)
            .map(|i| GrepFileEntry {
                path: format!("{i}.rs"),
                groups: vec![GrepMatchGroup::single(1, "")],
            })
            .collect(),
    }
}

#[test]
fn tool_done_grep_shows_matches() {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.tool_start(start("t1", GREP_TOOL_NAME));
    panel.tool_done(ToolDoneEvent {
        call: None,
        id: "t1".into(),
        tool: GREP_TOOL_NAME.into(),
        output: Arc::new(grep_output(2)),
        is_error: false,
        annotation: None,
        written_path: None,
        backgrounded: false,
    });
    let text = &panel.messages[0].text;
    assert!(!text.contains('\n'), "grep body should not be in msg.text");
    assert!(panel.messages[0].tool_output.is_some());
}

#[test]
fn tool_start_flushes_streaming_text() {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.streaming_text.set_buffer("partial response");

    panel.tool_start(start("t1", "read"));

    assert!(panel.streaming_text.is_empty());
    assert_eq!(panel.messages[0].role, DisplayRole::Assistant);
    assert!(matches!(panel.messages[1].role, DisplayRole::Tool(_)));
}

#[test]
fn a_flush_leaves_one_copy_of_the_text() {
    const STREAMED: &str = "one two three";

    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.text_delta(STREAMED);
    render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);

    panel.flush();
    let terminal = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let text = buffer_text(&terminal);

    assert_eq!(text.matches(STREAMED).count(), 1, "{text}");
}

#[test]
fn thinking_delta_separate_from_text() {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.thinking_delta("reasoning");
    assert_eq!(panel.streaming_thinking.buffer(), "reasoning");
    assert!(panel.streaming_text.is_empty());

    panel.text_delta("output");
    assert!(panel.streaming_thinking.is_empty());
    assert_eq!(panel.streaming_text.buffer(), "output");
    assert_eq!(panel.messages[0].role, DisplayRole::Thinking);
    assert_eq!(panel.messages[0].text, "reasoning");
}

#[test]
fn scroll_up_pins_viewport_during_streaming() {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.streaming_text.set_buffer(&"a\n".repeat(30));
    render(&mut panel, 80, 10);

    panel.scroll(1);
    panel.scroll(1);
    render(&mut panel, 80, 10);
    let pinned = panel.scroll;

    panel.text_delta("b\nb\nb\n");
    render(&mut panel, 80, 10);

    assert!(!panel.auto_scroll);
    assert_eq!(panel.scroll, pinned);
}

fn render_sel(
    panel: &mut MessagesPanel,
    width: u16,
    height: u16,
    has_selection: bool,
) -> ratatui::Terminal<TestBackend> {
    let backend = TestBackend::new(width, height);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal
        .draw(|f| {
            panel.view(f, f.area(), has_selection, true, &[]);
        })
        .unwrap();
    terminal
}

fn render(panel: &mut MessagesPanel, width: u16, height: u16) -> ratatui::Terminal<TestBackend> {
    render_sel(panel, width, height, false)
}

fn rebuild(panel: &mut MessagesPanel) {
    render(panel, 80, 24);
}

#[test]
fn ctrl_d_to_bottom_re_enables_auto_scroll() {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.streaming_text.set_buffer(&"a\n".repeat(30));
    render(&mut panel, 80, 10);
    assert!(panel.auto_scroll);

    let half = panel.half_page();
    panel.scroll(half);
    render(&mut panel, 80, 10);
    assert!(!panel.auto_scroll);

    panel.scroll(-half);
    render(&mut panel, 80, 10);
    assert!(panel.auto_scroll);
}

#[test]
fn unknown_tool_id_is_noop() {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.tool_output("ghost", "data");
    panel.tool_done(ToolDoneEvent {
        call: None,
        id: "orphan".into(),
        tool: "bash".into(),
        output: Arc::new(ToolOutput::Plain("output".into())),
        is_error: false,
        annotation: None,
        written_path: None,
        backgrounded: false,
    });
    assert!(panel.messages.is_empty());
}

#[test]
fn fail_in_progress_except_preserves_excluded_tool() {
    let mut panel = panel_with_tools(&[("agent", "task"), ("shell", "bash")]);
    let excluded = HashSet::from(["shell".to_string()]);

    panel.fail_in_progress_except("missing completion".into(), &excluded);

    assert_eq!(panel.in_progress_count(), 1);
    assert_eq!(msg_status(&panel, "agent"), ToolStatus::Error);
    assert_eq!(msg_status(&panel, "shell"), ToolStatus::InProgress);
    assert!(panel.messages[0].text.contains("missing completion"));
}

#[test]
fn in_progress_tracking() {
    let mut panel = panel_with_tools(&[("t1", "bash"), ("t2", "read")]);
    assert_eq!(panel.in_progress_count(), 2);

    panel.tool_done(ToolDoneEvent {
        call: None,
        id: "t1".into(),
        tool: "bash".into(),
        output: Arc::new(ToolOutput::Plain("ok".into())),
        is_error: false,
        annotation: None,
        written_path: None,
        backgrounded: false,
    });
    assert_eq!(panel.in_progress_count(), 1);

    panel.tool_done(ToolDoneEvent {
        call: None,
        id: "t2".into(),
        tool: "read".into(),
        output: Arc::new(ToolOutput::Plain("ok".into())),
        is_error: false,
        annotation: None,
        written_path: None,
        backgrounded: false,
    });
    assert_eq!(panel.in_progress_count(), 0);
}

fn has_scrollbar_thumb(terminal: &ratatui::Terminal<TestBackend>) -> bool {
    let buf = terminal.backend().buffer();
    (0..buf.area.height).any(|y| {
        buf.cell((buf.area.width - 1, y))
            .is_some_and(|c: &ratatui::buffer::Cell| c.symbol() == SCROLLBAR_THUMB)
    })
}

#[test_case(40, true  ; "rendered_when_content_overflows")]
#[test_case(1,  false ; "hidden_when_content_fits")]
fn scrollbar_visibility(line_count: usize, expected: bool) {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel
        .streaming_text
        .set_buffer(&"line\n".repeat(line_count));
    let terminal = render(&mut panel, 80, 10);
    assert_eq!(has_scrollbar_thumb(&terminal), expected);
}

fn seg_text(panel: &MessagesPanel, tool_id: &str) -> String {
    panel
        .cache
        .segments()
        .iter()
        .find(|s| s.tool_id.as_deref() == Some(tool_id))
        .unwrap()
        .lines()
        .iter()
        .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref()))
        .collect()
}

fn msg_status(panel: &MessagesPanel, tool_id: &str) -> ToolStatus {
    panel
        .messages
        .iter()
        .rfind(|m| matches!(&m.role, DisplayRole::Tool(t) if t.id == tool_id))
        .map(|m| match &m.role {
            DisplayRole::Tool(t) => t.status,
            _ => unreachable!(),
        })
        .unwrap()
}

fn has_seg(panel: &MessagesPanel, tool_id: &str) -> bool {
    panel
        .cache
        .segments()
        .iter()
        .any(|s| s.tool_id.as_deref() == Some(tool_id))
}

#[test]
fn events_before_cache_built_render_correctly() {
    let mut panel = panel_with_tools(&[("t1", "bash"), ("t2", "bash")]);
    panel.tool_output("t1", "early output");
    panel.tool_done(ToolDoneEvent {
        call: None,
        id: "t2".into(),
        tool: "bash".into(),
        output: Arc::new(ToolOutput::Plain("result".into())),
        is_error: false,
        annotation: None,
        written_path: None,
        backgrounded: false,
    });
    rebuild(&mut panel);
    assert!(seg_text(&panel, "t1").contains("early output"));
    assert_eq!(msg_status(&panel, "t2"), ToolStatus::Success);
    assert!(seg_text(&panel, "t2").contains("result"));
}

fn bash_code_start(panel: &mut MessagesPanel, id: &str, code: &str) {
    panel.tool_start(ToolStartEvent {
        id: id.into(),
        tool: BASH_TOOL_NAME.into(),
        summary: code.into(),
        compact_header: None,
        annotation: None,
        input: Some(ToolInput::Code {
            language: "bash".into(),
            code: code.into(),
        }),
        raw_input: None,
        output: None,
        render_header: None,
    });
}

#[test]
fn bash_live_output_with_code_input() {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    bash_code_start(&mut panel, "t1", "echo hello");
    rebuild(&mut panel);

    panel.tool_output("t1", "streaming");
    assert!(seg_text(&panel, "t1").contains("streaming"));

    panel.tool_done(ToolDoneEvent {
        call: None,
        id: "t1".into(),
        tool: BASH_TOOL_NAME.into(),
        output: Arc::new(ToolOutput::Plain("done".into())),
        is_error: false,
        annotation: None,
        written_path: None,
        backgrounded: false,
    });
    let text = seg_text(&panel, "t1");
    assert!(text.contains("echo hello") && text.contains("done"));
    assert_eq!(msg_status(&panel, "t1"), ToolStatus::Success);
}

#[test_case(true  ; "after_cache_built")]
#[test_case(false ; "before_cache_built")]
fn cancel_in_progress_marks_pending_as_error(cache_built: bool) {
    let mut panel = panel_with_tools(&[("t1", "bash"), ("t2", "read")]);
    panel.tool_done(ToolDoneEvent {
        call: None,
        id: "t1".into(),
        tool: "bash".into(),
        output: Arc::new(ToolOutput::Plain("ok".into())),
        is_error: false,
        annotation: None,
        written_path: None,
        backgrounded: false,
    });
    if cache_built {
        rebuild(&mut panel);
    }

    panel.cancel_in_progress();

    assert_eq!(panel.in_progress_count(), 0);
    assert_eq!(panel.cadence(), Cadence::IDLE);
    assert_eq!(msg_status(&panel, "t1"), ToolStatus::Success);
    assert_eq!(msg_status(&panel, "t2"), ToolStatus::Error);
}

const THINKING_TEXT: &str = "a long chain of reasoning";
const TAIL_ROWS: usize = DEFAULT_THINKING_LINES;
const STEP_COUNT: usize = 10;
const HIGHLIGHTED_CODE: &str = "fn main() {}";
const HIGHLIGHT_DEADLINE: Duration = Duration::from_secs(60);

/// Only `view` advances a typewriter, and thinking collapsed to its header
/// never draws the text, so its reveal can never finish. Believing it would
/// hold the loop at full frame rate for as long as the model reasons.
#[test_case(ThinkingLines::Never   => Cadence::SMOOTH ; "expanded_thinking_reveals")]
#[test_case(ThinkingLines::Tail(3) => Cadence::SMOOTH ; "the_tail_reveals")]
#[test_case(ThinkingLines::Tail(0) => Cadence::IDLE   ; "header_only_reveals_nothing")]
fn thinking_animates_only_while_it_is_on_screen(thinking_lines: ThinkingLines) -> Cadence {
    let mut panel = thinking_panel(thinking_lines);

    panel.thinking_delta(THINKING_TEXT);

    assert!(
        panel.streaming_thinking.is_animating(),
        "the typewriter is mid-reveal, it just has nowhere to draw"
    );
    panel.cadence()
}

/// A waiting tool used to claim the whole screen was animating, which is what
/// pinned the loop at full frame rate. It draws one spinner glyph, so the
/// glyph rate is all it may ask for. Text arriving beside it earns the smooth
/// budget.
#[test_case(false => Cadence::SPINNER ; "waiting_tool_only_spins")]
#[test_case(true  => Cadence::SMOOTH  ; "streaming_text_beside_it_wins")]
fn cadence_while_a_tool_is_in_progress(text_streaming: bool) -> Cadence {
    let mut panel = panel_with_tools(&[("t1", BASH_TOOL_NAME)]);
    if text_streaming {
        panel.text_delta("an answer arriving while the tool still runs");
    }
    assert_eq!(
        panel.in_progress_count(),
        1,
        "the spinner source has to be live or this proves nothing"
    );
    panel.cadence()
}

/// Without the `show_idle_splash` gate the splash keeps asking for smooth
/// frames for the rest of the session, long after the first message pushed it
/// off screen.
#[test]
fn splash_stops_driving_cadence_once_a_message_exists() {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    assert_eq!(
        panel.cadence(),
        Cadence::SMOOTH,
        "the starfield drifts while the splash is the only thing drawn"
    );

    panel.tool_start(start("t1", BASH_TOOL_NAME));
    panel.tool_done(done("t1"));

    assert_eq!(panel.cadence(), Cadence::IDLE, "the splash is gone");
}

/// `drain_highlights` moved out of `view`, so `tick` is the only thing feeding
/// the worker now. The wait is the worker's own round trip, not a sleep: the
/// loop ends the moment the result lands, and the deadline only turns a broken
/// drain into a failure instead of a hang.
#[test]
fn tick_drains_the_highlight_worker() {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.tool_start(start("t1", "read"));
    panel.tool_done(ToolDoneEvent {
        call: None,
        id: "t1".into(),
        tool: "read".into(),
        output: Arc::new(ToolOutput::ReadCode {
            path: "file.rs".into(),
            start_line: 1,
            lines: vec![HIGHLIGHTED_CODE.into()],
            total_lines: 1,
            instructions: None,
        }),
        is_error: false,
        annotation: None,
        written_path: None,
        backgrounded: false,
    });
    rebuild(&mut panel);

    let deadline = Instant::now() + HIGHLIGHT_DEADLINE;
    while panel.tick() == Dirty::NO {
        assert!(
            Instant::now() < deadline,
            "a highlighted tool stays unstyled until some unrelated repaint"
        );
        std::thread::yield_now();
    }

    assert!(
        seg_text(&panel, "t1").contains(HIGHLIGHTED_CODE),
        "the applied result replaces the highlight range in place"
    );
}

#[test]
fn new_tool_after_in_place_update() {
    let mut panel = panel_with_tools(&[("t1", "bash")]);
    rebuild(&mut panel);
    panel.tool_output("t1", "streaming data");

    panel.tool_start(start("t2", "read"));
    rebuild(&mut panel);

    assert!(seg_text(&panel, "t1").contains("streaming data"));
    assert!(has_seg(&panel, "t2"));
}

#[test]
fn tool_done_after_cancel_in_progress_does_not_underflow() {
    let mut panel = panel_with_tools(&[("t1", "bash"), ("t2", "read")]);
    panel.cancel_in_progress();
    assert_eq!(panel.in_progress_count(), 0);

    panel.tool_done(ToolDoneEvent {
        call: None,
        id: "t1".into(),
        tool: "bash".into(),
        output: Arc::new(ToolOutput::Plain("late".into())),
        is_error: false,
        annotation: None,
        written_path: None,
        backgrounded: false,
    });
    assert_eq!(panel.in_progress_count(), 0);
    assert_eq!(msg_status(&panel, "t1"), ToolStatus::Success);
}

#[test]
fn selection_freezes_viewport_during_auto_scroll() {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.streaming_text.set_buffer(&"a\n".repeat(30));
    render(&mut panel, 80, 10);
    assert!(panel.auto_scroll);
    let scroll_before = panel.scroll;
    assert!(scroll_before > ScrollPos::default());

    panel.streaming_text.set_buffer(&"a\n".repeat(35));
    render_sel(&mut panel, 80, 10, true);
    assert_eq!(panel.scroll, scroll_before);
    assert!(panel.auto_scroll);

    render_sel(&mut panel, 80, 10, false);
    assert!(panel.scroll > scroll_before);
    assert!(panel.auto_scroll);
}

fn seg_search(panel: &MessagesPanel, tool_id: &str) -> String {
    let idx = panel
        .cache
        .segments()
        .iter()
        .position(|s| s.tool_id.as_deref() == Some(tool_id))
        .unwrap();
    panel.segment_search_texts().swap_remove(idx)
}

#[test]
fn search_text_grep_result_includes_structured_output() {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.tool_start(start("t1", "grep"));
    panel.tool_done(ToolDoneEvent {
        call: None,
        id: "t1".into(),
        tool: "grep".into(),
        output: Arc::new(grep_output(2)),
        is_error: false,
        annotation: None,
        written_path: None,
        backgrounded: false,
    });
    rebuild(&mut panel);
    let text = seg_search(&panel, "t1");
    assert!(text.contains("0.rs:") && text.contains("1.rs:"));
}

#[test]
fn search_text_diff_output_includes_hunks() {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.tool_start(start("t1", "edit"));
    panel.tool_done(ToolDoneEvent {
        call: None,
        id: "t1".into(),
        tool: "edit".into(),
        output: Arc::new(ToolOutput::Diff {
            path: "src/main.rs".into(),
            before: "old\n".into(),
            after: "new\n".into(),
            summary: "1 edit".into(),
        }),
        is_error: false,
        annotation: None,
        written_path: None,
        backgrounded: false,
    });
    rebuild(&mut panel);
    let text = seg_search(&panel, "t1");
    assert!(text.contains("- old") && text.contains("+ new"));
}

#[test]
fn search_text_bash_with_code_input() {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    bash_code_start(&mut panel, "t1", "echo hello");
    panel.tool_done(ToolDoneEvent {
        call: None,
        id: "t1".into(),
        tool: BASH_TOOL_NAME.into(),
        output: Arc::new(ToolOutput::Plain("hello".into())),
        is_error: false,
        annotation: None,
        written_path: None,
        backgrounded: false,
    });
    rebuild(&mut panel);
    let text = seg_search(&panel, "t1");
    assert!(text.contains("echo hello") && text.contains("hello"));
}

/// The instruction segment is a corpus row no message owns: it is reached only
/// by stripping the `__inst` suffix back to a parent and re-reading that
/// parent's blocks. A wrong lookup misaligns the index `SearchAction::Select`
/// hands to `scroll_to_segment`, which scrolls somewhere else instead of failing.
#[test]
fn search_text_instruction_segment_indexes_its_own_blocks() {
    const PATH: &str = "agents.md";
    const BODY: &str = "follow style guide";

    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.tool_start(start("t1", "read"));
    panel.tool_done(ToolDoneEvent {
        call: None,
        id: "t1".into(),
        tool: "read".into(),
        output: Arc::new(read_code_with_instructions(vec![InstructionBlock {
            path: PATH.into(),
            content: BODY.into(),
        }])),
        is_error: false,
        annotation: None,
        written_path: None,
        backgrounded: false,
    });
    rebuild(&mut panel);

    let text = seg_search(&panel, &segment::instruction_id("t1"));
    assert!(
        text.starts_with(&format!("load> {PATH}")),
        "the instruction segment searches under its own header, got: {text}"
    );
    assert!(text.contains(BODY), "got: {text}");
    assert!(
        !seg_search(&panel, "t1").contains(BODY),
        "the parent tool renders the code, not the instructions it carried"
    );
}

#[test_case("fix src/__init__.py" ; "underscores")]
#[test_case("--- a/x\n+++ b/x\n- old\n+ new" ; "pasted_diff")]
#[test_case("    indented\n# not a heading" ; "indentation_and_hash")]
fn user_message_shows_as_typed(text: &str) {
    let message = DisplayMessage::new(DisplayRole::User, text.into());
    let rows: Vec<String> = build_message_lines(&message, &user_style(), VIEW_WIDTH, VIEW_WIDTH)
        .iter()
        .map(|row| row.to_string())
        .collect();
    assert_eq!(rows.join("\n"), format!("{}{text}", user_style().label));
}

#[test]
fn search_text_includes_role_label() {
    let md = "# Heading\n\nSome **bold** text";
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.push(DisplayMessage::new(DisplayRole::User, "hello".into()));
    panel.push(DisplayMessage::new(DisplayRole::Assistant, md.into()));
    panel.push(DisplayMessage::new(DisplayRole::Thinking, "hmm".into()));
    rebuild(&mut panel);
    let texts = panel.segment_search_texts();
    assert_eq!(texts[0], "you> hello");
    assert_eq!(texts[2], format!("maki> {md}"));
    assert_eq!(texts[4], "thinking> hmm");
}

#[test]
fn set_tool_turn_usage_updates_exact_tool_and_keeps_annotation() {
    const MODEL: &str = "anthropic/claude-sonnet-4-20250514";
    const USAGE: &str = "1.2k↑ 345↓ $0.010";

    let mut panel = panel_with_tools(&[("t1", "task"), ("t2", "task")]);
    panel.annotate_tool("t1", MODEL);

    panel.set_tool_turn_usage("t1", USAGE.into());

    assert_eq!(panel.tool_turn_usage("t1"), Some(USAGE));
    assert_eq!(panel.tool_turn_usage("t2"), None);
    assert_eq!(panel.messages[0].annotation.as_deref(), Some(MODEL));
}

#[test]
fn win_view_clamps_a_restored_offset_past_the_end() {
    const LINES: u16 = 15;
    const HEIGHT: u16 = 10;

    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel
        .streaming_text
        .set_buffer(&"a\n".repeat(LINES as usize));
    render(&mut panel, 80, HEIGHT);

    panel.restore_scroll(
        ScrollPos {
            seg: usize::MAX,
            row: u16::MAX,
        },
        true,
    );

    let view = panel.win_view();
    assert_eq!(view.scroll_top, u32::from(LINES - HEIGHT));
    assert_eq!(view.line_count, u32::from(LINES));
    assert_eq!(view.height, HEIGHT);
    assert!(view.auto_scroll);
}

/// Enough follows the tall segment that the bottom pin does not clamp the
/// scroll position back into range on its own.
const TAIL_MSGS: usize = 20;
const WIDE: u16 = 200;

fn push_tail_msgs(panel: &mut MessagesPanel) {
    for i in 0..TAIL_MSGS {
        panel.push(DisplayMessage::new(
            DisplayRole::Assistant,
            format!("tail {i}"),
        ));
    }
}

fn top_row_text(terminal: &ratatui::Terminal<TestBackend>) -> String {
    let buf = terminal.backend().buffer();
    (0..buf.area.width)
        .filter_map(|x| buf.cell((x, 0)).map(|c| c.symbol()))
        .collect::<String>()
        .trim()
        .to_owned()
}

fn assert_scroll_draws(panel: &MessagesPanel, terminal: &ratatui::Terminal<TestBackend>) {
    let scroll = panel.scroll;
    let height = panel
        .cache
        .get(scroll.seg)
        .map_or(0, |s| s.height(WIDE - 1));
    assert!(
        scroll.row < height,
        "{scroll:?} sits past the {height} rows of its segment"
    );
    assert!(
        !top_row_text(terminal).is_empty(),
        "the top of the viewport drew nothing"
    );
}

/// A segment can shrink under a stored scroll row: re-wrapping it wider is one
/// way, collapsing it back to a header is another. `Layout` reads a row past a
/// segment's end as "nothing left here" while `RenderCursor` carries the excess
/// into every segment below it, so leaving the row out of range draws an empty
/// transcript that only scrolling down escapes.
#[test]
fn a_wider_wrap_keeps_the_scroll_inside_its_segment() {
    const NARROW: u16 = 40;
    const HEIGHT: u16 = 10;
    const LINES: usize = 60;
    const LINE_WIDTH: usize = 150;
    /// Deep into the tall segment, but short of the messages that follow it.
    const DEEP_SCROLL: i32 = -200;

    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    let text = (0..LINES)
        .map(|i| format!("line{i:02} {}", "w".repeat(LINE_WIDTH)))
        .collect::<Vec<_>>()
        .join("\n");
    panel.push(DisplayMessage::new(DisplayRole::Assistant, text));
    push_tail_msgs(&mut panel);
    render(&mut panel, NARROW, HEIGHT);
    panel.scroll_to_top();
    render(&mut panel, NARROW, HEIGHT);
    panel.scroll(DEEP_SCROLL);
    render(&mut panel, NARROW, HEIGHT);

    let terminal = render(&mut panel, WIDE, HEIGHT);
    assert_scroll_draws(&panel, &terminal);
}

#[test]
fn collapsing_a_tool_keeps_the_scroll_inside_its_segment() {
    const HEIGHT: u16 = 24;
    const OUTPUT_LINES: usize = 400;
    const DEEP_SCROLL: i32 = -300;

    let mut panel = panel_with_long_tool(OUTPUT_LINES);
    push_tail_msgs(&mut panel);
    let area = Rect::new(0, 0, WIDE, HEIGHT);
    assert!(panel.toggle_at(area.y, area), "expand");
    render(&mut panel, WIDE, HEIGHT);
    panel.scroll_to_top();
    render(&mut panel, WIDE, HEIGHT);
    panel.scroll(DEEP_SCROLL);
    render(&mut panel, WIDE, HEIGHT);

    assert!(panel.toggle_at(area.y, area), "collapse");
    let terminal = render(&mut panel, WIDE, HEIGHT);
    assert_scroll_draws(&panel, &terminal);
}
/// `scroll` clamps as it moves, so an overscroll banks no rows: the wheel
/// answers on the first tick back up instead of eating three dead ones.
#[test]
fn overscrolling_down_banks_no_rows() {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.streaming_text.set_buffer(&"a\n".repeat(15));
    render(&mut panel, 80, 10);
    let bottom = panel.scroll;

    panel.scroll(-3);
    assert_eq!(panel.scroll, bottom, "there is nothing below the bottom");

    panel.scroll(1);
    assert_eq!(
        panel.scroll,
        ScrollPos {
            row: bottom.row - 1,
            ..bottom
        }
    );
}

#[test]
fn tool_start_upgrades_pending_in_place() {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.tool_pending("t1".into(), "bash");
    assert_eq!(panel.messages.len(), 1);
    assert_eq!(panel.in_progress_count(), 1);

    let mut event = start("t1", BASH_TOOL_NAME);
    event.annotation = Some("note".into());
    panel.tool_start(event);

    assert_eq!(panel.messages.len(), 1);
    assert_eq!(panel.in_progress_count(), 1);
    assert_eq!(panel.messages[0].text, "t1");
    assert_eq!(panel.messages[0].annotation.as_deref(), Some("note"));
}

fn chat_item(
    id: &str,
    label: &str,
    title: &str,
    status: ChatItemStatus,
    detail: Option<&str>,
) -> ChatItem {
    ChatItem {
        id: id.into(),
        label: label.into(),
        title: title.into(),
        status,
        detail: detail.map(str::to_owned),
    }
}

/// A closing call carries the label and, without a detail, the new title, so a
/// finished row never keeps its stale progress text or its old label.
#[test]
fn a_closed_plugin_item_updates_label_and_text() {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.upsert_plugin_item(&chat_item(
        "job-1",
        "monitor",
        "cargo test",
        ChatItemStatus::Running,
        None,
    ));
    panel.upsert_plugin_item(&chat_item(
        "job-1",
        "ci",
        "cargo test done",
        ChatItemStatus::Done,
        None,
    ));

    assert_eq!(panel.messages.len(), 1);
    let DisplayRole::PluginItem(role) = &panel.messages[0].role else {
        panic!("expected a plugin item row");
    };
    assert_eq!(role.status, ChatItemStatus::Done);
    assert_eq!(&*role.name, "ci", "the label follows the closing call");
    assert_eq!(
        panel.messages[0].text, "cargo test done",
        "the title replaces the progress text without a detail"
    );

    panel.upsert_plugin_item(&chat_item(
        "job-1",
        "ci",
        "cargo test done",
        ChatItemStatus::Failed,
        Some("exit 1"),
    ));
    let DisplayRole::PluginItem(role) = &panel.messages[0].role else {
        panic!("expected a plugin item row");
    };
    assert_eq!(role.status, ChatItemStatus::Failed);
    assert_eq!(
        panel.messages[0].text, "exit 1",
        "a detail wins over the title"
    );
}

#[test]
fn stream_reset_clears_streaming_and_fails_tools() {
    let mut panel = panel_with_tools(&[("t1", "bash")]);
    panel.streaming_thinking.set_buffer("partial thinking");
    panel.streaming_text.set_buffer("partial text");
    rebuild(&mut panel);

    panel.stream_reset();

    assert!(panel.streaming_thinking.is_empty());
    assert!(panel.streaming_text.is_empty());
    assert_eq!(panel.in_progress_count(), 0);
    assert_eq!(msg_status(&panel, "t1"), ToolStatus::Error);
}

/// Selections live per segment, so the tests that think in document rows
/// convert through the same walker the panel uses.
fn doc_at(panel: &MessagesPanel, row: u32, col: u16) -> DocPos {
    let pos = panel.layout().at_row(row);
    DocPos {
        seg: pos.seg,
        row: pos.row,
        col,
    }
}

fn seg_start_row(panel: &MessagesPanel, seg: usize) -> u32 {
    panel.layout().doc_row(ScrollPos { seg, row: 0 })
}

fn make_sel(
    panel: &MessagesPanel,
    area: Rect,
    anchor: (u32, u16),
    cursor: (u32, u16),
) -> Selection {
    let mut sel = Selection::start(
        doc_at(panel, anchor.0, anchor.1),
        area,
        SelectionZone::Messages,
    );
    sel.update(doc_at(panel, cursor.0, cursor.1));
    sel
}

fn panel_with_msgs(texts: &[&str], width: u16, height: u16) -> MessagesPanel {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    for &text in texts {
        panel.push(DisplayMessage::new(DisplayRole::Assistant, text.into()));
    }
    render(&mut panel, width, height);
    panel
}

#[test]
fn extract_partial_column_selection() {
    let panel = panel_with_msgs(&["Hello world"], 80, 24);
    let area = Rect::new(0, 0, 80, 24);
    let world_start = (assistant_style().label.len() + "Hello ".len()) as u16;
    let sel = make_sel(&panel, area, (0, world_start), (0, world_start + 4));
    let text = panel.extract_selection_text(&sel, area);
    assert_eq!(text, "world");
}

#[test]
fn extract_skips_out_of_range_segments() {
    let panel = panel_with_msgs(&["seg0", "seg1", "seg2"], 80, 24);
    let mid = panel.layout().total_rows() / 2;
    let area = Rect::new(0, 0, 80, 24);
    let sel = make_sel(&panel, area, (mid, 0), (mid, 79));
    let text = panel.extract_selection_text(&sel, area);
    assert!(text.contains("seg1"));
    assert!(!text.contains("seg0"));
    assert!(!text.contains("seg2"));
}

#[test]
fn extract_off_screen_rows_via_temp_buffer() {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    let text = (0..20)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    panel.push(DisplayMessage::new(DisplayRole::Assistant, text));
    render(&mut panel, 80, 5);

    let total = panel.layout().total_rows();
    assert!(total > 5, "content must exceed viewport");
    let sel_area = Rect::new(0, 0, 80, total as u16);
    let sel = make_sel(&panel, sel_area, (1, 0), (total - 1, 79));

    let extracted = panel.extract_selection_text(&sel, sel_area);
    assert!(!extracted.contains("line 0"), "first line excluded");
    assert!(extracted.contains("line 1") && extracted.contains("line 19"));
}

#[test]
fn extract_mixed_fully_enclosed_and_partial() {
    let panel = panel_with_msgs(&["full segment", "partial here"], 80, 24);
    let area = Rect::new(0, 0, 80, 24);
    let seg1_start = seg_start_row(&panel, 2);
    let partial_end = (assistant_style().label.len() + "partial".len() - 1) as u16;
    let sel = make_sel(&panel, area, (0, 0), (seg1_start, partial_end));
    let text = panel.extract_selection_text(&sel, area);
    assert!(text.contains("full segment"));
    assert!(text.contains("partial"));
}

#[test_case(&["line-0\nline-1\nline-2\nline-3"], "line-0", "line-3" ; "single_segment")]
#[test_case(&["seg-A-text", "seg-B-text"],      "seg-A-text", "seg-B-text" ; "across_segments")]
fn extract_partial_col_symmetric(msgs: &[&str], expect_start: &str, expect_end: &str) {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    for &text in msgs {
        panel.push(DisplayMessage::new(DisplayRole::Assistant, text.into()));
    }
    render(&mut panel, 80, 24);
    let total = panel.layout().total_rows();
    let area = Rect::new(0, 0, 80, 24);
    let down = make_sel(&panel, area, (0, 0), (total - 1, 79));
    let up = make_sel(&panel, area, (total - 1, 79), (0, 0));
    let text_down = panel.extract_selection_text(&down, area);
    let text_up = panel.extract_selection_text(&up, area);
    assert!(text_down.contains(expect_start));
    assert!(text_down.contains(expect_end));
    assert_eq!(text_down, text_up, "direction should not affect result");
}

#[test_case("```\n{L}\n```", (0, 1)  ; "wrapped_code_block")]
#[test_case("short\n{L}",   (0, 0)  ; "wrapped_long_line")]
fn extract_wrapped_no_soft_breaks(template: &str, anchor: (u32, u16)) {
    let long = "x".repeat(200);
    let msg = template.replace("{L}", &long);
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.push(DisplayMessage::new(DisplayRole::Assistant, msg));
    render(&mut panel, 40, 30);
    let total = panel.layout().total_rows();
    let area = Rect::new(0, 0, 40, 30);
    let sel = make_sel(&panel, area, anchor, (total - 1, 39));
    let text = panel.extract_selection_text(&sel, area);
    assert!(
        text.contains(&long),
        "wrapped line must be copied without newlines: {text:?}"
    );
}

#[test]
fn extract_partial_last_line_truncated() {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.push(DisplayMessage::new(
        DisplayRole::Assistant,
        "first\nABCDEFGHIJKLMNOP".into(),
    ));
    render(&mut panel, 80, 24);
    let total = panel.layout().total_rows();
    let area = Rect::new(0, 0, 80, 24);
    let sel = make_sel(&panel, area, (0, 0), (total - 1, 3));
    let text = panel.extract_selection_text(&sel, area);
    assert_eq!(text.lines().last().unwrap(), "ABCD");
}

fn panel_with_long_tool(line_count: usize) -> MessagesPanel {
    let body = (0..line_count)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.tool_start(ToolStartEvent {
        id: "t1".into(),
        tool: BASH_TOOL_NAME.into(),
        summary: "cmd".into(),
        compact_header: None,
        annotation: None,
        input: None,
        raw_input: None,
        output: None,
        render_header: None,
    });
    panel.tool_done(ToolDoneEvent {
        call: None,
        id: "t1".into(),
        tool: BASH_TOOL_NAME.into(),
        output: Arc::new(ToolOutput::Plain(body.into())),
        is_error: false,
        annotation: None,
        written_path: None,
        backgrounded: false,
    });
    render(&mut panel, 80, 24);
    panel
}

#[test]
fn toggle_expand_collapse_truncated_tool() {
    let mut panel = panel_with_long_tool(200);
    let area = Rect::new(0, 0, 80, 24);
    assert!(seg_text(&panel, "t1").contains("click to expand"));

    assert!(panel.toggle_at(area.y, area));
    render(&mut panel, 80, 24);
    assert!(!seg_text(&panel, "t1").contains("click to expand"));

    assert!(panel.toggle_at(area.y, area));
    render(&mut panel, 80, 24);
    assert!(seg_text(&panel, "t1").contains("click to expand"));
}

#[test]
fn extract_selection_copies_visible_content_only() {
    let panel = panel_with_long_tool(200);
    let area = Rect::new(0, 0, 80, 24);
    let total = panel.layout().total_rows();
    let sel = make_sel(&panel, area, (0, 0), (total - 1, 79));
    let text = panel.extract_selection_text(&sel, area);
    assert!(
        !text.contains("line 50"),
        "truncated line should not be copied"
    );
}

/// A segment far above the viewport is never reflowed, so its lines stay
/// wrapped for the old width. The copy path must still yield the whole
/// message: sizing the buffer from a height measured at another width used to
/// clip every off-screen line it copied.
#[test]
fn copy_after_resize_keeps_offscreen_text() {
    const MSGS: usize = 30;
    let body = "x".repeat(60);

    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    for i in 0..MSGS {
        panel.push(DisplayMessage::new(
            DisplayRole::Assistant,
            format!("m{i:02}{body}"),
        ));
    }
    render(&mut panel, 80, 10);
    render(&mut panel, 40, 10);

    let area = Rect::new(0, 0, 40, 10);
    let sel = make_sel(&panel, area, (0, 0), (panel.layout().total_rows() - 1, 39));

    let text = panel.extract_selection_text(&sel, area);
    assert!(
        text.contains(&format!("m00{body}")),
        "off-screen message was truncated in the copy: {text:?}"
    );
}

#[test]
fn toggle_returns_false_for_non_expandable() {
    let mut panel = panel_with_long_tool(3);
    let area = Rect::new(0, 0, 80, 24);
    assert!(!panel.toggle_at(area.y, area));
}

fn panel_with_grep_tool(match_count: usize) -> MessagesPanel {
    let entries = vec![GrepFileEntry {
        path: "src/main.rs".into(),
        groups: (1..=match_count)
            .map(|i| GrepMatchGroup::single(i, format!("match_{i}")))
            .collect(),
    }];
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.tool_start(ToolStartEvent {
        id: "t1".into(),
        tool: GREP_TOOL_NAME.into(),
        summary: "grep pattern".into(),
        compact_header: None,
        annotation: None,
        input: None,
        raw_input: None,
        output: None,
        render_header: None,
    });
    panel.tool_done(ToolDoneEvent {
        call: None,
        id: "t1".into(),
        tool: GREP_TOOL_NAME.into(),
        output: Arc::new(ToolOutput::GrepResult { entries }),
        is_error: false,
        annotation: None,
        written_path: None,
        backgrounded: false,
    });
    render(&mut panel, 80, 24);
    panel
}

#[test]
fn toggle_expand_collapse_grep_tool() {
    let mut panel = panel_with_grep_tool(8);
    let area = Rect::new(0, 0, 80, 24);
    assert!(seg_text(&panel, "t1").contains("click to expand"));

    assert!(panel.toggle_at(area.y, area));
    render(&mut panel, 80, 24);
    assert!(!seg_text(&panel, "t1").contains("click to expand"));

    assert!(panel.toggle_at(area.y, area));
    render(&mut panel, 80, 24);
    assert!(seg_text(&panel, "t1").contains("click to expand"));
}

fn buffer_text(terminal: &ratatui::Terminal<TestBackend>) -> String {
    let buf = terminal.backend().buffer();
    let mut text = String::new();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            if let Some(cell) = buf.cell((x, y)) {
                text.push_str(cell.symbol());
            }
        }
        text.push('\n');
    }
    text
}

#[test]
fn streaming_with_cached_segments_shows_end_on_auto_scroll() {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.push(DisplayMessage::new(
        DisplayRole::User,
        "a\n".repeat(20).trim().into(),
    ));
    panel.streaming_text.set_buffer(
        &(0..50)
            .map(|i| format!("stream_{i}"))
            .collect::<Vec<_>>()
            .join("\n"),
    );

    let terminal = render(&mut panel, 80, 10);
    assert!(panel.auto_scroll);

    let screen = buffer_text(&terminal);
    assert!(screen.contains("stream_49"), "should show end");
    assert!(!screen.contains("stream_0 "), "should not show beginning");
}

#[test]
fn search_text_includes_truncated_bash_output() {
    let full_output = (0..100)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    bash_code_start(&mut panel, "t1", "echo lines");
    panel.tool_done(ToolDoneEvent {
        call: None,
        id: "t1".into(),
        tool: BASH_TOOL_NAME.into(),
        output: Arc::new(ToolOutput::Plain(full_output.clone().into())),
        is_error: false,
        annotation: None,
        written_path: None,
        backgrounded: false,
    });
    rebuild(&mut panel);
    assert!(seg_search(&panel, "t1").contains(&full_output));
}

fn instruction_blocks() -> Vec<InstructionBlock> {
    vec![InstructionBlock {
        path: "agents.md".into(),
        content: "follow style guide".into(),
    }]
}

fn read_code_with_instructions(blocks: Vec<InstructionBlock>) -> ToolOutput {
    ToolOutput::ReadCode {
        path: "file.rs".into(),
        start_line: 1,
        lines: vec!["fn main() {}".into()],
        total_lines: 1,
        instructions: Some(blocks),
    }
}

fn prev_segment_is_spacer(panel: &MessagesPanel, tool_id: &str) -> bool {
    let idx = panel.cache.find_by_tool_id(tool_id).unwrap();
    panel.cache.get(idx - 1).unwrap().tool_id.is_none()
}

fn done_with_instructions(id: &str) -> ToolDoneEvent {
    ToolDoneEvent {
        call: None,
        id: id.into(),
        tool: "read".into(),
        output: Arc::new(read_code_with_instructions(instruction_blocks())),
        is_error: false,
        annotation: None,
        written_path: None,
        backgrounded: false,
    }
}

fn scrolled_tool(panel: &MessagesPanel) -> Option<&str> {
    panel.cache.get(panel.scroll.seg)?.tool_id.as_deref()
}

/// Without this, a tool finishing beside slower siblings pulls the scroll off
/// the segment the user parked it on.
#[test]
fn a_late_instruction_segment_keeps_the_scroll_on_its_segment() {
    const HEIGHT: u16 = 10;
    const SLOW_TOOL: &str = "t2";

    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.tool_start(start("t1", "read"));
    panel.tool_start(start(SLOW_TOOL, BASH_TOOL_NAME));
    push_tail_msgs(&mut panel);
    render(&mut panel, 80, HEIGHT);

    let target = panel.cache.find_by_tool_id(SLOW_TOOL).unwrap();
    panel.scroll_to_segment(target);
    render(&mut panel, 80, HEIGHT);
    assert_eq!(
        scrolled_tool(&panel),
        Some(SLOW_TOOL),
        "the scroll must start on the slow tool"
    );

    panel.tool_done(done_with_instructions("t1"));
    render(&mut panel, 80, HEIGHT);

    assert_eq!(scrolled_tool(&panel), Some(SLOW_TOOL));
}

/// The scroll can be nudged back after the fact, the search highlight and the
/// selection anchors cannot. This fails the day the cache stops growing only
/// at the end.
#[test]
fn a_late_instruction_segment_moves_no_index() {
    const SLOW_TOOL: &str = "t2";

    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.tool_start(start("t1", "read"));
    panel.tool_start(start(SLOW_TOOL, BASH_TOOL_NAME));
    push_tail_msgs(&mut panel);
    render(&mut panel, 80, 10);

    let before_len = panel.cache.len();
    let before_idx = panel.cache.find_by_tool_id(SLOW_TOOL).unwrap();

    panel.tool_done(done_with_instructions("t1"));
    render(&mut panel, 80, 10);

    assert_eq!(before_len, panel.cache.len(), "the cache must not grow");
    assert_eq!(
        Some(before_idx),
        panel.cache.find_by_tool_id(SLOW_TOOL),
        "a later segment must keep its index"
    );
    assert!(prev_segment_is_spacer(
        &panel,
        &segment::instruction_id("t1")
    ));
}

#[test]
fn instruction_segment_has_spacer_before_it() {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.tool_start(start("t1", "read"));
    panel.tool_done(ToolDoneEvent {
        call: None,
        id: "t1".into(),
        tool: "read".into(),
        output: Arc::new(read_code_with_instructions(instruction_blocks())),
        is_error: false,
        annotation: None,
        written_path: None,
        backgrounded: false,
    });
    rebuild(&mut panel);

    let inst_id = segment::instruction_id("t1");
    assert!(prev_segment_is_spacer(&panel, &inst_id));
}

fn seg_line_count(panel: &MessagesPanel, tool_id: &str) -> usize {
    panel
        .cache
        .segments()
        .iter()
        .find(|s| s.tool_id.as_deref() == Some(tool_id))
        .unwrap()
        .lines()
        .len()
}

#[test]
fn toggle_instruction_segment_expands_and_collapses() {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    let blocks = vec![InstructionBlock {
        path: "agents.md".into(),
        content: "x\n".repeat(100),
    }];
    panel.tool_start(start("t1", "read"));
    panel.tool_done(ToolDoneEvent {
        call: None,
        id: "t1".into(),
        tool: "read".into(),
        output: Arc::new(read_code_with_instructions(blocks)),
        is_error: false,
        annotation: None,
        written_path: None,
        backgrounded: false,
    });
    let area = Rect::new(0, 0, 80, 5);
    render(&mut panel, area.width, area.height);

    let inst_id = segment::instruction_id("t1");
    let collapsed = seg_line_count(&panel, &inst_id);
    panel.scroll_to_segment(panel.cache.find_by_tool_id(&inst_id).unwrap());

    assert!(panel.toggle_at(area.y, area));
    assert!(seg_line_count(&panel, &inst_id) > collapsed);

    assert!(panel.toggle_at(area.y, area));
    assert_eq!(seg_line_count(&panel, &inst_id), collapsed);
}

#[test]
fn handle_click_returns_nothing_when_no_segment_at_row() {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    render(&mut panel, 80, 24);
    let area = Rect::new(0, 0, 80, 24);
    assert_eq!(panel.handle_click(23, 0, area), ClickOutcome::None);
}

#[test_case(|end, _| end - 1         => true  ; "its_last_row")]
#[test_case(|end, height| end - height => true ; "its_header")]
#[test_case(|end, height| end - height - 1 => false ; "spacer_above_it")]
#[test_case(|end, _| end             => false ; "empty_rows_below")]
fn only_the_collapsed_view_expands_streaming_thinking(click_row: fn(u32, u32) -> u32) -> bool {
    let mut panel = thinking_panel(ThinkingLines::Tail(TAIL_ROWS));
    panel.push(DisplayMessage::new(DisplayRole::User, "hi".into()));
    panel.streaming_thinking.set_buffer(&steps(STEP_COUNT));
    render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);

    let collapsed_height = panel
        .cache
        .get(panel.cache.len() - 1)
        .unwrap()
        .height(VIEW_WIDTH - 1) as u32;
    assert_eq!(
        collapsed_height,
        TAIL_ROWS as u32 + 1,
        "header plus the tail"
    );
    let row = click_row(panel.layout().total_rows(), collapsed_height);
    panel.handle_click(row as u16, 0, Rect::new(0, 0, VIEW_WIDTH, VIEW_HEIGHT))
        == ClickOutcome::Handled
}

#[test]
fn handle_click_on_done_tool_records_click_row() {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.set_chat(MakiId::generate(), None);
    panel.tool_start(start("t1", BASH_TOOL_NAME));
    panel.tool_done(ToolDoneEvent {
        call: None,
        id: "t1".into(),
        tool: BASH_TOOL_NAME.into(),
        output: Arc::new(ToolOutput::Plain("output".into())),
        is_error: false,
        annotation: None,
        written_path: None,
        backgrounded: false,
    });
    panel.tool_snapshot(
        "t1",
        BufferSnapshot::from_arc(Arc::new(vec![snap_line("rendered")])),
        None,
    );
    render(&mut panel, 80, 24);
    let area = Rect::new(0, 0, 80, 24);
    assert_eq!(panel.handle_click(area.y, 0, area), ClickOutcome::Handled);
    assert_eq!(panel.lua_clicks.get("t1").map(Vec::len), Some(1));
}

#[test]
fn handle_click_on_running_tool_forwards_live_without_recording() {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.set_chat(MakiId::generate(), None);
    panel.tool_start(start("t1", BASH_TOOL_NAME));
    panel.tool_snapshot(
        "t1",
        BufferSnapshot::from_arc(Arc::new(vec![snap_line("streaming")])),
        None,
    );
    render(&mut panel, 80, 24);
    let area = Rect::new(0, 0, 80, 24);
    assert_eq!(panel.handle_click(area.y, 0, area), ClickOutcome::Handled);
    assert!(panel.lua_clicks.is_empty());
}

#[test]
fn handle_click_returns_toggled_for_truncated_tool_without_snapshot() {
    let mut panel = panel_with_long_tool(200);
    let area = Rect::new(0, 0, 80, 24);
    assert_eq!(panel.handle_click(area.y, 0, area), ClickOutcome::Handled);
}

#[test]
fn handle_click_non_tool_segment_returns_nothing() {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.push(DisplayMessage::new(
        DisplayRole::User,
        "user message".into(),
    ));
    render(&mut panel, 80, 24);
    let area = Rect::new(0, 0, 80, 24);
    assert_eq!(panel.handle_click(area.y, 0, area), ClickOutcome::None);
}

#[test]
fn tool_done_removes_live_buf_and_snapshots_dirty() {
    let buf = Arc::new(maki_agent::SharedBuf::new());
    buf.set_lines(vec![snap_line("dirty content")]);

    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.register_live_buf("t1".into(), Arc::clone(&buf));
    panel.tool_start(start("t1", BASH_TOOL_NAME));
    panel.tool_done(ToolDoneEvent {
        call: None,
        id: "t1".into(),
        tool: BASH_TOOL_NAME.into(),
        output: Arc::new(ToolOutput::Plain("output".into())),
        is_error: false,
        annotation: None,
        written_path: None,
        backgrounded: false,
    });

    let msg = panel.find_tool_msg_mut("t1").unwrap();
    assert_eq!(
        msg.render_snapshot.as_ref().unwrap().first_line_text(),
        "dirty content"
    );
}

/// The handler's buf must supersede the `start` preview: the UI keeps only
/// the last registered buf per tool_use_id.
#[test]
fn second_register_live_buf_replaces_first() {
    let preview = Arc::new(maki_agent::SharedBuf::new());
    preview.set_lines(vec![snap_line("preview")]);
    let handler = Arc::new(maki_agent::SharedBuf::new());
    handler.set_lines(vec![snap_line("handler")]);

    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.tool_start(start("t1", BASH_TOOL_NAME));
    panel.register_live_buf("t1".into(), Arc::clone(&preview));
    panel.register_live_buf("t1".into(), Arc::clone(&handler));
    let _ = panel.poll_live_bufs();

    let msg = panel.find_tool_msg_mut("t1").unwrap();
    assert_eq!(
        msg.render_snapshot.as_ref().unwrap().first_line_text(),
        "handler"
    );
}

/// Every finished-tool click on a watched buf carries the full recorded
/// click list as a restore fallback: the runtime serves it warm when it
/// can and restores otherwise, so the UI never guesses runtime state.
#[test_case(false ; "success")]
#[test_case(true ; "error_finish")]
fn handle_click_on_watched_tool_sends_click_with_fallback(is_error: bool) {
    let (eh, probe) = maki_lua::test_support::probed_event_handle();
    let (tx, _rx) = unbounded_channel();
    let mut panel = MessagesPanel::new(UiConfig::default(), eh);
    panel.set_chat(MakiId::generate(), None);
    panel.set_restore_channel(Some(EventSender::new(tx, 0)));
    finish_with_live_buf(&mut panel, "t1", "body", is_error);
    assert!(panel.watching("t1"));

    render(&mut panel, 80, 24);
    let area = Rect::new(0, 0, 80, 24);
    assert_eq!(panel.handle_click(area.y, 0, area), ClickOutcome::Handled);
    let recorded = panel.lua_clicks["t1"].clone();
    assert_eq!(recorded.len(), 1);
    assert_eq!(probe.try_recv(), Some(("click_fallback", recorded)));
    assert_eq!(probe.try_recv(), None);
}

#[test]
fn tool_done_moves_live_buf_to_watched_polled_but_not_animating() {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    let buf = finish_with_live_buf(&mut panel, "t1", "before", false);
    assert!(panel.watching("t1"));
    assert_eq!(
        panel.cadence(),
        Cadence::IDLE,
        "a finished tool must not leave a spinner running"
    );

    buf.set_lines(vec![snap_line("after")]);
    assert_eq!(panel.poll_live_bufs(), Dirty::YES, "{OWED}");
    let msg = panel.find_tool_msg_mut("t1").unwrap();
    assert_eq!(
        msg.render_snapshot.as_ref().unwrap().first_line_text(),
        "after"
    );
}

#[test]
fn watched_fifo_evicts_oldest_which_stops_polling_and_restores_with_recorded_clicks() {
    let (eh, probe) = maki_lua::test_support::probed_event_handle();
    let (tx, _rx) = unbounded_channel();
    let mut panel = MessagesPanel::new(UiConfig::default(), eh);
    panel.set_chat(MakiId::generate(), None);
    panel.set_restore_channel(Some(EventSender::new(tx, 0)));
    let buf = finish_with_live_buf(&mut panel, "t0", "before", false);

    render(&mut panel, 80, 24);
    let area = Rect::new(0, 0, 80, 24);
    assert_eq!(panel.handle_click(area.y, 0, area), ClickOutcome::Handled);
    assert_eq!(panel.lua_clicks.get("t0").map(Vec::len), Some(1));
    assert_eq!(
        probe.try_recv(),
        Some(("click_fallback", panel.lua_clicks["t0"].clone()))
    );

    for i in 1..=WARM_TOOL_CAP {
        finish_with_live_buf(&mut panel, &format!("t{i}"), "body", false);
    }
    assert_eq!(panel.watched_bufs.len(), WARM_TOOL_CAP);
    assert!(!panel.watching("t0"));

    buf.set_lines(vec![snap_line("after-eviction")]);
    assert_eq!(
        panel.poll_live_bufs(),
        Dirty::NO,
        "evicted buf must no longer be polled"
    );
    let msg = panel.find_tool_msg_mut("t0").unwrap();
    assert_eq!(
        msg.render_snapshot.as_ref().unwrap().first_line_text(),
        "before",
        "evicted buf must no longer be polled"
    );

    render(&mut panel, 80, 24);
    panel.scroll_to_top();
    assert_eq!(panel.handle_click(area.y, 0, area), ClickOutcome::Handled);
    let recorded = panel.lua_clicks["t0"].clone();
    assert_eq!(recorded.len(), 2);
    assert_eq!(probe.try_recv(), Some(("restore", recorded)));
    assert_eq!(probe.try_recv(), None);
}

#[test]
fn tool_done_without_live_buf_is_not_watched_and_click_restores() {
    let (eh, probe) = maki_lua::test_support::probed_event_handle();
    let (tx, _rx) = unbounded_channel();
    let mut panel = MessagesPanel::new(UiConfig::default(), eh);
    panel.set_chat(MakiId::generate(), None);
    panel.set_restore_channel(Some(EventSender::new(tx, 0)));
    let mut ev = start("t1", BASH_TOOL_NAME);
    ev.raw_input = Some(serde_json::json!({ "command": "true" }));
    panel.tool_start(ev);
    panel.tool_snapshot(
        "t1",
        BufferSnapshot::from_arc(Arc::new(vec![snap_line("body")])),
        None,
    );
    panel.tool_done(done("t1"));
    assert!(!panel.watching("t1"));

    render(&mut panel, 80, 24);
    let area = Rect::new(0, 0, 80, 24);
    assert_eq!(panel.handle_click(area.y, 0, area), ClickOutcome::Handled);
    assert_eq!(
        probe.try_recv(),
        Some(("restore", panel.lua_clicks["t1"].clone()))
    );
    assert_eq!(probe.try_recv(), None);
}

/// The stale-run_id filter drops ToolDone events after a cancel, so the
/// cancel path itself must retire live bufs: no spinner left running, and
/// the tool stays clickable through the warm path.
#[test]
fn cancel_in_progress_retires_live_buf_to_watched() {
    let (eh, probe) = maki_lua::test_support::probed_event_handle();
    let (tx, _rx) = unbounded_channel();
    let mut panel = MessagesPanel::new(UiConfig::default(), eh);
    panel.set_chat(MakiId::generate(), None);
    panel.set_restore_channel(Some(EventSender::new(tx, 0)));
    let buf = Arc::new(maki_agent::SharedBuf::new());
    buf.set_lines(vec![snap_line("body")]);
    let mut ev = start("t1", BASH_TOOL_NAME);
    ev.raw_input = Some(serde_json::json!({ "command": "true" }));
    panel.tool_start(ev);
    panel.register_live_buf("t1".into(), Arc::clone(&buf));

    panel.cancel_in_progress();
    assert_eq!(
        panel.cadence(),
        Cadence::IDLE,
        "cancel must not leave a tool marked in progress"
    );
    assert!(panel.watching("t1"));

    buf.set_lines(vec![snap_line("after-cancel")]);
    // The tool hands that same repaint to the host as its reply body, and the
    // stale-run_id filter drops it. Taking a body must not cost the screen the
    // last thing a cancelled tool painted.
    let _dropped_reply = buf.take();
    assert_eq!(panel.poll_live_bufs(), Dirty::YES, "{OWED}");
    let msg = panel.find_tool_msg_mut("t1").unwrap();
    assert_eq!(
        msg.render_snapshot.as_ref().unwrap().first_line_text(),
        "after-cancel"
    );

    render(&mut panel, 80, 24);
    let area = Rect::new(0, 0, 80, 24);
    assert_eq!(panel.handle_click(area.y, 0, area), ClickOutcome::Handled);
    assert_eq!(probe.try_recv(), Some(("click", vec![])));
    assert_eq!(probe.try_recv(), None);
}

/// A restore reply supersedes the old live view: the buf must stop
/// being watched so its stale content can't overwrite the fresh
/// snapshot, and later clicks must go through restore.
#[test]
fn restore_reply_stops_watching_buf() {
    let (eh, probe) = maki_lua::test_support::probed_event_handle();
    let (tx, _rx) = unbounded_channel();
    let mut panel = MessagesPanel::new(UiConfig::default(), eh);
    panel.set_chat(MakiId::generate(), None);
    panel.set_restore_channel(Some(EventSender::new(tx, 0)));
    let buf = finish_with_live_buf(&mut panel, "t1", "old-theme", false);
    assert!(panel.watching("t1"));

    let baked_gen = panel.snapshot_gen_of("t1").unwrap();
    panel.tool_snapshot(
        "t1",
        BufferSnapshot::from_arc(Arc::new(vec![snap_line("rebaked")])),
        Some(baked_gen),
    );
    assert!(!panel.watching("t1"));

    buf.set_lines(vec![snap_line("stale-mutation")]);
    assert_eq!(
        panel.poll_live_bufs(),
        Dirty::NO,
        "unwatched buf must no longer be polled"
    );
    let msg = panel.find_tool_msg_mut("t1").unwrap();
    assert_eq!(
        msg.render_snapshot.as_ref().unwrap().first_line_text(),
        "rebaked",
        "unwatched buf must not overwrite the restored snapshot"
    );

    render(&mut panel, 80, 24);
    let area = Rect::new(0, 0, 80, 24);
    assert_eq!(panel.handle_click(area.y, 0, area), ClickOutcome::Handled);
    assert_eq!(
        probe.try_recv(),
        Some(("restore", panel.lua_clicks["t1"].clone()))
    );
    assert_eq!(probe.try_recv(), None);
}

/// Requesting a rebake already stops watching: clicks inside the
/// request/reply window must restore (with the new theme) instead of
/// mutating the old-theme buf.
#[test]
fn rebake_request_stops_watching_buf() {
    let (eh, probe) = maki_lua::test_support::probed_event_handle();
    let (tx, _rx) = unbounded_channel();
    let mut panel = MessagesPanel::new(UiConfig::default(), eh);
    panel.set_chat(MakiId::generate(), None);
    panel.set_restore_channel(Some(EventSender::new(tx, 0)));
    finish_with_live_buf(&mut panel, "t1", "old-theme", false);
    assert!(panel.watching("t1"));

    let next_gen = panel.snapshot_gen_of("t1").unwrap() + 1;
    panel.rebake_stale_snapshots(next_gen);
    assert!(!panel.watching("t1"));
    assert_eq!(probe.try_recv(), Some(("restore", vec![])));
    assert_eq!(probe.try_recv(), None);
}

const REBAKE_TASK_ID: &str = "toolu_sub";

/// A rebake replays one call for its colors. The plugin behind it only sees
/// the item, so the item has to say which chat it is and that nothing but
/// the buf is wanted, or a stateful tool (the todo panel) would treat a
/// years-old call as news from the main chat.
#[test]
fn rebake_stamps_the_chat_and_asks_for_a_rerender() {
    let (eh, probe) = maki_lua::test_support::probed_event_handle();
    let session_id = MakiId::generate();
    let mut panel = MessagesPanel::new(UiConfig::default(), eh);
    panel.set_chat(session_id, Some(Arc::from(REBAKE_TASK_ID)));
    panel.set_restore_channel(Some(test_event_sender()));
    finish_with_live_buf(&mut panel, "t1", "old-theme", false);

    panel.rebake_stale_snapshots(panel.snapshot_gen_of("t1").unwrap() + 1);

    let item = probe
        .try_recv_restore_item()
        .expect("rebake requests a restore");
    assert_eq!(item.session_id.map(|s| s.id()), Some(session_id));
    assert_eq!(item.task_id.as_deref(), Some(REBAKE_TASK_ID));
    assert_eq!(item.reason, maki_lua::RestoreReason::Rerender);
}

#[test]
fn live_buf_streams_across_clean_polls() {
    let buf = Arc::new(maki_agent::SharedBuf::new());
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.tool_start(start("t1", BASH_TOOL_NAME));
    panel.register_live_buf("t1".into(), Arc::clone(&buf));

    buf.append(snap_line("first"));
    assert_eq!(panel.poll_live_bufs(), Dirty::YES);
    assert_eq!(panel.poll_live_bufs(), Dirty::NO, "{QUIET}");

    buf.append(snap_line("second"));
    assert_eq!(panel.poll_live_bufs(), Dirty::YES);

    let msg = panel.find_tool_msg_mut("t1").unwrap();
    let snapshot = msg.render_snapshot.as_ref().unwrap();
    assert_eq!(snapshot.lines.len(), 2);
}

#[test]
fn tool_done_without_live_buf_preserves_existing_snapshot() {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.tool_start(start("t1", BASH_TOOL_NAME));
    panel.tool_snapshot(
        "t1",
        BufferSnapshot::from_arc(Arc::new(vec![snap_line("pre-existing")])),
        None,
    );
    panel.tool_done(ToolDoneEvent {
        call: None,
        id: "t1".into(),
        tool: BASH_TOOL_NAME.into(),
        output: Arc::new(ToolOutput::Plain("output".into())),
        is_error: false,
        annotation: None,
        written_path: None,
        backgrounded: false,
    });

    let msg = panel.find_tool_msg_mut("t1").unwrap();
    assert_eq!(
        msg.render_snapshot.as_ref().unwrap().first_line_text(),
        "pre-existing"
    );
}

#[test]
fn tool_done_clean_live_buf_does_not_snapshot() {
    let buf = Arc::new(maki_agent::SharedBuf::new());

    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.register_live_buf("t1".into(), Arc::clone(&buf));
    panel.tool_start(start("t1", BASH_TOOL_NAME));
    panel.tool_done(ToolDoneEvent {
        call: None,
        id: "t1".into(),
        tool: BASH_TOOL_NAME.into(),
        output: Arc::new(ToolOutput::Plain("output".into())),
        is_error: false,
        annotation: None,
        written_path: None,
        backgrounded: false,
    });

    let msg = panel.find_tool_msg_mut("t1").unwrap();
    assert!(
        msg.render_snapshot.is_none(),
        "clean (never-written) live buf should not produce a snapshot"
    );
}

const REQUEST_RECORDED_MSG: &str = "a fired re-bake records the requested generation";
const NOT_RESTAMPED_MSG: &str =
    "the re-bake walk must not optimistically stamp the displayed generation";
const NO_REQUEST_MSG: &str = "snapshot-free message must not trigger a re-bake request";
const SUPERSEDED_DROP_MSG: &str =
    "a re-bake reply older than the applied generation must be dropped (monotonic)";

fn bash_tool_with_snapshot(id: &str) -> MessagesPanel {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.tool_start(start(id, BASH_TOOL_NAME));
    panel.tool_done(ToolDoneEvent {
        call: None,
        id: id.into(),
        tool: BASH_TOOL_NAME.into(),
        output: Arc::new(ToolOutput::Plain("output".into())),
        is_error: false,
        annotation: None,
        written_path: None,
        backgrounded: false,
    });
    panel.tool_snapshot(
        id,
        BufferSnapshot::from_arc(Arc::new(vec![snap_line("rendered")])),
        None,
    );
    panel
}

fn rendered_snapshot() -> BufferSnapshot {
    BufferSnapshot::from_arc(Arc::new(vec![snap_line("rendered")]))
}

#[test]
fn rebake_walk_requests_without_stamping_displayed_generation() {
    let mut panel = bash_tool_with_snapshot("t1");
    panel.find_tool_msg_mut("t1").unwrap().tool_raw_input =
        Some(Arc::new(serde_json::json!({ "command": "echo" })));
    panel.push(DisplayMessage::new(DisplayRole::Assistant, "plain".into()));
    panel.set_restore_channel(Some(test_event_sender()));

    let baked_gen = panel.snapshot_gen_of("t1").unwrap();
    let next_gen = baked_gen + 1;
    panel.rebake_stale_snapshots(next_gen);

    assert_eq!(
        panel.snapshot_gen_of("t1"),
        Some(baked_gen),
        "{NOT_RESTAMPED_MSG}"
    );
    assert_eq!(
        panel.rebake_requested_gen("t1"),
        Some(next_gen),
        "{REQUEST_RECORDED_MSG}"
    );
    assert_eq!(panel.messages[1].snapshot_theme_gen, 0, "{NO_REQUEST_MSG}");
}

#[test]
fn superseded_rebake_reply_is_dropped() {
    let mut panel = bash_tool_with_snapshot("t1");
    let baked = panel.snapshot_gen_of("t1").unwrap();
    let newer = baked + 3;
    panel.tool_snapshot("t1", rendered_snapshot(), Some(newer));
    panel.tool_snapshot("t1", rendered_snapshot(), Some(baked + 1));
    assert_eq!(
        panel.snapshot_gen_of("t1"),
        Some(newer),
        "{SUPERSEDED_DROP_MSG}"
    );
}

fn test_event_sender() -> maki_agent::EventSender {
    let (tx, _rx) = unbounded_channel();
    maki_agent::EventSender::new(tx, 0)
}

fn drain_restore_ids(probe: &maki_lua::test_support::RequestProbe) -> Vec<String> {
    std::iter::from_fn(|| probe.try_recv_restore_item())
        .map(|item| item.tool_use_id)
        .collect()
}

/// A loaded transcript restores the screen it opens on, and every other call
/// once it nears the viewport, so how long a load takes never depends on how
/// many calls the session made.
#[test]
fn loaded_restores_wait_until_their_call_nears_the_viewport() {
    const CALLS: usize = VIEW_HEIGHT as usize * 8;

    let (eh, probe) = maki_lua::test_support::probed_event_handle();
    let mut panel = MessagesPanel::new(UiConfig::default(), eh);
    panel.set_chat(MakiId::generate(), None);
    panel.set_restore_channel(Some(test_event_sender()));
    let ids: Vec<String> = (0..CALLS).map(|i| format!("t{i}")).collect();
    for id in &ids {
        let mut ev = start(id, BASH_TOOL_NAME);
        ev.raw_input = Some(serde_json::json!({ "command": "true" }));
        panel.tool_start(ev);
        panel.tool_done(done(id));
    }
    panel.load_messages(panel.messages.clone());
    let (first, last) = (&ids[0], &ids[CALLS - 1]);

    panel.request_restores();
    let mut sent = drain_restore_ids(&probe);
    assert!(
        sent.contains(last),
        "the screen a chat opens on goes at once"
    );

    render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    sent.extend(drain_restore_ids(&probe));
    assert!(!sent.contains(first), "the top is far off screen");

    panel.scroll_to_top();
    render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    sent.extend(drain_restore_ids(&probe));
    assert!(
        sent.contains(first),
        "scrolling up restores what comes into view"
    );
    assert_eq!(
        sent.iter().collect::<HashSet<_>>().len(),
        sent.len(),
        "a call is restored once"
    );
}

const RAW_INPUT_SET_MSG: &str = "tool_raw_input must be set from event payload";
const HEADER_GEN_MSG: &str = "header snapshot must stamp the provided generation";
const LIVE_PANEL_GEN_MSG: &str = "live snapshot (None gen) must stamp with panel theme_generation";
const REBAKE_NOOP_MSG: &str = "rebake without channel must be a no-op (no requested gen)";

#[test_case(false ; "fresh_start")]
#[test_case(true  ; "upgrade_from_pending")]
fn tool_start_propagates_raw_input(pre_pending: bool) {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    if pre_pending {
        panel.tool_pending("t1".into(), BASH_TOOL_NAME);
    }
    let mut event = start("t1", BASH_TOOL_NAME);
    event.raw_input = Some(serde_json::json!({"command": "echo"}));
    panel.tool_start(event);

    let raw = panel
        .find_tool_msg_mut("t1")
        .unwrap()
        .tool_raw_input
        .as_ref();
    assert!(raw.is_some(), "{RAW_INPUT_SET_MSG}");
    assert_eq!(
        raw.unwrap().as_ref(),
        &serde_json::json!({"command": "echo"}),
        "{RAW_INPUT_SET_MSG}"
    );
}

#[test]
fn header_snapshot_stamps_gen_on_top_level() {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.tool_start(start("t1", BASH_TOOL_NAME));
    panel.tool_header_snapshot("t1", rendered_snapshot(), Some(5));

    assert_eq!(panel.snapshot_gen_of("t1"), Some(5), "{HEADER_GEN_MSG}");
    let msg = panel.find_tool_msg_mut("t1").unwrap();
    assert!(msg.render_header.is_some(), "render_header must be set");
}

/// A headless session stores no tool outputs, so a reopened failed call has
/// its error only in the row text. The header must keep it, and a body view
/// must replace it, or a tail view of a long error draws it twice.
#[test]
fn restored_row_text_stays_until_a_body_view_lands() {
    const ERROR_BODY: &str = "error: path not found";
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.tool_start(start("t1", BASH_TOOL_NAME));
    panel.find_tool_msg_mut("t1").unwrap().text = format!("t1\n{ERROR_BODY}");

    panel.tool_header_snapshot("t1", rendered_snapshot(), Some(1));
    assert_eq!(
        panel.find_tool_msg_mut("t1").unwrap().text,
        format!("rendered\n{ERROR_BODY}")
    );

    panel.tool_snapshot("t1", rendered_snapshot(), Some(1));
    assert_eq!(panel.find_tool_msg_mut("t1").unwrap().text, "rendered");
}

#[test]
fn live_snapshot_uses_panel_generation() {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.tool_start(start("t1", BASH_TOOL_NAME));
    panel.tool_snapshot("t1", rendered_snapshot(), None);

    // The panel stamps its own generation, which is the process-wide counter:
    // another test having switched themes only moves the number, not the rule.
    assert_eq!(
        panel.snapshot_gen_of("t1"),
        Some(theme::generation()),
        "{LIVE_PANEL_GEN_MSG}"
    );
}

#[test]
fn rebake_without_channel_is_noop() {
    let mut panel = bash_tool_with_snapshot("t1");
    panel.find_tool_msg_mut("t1").unwrap().tool_raw_input =
        Some(Arc::new(serde_json::json!({"command": "echo"})));
    let baked_gen = panel.snapshot_gen_of("t1").unwrap();

    panel.rebake_stale_snapshots(baked_gen + 1);

    assert!(
        panel.rebake_requested_gen("t1").is_none(),
        "{REBAKE_NOOP_MSG}"
    );
}

fn thinking_panel(thinking_lines: ThinkingLines) -> MessagesPanel {
    let config = UiConfig {
        thinking_lines,
        ..UiConfig::default()
    };
    MessagesPanel::new(config, EventHandle::disconnected_for_test())
}

fn steps(count: usize) -> String {
    (1..=count)
        .map(|n| format!("- {}", step(n)))
        .collect::<Vec<_>>()
        .join("\n")
}

fn step(n: usize) -> String {
    format!("step {n:02}")
}

fn collapsed_header(line_count: usize) -> String {
    format!(
        "{}{TRUNCATION_PREFIX} ({line_count} lines)",
        thinking_style().label
    )
}

/// Streaming thinking goes in through `set_buffer` so the typewriter has
/// already revealed all of it; flushed thinking is a cached message.
fn add_thinking(panel: &mut MessagesPanel, text: &str, flushed: bool) {
    if flushed {
        panel.thinking_delta(text);
        panel.flush();
    } else {
        panel.streaming_thinking.set_buffer(text);
    }
}

/// The thinking segment is the only one these panels hold.
fn thinking_rows(panel: &MessagesPanel) -> Vec<String> {
    panel
        .cache
        .get(0)
        .unwrap()
        .lines()
        .iter()
        .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
        .collect()
}

fn view_text(panel: &mut MessagesPanel) -> String {
    buffer_text(&render(panel, VIEW_WIDTH, VIEW_HEIGHT))
}

fn view_area() -> Rect {
    Rect::new(0, 0, VIEW_WIDTH, VIEW_HEIGHT)
}

#[test_case(false ; "streaming")]
#[test_case(true  ; "cached")]
fn default_collapses_to_header_and_last_rows(flushed: bool) {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    add_thinking(&mut panel, &steps(STEP_COUNT), flushed);
    let text = view_text(&mut panel);

    assert!(text.contains(&collapsed_header(STEP_COUNT)), "{text}");
    assert!(text.contains(EXPAND_HINT), "{text}");
    for n in STEP_COUNT - TAIL_ROWS + 1..=STEP_COUNT {
        assert!(text.contains(&step(n)), "tail row {n} missing: {text}");
    }
    assert!(
        !text.contains(&step(STEP_COUNT - TAIL_ROWS)),
        "rows above the tail must stay hidden: {text}"
    );
    assert_eq!(thinking_rows(&panel).len(), TAIL_ROWS + 1);
}

#[test_case(false ; "streaming")]
#[test_case(true  ; "cached")]
fn click_expands_then_collapses_thinking(flushed: bool) {
    let mut panel = thinking_panel(ThinkingLines::Tail(TAIL_ROWS));
    add_thinking(&mut panel, &steps(STEP_COUNT), flushed);
    view_text(&mut panel);

    assert!(
        panel.handle_click(0, 0, view_area()) == ClickOutcome::Handled,
        "collapsed thinking expands"
    );
    let expanded = view_text(&mut panel);
    assert!(expanded.contains(&step(1)), "{expanded}");
    assert!(!expanded.contains(TRUNCATION_PREFIX), "{expanded}");

    assert!(
        panel.handle_click(0, 0, view_area()) == ClickOutcome::Handled,
        "expanded thinking collapses"
    );
    let collapsed = view_text(&mut panel);
    assert!(
        collapsed.contains(&collapsed_header(STEP_COUNT)),
        "{collapsed}"
    );
    assert!(!collapsed.contains(&step(1)), "{collapsed}");
}

#[test_case(false ; "streaming")]
#[test_case(true  ; "cached")]
fn never_collapsing_shows_everything_and_ignores_clicks(flushed: bool) {
    let mut panel = thinking_panel(ThinkingLines::Never);
    add_thinking(&mut panel, &steps(STEP_COUNT), flushed);
    let text = view_text(&mut panel);

    assert!(
        text.contains(&step(1)) && text.contains(&step(STEP_COUNT)),
        "{text}"
    );
    assert!(!text.contains(TRUNCATION_PREFIX), "{text}");
    assert_eq!(panel.handle_click(0, 0, view_area()), ClickOutcome::None);
}

#[test_case(false ; "streaming")]
#[test_case(true  ; "cached")]
fn zero_rows_collapses_to_the_header(flushed: bool) {
    let mut panel = thinking_panel(ThinkingLines::Tail(0));
    add_thinking(&mut panel, &steps(STEP_COUNT), flushed);
    let text = view_text(&mut panel);

    assert_eq!(
        thinking_rows(&panel),
        [format!("{} {EXPAND_HINT}", collapsed_header(STEP_COUNT))]
    );
    assert!(!text.contains(&step(STEP_COUNT)), "{text}");
}

/// Collapsing would hide a single row, which is not worth a click.
#[test_case(false ; "streaming")]
#[test_case(true  ; "cached")]
fn thinking_that_fits_is_shown_in_full_and_not_clickable(flushed: bool) {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    add_thinking(&mut panel, &steps(TAIL_ROWS + 1), flushed);
    let text = view_text(&mut panel);

    assert!(
        text.contains(&step(1)) && text.contains(&step(TAIL_ROWS + 1)),
        "{text}"
    );
    assert!(!text.contains(TRUNCATION_PREFIX), "{text}");
    assert_eq!(panel.handle_click(0, 0, view_area()), ClickOutcome::None);
}

#[test]
fn collapsed_tail_rewraps_on_resize() {
    const NARROW: u16 = 40;
    let mut panel = thinking_panel(ThinkingLines::Tail(TAIL_ROWS));
    add_thinking(&mut panel, &"word ".repeat(80), true);
    render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let wide = thinking_rows(&panel);

    render(&mut panel, NARROW, VIEW_HEIGHT);
    let narrow = thinking_rows(&panel);

    assert_eq!(narrow.len(), TAIL_ROWS + 1);
    assert_ne!(wide, narrow, "the tail must be rebuilt for the new width");
    assert!(
        narrow
            .iter()
            .skip(1)
            .all(|row| row.chars().count() < usize::from(NARROW)),
        "{narrow:?}"
    );
}

#[test]
fn expanded_live_thinking_stays_expanded_after_the_flush() {
    let mut panel = thinking_panel(ThinkingLines::Tail(TAIL_ROWS));
    add_thinking(&mut panel, &steps(STEP_COUNT), false);
    view_text(&mut panel);
    assert_eq!(panel.handle_click(0, 0, view_area()), ClickOutcome::Handled);

    panel.flush();
    let text = view_text(&mut panel);

    assert!(text.contains(&step(1)), "{text}");
    assert!(
        !panel.live_thinking_expanded,
        "the next stream starts collapsed"
    );
}

#[test]
fn stream_reset_clears_thinking_expand_state() {
    let mut panel = thinking_panel(ThinkingLines::Tail(0));
    panel.streaming_thinking.set_buffer("secret reasoning");
    render(&mut panel, 80, 10);
    assert!(
        panel.handle_click(0, 0, view_area()) == ClickOutcome::Handled,
        "clicking collapsed thinking should toggle expand"
    );
    assert!(panel.live_thinking_expanded);
    panel.stream_reset();
    assert!(
        !panel.live_thinking_expanded,
        "stream_reset must restore the collapsed default so it does not leak into retries"
    );
    panel.streaming_thinking.set_buffer("fresh reasoning");
    let terminal = render(&mut panel, 80, 10);
    let text = buffer_text(&terminal);
    assert!(
        text.contains(&collapsed_header(1)),
        "new stream after reset should collapse again; got: {text}"
    );
    assert!(
        !text.contains("fresh reasoning"),
        "new stream must stay hidden; got: {text}"
    );
}

#[test]
fn height_measures_the_width_asked_for_even_while_stale() {
    let mut seg = Segment::with_lines(vec![Line::from("x".repeat(80))], None);
    // Measure once so the cache holds a height for the pre-resize width.
    assert_eq!(seg.height(80), 1, "80 chars at width 80 fits on one line");

    // Staleness is about content, not geometry, and every caller has to see
    // the same number or the copy path clips what the screen paints.
    seg.stale = true;
    assert_eq!(
        seg.height(40),
        2,
        "a stale segment must report what its lines really draw as"
    );
}

const ROW_WALK_WIDTH: u16 = 10;

/// Rows at width 10: `a` on 0, `bbb...` on 1-3, `c` on 4, `ddd...` on 5-6.
fn wrapped_segment() -> Segment {
    let seg = Segment::with_lines(
        vec![
            Line::from("a"),
            Line::from("b".repeat(25)),
            Line::from("c"),
            Line::from("d".repeat(15)),
        ],
        None,
    );
    assert_eq!(seg.height(ROW_WALK_WIDTH), 7, "fixture must wrap as above");
    seg
}

/// The copy path draws a chunk at the row the cursor reports, so a seek landing
/// in the middle of a wrapped line has to back up to that line's first row. Off
/// by one there and the whole chunk lands on the wrong rows.
#[test_case(0 => Some((0, 0..1)) ; "row_of_its_own")]
#[test_case(1 => Some((1, 1..4)) ; "first_row_of_a_wrapped_line")]
#[test_case(3 => Some((1, 1..4)) ; "last_row_backs_up_to_the_line_start")]
#[test_case(7 => None ; "past_the_last_row")]
fn row_walk_seeks_to_the_line_covering_a_row(row: u16) -> Option<(usize, Range<u16>)> {
    let seg = wrapped_segment();
    let mut walk = seg.rows_from(row, ROW_WALK_WIDTH);
    let line = walk.line()?;
    Some((line, walk.next_chunk(1)?.1))
}

/// Chunking is only invisible to the copy path if the pieces tile the segment:
/// contiguous rows, each source line in exactly one piece, every row down to
/// the last covered. No row budget may change that, not even one too small to
/// fit the tallest line.
#[test_case(1 ; "one_row_at_a_time")]
#[test_case(2 ; "budget_shorter_than_the_tallest_line")]
#[test_case(7 ; "budget_taller_than_the_segment")]
fn row_walk_tiles_the_segment(max_rows: u16) {
    let seg = wrapped_segment();
    let mut walk = seg.rows_from(0, ROW_WALK_WIDTH);
    let mut covered = 0..0;
    let mut lines = 0;
    while let Some((chunk, rows)) = walk.next_chunk(max_rows) {
        assert_eq!(rows.start, covered.end, "chunks must be contiguous");
        assert_eq!(
            wrap::total_rows(chunk, ROW_WALK_WIDTH),
            rows.end - rows.start,
            "a chunk must report the rows its lines really draw as"
        );
        lines += chunk.len();
        covered = rows;
    }
    assert_eq!(covered.end, seg.height(ROW_WALK_WIDTH), "every row covered");
    assert_eq!(lines, seg.lines().len(), "every line covered once");
}

/// The copy path sizes its buffer from `height` and then re-wraps the lines
/// itself, so a height left over from the old width used to clip every off
/// screen line it copied.
#[test]
fn resize_leaves_the_document_a_fresh_panel_would_build() {
    const WIDE: u16 = 120;
    const NARROW: u16 = 40;
    const HEIGHT: u16 = 10;

    let body = "x".repeat(120);
    let texts: Vec<String> = (0..40).map(|i| format!("m{i:02} {body}")).collect();
    let texts: Vec<&str> = texts.iter().map(String::as_str).collect();

    let mut resized = panel_with_msgs(&texts, WIDE, HEIGHT);
    render(&mut resized, NARROW, HEIGHT);
    assert!(
        resized.cache.segments().iter().any(|s| s.stale),
        "the test needs segments the reflow window never reached"
    );

    let total = resized.layout().total_rows();
    assert_eq!(
        total,
        panel_with_msgs(&texts, NARROW, HEIGHT)
            .layout()
            .total_rows(),
        "stale segments must be measured at the width on screen"
    );

    let area = Rect::new(0, 0, NARROW, HEIGHT);
    let sel = make_sel(&resized, area, (0, 0), (total - 1, NARROW - 1));
    let text = resized.extract_selection_text(&sel, area);
    assert!(
        text.contains(texts[0]),
        "off-screen message was truncated in the copy: {text:?}"
    );
}

#[test]
fn resize_reflows_only_viewport_segments() {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    // 30 messages, each ~60 chars beyond the label — enough to exceed
    // viewport (10) + reflow margin (1 * 10 = 10 lines) so top segments
    // stay out of the reflow range when auto-scrolled to the bottom.
    for i in 0..30 {
        panel.push(DisplayMessage::new(
            DisplayRole::Assistant,
            format!("message {i:02} {}", "x".repeat(60)),
        ));
    }
    render(&mut panel, 80, 10);
    let seg_count_before = panel.cache.len();
    assert!(seg_count_before > 0);

    render(&mut panel, 40, 10);

    // Cache preserved — no nuke
    assert_eq!(
        panel.cache.len(),
        seg_count_before,
        "resize must not clear the segment cache"
    );

    let segs = panel.cache.segments();

    // Bottom segments (near the auto-scrolled viewport) are reflowed
    let bottom_fresh = segs
        .iter()
        .filter(|s| s.msg_index.is_some())
        .rev()
        .take(5)
        .all(|s| !s.stale);
    assert!(
        bottom_fresh,
        "viewport segments should be reflowed to new width"
    );

    // Top segments (far above the viewport) remain width-stale
    let top_stale = segs
        .iter()
        .filter(|s| s.msg_index.is_some())
        .take(5)
        .all(|s| s.stale);
    assert!(
        top_stale,
        "off-viewport segments should stay width-stale after resize"
    );
}

fn msg_seg_text(panel: &MessagesPanel, msg_idx: usize) -> String {
    panel
        .cache
        .segments()
        .iter()
        .find(|s| s.msg_index == Some(msg_idx) && s.tool_id.is_none())
        .unwrap()
        .lines()
        .iter()
        .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref()))
        .collect()
}

#[test]
fn reflow_rebuilds_collapsed_thinking_instead_of_only_stamping() {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.thinking_lines = ThinkingLines::Tail(0);
    panel.push(DisplayMessage::new(
        DisplayRole::Thinking,
        "one\ntwo".to_string(),
    ));
    render(&mut panel, 80, 10);
    assert!(
        msg_seg_text(&panel, 0).contains("(2 lines)"),
        "indicator should report the initial line count"
    );

    // Change what the indicator renders, then mark it stale the way a theme
    // change does. Clearing the flag without rebuilding keeps the old spans.
    panel.messages[0].text = "one\ntwo\nthree\nfour".to_string();
    panel.cache.mark_all_stale();
    render(&mut panel, 80, 10);

    assert!(
        msg_seg_text(&panel, 0).contains("(4 lines)"),
        "stale collapsed-thinking segment must be rebuilt, not just stamped; got: {}",
        msg_seg_text(&panel, 0)
    );
}

#[test]
fn reflow_runs_without_a_width_or_scroll_change() {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    for i in 0..5 {
        panel.push(DisplayMessage::new(
            DisplayRole::Assistant,
            format!("message {i}"),
        ));
    }
    render(&mut panel, 80, 10);

    // Segments go stale between frames without either trigger firing.
    panel.cache.mark_all_stale();
    render(&mut panel, 80, 10);

    assert!(
        panel.cache.segments().iter().all(|s| !s.stale),
        "visible segments must be reflowed even when width and scroll_top are unchanged"
    );
}

#[test]
fn resize_reflows_tool_segment_and_keeps_instruction_segment() {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.tool_start(start("t1", "read"));
    panel.tool_done(ToolDoneEvent {
        call: None,
        id: "t1".into(),
        tool: "read".into(),
        output: Arc::new(read_code_with_instructions(instruction_blocks())),
        is_error: false,
        annotation: None,
        written_path: None,
        backgrounded: false,
    });
    render(&mut panel, 80, 10);

    // Tool + spacer + instruction segments are built up front.
    let seg_count = panel.cache.len();
    assert!(seg_count >= 3);

    render(&mut panel, 40, 10);

    // The instruction segment already exists, so reflowing the tool segment
    // updates it in place rather than re-inserting (exercises the to_reflow
    // index path through `rebuild_tool_segment` and the upsert).
    assert_eq!(
        panel.cache.len(),
        seg_count,
        "reflow must reuse the existing instruction segment, not re-insert"
    );
    // The viewport auto-scrolls to the bottom, where the tool and instruction
    // segments sit, so neither stays stale after the resize.
    assert!(
        panel.cache.segments().iter().all(|s| !s.stale),
        "tool and instruction segments in the viewport must be reflowed, not left stale"
    );
}

#[test_case("", "─", "" => true ; "a_rule")]
#[test_case("head", " ", "3 lines" => true ; "a_padded_row")]
#[test_case("", "x", "" => false ; "long_text_still_wraps")]
fn a_row_painted_wide_takes_one_row_when_narrow(head: &str, fill: &str, slot: &str) -> bool {
    const ID: &str = "t1";
    let cols = usize::from(body_width(WIDE - 1));
    let fill = fill.repeat(cols - head.len() - slot.len());
    let spans = [head, &fill, slot].map(|text| SnapshotSpan {
        text: text.into(),
        style: SpanStyle::Named("dim".into()),
    });
    let snapshot = BufferSnapshot::from_arc(Arc::new(vec![SnapshotLine {
        spans: spans.into(),
    }]));
    let mut panel = panel_with_tools(&[(ID, BASH_TOOL_NAME)]);
    panel.tool_done(done(ID));
    panel.tool_snapshot(ID, snapshot, None);

    render(&mut panel, WIDE, VIEW_HEIGHT);
    assert!(
        seg_text(&panel, ID).ends_with(&format!("{head}{fill}{slot}")),
        "the row keeps its full width while it fits"
    );

    render(&mut panel, NARROW_WIDTH, VIEW_HEIGHT);
    assert!(seg_text(&panel, ID).ends_with(slot), "the text stays");
    let seg = panel.cache.find_by_tool_id(ID).unwrap();
    let row = panel.cache.get(seg).unwrap().lines().last().unwrap();
    wrap::Measure::new(body_width(NARROW_WIDTH - 1)).rows(row) == 1
}

#[test]
fn big_widen_keeps_no_stale_segment_in_the_viewport() {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    for i in 0..40 {
        panel.push(DisplayMessage::new(
            DisplayRole::Assistant,
            format!("message {i:02} {}", "x".repeat(150)),
        ));
    }
    render(&mut panel, 80, 30);
    render(&mut panel, 240, 30);

    // 3x widen: content shrinks and the bottom pin pulls up, so a single
    // pre-reflow pass would leave stale segments in the viewport.
    assert_no_stale_segment_in_the_viewport(&panel);
    assert!(
        panel.cache.segments().iter().any(|s| s.stale),
        "off-viewport segments must stay stale so the test exercises convergence"
    );
}

/// The scroll position sits inside its segment, so a downward reflow window
/// measured from that segment's start can be consumed entirely by rows above
/// the first visible one, leaving the screen full of segments still wrapped at
/// the old width.
#[test]
fn resize_low_in_a_tall_segment_leaves_no_stale_segment_in_the_viewport() {
    const VIEWPORT_HEIGHT: u16 = 10;
    const TALL_LINES: usize = 100;

    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    let tall = (0..TALL_LINES)
        .map(|i| format!("line {i:03}"))
        .collect::<Vec<_>>()
        .join("\n");
    panel.push(DisplayMessage::new(DisplayRole::Assistant, tall));
    for i in 0..8 {
        panel.push(DisplayMessage::new(
            DisplayRole::Assistant,
            format!("tail {i} {}", "x".repeat(60)),
        ));
    }
    render(&mut panel, 80, VIEWPORT_HEIGHT);

    // Five rows from the bottom of the tall first segment: the rest of the
    // viewport is filled by the segments after it.
    panel.scroll_to_row(TALL_LINES as u32 - 5);
    render(&mut panel, 80, VIEWPORT_HEIGHT);
    assert!(
        !panel.auto_scroll(),
        "the test must start anchored deep inside the tall segment"
    );

    render(&mut panel, 40, VIEWPORT_HEIGHT);

    assert_no_stale_segment_in_the_viewport(&panel);
}

/// Wrapped messages with the viewport parked mid-transcript, away from the
/// bottom pin that would otherwise do the positioning for us.
fn panel_scrolled_to_the_middle() -> MessagesPanel {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    for i in 0..40 {
        panel.push(DisplayMessage::new(
            DisplayRole::Assistant,
            format!("message {i:02} {}", "x".repeat(60)),
        ));
    }
    render(&mut panel, 80, 10);
    panel.scroll_to_segment(panel.cache.len() / 2);
    render(&mut panel, 80, 10);
    assert!(
        !panel.auto_scroll(),
        "the test must start anchored, not pinned"
    );
    panel
}

/// The headline claim of scrolling in `(segment, row)`: a resize is not a
/// scroll, at any width.
#[test_case(40  ; "narrow")]
#[test_case(120 ; "widen")]
fn resize_does_not_move_the_scroll_position(width: u16) {
    let mut panel = panel_scrolled_to_the_middle();
    let before = panel.scroll_pos();

    render(&mut panel, width, 10);

    assert_eq!(
        panel.scroll_pos(),
        before,
        "a resize must leave the viewport where the reader put it"
    );
    assert!(
        !panel.auto_scroll(),
        "an anchored mid-transcript resize must not flip to the bottom pin"
    );
}

#[test]
fn winsaveview_round_trips_through_winrestview() {
    let mut panel = panel_scrolled_to_the_middle();
    let pos = panel.scroll_pos();

    let saved = panel.win_view();
    panel.scroll_to_top();
    panel.scroll_to_row(saved.scroll_top);

    assert_eq!(panel.scroll_pos(), pos);
}

const THEME_CODE: &str = "fn main() { let x = 1; }";
const THEME_CODE_KEYWORDS: [&str; 3] = ["fn", "main", "let"];

fn code_span_styles(panel: &MessagesPanel, tool_id: &str) -> Vec<(String, Style)> {
    panel
        .cache
        .segments()
        .iter()
        .find(|s| s.tool_id.as_deref() == Some(tool_id))
        .unwrap()
        .lines()
        .iter()
        .flat_map(|l| l.spans.iter())
        .filter(|s| THEME_CODE_KEYWORDS.contains(&s.content.trim()))
        .map(|s| (s.content.to_string(), s.style))
        .collect()
}

fn drain_highlight_worker(panel: &mut MessagesPanel) {
    let deadline = Instant::now() + HIGHLIGHT_DEADLINE;
    while panel.tick() == Dirty::NO {
        assert!(
            Instant::now() < deadline,
            "the highlight worker never delivered a result"
        );
        std::thread::yield_now();
    }
    render(panel, 80, 20);
}

/// The unit test above only proves two generations make two keys. This is the
/// wiring: drop `theme_gen` at a call site and the old palette gets spliced
/// straight back in with no test to catch it.
#[test]
fn theme_switch_repaints_highlighted_code() {
    theme::set(theme::load_by_name("dracula").unwrap());
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.tool_start(start("t1", "read"));
    panel.tool_done(ToolDoneEvent {
        call: None,
        id: "t1".into(),
        tool: "read".into(),
        output: Arc::new(ToolOutput::ReadCode {
            path: "file.rs".into(),
            start_line: 1,
            lines: vec![THEME_CODE.into()],
            total_lines: 1,
            instructions: None,
        }),
        is_error: false,
        annotation: None,
        written_path: None,
        backgrounded: false,
    });
    render(&mut panel, 80, 20);
    drain_highlight_worker(&mut panel);
    let dracula = code_span_styles(&panel, "t1");
    assert!(!dracula.is_empty(), "no highlighted keywords to compare");

    theme::set(theme::load_by_name("tokyonight").unwrap());
    render(&mut panel, 80, 20);
    drain_highlight_worker(&mut panel);

    assert_ne!(
        dracula,
        code_span_styles(&panel, "t1"),
        "a theme switch must re-highlight, not splice old-palette lines back"
    );
}

const FIRST_TEXT: &str = "run the migration";
const FOLLOW_UP_TEXT: &str = "and then deploy";
const STALE_BUBBLE_MSG: &str = "the superseded bubble must disappear from the viewport";
const UNTOUCHED_MSG: &str = "a rejected replace must leave the transcript untouched";

fn row_of(terminal: &ratatui::Terminal<TestBackend>, text: &str) -> u16 {
    let buf = terminal.backend().buffer();
    for y in 0..buf.area.height {
        let row: String = (0..buf.area.width)
            .filter_map(|x| buf.cell((x, y)).map(|c| c.symbol()))
            .collect();
        if row.contains(text) {
            return y;
        }
    }
    panic!("{text} was never rendered");
}

fn style_of(terminal: &ratatui::Terminal<TestBackend>, text: &str) -> Style {
    let buf = terminal.backend().buffer();
    let y = row_of(terminal, text);
    let row: String = (0..buf.area.width)
        .filter_map(|x| buf.cell((x, y)).map(|c| c.symbol()))
        .collect();
    let col = row.find(text).expect("row_of found the text");
    buf.cell((col as u16, y)).unwrap().style()
}

const USER_BG_THEME: &str = r##"
[palette]
background = "#000000"
surface = "#1d2021"
assistant_fg = "#111111"
user_fg = "#eeeeee"
[ui]
assistant = { fg = "assistant_fg" }
user_text = { fg = "user_fg" }
user_bg = { bg = "surface" }
"##;

#[test]
fn user_message_uses_user_bg_and_user_text() {
    crate::theme::set(Theme::from_toml(USER_BG_THEME).unwrap());
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.push(DisplayMessage::new(
        DisplayRole::User,
        "hello\nworld".into(),
    ));
    panel.push(DisplayMessage::new(DisplayRole::Assistant, "reply".into()));
    let terminal = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let buf = terminal.backend().buffer();
    let user_bg = Color::Rgb(0x1d, 0x20, 0x21);
    let user_fg = Color::Rgb(0xee, 0xee, 0xee);
    let assistant_fg = Color::Rgb(0x11, 0x11, 0x11);
    for row in [row_of(&terminal, "hello"), row_of(&terminal, "world")] {
        assert_eq!(buf.cell((0, row)).unwrap().bg, user_bg);
        assert_eq!(buf.cell((VIEW_WIDTH - 2, row)).unwrap().bg, user_bg);
    }
    assert_eq!(style_of(&terminal, "hello").fg, Some(user_fg));
    assert_eq!(style_of(&terminal, "reply").fg, Some(assistant_fg));
    let reply_row = row_of(&terminal, "reply");
    assert_ne!(buf.cell((VIEW_WIDTH - 2, reply_row)).unwrap().bg, user_bg);
}

/// `Chat::mark_finished` corrects a bubble long after it was drawn, with the
/// transcript still growing in between. Unless `replace` throws the baked
/// segments away, the viewport keeps painting a green "Done!" the message
/// vector no longer holds.
#[test]
fn replace_repaints_the_corrected_bubble_in_place() {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.push(DisplayMessage::new(DisplayRole::User, FIRST_TEXT.into()));
    let bubble = panel.push(DisplayMessage::new(DisplayRole::Done, DONE_TEXT.into()));
    panel.push(DisplayMessage::new(
        DisplayRole::User,
        FOLLOW_UP_TEXT.into(),
    ));
    let done_style = style_of(&render(&mut panel, 80, 24), DONE_TEXT);

    panel.replace(
        bubble,
        DisplayMessage::new(DisplayRole::Error, ERROR_TEXT.into()),
    );

    let rendered = render(&mut panel, 80, 24);
    let text = buffer_text(&rendered);
    let texts: Vec<&str> = panel.messages.iter().map(|m| m.text.as_str()).collect();
    assert_eq!(texts, [FIRST_TEXT, ERROR_TEXT, FOLLOW_UP_TEXT]);
    assert!(text.contains(ERROR_TEXT), "got: {text}");
    assert!(text.contains(FOLLOW_UP_TEXT), "got: {text}");
    assert!(!text.contains(DONE_TEXT), "{STALE_BUBBLE_MSG}: {text}");
    assert_ne!(
        style_of(&rendered, ERROR_TEXT),
        done_style,
        "the corrected bubble kept the success styling"
    );
}

#[test]
fn replace_past_the_end_is_a_noop() {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.push(DisplayMessage::new(DisplayRole::Done, DONE_TEXT.into()));
    rebuild(&mut panel);

    panel.replace(
        panel.message_count(),
        DisplayMessage::new(DisplayRole::Error, ERROR_TEXT.into()),
    );

    assert_eq!(panel.message_count(), 1, "{UNTOUCHED_MSG}");
    let text = buffer_text(&render(&mut panel, 80, 10));
    assert!(text.contains(DONE_TEXT), "{UNTOUCHED_MSG}: {text}");
    assert!(!text.contains(ERROR_TEXT), "{UNTOUCHED_MSG}: {text}");
}

/// Walks the viewport the way `view` does: from the scroll position, not from
/// the top of the document.
fn assert_no_stale_segment_in_the_viewport(panel: &MessagesPanel) {
    let start = panel.scroll_pos();
    let last = panel
        .layout()
        .advance(start, u32::from(panel.viewport_height).saturating_sub(1));
    let width = panel.viewport_width;
    for (i, seg) in panel
        .cache
        .segments()
        .iter()
        .enumerate()
        .take(last.seg + 1)
        .skip(start.seg)
    {
        assert!(
            !seg.stale,
            "segment {i} is stale but overlaps the viewport at width {width}"
        );
    }
}

/// `view` draws the streaming tail in the order `rebuild_line_cache` will push
/// it, so the flush at the end of a turn is a no-op for the scroll position.
/// Without that the view yanks to the bottom the moment the turn ends.
#[test]
fn scroll_position_survives_a_flush() {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.push(DisplayMessage::new(DisplayRole::User, "go".into()));
    panel.streaming_text.set_buffer(
        &(0..60)
            .map(|i| format!("stream_{i:02}"))
            .collect::<Vec<_>>()
            .join("\n"),
    );
    render(&mut panel, 80, 10);
    panel.scroll(2);
    let before = buffer_text(&render(&mut panel, 80, 10));

    panel.flush();

    assert_eq!(
        buffer_text(&render(&mut panel, 80, 10)),
        before,
        "the flush moved the content under the viewport"
    );
}

fn panel_with_snapshot_tools(count: usize) -> MessagesPanel {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.set_chat(MakiId::generate(), None);
    for i in 0..count {
        let id = format!("t{i}");
        panel.tool_start(start(&id, BASH_TOOL_NAME));
        panel.tool_done(done(&id));
        panel.tool_snapshot(
            &id,
            BufferSnapshot::from_arc(Arc::new(vec![snap_line(&format!("out {i}"))])),
            None,
        );
    }
    panel
}

/// A click arrives as a screen row, so it only means something relative to
/// the scroll position. Counted from the top of the document it would land on
/// the first segment, and on yet another one after a resize.
#[test]
fn a_click_on_the_top_row_reaches_the_scrolled_segment() {
    const TARGET: &str = "t2";

    let mut panel = panel_with_snapshot_tools(10);
    render(&mut panel, 80, 10);
    panel.scroll_to_segment(panel.cache.find_by_tool_id(TARGET).unwrap());

    for width in [80, 40] {
        render(&mut panel, width, 10);
        let area = Rect::new(0, 0, width, 10);
        assert!(
            panel.handle_click(area.y, 0, area) == ClickOutcome::Handled,
            "no click at width {width}"
        );
    }

    assert_eq!(panel.lua_clicks.get(TARGET).map(Vec::len), Some(2));
    assert_eq!(panel.lua_clicks.len(), 1, "no other tool was clicked");
}

/// A document row used to be a `u16`, so a long session silently clamped: the
/// scrollbar and `winsaveview` both reported a transcript far shorter than it
/// was, and the bottom pin wrapped around to the wrong segment.
#[test]
fn transcript_past_u16_max_rows_keeps_its_document_rows() {
    const MSGS: usize = 700;
    const LINES: usize = 100;

    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    let body = (0..LINES)
        .map(|i| format!("line {i:03}"))
        .collect::<Vec<_>>()
        .join("\n");
    for _ in 0..MSGS {
        panel.push(DisplayMessage::new(DisplayRole::Error, body.clone()));
    }
    render(&mut panel, 80, 10);

    let view = panel.win_view();
    assert!(
        view.line_count > u32::from(u16::MAX),
        "the transcript has to pass the old clamp: {}",
        view.line_count
    );
    assert_eq!(view.scroll_top, view.line_count - u32::from(view.height));
    assert_eq!(
        panel.scroll_pos().seg,
        panel.cache.len() - 1,
        "the bottom pin must land in the last segment, not wrap"
    );
}

fn first_row_of(panel: &MessagesPanel, needle: &str, col: u16) -> DocPos {
    let seg = panel
        .segment_search_texts()
        .iter()
        .position(|text| text.contains(needle))
        .unwrap_or_else(|| panic!("no segment holds {needle}"));
    DocPos { seg, row: 0, col }
}

/// A message above the selection re-wraps, which moves every document row
/// below it. Anchored to segments the copy does not notice; anchored to rows
/// it would silently return different text.
#[test]
fn selection_survives_a_resize() {
    const ALPHA: &str = "alpha";
    const BETA: &str = "beta";

    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.push(DisplayMessage::new(DisplayRole::Assistant, "x".repeat(200)));
    panel.push(DisplayMessage::new(DisplayRole::Assistant, ALPHA.into()));
    panel.push(DisplayMessage::new(DisplayRole::Assistant, BETA.into()));
    render(&mut panel, 80, 24);

    let wide = Rect::new(0, 0, 80, 24);
    let mut sel = Selection::start(
        first_row_of(&panel, ALPHA, GUTTER_COLS),
        wide,
        SelectionZone::Messages,
    );
    sel.update(first_row_of(&panel, BETA, wide.width - 1));

    let before = panel.extract_selection_text(&sel, wide);
    assert!(
        before.contains(ALPHA) && before.contains(BETA),
        "the selection must span both messages to start with: {before:?}"
    );

    render(&mut panel, 40, 24);

    assert_eq!(
        panel.extract_selection_text(&sel, Rect::new(0, 0, 40, 24)),
        before,
        "the reflow above the selection dragged the copy with it"
    );
}

const MOVABLE_ID: &str = "t1";
const NARROW_WIDTH: u16 = 24;
const RECEIPT: &str = "Moved to the background. Last 2 lines: Running unittests";
const STREAMED: &str = "streamed output";
const COMMAND: &str = "cargo test";
const NEW_COMMAND: &str = "cargo test --workspace";
const CLICK_HINT: &str = "click to open";
const ELAPSED_MINUTE: &str = "1m";
const ELAPSED_SECS: u64 = 72;
const NOTICE_TEXT: &str = "Background bash finished: cargo test";
const NOTICE_DETAIL: &str = "all 8175 tests passed";

fn movable_panel(movable: bool) -> MessagesPanel {
    let mut panel = panel_with_tools(&[(MOVABLE_ID, BASH_TOOL_NAME)]);
    panel.messages[0].timestamp = None;
    panel.set_tool_movable(MOVABLE_ID, movable);
    panel
}

fn header_line<'a>(panel: &'a MessagesPanel, id: &str) -> &'a Line<'static> {
    let index = panel.cache.find_by_tool_id(id).unwrap();
    &panel.cache.get(index).unwrap().lines()[0]
}

fn header_gutter(panel: &MessagesPanel, id: &str) -> Span<'static> {
    let index = panel.cache.find_by_tool_id(id).unwrap();
    panel.cache.get(index).unwrap().gutter.clone().unwrap()
}

fn header_text(panel: &MessagesPanel, id: &str) -> String {
    header_line(panel, id)
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

fn backgrounded_done(receipt: &str) -> ToolDoneEvent {
    ToolDoneEvent {
        output: Arc::new(ToolOutput::Plain(receipt.into())),
        backgrounded: true,
        ..done(MOVABLE_ID)
    }
}

fn moved_panel() -> MessagesPanel {
    let mut panel = panel_with_tools(&[(MOVABLE_ID, BASH_TOOL_NAME)]);
    panel.tool_done(backgrounded_done(RECEIPT));
    render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    panel
}

#[test_case(VIEW_WIDTH, true ; "room_for_hint")]
#[test_case(NARROW_WIDTH, false ; "no_room_drops_hint")]
fn movable_hint_is_right_aligned_and_never_shifts_header(width: u16, shown: bool) {
    let mut plain = movable_panel(false);
    let mut movable = movable_panel(true);
    render(&mut plain, width, VIEW_HEIGHT);
    render(&mut movable, width, VIEW_HEIGHT);

    let plain_header = header_text(&plain, MOVABLE_ID);
    let movable_header = header_text(&movable, MOVABLE_ID);
    assert!(movable_header.starts_with(&plain_header));
    assert_eq!(movable_header == plain_header, !shown);
    assert_eq!(movable_header.ends_with(MOVABLE_HINT), shown);
    let hint_end = hint_columns(header_line(&movable, MOVABLE_ID)).map(|cols| cols.end);
    assert_eq!(hint_end, shown.then_some(width - GUTTER_COLS - 2));
}

#[test]
fn movable_hint_disappears_after_tool_done() {
    let mut panel = movable_panel(true);
    render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    assert!(hint_columns(header_line(&panel, MOVABLE_ID)).is_some());

    panel.tool_done(done(MOVABLE_ID));
    render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    assert!(hint_columns(header_line(&panel, MOVABLE_ID)).is_none());
    assert!(!panel.messages[0].movable);
}

/// The hint's columns are the body's own, so the panel's offset and the
/// gutter both shift them.
#[test]
fn clicking_the_hint_counts_from_the_panels_left_edge() {
    const PANEL_X: u16 = 4;
    let mut panel = movable_panel(true);
    render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let cols = hint_columns(header_line(&panel, MOVABLE_ID)).unwrap();
    let area = Rect {
        x: PANEL_X,
        ..view_area()
    };
    let offset = PANEL_X + GUTTER_COLS;

    for col in [cols.start, cols.end - 1] {
        assert_eq!(
            panel.handle_click(0, col + offset, area),
            ClickOutcome::MoveCall(MOVABLE_ID.into())
        );
    }
    assert_eq!(
        panel.handle_click(0, cols.start + offset - 1, area),
        ClickOutcome::None
    );
}

#[test]
fn clicking_a_moved_row_opens_its_task() {
    let mut panel = moved_panel();
    assert_eq!(
        panel.handle_click(0, 0, view_area()),
        ClickOutcome::OpenTask(MOVABLE_ID.into())
    );
}

/// Its body moved to the task's tab, so there is nothing left to unfold.
#[test]
fn a_moved_row_takes_no_toggle() {
    let mut panel = moved_panel();
    assert_eq!(panel.toggle_click(0, view_area()), ClickOutcome::None);
}

/// The row keeps the lines that say what runs, from the move on. The colored
/// command can land after the move, so the row keeps following the buf.
#[test]
fn a_moved_row_keeps_its_head_and_follows_it() {
    let buf = Arc::new(maki_agent::SharedBuf::new());
    buf.set_lines_with_head(vec![snap_line(COMMAND), snap_line(STREAMED)], 1);
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.tool_start(start(MOVABLE_ID, BASH_TOOL_NAME));
    panel.register_live_buf(MOVABLE_ID.into(), Arc::clone(&buf));
    panel.tool_done(backgrounded_done(RECEIPT));

    let text = view_text(&mut panel);
    assert!(text.contains(COMMAND), "{text}");
    assert!(!text.contains(RECEIPT), "{text}");
    assert!(!text.contains(STREAMED), "{text}");
    assert!(text.contains(BACKGROUND_INDICATOR.trim()), "{text}");
    assert!(!text.contains(TOOL_INDICATOR.trim()), "{text}");
    assert!(text.contains(CLICK_HINT), "{text}");

    buf.set_lines_with_head(vec![snap_line(NEW_COMMAND), snap_line(STREAMED)], 1);
    assert_eq!(panel.tick(), Dirty::YES);
    assert!(view_text(&mut panel).contains(NEW_COMMAND));
}

/// A long moved call outlives many quick calls after it, and those must not
/// evict it from what the panel polls before its outcome lands. A move that
/// races Esc lands on a row Esc already ended, and streams again all the same.
#[test_case(false ; "moved_while_running")]
#[test_case(true ; "moved_after_esc")]
fn a_moved_row_follows_its_buf_until_its_outcome(esc_first: bool) {
    let buf = Arc::new(maki_agent::SharedBuf::new());
    buf.set_lines_with_head(vec![snap_line(COMMAND)], 1);
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.tool_start(start(MOVABLE_ID, BASH_TOOL_NAME));
    panel.register_live_buf(MOVABLE_ID.into(), Arc::clone(&buf));
    if esc_first {
        panel.cancel_in_progress();
    }
    panel.tool_done(backgrounded_done(RECEIPT));
    for i in 0..=WARM_TOOL_CAP {
        finish_with_live_buf(&mut panel, &format!("quick{i}"), STREAMED, false);
    }

    buf.set_lines_with_head(vec![snap_line(NEW_COMMAND)], 1);
    assert_eq!(panel.poll_live_bufs(), Dirty::YES);
    let snapshot = panel
        .find_tool_msg(MOVABLE_ID)
        .unwrap()
        .render_snapshot
        .as_ref();
    assert_eq!(
        snapshot.map(BufferSnapshot::text).as_deref(),
        Some(NEW_COMMAND)
    );

    panel.set_background_outcome(MOVABLE_ID, BackgroundOutcome::Done);
    assert!(!panel.live_bufs.contains_key(MOVABLE_ID));
}

#[test_case(None, BACKGROUND_INDICATOR, |t| t.tool_dim ; "running")]
#[test_case(Some(BackgroundOutcome::Done), TOOL_INDICATOR, |t| t.tool_success ; "done")]
#[test_case(Some(BackgroundOutcome::Error), TOOL_INDICATOR, |t| t.tool_error ; "error")]
#[test_case(Some(BackgroundOutcome::Cancelled), TOOL_INDICATOR, Theme::tool_cancelled ; "cancelled")]
#[test_case(Some(BackgroundOutcome::Lost), TOOL_INDICATOR, Theme::tool_cancelled ; "lost")]
fn badge_outcome_switches_indicator(
    outcome: Option<BackgroundOutcome>,
    glyph: &str,
    style: fn(&Theme) -> Style,
) {
    let mut panel = moved_panel();
    if let Some(outcome) = outcome {
        panel.set_background_outcome(MOVABLE_ID, outcome);
    }
    render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);

    let indicator = header_gutter(&panel, MOVABLE_ID);
    assert_eq!(indicator.content, glyph);
    assert_eq!(indicator.style, style(&theme::current()));
    assert_eq!(
        header_text(&panel, MOVABLE_ID).contains(CLICK_HINT),
        outcome.is_none()
    );
}

#[test]
fn moved_row_shows_elapsed_since_the_move() {
    let mut panel = moved_panel();
    panel.set_tool_background(
        MOVABLE_ID,
        BackgroundBadge {
            id: MOVABLE_ID.into(),
            started_at: Instant::now().checked_sub(Duration::from_secs(ELAPSED_SECS)),
            outcome: None,
        },
    );
    render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    assert!(header_text(&panel, MOVABLE_ID).contains(ELAPSED_MINUTE));
}

fn notice_panel(detail: Option<&str>) -> MessagesPanel {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    let mut notice = DisplayMessage::new(DisplayRole::Notice, NOTICE_TEXT.into());
    notice.detail = detail.map(|text| NoticeDetail {
        text: text.into(),
        markdown: false,
    });
    panel.push(notice);
    panel
}

#[test]
fn notice_detail_expands_then_collapses_on_click() {
    let mut panel = notice_panel(Some(NOTICE_DETAIL));
    assert!(!view_text(&mut panel).contains(NOTICE_DETAIL));

    assert_eq!(panel.handle_click(0, 0, view_area()), ClickOutcome::Handled);
    assert!(view_text(&mut panel).contains(NOTICE_DETAIL));

    assert_eq!(panel.handle_click(0, 0, view_area()), ClickOutcome::Handled);
    assert!(!view_text(&mut panel).contains(NOTICE_DETAIL));
}

#[test_case(None, None ; "plain_notice")]
#[test_case(Some(BackgroundOutcome::Error), Some(|t: &Theme| t.tool_error) ; "failed_task")]
#[test_case(Some(BackgroundOutcome::Done), Some(|t: &Theme| t.tool_success) ; "done_task")]
fn a_task_notice_opens_with_its_ending_dot(
    task_end: Option<BackgroundOutcome>,
    style: Option<fn(&Theme) -> Style>,
) {
    let mut panel = notice_panel(None);
    panel.messages[0].task_end = task_end;
    render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);

    let gutter = panel.cache.get(0).unwrap().gutter.clone();
    let dot = gutter
        .filter(|gutter| gutter.content == TOOL_INDICATOR)
        .map(|gutter| gutter.style);
    assert_eq!(dot, style.map(|style| style(&theme::current())));
}

/// Shell output is not markdown: a diff's `-` lines would turn into bullets.
#[test_case(false, "- removed line", "- removed line" ; "plain_output_stays_as_written")]
#[test_case(true, "```\nlet answer = 42;\n```", &format!("{CODE_BAR}let answer = 42;") ; "markdown_reply_renders_its_code_block")]
fn notice_detail_follows_its_format(markdown: bool, text: &str, expected_row: &str) {
    let detail = NoticeDetail {
        text: text.into(),
        markdown,
    };
    let rows: Vec<String> = notice_detail_lines(&detail, VIEW_WIDTH)
        .map(|row| row.to_string())
        .collect();
    assert!(rows.iter().any(|row| row == expected_row), "{rows:?}");
}

#[test]
fn notice_without_detail_does_not_toggle() {
    let mut panel = notice_panel(None);
    render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    assert_eq!(panel.handle_click(0, 0, view_area()), ClickOutcome::None);
}

#[test]
fn scrollbar_sits_on_the_theme_window_background() {
    let dracula = crate::BUNDLED_THEMES
        .iter()
        .find(|e| e.name == "dracula")
        .unwrap()
        .toml;
    crate::theme::set(crate::theme::Theme::from_toml(dracula).unwrap());

    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.streaming_text.set_buffer(&"line\n".repeat(40));
    let backend = TestBackend::new(80, 10);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal
        .draw(|f| {
            ratatui::widgets::Widget::render(
                ratatui::widgets::Block::new()
                    .style(ratatui::style::Style::new().bg(crate::theme::current().background)),
                f.area(),
                f.buffer_mut(),
            );
            panel.view(f, f.area(), false, true, &[]);
        })
        .unwrap();

    let theme = crate::theme::current();
    let buf = terminal.backend().buffer();
    for y in 0..buf.area.height {
        let c = buf.cell((buf.area.width - 1, y)).unwrap();
        assert_eq!(
            c.bg, theme.background,
            "the scrollbar column must sit on the theme bg, not the terminal's"
        );
    }
}
const GUTTER_TEST_WIDTH: u16 = 40;
const GUTTER_TEST_HEIGHT: u16 = 12;
const GUTTER_INDENT: &str = "  ";
const LONG_PROSE: &str = "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi";

fn screen_rows(panel: &mut MessagesPanel) -> Vec<String> {
    let terminal = render(panel, GUTTER_TEST_WIDTH, GUTTER_TEST_HEIGHT);
    buffer_text(&terminal)
        .lines()
        .filter(|row| !row.trim().is_empty())
        .map(str::to_owned)
        .collect()
}

#[test_case(DisplayRole::User ; "user")]
#[test_case(DisplayRole::Assistant ; "assistant")]
#[test_case(DisplayRole::Thinking ; "thinking")]
#[test_case(DisplayRole::Error ; "error")]
fn wrapped_prose_starts_flush_left(role: DisplayRole) {
    let label = message_style(&role).label;
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.push(DisplayMessage::new(role, LONG_PROSE.into()));
    let rows = screen_rows(&mut panel);
    assert!(rows.len() > 1, "prose must wrap: {rows:?}");
    assert!(rows[0].starts_with(&format!("{label}alpha")), "{rows:?}");
    for row in &rows[1..] {
        assert!(!row.starts_with(' '), "{rows:?}");
    }
}

#[test]
fn streaming_text_lays_out_like_the_flushed_message() {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.streaming_text.set_buffer(LONG_PROSE);
    let streaming = screen_rows(&mut panel);
    panel.flush();
    assert_eq!(screen_rows(&mut panel), streaming);
}

#[test]
fn thinking_starting_with_heading_keeps_markdown() {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.push(DisplayMessage::new(
        DisplayRole::Thinking,
        "# Plan\n- a".into(),
    ));
    let terminal = render(&mut panel, GUTTER_TEST_WIDTH, GUTTER_TEST_HEIGHT);
    let rows: Vec<String> = buffer_text(&terminal).lines().map(str::to_owned).collect();
    let label = thinking_style().label;
    assert!(rows[0].starts_with(&format!("{label}Plan")), "{rows:?}");
    assert!(rows[1].starts_with("• a"), "{rows:?}");
    let x = rows[0].find("Plan").unwrap() as u16;
    let cell = terminal.backend().buffer().cell((x, 0)).unwrap();
    assert_eq!(cell.fg, theme::current().heading.fg.unwrap());
}

#[test]
fn tool_output_wraps_behind_the_gutter_and_copies_without_it() {
    const TOKEN: &str = "abcdefghij";
    let output = format!("{TOKEN} ").repeat(12);
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.tool_start(start("t1", BASH_TOOL_NAME));
    panel.tool_done(ToolDoneEvent {
        output: Arc::new(ToolOutput::Plain(output.trim_end().into())),
        ..done("t1")
    });
    let rows = screen_rows(&mut panel);
    let output_rows: Vec<&String> = rows.iter().filter(|r| r.contains(TOKEN)).collect();
    assert!(output_rows.len() > 1, "output should wrap: {rows:?}");
    for row in output_rows {
        assert!(
            row.starts_with(&format!("{GUTTER_INDENT}{TOKEN}")),
            "{row:?}"
        );
    }

    let area = Rect::new(0, 0, GUTTER_TEST_WIDTH, GUTTER_TEST_HEIGHT);
    let sel = make_sel(
        &panel,
        area,
        (0, 0),
        (u32::from(GUTTER_TEST_HEIGHT) - 1, GUTTER_TEST_WIDTH - 1),
    );
    let copied = panel.extract_selection_text(&sel, area);
    assert!(
        copied.lines().all(|l| !l.starts_with(' ')),
        "copy kept the gutter: {copied:?}"
    );
}

const REVEAL_TOOL: &str = "reveal_tool";
const REVEAL_TEXT: &str = "the card's newest thought";

/// Typing a reveal wants smooth frames, and a row that ends shows it in full,
/// so nothing keeps the loop busy.
#[test]
fn reveal_types_while_running_and_stops_once_done() {
    let mut panel = panel_with_tools(&[(REVEAL_TOOL, BASH_TOOL_NAME)]);
    panel.rebuild_line_cache();
    let snapshot = BufferSnapshot::from_arc(Arc::new(vec![SnapshotLine {
        spans: vec![SnapshotSpan {
            text: REVEAL_TEXT.into(),
            style: reveal_style(1, "tool"),
        }],
    }]));
    panel.tool_snapshot(REVEAL_TOOL, snapshot, None);
    assert_eq!(panel.cadence(), Cadence::SMOOTH);

    panel.tool_done(done(REVEAL_TOOL));
    assert_eq!(panel.cadence(), Cadence::IDLE);
}

#[test]
fn toggling_tools_keeps_the_message_under_the_viewport() {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    for i in 0..30 {
        panel.push(DisplayMessage::new(
            DisplayRole::Assistant,
            format!("message {i:02}"),
        ));
        panel.tool_start(start(&format!("t{i}"), BASH_TOOL_NAME));
        panel.tool_done(done(&format!("t{i}")));
    }
    render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let anchor_seg = panel
        .cache
        .segments()
        .iter()
        .position(|seg| {
            seg.msg_index.is_some_and(|index| {
                index > 20 && panel.messages[index].role == DisplayRole::Assistant
            })
        })
        .expect("an assistant segment to anchor on");
    panel.scroll_to_segment(anchor_seg);
    render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let anchor_msg = panel
        .cache
        .get(panel.scroll_pos().seg)
        .and_then(|seg| seg.msg_index)
        .expect("the anchor must be on a message");
    assert!(!panel.auto_scroll());

    panel.set_show_tools(false);
    render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let moved = panel.doc_pos_at(0, 0);
    assert_eq!(
        panel.cache.get(moved.seg).and_then(|seg| seg.msg_index),
        Some(anchor_msg),
        "hiding tool rows moved the reader to another message"
    );

    panel.set_show_tools(true);
    render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let back = panel.doc_pos_at(0, 0);
    assert_eq!(
        panel.cache.get(back.seg).and_then(|seg| seg.msg_index),
        Some(anchor_msg),
        "showing tool rows moved the reader to another message"
    );
}

#[test]
fn hidden_tools_restore_when_their_rows_come_back() {
    let (eh, probe) = maki_lua::test_support::probed_event_handle();
    let mut panel = MessagesPanel::new(
        UiConfig {
            show_tools: false,
            ..UiConfig::default()
        },
        eh,
    );
    panel.set_restore_channel(Some(test_event_sender()));
    let mut ev = start("t1", BASH_TOOL_NAME);
    ev.raw_input = Some(serde_json::json!({ "command": "true" }));
    panel.tool_start(ev);
    panel.tool_done(done("t1"));
    panel.load_messages(panel.messages.clone());

    panel.request_restores();
    assert_eq!(
        drain_restore_ids(&probe),
        vec!["t1".to_owned()],
        "a hidden tool's body must still be prepared while it is off screen"
    );
    assert_eq!(panel.cache.find_by_tool_id("t1"), None);

    panel.set_show_tools(true);
    render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    assert!(panel.cache.find_by_tool_id("t1").is_some());
}

#[test]
fn hidden_edits_render_collapsed_even_after_being_expanded_while_tools_shown() {
    let mut panel = MessagesPanel::new(UiConfig::default(), EventHandle::disconnected_for_test());
    panel.push(DisplayMessage::new(DisplayRole::User, "please edit".into()));
    panel.tool_start(start("ed", "edit"));
    let before: String = (0..30).map(|i| format!("old {i}\n")).collect();
    let after: String = (0..30).map(|i| format!("new {i}\n")).collect();
    panel.tool_done(ToolDoneEvent {
        id: "ed".into(),
        tool: "edit".into(),
        output: Arc::new(ToolOutput::Diff {
            path: "src/main.rs".into(),
            before,
            after,
            summary: "edited src/main.rs".into(),
        }),
        ..done("ed")
    });
    let terminal = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let text = buffer_text(&terminal);
    assert!(
        text.contains("+ new ") && !text.contains(TRUNCATION_PREFIX),
        "a diff is not capped: {text}"
    );

    let area = Rect::new(0, 0, VIEW_WIDTH, VIEW_HEIGHT);
    panel.set_show_tools(false);
    assert!(!panel.show_tools());
    let terminal = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let hidden = buffer_text(&terminal);
    assert!(
        !hidden.contains(TRUNCATION_PREFIX),
        "no diff body: {hidden}"
    );
    assert!(!hidden.contains("old 0"), "no diff body: {hidden}");
    assert!(hidden.contains("edit>"), "header stays: {hidden}");
    assert!(
        hidden.contains(HIDDEN_EDIT_HINT),
        "hidden edit offers the click hint: {hidden}"
    );

    let row = hidden
        .lines()
        .position(|l| l.contains("edit>"))
        .expect("edit row") as u16;
    assert_eq!(panel.handle_click(row, 0, area), ClickOutcome::Handled);
    let terminal = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let reopened = buffer_text(&terminal);
    assert!(
        reopened.contains("+ new ") || reopened.contains("- old "),
        "clicking the hidden edit shows its diff: {reopened}"
    );
    assert!(
        !reopened.contains(HIDDEN_EDIT_HINT),
        "hint goes once the diff is open: {reopened}"
    );

    panel.scroll_to_top();
    let terminal = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let reopened = buffer_text(&terminal);
    let row = reopened
        .lines()
        .position(|l| l.contains("edit>"))
        .expect("edit row") as u16;
    assert_eq!(panel.handle_click(row, 0, area), ClickOutcome::Handled);
    let terminal = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let closed = buffer_text(&terminal);
    assert!(
        !closed.contains("+ new ") && !closed.contains("- old "),
        "clicking folds it back: {closed}"
    );
    assert!(
        closed.contains(HIDDEN_EDIT_HINT),
        "hint returns when folded: {closed}"
    );
}

#[test]
fn hidden_keeps_edits_in_every_turn_and_folds_finished_errors() {
    let mut panel = MessagesPanel::new(
        UiConfig {
            show_tools: false,
            ..UiConfig::default()
        },
        EventHandle::disconnected_for_test(),
    );
    panel.push(DisplayMessage::new(DisplayRole::User, "first turn".into()));
    panel.tool_start(start("e1", BASH_TOOL_NAME));
    panel.tool_done(ToolDoneEvent {
        is_error: true,
        ..done("e1")
    });
    panel.tool_start(start("ed1", "edit"));
    panel.tool_done(diff_done("ed1"));
    panel.tool_start(start("shell-0", BASH_TOOL_NAME));
    panel.tool_done(done("shell-0"));

    panel.push(DisplayMessage::new(DisplayRole::User, "second turn".into()));
    panel.tool_start(start("e2", BASH_TOOL_NAME));
    panel.tool_done(ToolDoneEvent {
        is_error: true,
        ..done("e2")
    });
    panel.tool_start(start("ed2", "edit"));
    panel.tool_done(diff_done("ed2"));
    panel.tool_start(start("shell-1", BASH_TOOL_NAME));
    panel.tool_done(done("shell-1"));

    render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    assert_eq!(panel.cache.find_by_tool_id("e1"), None);
    assert_eq!(
        panel.cache.find_by_tool_id("e2"),
        None,
        "a finished error call folds unless it is the latest call of the turn"
    );
    assert!(panel.cache.find_by_tool_id("ed1").is_some());
    assert!(panel.cache.find_by_tool_id("shell-0").is_some());
    assert!(panel.cache.find_by_tool_id("ed2").is_some());
    assert!(panel.cache.find_by_tool_id("shell-1").is_some());
}

#[test]
fn clicking_a_blank_row_outside_an_expanded_cluster_does_nothing() {
    let mut panel = MessagesPanel::new(
        UiConfig {
            show_tools: false,
            ..UiConfig::default()
        },
        EventHandle::disconnected_for_test(),
    );
    panel.push(DisplayMessage::new(DisplayRole::Assistant, "before".into()));
    for id in ["t1", "t2", "t3", "t4"] {
        panel.tool_start(start(id, "read"));
        panel.tool_done(done(id));
    }
    panel.push(DisplayMessage::new(DisplayRole::Assistant, "after".into()));
    let terminal = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let area = Rect::new(0, 0, VIEW_WIDTH, VIEW_HEIGHT);
    let summary_row = buffer_text(&terminal)
        .lines()
        .position(|l| l.contains("3 tool calls"))
        .expect("summary") as u16;
    assert_eq!(
        panel.handle_click(summary_row, 0, area),
        ClickOutcome::Handled
    );
    let terminal = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let text = buffer_text(&terminal);
    assert!(text.contains("read>"), "expanded missing: {text}");
    let after_row = text.lines().position(|l| l.contains("after")).unwrap() as u16;
    assert_eq!(
        panel.handle_click(after_row + 1, 0, area),
        ClickOutcome::None
    );
    let terminal = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    assert!(
        buffer_text(&terminal).contains("read>"),
        "outside blank folded the cluster"
    );
}

#[test]
fn hidden_shows_only_the_last_call_of_the_current_turn_apart_from_edits() {
    let mut panel = MessagesPanel::new(
        UiConfig {
            show_tools: false,
            ..UiConfig::default()
        },
        EventHandle::disconnected_for_test(),
    );
    panel.push(DisplayMessage::new(DisplayRole::User, "first".into()));
    for id in ["a1", "a2"] {
        panel.tool_start(start(id, "read"));
        panel.tool_done(done(id));
    }
    panel.push(DisplayMessage::new(DisplayRole::User, "second".into()));
    for id in ["b1", "b2", "b3"] {
        panel.tool_start(start(id, "read"));
        panel.tool_done(done(id));
    }
    let terminal = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let text = buffer_text(&terminal);
    assert_eq!(
        text.matches("2 tool calls").count(),
        2,
        "each turn's earlier calls fold: {text}"
    );
    assert_eq!(panel.cache.find_by_tool_id("a1"), None);
    assert_eq!(panel.cache.find_by_tool_id("a2"), None);
    assert_eq!(panel.cache.find_by_tool_id("b1"), None);
    assert_eq!(panel.cache.find_by_tool_id("b2"), None);
    assert!(panel.cache.find_by_tool_id("b3").is_some());
    assert!(text.contains("b3"), "last call of the turn shows: {text}");
}

#[test]
fn hidden_folds_a_failed_edit_with_the_other_calls() {
    let mut panel = MessagesPanel::new(
        UiConfig {
            show_tools: false,
            ..UiConfig::default()
        },
        EventHandle::disconnected_for_test(),
    );
    panel.push(DisplayMessage::new(DisplayRole::User, "edit it".into()));
    panel.tool_start(start("bad", "edit"));
    panel.tool_done(ToolDoneEvent {
        is_error: true,
        ..diff_done("bad")
    });
    panel.tool_start(start("ok", "edit"));
    panel.tool_done(diff_done("ok"));
    let terminal = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let text = buffer_text(&terminal);
    assert!(
        !text.contains("tool call"),
        "a single failed edit takes no row: {text}"
    );
    assert_eq!(panel.cache.find_by_tool_id("bad"), None);
    assert!(
        panel.cache.find_by_tool_id("ok").is_some(),
        "the edit that landed stays"
    );
}

#[test]
fn clicking_a_blank_row_inside_an_expanded_cluster_folds_it() {
    let mut panel = MessagesPanel::new(
        UiConfig {
            show_tools: false,
            ..UiConfig::default()
        },
        EventHandle::disconnected_for_test(),
    );
    for id in ["t1", "t2", "t3", "t4"] {
        panel.tool_start(start(id, "read"));
        panel.tool_done(done(id));
    }
    let _ = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let area = Rect::new(0, 0, VIEW_WIDTH, VIEW_HEIGHT);
    assert_eq!(panel.handle_click(0, 0, area), ClickOutcome::Handled);
    let terminal = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let text = buffer_text(&terminal);
    assert!(text.contains("read>"), "expanded missing: {text}");
    let blank_row = (0..VIEW_HEIGHT)
        .find(|&y| {
            let line = text.lines().nth(usize::from(y)).unwrap_or("");
            !line.contains("read>") && line.trim().is_empty()
        })
        .expect("blank row inside the expanded cluster");
    assert_eq!(
        panel.handle_click(blank_row, 0, area),
        ClickOutcome::Handled
    );
    let terminal = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let text = buffer_text(&terminal);
    assert!(!text.contains("t1"), "blank click folds: {text}");
    assert!(text.contains("3 tool calls"), "summary back: {text}");
}

fn hidden_panel() -> MessagesPanel {
    MessagesPanel::new(
        UiConfig {
            show_tools: false,
            ..UiConfig::default()
        },
        EventHandle::disconnected_for_test(),
    )
}

#[test]
fn a_new_user_message_folds_the_previous_turns_latest_call() {
    let mut panel = hidden_panel();
    panel.tool_start(start("t1", "read"));
    panel.tool_done(done("t1"));
    let _ = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    assert!(
        panel.cache.find_by_tool_id("t1").is_some(),
        "the latest call of the turn stays on screen"
    );

    panel.push(DisplayMessage::new(DisplayRole::User, "next".into()));
    let terminal = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let text = buffer_text(&terminal);
    assert!(
        panel.cache.find_by_tool_id("t1").is_none(),
        "a new user message folds the call that stopped being latest"
    );
    assert!(
        text.contains("1 tool call"),
        "an earlier turn's lone call becomes a summary: {text}"
    );
}

#[test]
fn a_backgrounded_latest_call_keeps_its_body() {
    let mut panel = hidden_panel();
    let mut ev = start("t1", BASH_TOOL_NAME);
    ev.raw_input = Some(serde_json::json!({ "command": "true" }));
    panel.tool_start(ev);
    panel.set_tool_background(
        "t1",
        BackgroundBadge {
            id: "t1".into(),
            started_at: None,
            outcome: None,
        },
    );
    let terminal = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let text = buffer_text(&terminal);
    assert!(
        !text.contains(HIDDEN_EDIT_HINT),
        "a moved call opens in its task tab, so it must not offer expand: {text}"
    );
    assert!(
        text.contains("click to open"),
        "the row keeps the task-tab hint: {text}"
    );
}

#[test]
fn a_hidden_latest_call_draws_neither_its_image_nor_its_instructions() {
    let mut panel = hidden_panel();
    panel.tool_start(start("t1", "read"));
    panel.tool_done(done_with_instructions("t1"));
    panel
        .tool_msg_mut("t1")
        .unwrap()
        .images
        .push(ImageSource::new(
            ImageMediaType::Png,
            Arc::from(UNDECODABLE_IMAGE),
        ));
    let _ = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);

    let seg = panel.cache.find_by_tool_id("t1").expect("latest stays");
    assert!(
        panel.cache.get(seg).unwrap().images.is_empty(),
        "a header-only row draws no image"
    );
    let inst = segment::instruction_id("t1");
    let inst_seg = panel.cache.find_by_tool_id(&inst).expect("slot reserved");
    assert!(
        panel.cache.get(inst_seg).unwrap().lines().is_empty(),
        "a header-only row draws no instructions"
    );

    let area = Rect::new(0, 0, VIEW_WIDTH, VIEW_HEIGHT);
    assert_eq!(panel.handle_click(0, 0, area), ClickOutcome::Handled);
    let _ = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    assert!(
        !panel.cache.get(inst_seg).unwrap().lines().is_empty(),
        "opening the row paints the instructions"
    );
    assert_eq!(panel.handle_click(0, 0, area), ClickOutcome::Handled);
    let _ = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    assert!(
        panel.cache.get(inst_seg).unwrap().lines().is_empty(),
        "folding the row clears the instructions"
    );
    assert!(
        panel
            .cache
            .get(inst_seg)
            .unwrap()
            .pending_highlight()
            .is_none(),
        "folding drops the highlight the expand asked for"
    );
}

#[test]
fn a_second_cache_drop_keeps_the_first_scroll_anchor() {
    let mut panel = hidden_panel();
    for id in ["t1", "t2", "t3", "t4", "t5", "t6"] {
        panel.tool_start(start(id, "read"));
        panel.tool_done(done(id));
    }
    let _ = render(&mut panel, VIEW_WIDTH, 6);
    panel.scroll_to_top();
    let parked = panel.scroll_pos();
    let _ = render(&mut panel, VIEW_WIDTH, 6);

    panel.tool_pending("t7".into(), "read");
    panel.push(DisplayMessage::new(DisplayRole::User, "next".into()));
    let _ = render(&mut panel, VIEW_WIDTH, 6);
    assert_eq!(
        panel.scroll_pos().seg,
        parked.seg,
        "the second drop must not throw away the anchor the first one saved"
    );
}

#[test]
fn a_snapshot_of_a_folded_call_does_not_rebuild_the_transcript() {
    let mut panel = hidden_panel();
    panel.push(DisplayMessage::new(DisplayRole::User, "go".into()));
    panel.tool_start(start("old", "read"));
    panel.tool_done(done("old"));
    panel.tool_start(start("latest", "read"));
    panel.tool_done(done("latest"));
    let _ = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);
    let before = panel.cache.len();

    panel.tool_snapshot(
        "old",
        BufferSnapshot::from_arc(Arc::new(vec![snap_line("stale")])),
        None,
    );
    assert_eq!(
        panel.cache.len(),
        before,
        "a folded call's snapshot changes nothing on screen"
    );
}

/// A call the current turn never drew a row for has no segment to rewind to.
/// Cutting the cache at its end instead redraws the cluster behind the row
/// that is still on screen.
#[test]
fn a_new_turn_does_not_redraw_a_call_that_never_had_a_row() {
    let mut panel = hidden_panel();
    panel.push(DisplayMessage::new(DisplayRole::User, "go".into()));
    panel.tool_start(start("t1", "read"));
    panel.tool_done(done("t1"));
    panel.tool_start(start("t2", BASH_TOOL_NAME));
    panel.tool_done(done("t2"));
    let _ = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);

    panel.push(DisplayMessage::new(DisplayRole::User, "next".into()));
    let text = buffer_text(&render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT));
    let summaries = text.matches("tool call").count();
    assert_eq!(
        summaries, 1,
        "the folded calls appear once, not behind the old row: {text}"
    );
    assert!(
        panel.cache.find_by_tool_id("t2").is_none(),
        "the old row is gone"
    );
}

/// The blank row in front of a folded call belongs to it. Leaving it makes
/// the rebuild push another, so the summary sits two rows below the user.
#[test]
fn folding_a_lone_call_keeps_a_single_blank_row() {
    let mut panel = hidden_panel();
    panel.push(DisplayMessage::new(DisplayRole::User, "go".into()));
    panel.tool_start(start("t1", "read"));
    panel.tool_done(done("t1"));
    let _ = render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT);

    panel.push(DisplayMessage::new(DisplayRole::User, "next".into()));
    let text = buffer_text(&render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT));
    let gap = text
        .lines()
        .skip_while(|line| !line.contains("go"))
        .skip(1)
        .take_while(|line| line.trim().is_empty())
        .count();
    assert_eq!(
        gap, 1,
        "one blank row between the user and the summary:\n{text}"
    );
}

/// The row a finished call holds stays taken until the next call replaces it.
/// Folding it the moment it ends, then opening a new row for the next call,
/// makes the transcript jump down and back up between the two frames.
#[test]
fn a_finished_call_keeps_its_row_until_the_next_one_lands() {
    let mut panel = hidden_panel();
    panel.push(DisplayMessage::new(DisplayRole::User, "go".into()));
    panel.tool_start(start("t1", BASH_TOOL_NAME));
    let running = buffer_text(&render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT));
    let running_rows = running.lines().filter(|l| !l.trim().is_empty()).count();

    panel.tool_done(done("t1"));
    let finished = buffer_text(&render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT));
    let finished_rows = finished.lines().filter(|l| !l.trim().is_empty()).count();
    assert_eq!(
        finished_rows, running_rows,
        "finishing the call must not shrink the transcript:\n{finished}"
    );

    panel.tool_start(start("t2", BASH_TOOL_NAME));
    let next = buffer_text(&render(&mut panel, VIEW_WIDTH, VIEW_HEIGHT));
    let next_rows = next.lines().filter(|l| !l.trim().is_empty()).count();
    assert_eq!(
        next_rows, running_rows,
        "the next call replaces the finished row instead of stacking:\n{next}"
    );
}
