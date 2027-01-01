//! Frame-time and input-to-next-paint percentiles for the UI loop's steady
//! state.
//!
//! The workload is a loaded transcript plus a live full-thinking stream
//! (`thinking_lines = -1`), the shape that leaves render work with no
//! headroom: pointer motion, a status-plugin heartbeat, and a new flushed
//! message all land on frames that already have to draw the stream.

use std::hint::black_box;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use maki_config::{ThinkingLines, UiConfig};
use maki_storage::StateDir;
use maki_ui::app::{App, Msg};
use maki_ui::bench_support::{self, SeedRole};
use maki_ui::repaint::{Dirty, FRAME_BUDGET};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use tempfile::TempDir;
use tokio::runtime::Runtime;

const NO_RUNTIME: &str = "tokio runtime for the app's storage writer";

static RUNTIME: LazyLock<Runtime> = LazyLock::new(|| Runtime::new().expect(NO_RUNTIME));

const WIDTH: u16 = 120;
const HEIGHT: u16 = 40;
const HISTORY_MESSAGES: usize = 400;
const HISTORY_CHARS_PER_MESSAGE: usize = 4_000;
const STREAM_CHUNKS: usize = 16;
const STREAM_CHUNK_CHARS: usize = 16 * 1024;
const DEEP_THINKING_CHARS: usize = 4_000_000;
const POINTER_EVENTS: usize = 60;
const POINTER_INTERVAL: Duration = Duration::from_millis(2);
const HEARTBEATS: usize = 20;
const INPUT_SAMPLES: usize = 24;
const INPUT_INTERVAL: Duration = Duration::from_millis(20);
const FLUSH_CHUNK_CHARS: usize = 128;
const PERCENTILES: [f64; 5] = [0.5, 0.9, 0.95, 0.99, 1.0];

struct Workspace {
    app: App,
    terminal: Terminal<TestBackend>,
    _storage: TempDir,
}

impl Workspace {
    fn new(ui_config: UiConfig) -> Self {
        let storage = TempDir::new().unwrap();
        let mut app = {
            let _runtime = LazyLock::force(&RUNTIME).enter();
            bench_support::app_with_config(
                StateDir::from_path(storage.path().to_path_buf()),
                ui_config,
            )
        };
        let mut rows: Vec<(SeedRole, String)> = (0..HISTORY_MESSAGES)
            .map(|i| {
                let role = match i % 3 {
                    0 => SeedRole::User,
                    1 => SeedRole::Assistant,
                    _ => SeedRole::Thinking,
                };
                (role, history_message(i))
            })
            .collect();
        rows.push((SeedRole::Thinking, deep_thinking()));
        bench_support::seed_history(&mut app, rows);
        let mut terminal = Terminal::new(TestBackend::new(WIDTH, HEIGHT)).unwrap();
        let start = Instant::now();
        terminal
            .draw(|frame| {
                black_box(app.view(frame));
            })
            .unwrap();
        let mut ws = Self {
            app,
            terminal,
            _storage: storage,
        };
        while bench_support::pending_text_renders(&ws.app) > 0 {
            let _ = ws.app.tick();
            std::thread::sleep(Duration::from_millis(1));
        }
        ws.settle_pending();
        eprintln!(
            "history setup and first frame: {:.1} ms",
            start.elapsed().as_secs_f64() * 1e3
        );
        ws
    }

    fn settle_pending(&mut self) {
        while bench_support::pending_text_renders(&self.app) > 0 {
            let _ = self.app.tick();
            std::thread::sleep(Duration::from_millis(1));
        }
        let _ = self.frame_work();
    }

    /// One frame's full UI-thread work, without waiting for the frame budget.
    fn frame_work(&mut self) -> Duration {
        let start = Instant::now();
        let _ = self.app.tick();
        self.terminal
            .draw(|frame| {
                black_box(self.app.view(frame));
            })
            .unwrap();
        start.elapsed()
    }

    fn stream_thinking(&mut self) {
        for i in 0..STREAM_CHUNKS {
            let chunk = thinking_chunk(i);
            let _ = bench_support::agent_event(
                &mut self.app,
                maki_agent::AgentEvent::ThinkingDelta { text: chunk },
            );
        }
    }

