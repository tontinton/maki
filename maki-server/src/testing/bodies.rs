//! The body of a running call under random writes, and what the projection sends
//! its clients of it.

use std::sync::Arc;

use maki_agent::{
    AgentEvent, BufferSnapshot, LineLayout, SharedBuf, SnapshotLine, SnapshotSpan, SpanStyle,
    ToolStartEvent,
};
use maki_lua::styled_line;
use maki_protocol::{CallBody, SessionEvent, SessionTotals};
use proptest::collection::vec;
use proptest::option;
use proptest::prelude::{Just, Strategy, any, prop_oneof};
use proptest::sample::{Index, select};
use proptest::test_runner::{Config, RngSeed, TestRunner};

use crate::projection::{Input, Projection};

const SEED: u64 = 15;
const TOOL: &str = "batch";
const MINTED: &str = "minted";
const STYLE: &str = "dim";
const NOT_JSON: &str = "an event survives its JSON";
/// So few that equal lines meet all the time.
const TEXTS: &[&str] = &["", "a", "b", "- item"];
const MAX_BLOCK: usize = 5;
const MAX_HEAD: usize = 8;
const MAX_COUNT: usize = 9;

/// What a tool or the host does next to a [`LiveBody`].
#[derive(Debug, Clone)]
pub enum BodyEdit {
    /// As `Buf:append` writes, line by line.
    Append(Vec<SnapshotLine>),
    /// As `Buf:set_lines` writes: the whole body again, with `lines` in place
    /// of the `gone` ones from some place on.
    Rewrite {
        at: Index,
        gone: usize,
        lines: Vec<SnapshotLine>,
    },
    Head(usize),
    /// A body that comes beside the buffer, as with the result of a call.
    Reply {
        lines: Vec<SnapshotLine>,
    },
    /// The host looks at the buffer.
    Look,
}

/// A runner that tries the same edits each time.
pub fn body_runner(cases: u32) -> TestRunner {
    TestRunner::new(Config {
        cases,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(SEED),
        ..Config::default()
    })
}

pub fn body_edit() -> impl Strategy<Value = BodyEdit> {
    let gone = prop_oneof![9 => 0..MAX_BLOCK, 1 => Just(usize::MAX)];
    let rewrite = (any::<Index>(), gone, block()).prop_map(|(at, gone, lines)| BodyEdit::Rewrite {
        at,
        gone,
        lines,
    });
    prop_oneof![
        3 => block().prop_map(BodyEdit::Append),
        6 => rewrite,
        1 => (0..MAX_HEAD).prop_map(BodyEdit::Head),
        1 => block().prop_map(|lines| BodyEdit::Reply { lines }),
        8 => Just(BodyEdit::Look),
    ]
}

/// Loose lines, or a whole document whose marker counts it right.
fn block() -> impl Strategy<Value = Vec<SnapshotLine>> {
    let document = vec(select(TEXTS), 1..MAX_BLOCK).prop_map(|texts| {
        let mut lines: Vec<_> = texts.into_iter().map(plain).collect();
        lines[0].layout = Some(LineLayout::Markdown {
            lines: lines.len(),
            max_width: None,
        });
        lines
    });
    prop_oneof![vec(line(), 0..MAX_BLOCK), document]
}

fn line() -> impl Strategy<Value = SnapshotLine> {
    let layout = prop_oneof![
        (0..MAX_COUNT, option::of(any::<u16>()))
            .prop_map(|(lines, max_width)| LineLayout::Markdown { lines, max_width }),
        (0..MAX_COUNT, 0..MAX_COUNT, any::<bool>()).prop_map(|(lines, max_lines, tail)| {
            LineLayout::Fold {
                lines,
                max_lines,
                open_lines: None,
                tail,
                dropped: 0,
            }
        }),
        (0..MAX_COUNT, any::<bool>()).prop_map(|(tail, flush)| LineLayout::Row { tail, flush }),
    ];
    let styled = |text: &str| {
        SnapshotLine::from(vec![SnapshotSpan {
            text: text.into(),
            style: SpanStyle::Named(STYLE.into()),
        }])
    };
    prop_oneof![
        6 => select(TEXTS).prop_map(plain),
        1 => select(TEXTS).prop_map(styled),
        2 => (select(TEXTS), layout).prop_map(|(text, layout)| SnapshotLine {
            layout: Some(layout),
            ..plain(text)
        }),
    ]
}

