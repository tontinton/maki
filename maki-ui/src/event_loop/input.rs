//! From an event of the terminal to a message for the app.

use crossterm::event::{
    Event, KeyEvent, KeyEventKind, MouseButton, MouseEvent as CtMouseEvent, MouseEventKind,
};
use maki_lua::Key;

use super::EventLoop;
use super::notify::Focus;
use crate::app::Msg;
use crate::terminal_image;

impl EventLoop<'_> {
    /// Handles one input event plus any leftover produced while coalescing
    /// bursts of scroll/drag events.
    pub(super) fn handle_input(&mut self, raw: Event) {
        let mut pending = Some(raw);
        while let Some(ev) = pending.take() {
            let (msg, leftover) = self.translate(ev);
            if let Some(msg) = msg {
                let actions = self.sessions[self.focused].app.update(msg);
                self.dispatch(self.focused, actions);
            }
            pending = leftover;
        }
    }

    fn translate(&mut self, raw: Event) -> (Option<Msg>, Option<Event>) {
        match raw {
            Event::FocusGained => {
                self.focus.report(Focus::Focused);
                (None, None)
            }
            Event::FocusLost => {
                self.focus.report(Focus::Unfocused);
                (None, None)
            }
            // The one place the host's view of a keypress is normalized, so
            // it can never disagree with the identity a plugin is handed. A
            // key no notation names passes through untouched: nothing to
            // normalize, and `text_buffer` still reads its SUPER bit. Whether
            // Ctrl+H means Backspace depends on the bindings active at the
            // key's turn, so the app settles that before anyone sees the key.
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                self.focus.note_input();
                (
                    Some(Msg::Key(Key::from_event(key).map_or(key, KeyEvent::from))),
                    None,
                )
            }
            Event::Key(_) => (None, None),
            Event::Paste(text) => {
                self.focus.note_input();
                (Some(Msg::Paste(text)), None)
            }
            Event::Mouse(mouse) => {
                self.focus.note_input();
                self.translate_mouse(mouse)
            }
            Event::Resize(..) => {
                terminal_image::invalidate_if_font_changed();
                (None, None)
            }
        }
    }

    fn translate_mouse(&mut self, mouse: CtMouseEvent) -> (Option<Msg>, Option<Event>) {
        match mouse.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let scroll_lines = self.focused_app().ui_config.mouse_scroll_lines;
                let (msg, leftover) = self.aggregate_scroll(mouse, scroll_lines);
                (Some(msg), leftover)
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                let (drag, leftover) = self.coalesce_drag(mouse);
                (Some(Msg::Mouse(drag)), leftover)
            }
            _ => (Some(Msg::Mouse(mouse)), None),
        }
    }

    /// Sums queued scroll events into one delta; the first non-scroll event
    /// drained along the way is returned so it isn't lost.
    fn aggregate_scroll(&self, first: CtMouseEvent, scroll_lines: u32) -> (Msg, Option<Event>) {
        let mut delta = scroll_delta(first.kind, scroll_lines);
        let mut leftover = None;
        while let Some(next) = self.input.try_next() {
            match next {
                Event::Mouse(m)
                    if matches!(
                        m.kind,
                        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                    ) =>
                {
                    delta += scroll_delta(m.kind, scroll_lines);
                }
                other => {
                    leftover = Some(other);
                    break;
                }
            }
        }
        (
            Msg::Scroll {
                column: first.column,
                row: first.row,
                delta,
            },
            leftover,
        )
    }

    /// Keeps only the newest queued drag position; the first non-drag event
    /// drained along the way is returned so it isn't lost.
    fn coalesce_drag(&self, mut latest: CtMouseEvent) -> (CtMouseEvent, Option<Event>) {
        let mut leftover = None;
        while let Some(next) = self.input.try_next() {
            match next {
                Event::Mouse(m) if matches!(m.kind, MouseEventKind::Drag(MouseButton::Left)) => {
                    latest = m;
                }
                other => {
                    leftover = Some(other);
                    break;
                }
            }
        }
        (latest, leftover)
    }
}

fn scroll_delta(kind: MouseEventKind, lines: u32) -> i32 {
    if kind == MouseEventKind::ScrollUp {
        lines as i32
    } else {
        -(lines as i32)
    }
}