    fn flush_streamed_thinking(&mut self) {
        let _ = bench_support::agent_event(
            &mut self.app,
            maki_agent::AgentEvent::TextDelta {
                text: "final answer".repeat(FLUSH_CHUNK_CHARS / 12),
            },
        );
    }
}

fn deep_thinking() -> String {
    let mut text = String::with_capacity(DEEP_THINKING_CHARS + 64);
    let mut line = 0;
    while text.len() < DEEP_THINKING_CHARS {
        match line % 4 {
            0 => text.push_str("a long reasoning line with **bold** and `code` to render\n"),
            1 => text.push_str("- a list item in the reasoning\n"),
            2 => text.push('\n'),
            _ => text.push_str("plain thinking prose that keeps a full transcript heavy\n"),
        }
        line += 1;
    }
    text
}

fn history_message(i: usize) -> String {
    let mut text = String::with_capacity(HISTORY_CHARS_PER_MESSAGE + 64);
    let mut written = 0;
    while written + 64 < HISTORY_CHARS_PER_MESSAGE {
        if i.is_multiple_of(7) && written == 0 {
            text.push_str("## Notes\n\n");
            written += 10;
        }
        for n in 0..4 {
            let line = format!("message {i:04} line {n:02} lorem ipsum dolor sit amet\n");
            text.push_str(&line);
            written += line.len();
        }
        text.push('\n');
        written += 1;
    }
    text
}

fn thinking_chunk(i: usize) -> String {
    let mut text = String::with_capacity(STREAM_CHUNK_CHARS + 64);
    let mut line = 0;
    while text.len() < STREAM_CHUNK_CHARS {
        let kind = i.wrapping_add(line) % 5;
        match kind {
            0 => text.push_str(&format!(
                "thinking {i} step {line}: checking the solver path\n"
            )),
            1 => text.push_str("some **bold** and `code` inline reasoning here\n"),
            2 => text.push_str("- a list item that is a little longer than the others\n"),
            3 => text.push('\n'),
            _ => text.push_str("plain reasoning text without much markup at all\n"),
        }
        line += 1;
    }
    text
}

fn percentiles(mut samples: Vec<Duration>) -> Vec<(f64, f64)> {
    if samples.is_empty() {
        return vec![];
    }
    samples.sort();
    PERCENTILES
        .iter()
        .map(|&p| {
            let idx = ((samples.len() as f64 * p).ceil() as usize)
                .saturating_sub(1)
                .min(samples.len() - 1);
            (p, samples[idx].as_secs_f64() * 1e3)
        })
        .collect()
}

fn report(name: &str, samples: Vec<Duration>) {
    let count = samples.len();
    let line = percentiles(samples)
        .into_iter()
        .map(|(p, ms)| format!("p{:.0}={ms:.2}ms", p * 100.0))
        .collect::<Vec<_>>()
        .join(" ");
    eprintln!("{name} (n={count}): {line}");
}

fn moved_event(column: u16, row: u16) -> MouseEvent {
    MouseEvent {
        kind: MouseEventKind::Moved,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    }
}

fn click_event(column: u16, row: u16) -> MouseEvent {
    MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column,
        row,
        modifiers: KeyModifiers::NONE,
    }
}

fn key_event() -> KeyEvent {
    KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE)
}

fn to_msg(event: Event) -> Option<Msg> {
    match event {
        Event::Mouse(mouse) => Some(Msg::Mouse(mouse)),
        Event::Key(key) if key.kind == KeyEventKind::Press => Some(Msg::Key(key)),
        Event::Paste(text) => Some(Msg::Paste(text)),
        _ => None,
    }
}