fn plain(text: &str) -> SnapshotLine {
    SnapshotLine::plain(text.into())
}

/// A running call on a real projection, and the buffer its tool writes to.
pub struct LiveBody {
    call: String,
    projection: Projection<fn() -> String>,
    buf: Arc<SharedBuf>,
    /// Whether the buffer changed since the host last looked.
    written: bool,
    told: Option<CallBody>,
}

impl LiveBody {
    /// The call, with the events that start it.
    pub fn start(call: &str) -> (Self, Vec<SessionEvent>) {
        let buf = Arc::new(SharedBuf::default());
        let mut live = Self {
            call: call.to_owned(),
            projection: Projection::new(|| MINTED.to_owned(), SessionTotals::default()),
            buf: Arc::clone(&buf),
            written: false,
            told: None,
        };
        let start = AgentEvent::ToolStart(Box::new(ToolStartEvent {
            id: call.to_owned(),
            tool: Arc::from(TOOL),
            summary: String::new(),
            render_header: None,
            annotation: None,
            input: None,
            raw_input: None,
            compact_header: None,
        }));
        let mut events = live.agent(start);
        events.extend(live.agent(AgentEvent::LiveToolBuf {
            id: call.to_owned(),
            body: buf,
        }));
        (live, events)
    }

    /// The body as the host last told it, which every client must have. `None`
    /// until it told one.
    pub fn told(&self) -> Option<&CallBody> {
        self.told.as_ref()
    }

    /// Makes `edit`, and returns what the host tells of it, read back from its
    /// JSON.
    pub fn edit(&mut self, edit: BodyEdit) -> Vec<SessionEvent> {
        match edit {
            BodyEdit::Append(lines) => {
                self.written |= !lines.is_empty();
                for line in lines {
                    self.buf.append(line);
                }
                Vec::new()
            }
            BodyEdit::Rewrite { at, gone, lines } => {
                let BufferSnapshot { lines: old, head } = self.buf.take();
                let mut all = Vec::clone(&old);
                let start = at.index(all.len() + 1);
                let end = start.saturating_add(gone).min(all.len());
                all.splice(start..end, lines);
                self.set(all, head);
                Vec::new()
            }
            BodyEdit::Head(head) => {
                let lines = self.buf.read();
                self.set(Vec::clone(&lines), head);
                Vec::new()
            }
            BodyEdit::Reply { lines } => {
                self.written = false;
                let snapshot = BufferSnapshot::from_arc(Arc::new(lines));
                self.told = Some(body_of(&snapshot));
                self.agent(AgentEvent::ToolSnapshot {
                    id: self.call.clone(),
                    snapshot,
                    theme_gen: None,
                })
            }
            BodyEdit::Look => {
                if self.written {
                    self.written = false;
                    self.told = Some(body_of(&self.buf.take()));
                }
                let told = self.projection.sample();
                told.into_iter()
                    .map(|told| over_json(&told.event))
                    .collect()
            }
        }
    }

    fn set(&mut self, lines: Vec<SnapshotLine>, head: usize) {
        self.written = true;
        self.buf.set_lines_with_head(lines, head);
    }

    fn agent(&mut self, event: AgentEvent) -> Vec<SessionEvent> {
        let told = self.projection.project(Input::Agent {
            event,
            subagent: None,
            at: 0,
        });
        told.into_iter()
            .map(|told| over_json(&told.event))
            .collect()
    }
}

fn body_of(snapshot: &BufferSnapshot) -> CallBody {
    CallBody {
        head: u32::try_from(snapshot.head).unwrap_or(u32::MAX),
        lines: snapshot.lines.iter().map(styled_line).collect(),
    }
}

fn over_json(event: &SessionEvent) -> SessionEvent {
    let json = serde_json::to_string(event).expect(NOT_JSON);
    serde_json::from_str(&json).expect(NOT_JSON)
}