/// Wall-clock loop: drivers deliver events on their intervals, the input layer
/// filters no-ops, the loop paints only when dirty and past the frame budget.
/// Returns per-paint frame times and each input's arrival-to-paint latency.
fn run_script(ws: &mut Workspace, script: Vec<(Instant, Event)>) -> (Vec<Duration>, Vec<Duration>) {
    let budget = FRAME_BUDGET;
    let mut last_paint: Option<Instant> = None;
    let mut frames = Vec::new();
    let mut latencies = Vec::new();
    let mut pending_inputs: Vec<Instant> = Vec::new();
    let mut dirty = Dirty::NO;

    for (arrival, event) in script {
        let now = Instant::now();
        if arrival > now {
            std::thread::sleep(arrival - now);
        }
        if bench_support::drops_input_event(&event) {
            continue;
        }
        let Some(msg) = to_msg(event) else {
            continue;
        };
        pending_inputs.push(Instant::now());
        dirty |= bench_support::dispatch_msg(&mut ws.app, msg);
        if dirty != Dirty::YES {
            continue;
        }
        let now = Instant::now();
        let due = last_paint.map_or(now, |at| at + budget);
        if due > now {
            std::thread::sleep(due - now);
        }
        let frame = ws.frame_work();
        last_paint = Some(Instant::now());
        frames.push(frame);
        let painted = Instant::now();
        for input in pending_inputs.drain(..) {
            latencies.push(painted.saturating_duration_since(input));
        }
        dirty = Dirty::NO;
    }
    if dirty == Dirty::YES {
        let frame = ws.frame_work();
        frames.push(frame);
        let painted = Instant::now();
        for input in pending_inputs.drain(..) {
            latencies.push(painted.saturating_duration_since(input));
        }
    }
    (frames, latencies)
}

fn main() {
    let config = UiConfig {
        thinking_lines: ThinkingLines::Never,
        splash_animation: false,
        ..UiConfig::default()
    };

    let mut idle = Workspace::new(config.clone());
    let samples: Vec<_> = (0..30).map(|_| idle.frame_work()).collect();
    report("idle frame", samples);

    let mut streaming = Workspace::new(config.clone());
    streaming.stream_thinking();
    let _ = streaming.frame_work();
    let samples: Vec<_> = (0..STREAM_CHUNKS)
        .map(|_| {
            let _ = bench_support::agent_event(
                &mut streaming.app,
                maki_agent::AgentEvent::ThinkingDelta {
                    text: "a new line of streaming thought arrives now\n".to_owned(),
                },
            );
            streaming.frame_work()
        })
        .collect();
    report("streaming frame", samples);

    let mut pointer = Workspace::new(config.clone());
    pointer.stream_thinking();
    let _ = pointer.frame_work();
    let start = Instant::now();
    let script = (0..POINTER_EVENTS)
        .map(|i| {
            (
                start + POINTER_INTERVAL * i as u32,
                Event::Mouse(moved_event((i % WIDTH as usize) as u16, 5)),
            )
        })
        .collect();
    let (frames, latencies) = run_script(&mut pointer, script);
    eprintln!("pointer-move frames: {}", frames.len());
    report("pointer-move repaint", frames);
    report("pointer-move input-to-paint", latencies);

    let mut heartbeat = Workspace::new(config.clone());
    heartbeat.stream_thinking();
    let _ = heartbeat.frame_work();
    let mut frames = Vec::new();
    for _ in 0..HEARTBEATS {
        let dirty = bench_support::noop_wake_dirty(&mut heartbeat.app);
        if dirty == Dirty::YES {
            frames.push(heartbeat.frame_work());
        } else {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    eprintln!("heartbeat frames: {}", frames.len());
    report("heartbeat repaint", frames);

    let mut flush = Workspace::new(config.clone());
    flush.stream_thinking();
    let _ = flush.frame_work();
    flush.flush_streamed_thinking();
    let samples: Vec<_> = (0..5)
        .map(|_| {
            let frame = flush.frame_work();
            let _ = bench_support::agent_event(
                &mut flush.app,
                maki_agent::AgentEvent::TextDelta {
                    text: "another chunk of the answer\n".to_owned(),
                },
            );
            frame
        })
        .collect();
    report("flush frame", samples);

    let mut input = Workspace::new(config.clone());
    input.stream_thinking();
    let _ = input.frame_work();
    let start = Instant::now();
    let script = (0..INPUT_SAMPLES)
        .map(|i| {
            let event = if i % 2 == 0 {
                Event::Mouse(click_event(4, 4))
            } else {
                Event::Key(key_event())
            };
            (start + INPUT_INTERVAL * i as u32, event)
        })
        .collect();
    let (frames, latencies) = run_script(&mut input, script);
    eprintln!("input frames: {}", frames.len());
    report("input frame", frames);
    report("input-to-next-paint", latencies);
}
