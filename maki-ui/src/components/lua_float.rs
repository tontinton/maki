use std::borrow::Cow;
use std::ops::Range;
use std::sync::Arc;

use crossterm::event::KeyEvent;
use maki_agent::{SnapshotLine, SnapshotSpan, SpanStyle};
use maki_lua::{Anchor, Axis, Border, Documents, FloatConfig, InputMode, Key, Split, TitlePos};
use ratatui::Frame;
use ratatui::layout::{HorizontalAlignment, Position, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph};
use unicode_width::UnicodeWidthStr;

use crate::animation::{animation_elapsed_ms, spinner_str};
use crate::components::split_layout::SplitReq;
use crate::components::{
    Caret, Overlay, hint_footer, painted_caret, painted_width,
    scrollbar::{ScrollOwner, render_vertical_scrollbar},
    tool_display::{SPINNER_STYLE_NAME, SPINNER_STYLE_PREFIX, resolve_span_style},
};
use crate::repaint::{Cadence, Dirty};
use crate::theme;

/// Blank rows kept between two windows of the same stack.
const STACK_GAP: u16 = 1;
/// Cells a border takes from a row, one at each end.
const BORDER_CELLS: u16 = 2;
/// Plugins paint their caret with this span style.
pub(crate) const CURSOR_STYLE_NAME: &str = "cursor";

/// What the user did in a window, for the plugin that opened it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FloatEvent {
    Key(Key),
    Paste(String),
    /// The cells inside its border, as the last frame drew it.
    Resize {
        width: u16,
        height: u16,
    },
    Close,
}

/// A key a window takes.
#[derive(Clone, Copy)]
pub(crate) struct Claim {
    pub key: Key,
    /// `None` in any.
    pub mode: Option<InputMode>,
}

impl Claim {
    fn is_of(&self, key: Key, mode: InputMode) -> bool {
        self.key == key && self.mode.is_none_or(|it| it == mode)
    }
}

/// A top band, a bottom band, and the scrollable middle. When the window is too
/// short for both bands the bottom wins, so footers like keybind hints survive
/// even when the header gets squeezed out.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct Layout {
    reserved_top: usize,
    reserved_bot: usize,
    scrollable: usize,
}

impl Layout {
    fn new(reserved_top: usize, reserved_bottom: usize, line_count: usize) -> Self {
        let reserved_bot = reserved_bottom.min(line_count);
        let reserved_top = reserved_top.min(line_count - reserved_bot);
        Self {
            reserved_top,
            reserved_bot,
            scrollable: line_count - reserved_top - reserved_bot,
        }
    }

    fn max_offset(self, viewport_h: u16) -> usize {
        self.scrollable.saturating_sub(viewport_h as usize)
    }
}

/// How the rows of a window came out of its buffer, for one whose lines ask for
/// a layout. The plugin names lines of the buffer, as it cannot know the rows.
struct RowMap {
    lines: Arc<Vec<SnapshotLine>>,
    /// The line each row came from.
    sources: Vec<usize>,
}

impl RowMap {
    /// The rows {line} drew. One inside a document has none of its own, so it
    /// stands for the document.
    fn rows(&self, line: usize) -> Range<usize> {
        let drawn = self.sources.iter().filter(|&&source| source <= line).max();
        let Some(start) = drawn.and_then(|line| self.sources.iter().position(|s| s == line)) else {
            return 0..0;
        };
        let line = self.sources[start];
        let rows = self.sources[start..].iter().take_while(|&&s| s == line);
        start..start + rows.count()
    }

    /// The rows of the first {top} lines and of the last {bottom} ones.
    fn reserved(&self, top: usize, bottom: usize) -> (usize, usize) {
        let rows = self.sources.len();
        let bottom = self.lines.len().saturating_sub(bottom);
        let below_top = self.sources.iter().position(|&line| line >= top);
        let above_bottom = self.sources.iter().rposition(|&line| line < bottom);
        (
            below_top.unwrap_or(rows),
            rows - above_bottom.map_or(0, |row| row + 1),
        )
    }
}

/// A floating window managed by lua.
///
/// Every public method leaves these promises intact:
///
/// 1. `cursor` is a line of the buffer, and in bounds while there are any.
/// 2. `scroll_offset` stays at or below `layout().max_offset(viewport_h)`.
/// 3. [`set_cursor`] and [`bring_cursor_into_view`] place the cursor inside
///    the visible band whenever there is anything to scroll.
/// 4. [`refresh_layout`] only ever clamps the offset down to fit. It never
///    drags it back toward the cursor, which is the bug that ate wheel input
///    on every frame.
struct FloatWindow {
    id: u32,
    config: FloatConfig,
    /// What it takes without focus, see [`FloatManager::take_claimed`].
    keys: Vec<Claim>,
    scroll_offset: usize,
    /// The rows it shows, which are the lines of the plugin without a `row_map`.
    cached_lines: Arc<Vec<SnapshotLine>>,
    row_map: Option<RowMap>,
    documents: Documents,
    /// The one `documents` was last laid out for, since code carries its colors.
    theme_generation: u64,
    /// Locked at the last render. Only [`refresh_layout`] writes here, so
    /// scroll math stays consistent between frames.
    viewport_h: u16,
    last_content: Rect,
    cursor: usize,
    /// Whether the window asked for focus when it opened. A window that did
    /// not is never handed focus later either: it is up while the user types
    /// somewhere else, and focusing it would turn it into a key sink.
    opened_focused: bool,
    /// Set by [`render_window`] while the frame paints this window into a
    /// rect with cells in it, and moved to `on_screen` when the frame ends.
    painting: bool,
    /// Whether the last frame really put this window on screen, `None` until
    /// a frame has ended since it opened or was last shown. `config.visible` is the
    /// plugin's own switch and says nothing about geometry: a plugin-supplied
    /// width or height of zero paints nothing, and a claim on a window nobody
    /// can see is a key taken from the user with no footer to tell them where
    /// it went.
    on_screen: Option<bool>,
}

impl FloatWindow {
    fn needs_input(&self) -> bool {
        self.config.visible && self.config.needs_input
    }

    /// In rows.
    fn layout(&self) -> Layout {
        let (top, bottom) = (self.config.reserved_top, self.config.reserved_bottom);
        let (top, bottom) = self
            .row_map
            .as_ref()
            .map_or((top, bottom), |map| map.reserved(top, bottom));
        Layout::new(top, bottom, self.cached_lines.len())
    }

    fn cursor_rows(&self) -> Range<usize> {
        self.row_map
            .as_ref()
            .map_or(self.cursor..self.cursor + 1, |map| map.rows(self.cursor))
    }

    fn show(&mut self, lines: Arc<Vec<SnapshotLine>>) {
        self.row_map = None;
        self.cached_lines = lines;
        self.lay_out();
    }

    /// Lines that need a width get the window's, again after each resize.
    fn lay_out(&mut self) {
        let lines = self
            .row_map
            .take()
            .map_or_else(|| Arc::clone(&self.cached_lines), |map| map.lines);
        if let Some(drawn) = self.documents.lay_out(&lines, self.last_content.width) {
            let sources = drawn.sources;
            self.cached_lines = Arc::new(drawn.lines.into_iter().map(Cow::into_owned).collect());
            self.row_map = Some(RowMap { lines, sources });
        }
    }

    /// Positive `delta` scrolls up (closer to the top of the buffer, smaller
    /// `scroll_offset`), negative scrolls down. The cursor is left alone on
    /// purpose so the user can scroll past it and scroll back.
    fn scroll_by(&mut self, delta: i32) {
        let max_offset = self.layout().max_offset(self.viewport_h);
        if delta >= 0 {
            self.scroll_offset = self.scroll_offset.saturating_sub(delta as usize);
        } else {
            self.scroll_offset =
                (self.scroll_offset + delta.unsigned_abs() as usize).min(max_offset);
        }
    }

    fn scroll_to(&mut self, offset: usize) {
        self.scroll_offset = offset.min(self.layout().max_offset(self.viewport_h));
    }

    fn set_cursor(&mut self, line: usize) {
        self.cursor = line;
        self.bring_cursor_into_view();
    }

    /// Called once per frame from the render path. Only shrinks the offset
    /// when it falls off the end, never nudges it toward the cursor. That
    /// restraint is what keeps mouse wheel scroll from snapping back.
    fn refresh_layout(&mut self, viewport_h: u16) -> Layout {
        self.viewport_h = viewport_h;
        let layout = self.layout();
        let max_offset = layout.max_offset(viewport_h);
        if self.scroll_offset > max_offset {
            self.scroll_offset = max_offset;
        }
        layout
    }

    /// Pulls the cursor into the scrollable band and then slides the offset
    /// to follow it. Use this after the cursor moves or the buffer changes,
    /// never on a plain redraw.
    fn bring_cursor_into_view(&mut self) {
        let lines = Layout::new(
            self.config.reserved_top,
            self.config.reserved_bottom,
            self.row_map
                .as_ref()
                .map_or(self.cached_lines.len(), |map| map.lines.len()),
        );
        let effective_cursor = self.cursor.saturating_sub(lines.reserved_top);
        self.cursor = effective_cursor.min(lines.scrollable.saturating_sub(1)) + lines.reserved_top;
        let layout = self.layout();
        let rows = self.cursor_rows();
        // The first row goes last, so it wins where the line is taller than the
        // window.
        for row in [rows.end.saturating_sub(1), rows.start] {
            self.scroll_offset = adjust_scroll(
                row.saturating_sub(layout.reserved_top),
                self.scroll_offset,
                layout.scrollable,
                self.viewport_h,
            );
        }
    }
}

pub(crate) struct FloatManager {
    windows: Vec<FloatWindow>,
    focused_id: Option<u32>,
    focused_rect: Option<Rect>,
    /// Where the focused window painted its caret on the last frame.
    focused_caret: Option<Position>,
    /// This frame's, swapped in by [`Self::view`] the way `painting` becomes
    /// `on_screen`, so a window that stops painting a caret leaves none behind.
    painting_caret: Option<Position>,
    next_id: u32,
    /// How many times a window started waiting on the user, by opening,
    /// showing or being reconfigured to need input.
    prompts_opened: u64,
    /// By the id of the window, oldest first, see [`Self::take_events`].
    events: Vec<(u32, FloatEvent)>,
}

impl FloatManager {
    pub fn new() -> Self {
        Self {
            windows: Vec::new(),
            focused_id: None,
            focused_rect: None,
            focused_caret: None,
            painting_caret: None,
            next_id: 0,
            prompts_opened: 0,
            events: Vec::new(),
        }
    }

    pub fn prompts_opened(&self) -> u64 {
        self.prompts_opened
    }

    pub fn focused_id(&self) -> Option<u32> {
        self.focused_id
    }

    pub fn focused_caret(&self) -> Option<Position> {
        self.focused_caret
    }

    /// The windows this frame lays out. A hidden one takes no cells and is
    /// never painted, so `on_screen` clears at the end of the frame and its
    /// keys stop being claimed too.
    ///
    /// Ticks, events and what a plugin changes do not go through here. It can keep
    /// working on a window nobody can see.
    ///
    /// Every layout pass should use this. When each pass checked `visible` on
    /// its own, two of them forgot and a hidden split kept its cells.
    fn laid_out(&self) -> impl Iterator<Item = (usize, &FloatWindow)> {
        self.windows
            .iter()
            .enumerate()
            .filter(|(_, w)| w.config.visible)
    }

    fn split_window_idx(&self, dir: Split) -> Option<usize> {
        self.laid_out()
            .find(|(_, w)| w.config.split == dir)
            .map(|(i, _)| i)
    }

    /// The one path windows take to leave the manager. Routing every removal
    /// here is what keeps the close event, the window list, and `focused_id`
    /// from ever drifting apart.
    ///
    /// Focus given up by a closing window goes to the topmost window that
    /// asked for focus when it opened, and to nothing if there is none. A
    /// window opened `focus = false` is up while the user works somewhere
    /// else: handing it the keyboard would turn a popup that takes five keys
    /// into one that takes every key and drops the rest.
    fn remove_windows(&mut self, should_remove: impl Fn(&FloatWindow) -> bool) {
        let focus_lost = self
            .focused_id
            .and_then(|fid| self.windows.iter().find(|w| w.id == fid))
            .is_some_and(&should_remove);

        let events = &mut self.events;
        self.windows.retain(|w| {
            let remove = should_remove(w);
            if remove {
                events.push((w.id, FloatEvent::Close));
            }
            !remove
        });

        if focus_lost {
            self.focused_id = self
                .windows
                .iter()
                .rev()
                .find(|w| w.opened_focused && w.config.split != Split::Panel)
                .map(|w| w.id);
            self.focused_rect = None;
        }
    }

    /// {keys} are what it takes without {focus}, and else only say what does something there,
    /// see [`Self::focused_claims`]. Returns the id that everything else here
    /// knows it by.
    pub fn open(
        &mut self,
        config: FloatConfig,
        lines: Vec<SnapshotLine>,
        keys: Vec<Claim>,
        focus: bool,
    ) -> u32 {
        let id = self.next_id;
        self.next_id += 1;

        // One split per direction, so evicting the old same-direction window
        // goes through the same removal path that guarantees it hears its close.
        if config.split != Split::None && config.split != Split::Panel {
            let dir = config.split;
            self.remove_windows(|w| w.config.split == dir);
        }

        let win = FloatWindow {
            id,
            config,
            keys,
            scroll_offset: 0,
            cached_lines: Arc::new(lines),
            row_map: None,
            documents: Documents::default(),
            theme_generation: theme::generation(),
            viewport_h: 1,
            last_content: Rect::default(),
            cursor: 0,
            opened_focused: focus,
            painting: false,
            on_screen: None,
        };
        self.prompts_opened += u64::from(win.needs_input());

        self.windows.push(win);
        self.windows.sort_by_key(|w| w.config.zindex);

        if focus {
            self.focused_id = Some(id);
        }
        id
    }

    fn window_mut(&mut self, id: u32) -> Option<&mut FloatWindow> {
        self.windows.iter_mut().find(|w| w.id == id)
    }

    /// Lines come ahead of a cursor on one of them, see [`Self::put_cursor`].
    pub fn show(&mut self, id: u32, lines: Vec<SnapshotLine>) {
        if let Some(win) = self.window_mut(id) {
            win.show(Arc::new(lines));
            win.bring_cursor_into_view();
        }
    }

    pub fn set_keys(&mut self, id: u32, keys: Vec<Claim>) {
        if let Some(win) = self.window_mut(id) {
            win.keys = keys;
        }
    }

    /// Clamps to the lines the window has by now.
    pub fn put_cursor(&mut self, id: u32, line: usize) {
        if let Some(win) = self.window_mut(id) {
            win.set_cursor(line);
        }
    }

    /// All of {config} but what a window keeps from its opening.
    ///
    /// The list is sorted again, because z-order is what decides both who is drawn in
    /// front and who answers a claimed key: a window raised over another and left where it
    /// was opened would be drawn in front while the one underneath went on taking the key.
    /// The sort is stable, so windows sharing a `zindex` keep open order.
    pub fn configure(&mut self, id: u32, config: FloatConfig) {
        let Some(win) = self.window_mut(id) else {
            return;
        };
        let needed_input = win.needs_input();
        if config.visible && !win.config.visible {
            win.on_screen = None;
        }
        win.config = FloatConfig {
            stack: win.config.stack,
            reserved_bottom: win.config.reserved_bottom,
            ..config
        };
        let starts_waiting = !needed_input && win.needs_input();
        self.prompts_opened += u64::from(starts_waiting);
        self.windows.sort_by_key(|w| w.config.zindex);
    }

    pub fn has(&self, id: u32) -> bool {
        self.windows.iter().any(|w| w.id == id)
    }

    pub fn close(&mut self, id: u32) {
        self.remove_windows(|w| w.id == id);
    }

    /// What the user did since the last look, a window that is gone included.
    pub fn take_events(&mut self) -> Vec<(u32, FloatEvent)> {
        std::mem::take(&mut self.events)
    }

    /// Takes in the colors that came for code in a window.
    pub fn tick(&mut self) -> Dirty {
        let mut dirty = Dirty::NO;
        for win in &mut self.windows {
            if win.documents.poll() {
                win.lay_out();
                dirty = Dirty::YES;
            }
        }
        dirty
    }

    /// Float snapshots bake spinner spans at render time, so an open float has
    /// to keep painting for plugin spinners to turn.
    pub fn cadence(&self) -> Cadence {
        Cadence::when(self.is_open(), Cadence::SPINNER)
    }

    /// Whether a window on screen is waiting on the user. It checks `visible`
    /// itself instead of using [`Self::laid_out`], because this is about who
    /// can answer, not about layout. Nobody can answer a window they cannot see.
    pub fn needs_input(&self) -> bool {
        self.windows.iter().any(FloatWindow::needs_input)
    }

    /// The focused window is handed every key the app routes to it: it is the
    /// thing the user is looking at and typing into. The app decides which
    /// overlays answer first: an alert always does, the bottom panel prompts
    /// do for a focused split, and a permission prompt keeps `<C-c>` even
    /// under a focused float.
    ///
    /// A press no notation names, like `Super+Enter`, is still spent here with
    /// nothing sent. Letting it through would run a built-in binding on the
    /// chat hidden behind the window.
    pub fn handle_focused_key(&mut self, key: KeyEvent) -> bool {
        let Some(id) = self.focused().map(|w| w.id) else {
            return false;
        };
        let key = Key::from_event(key).map(FloatEvent::Key);
        self.events.extend(key.map(|key| (id, key)));
        true
    }

    fn focused(&self) -> Option<&FloatWindow> {
        let fid = self.focused_id?;
        self.windows.iter().find(|w| w.id == fid)
    }

    /// Whether the focused window is visible and the last frame painted it,
    /// or no frame has had the chance to yet. `win:hide()` and
    /// `visible = false` keep the focus, so focus alone would let a window
    /// nobody can see eat the keys meant for a prompt on screen.
    pub fn focused_on_screen(&self) -> bool {
        self.focused()
            .is_some_and(|w| w.config.visible && w.on_screen != Some(false))
    }

    /// Hands {pressed} to the front window that takes {key} in {mode}, and
    /// returns its id. A claimed key is consumed here and never also reaches the chat input
    /// under it, a global binding, or a built-in key.
    ///
    /// Nothing has to be released. The claim list lives on the window, so it
    /// goes when the window does, through the one removal path, and a list can
    /// never outlive what the user can see.
    pub fn take_claimed(&mut self, key: Key, mode: InputMode, pressed: FloatEvent) -> Option<u32> {
        let id = self.claimant(key, mode)?.id;
        self.events.push((id, pressed));
        Some(id)
    }

    /// Whether [`Self::take_claimed`] would take {key}, without sending it.
    pub fn claims(&self, key: Key, mode: InputMode) -> bool {
        self.claimant(key, mode).is_some()
    }

    /// Whether a plugin bound {key} for the focused window, which gets it either way.
    pub fn focused_claims(&self, key: Key) -> bool {
        let focused = self.focused();
        focused.is_some_and(|w| w.keys.iter().any(|it| it.is_of(key, InputMode::Normal)))
    }

    /// Front first, so a popup opened over another popup gets the key.
    /// `windows` is sorted by `zindex`, which is why this walks it backwards.
    ///
    /// Being on screen is the whole gate, and it means the last frame painted
    /// this window into a rect with cells in it. A window sized to nothing, one
    /// that has not painted yet and a float the plugin hid all paint nothing,
    /// so none of them takes a key. Otherwise a window nobody can see would
    /// hold keys for the rest of the run while drawing no footer to say so.
    fn claimant(&self, key: Key, mode: InputMode) -> Option<&FloatWindow> {
        let mut front_first = self.windows.iter().rev();
        let takes = |w: &FloatWindow| w.keys.iter().any(|it| it.is_of(key, mode));
        front_first.find(|w| w.on_screen == Some(true) && takes(w))
    }

    pub fn handle_paste(&mut self, text: &str) -> bool {
        let Some(id) = self.focused().map(|w| w.id) else {
            return false;
        };
        let paste = FloatEvent::Paste(text.to_owned());
        self.events.push((id, paste));
        true
    }

    /// A stacked window sits below (or above, for the south anchors and a
    /// caret the host placed above) every stacked window laid out before it in
    /// the same corner, so its offset can only be known here, where the whole
    /// list is in scope. Recomputing it each frame is what makes survivors
    /// close the hole left by a window that went away, with nothing to keep
    /// in sync.
    ///
    /// The rows summed are the ones each earlier window really takes: a caret
    /// anchor trims its height to the side it landed on, and summing the
    /// request would leave a gap as tall as the rows that were cut.
    fn stack_offset(&self, idx: usize, area: Rect, caret: Option<Position>) -> u16 {
        let win = &self.windows[idx];
        if !stacks(win) {
            return 0;
        }
        self.laid_out()
            .map(|(_, w)| w)
            .filter(|w| stacks(w) && w.config.anchor == win.config.anchor && w.id < win.id)
            .fold(0, |acc, w| {
                acc.saturating_add(effective_height(&w.config, area, caret))
                    .saturating_add(STACK_GAP)
            })
    }

    /// {caret} is the cell the frame being painted put the chat input caret
    /// on, so an [`Anchor::InputCaret`] window follows it through wraps and
    /// resizes with nobody re-placing it.
    ///
    /// The last float pass of the frame, so it is also where the frame's
    /// painting is settled: the splits and panels drawn earlier have already
    /// marked themselves, and what every window did this frame becomes what it
    /// did on the last one, which is what a claim is weighed against.
    pub fn view(&mut self, frame: &mut Frame, area: Rect, caret: Option<Position>) -> Rect {
        let floats: Vec<usize> = self
            .laid_out()
            .filter(|(_, w)| w.config.split == Split::None)
            .map(|(i, _)| i)
            .collect();
        let mut union = Rect::default();

        for idx in floats {
            let popup = resolve_rect(
                &self.windows[idx].config,
                area,
                self.stack_offset(idx, area, caret),
                caret,
            );
            if popup.width == 0 || popup.height == 0 {
                continue;
            }
            self.render_window(frame, idx, popup);
            union = union_rect(union, popup);
        }

        for win in &mut self.windows {
            win.on_screen = Some(std::mem::take(&mut win.painting));
        }
        self.focused_caret = std::mem::take(&mut self.painting_caret);

        union
    }

    /// Turns each split this frame lays out into a cell count. `carve` then
    /// clamps that against the chat minimum.
    pub fn split_reqs(&self, area: Rect) -> Vec<SplitReq> {
        self.laid_out()
            .filter_map(|(_, w)| {
                let split = w.config.split;
                let edge = split.edge()?;
                let extent = match edge.axis {
                    Axis::Vertical => w.config.height.resolve(area.height),
                    Axis::Horizontal => w.config.width.resolve(area.width),
                };
                Some(SplitReq { split, extent })
            })
            .collect()
    }

    /// The layout owns the geometry; we only fill the rect it carved.
    /// render_window records focused_rect for the focused window alone, so a
    /// mouse click never lands on an unfocused split.
    pub fn view_split(&mut self, frame: &mut Frame, dir: Split, rect: Rect) {
        let Some(idx) = self.split_window_idx(dir) else {
            return;
        };
        if rect.width == 0 || rect.height == 0 {
            return;
        }
        self.render_window(frame, idx, rect);
    }

    pub fn panel_reqs(&self) -> Vec<(usize, u16)> {
        let mut reqs: Vec<(usize, u16)> = self
            .laid_out()
            .filter(|(_, w)| w.config.split == Split::Panel)
            .map(|(i, w)| (i, w.config.height.resolve(100)))
            .collect();
        reqs.sort_by_key(|(i, _)| self.windows[*i].config.order);
        reqs
    }

    pub fn view_panel(&mut self, frame: &mut Frame, idx: usize, rect: Rect) {
        if rect.width == 0 || rect.height == 0 {
            return;
        }
        self.render_window(frame, idx, rect);
    }

    /// Every caller resolves {popup} first and skips a window it left with no
    /// cells, so reaching here is what puts a window on screen this frame.
    fn render_window(&mut self, frame: &mut Frame, idx: usize, popup: Rect) {
        let t = theme::current();
        let win = &mut self.windows[idx];
        win.painting = true;

        frame.render_widget(Clear, popup);

        let border_type = match win.config.border {
            Border::None => None,
            Border::Single => Some(BorderType::Plain),
            Border::Double => Some(BorderType::Double),
            Border::Rounded => Some(BorderType::Rounded),
        };

        let block = if let Some(bt) = border_type {
            let mut b = Block::bordered()
                .border_type(bt)
                .border_style(t.panel_border)
                .style(ratatui::style::Style::new().bg(t.background));

            if !win.config.title.is_empty() {
                let alignment = match win.config.title_pos {
                    TitlePos::Left => HorizontalAlignment::Left,
                    TitlePos::Center => HorizontalAlignment::Center,
                    TitlePos::Right => HorizontalAlignment::Right,
                };
                b = b
                    .title(win.config.title.as_str())
                    .title_alignment(alignment)
                    .title_style(t.panel_title);
            }
            if !win.config.footer.is_empty() {
                b = b.title_bottom(hint_footer(&win.config.footer));
            }
            b
        } else {
            Block::new().style(ratatui::style::Style::new().bg(t.background))
        };

        let inner = block.inner(popup);
        frame.render_widget(block, popup);

        let content_area = inner;

        let resized = win.last_content != content_area;
        if resized {
            let resize = FloatEvent::Resize {
                width: content_area.width,
                height: content_area.height,
            };
            self.events.push((win.id, resize));
            win.last_content = content_area;
        }
        let theme_generation = theme::generation();
        if resized || win.theme_generation != theme_generation {
            win.theme_generation = theme_generation;
            win.lay_out();
        }

        let layout = win.layout();
        let reserved_top_h = layout.reserved_top as u16;
        let reserved_bot_h = layout.reserved_bot as u16;
        let chrome_h = reserved_top_h.saturating_add(reserved_bot_h);

        let (pinned_top_area, scroll_area, pinned_bot_area) =
            if chrome_h > 0 && content_area.height > chrome_h {
                let top_area = (layout.reserved_top > 0).then_some(Rect {
                    x: content_area.x,
                    y: content_area.y,
                    width: content_area.width,
                    height: reserved_top_h,
                });
                let sa = Rect {
                    x: content_area.x,
                    y: content_area.y + reserved_top_h,
                    width: content_area.width,
                    height: content_area.height - chrome_h,
                };
                let bot_area = (layout.reserved_bot > 0).then_some(Rect {
                    x: content_area.x,
                    y: sa.y + sa.height,
                    width: content_area.width,
                    height: reserved_bot_h,
                });
                (top_area, sa, bot_area)
            } else {
                (None, content_area, None)
            };

        win.refresh_layout(scroll_area.height);
        // The rows above the cursor were counted anew, so it moved on its own.
        if resized && win.config.cursor_line && win.row_map.is_some() {
            win.bring_cursor_into_view();
        }
        let top = layout.reserved_top;
        let scrollable = layout.scrollable;

        let vh = win.viewport_h as usize;
        let end = (top + win.scroll_offset + vh).min(top + scrollable);
        let visible = &win.cached_lines[top + win.scroll_offset..end];

        let cursor_rows = win.cursor_rows();
        let lines: Vec<Line<'_>> = visible
            .iter()
            .enumerate()
            .map(|(i, sline)| {
                let mut line = snapshot_to_line(sline);
                if win.config.cursor_line && cursor_rows.contains(&(top + win.scroll_offset + i)) {
                    line = line.style(t.item_selected);
                }
                line
            })
            .collect();

        let focused = Some(win.id) == self.focused_id;
        let spot_of = |snapshot: &[SnapshotLine], lines: &[Line<'_>], area| {
            focused.then(|| caret_spot(snapshot, lines, area)).flatten()
        };
        let scroll_spot = spot_of(visible, &lines, scroll_area);
        frame.render_widget(Paragraph::new(lines), scroll_area);

        let mut top_spot = None;
        if let Some(pa) = pinned_top_area {
            let snapshot = &win.cached_lines[..top];
            let pinned: Vec<Line<'_>> = snapshot.iter().map(snapshot_to_line).collect();
            top_spot = spot_of(snapshot, &pinned, pa);
            frame.render_widget(Paragraph::new(pinned), pa);
        }

        let mut bottom_spot = None;
        if let Some(pa) = pinned_bot_area {
            let snapshot = &win.cached_lines[top + scrollable..];
            let pinned: Vec<Line<'_>> = snapshot.iter().map(snapshot_to_line).collect();
            bottom_spot = spot_of(snapshot, &pinned, pa);
            frame.render_widget(Paragraph::new(pinned), pa);
        }

        if scrollable as u16 > win.viewport_h {
            render_vertical_scrollbar(
                frame,
                scroll_area,
                ScrollOwner::Float(win.id),
                scrollable as u32,
                win.scroll_offset as u32,
            );
        }

        if focused {
            self.focused_rect = Some(popup);
            self.painting_caret = top_spot.or(scroll_spot).or(bottom_spot).and_then(|spot| {
                painted_caret(frame.buffer_mut(), spot.area, &spot.caret, spot.row)
            });
        }
    }

    pub fn contains(&self, pos: ratatui::layout::Position) -> bool {
        // `focused_rect` outlives `win:hide()`, and the chat now fills those cells.
        self.focused_on_screen() && self.focused_rect.is_some_and(|r| r.contains(pos))
    }

    /// Scrolls the window {id} painted, focused or not: its scrollbar is a
    /// mouse target whichever window holds the keyboard.
    pub fn scroll_to(&mut self, id: u32, offset: u32) {
        if let Some(win) = self.window_mut(id) {
            win.scroll_to(usize::try_from(offset).unwrap_or(usize::MAX));
        }
    }

    pub fn scroll(&mut self, delta: i32) {
        let Some(fid) = self.focused_id else {
            return;
        };
        if let Some(win) = self.window_mut(fid) {
            win.scroll_by(delta);
        }
    }

    pub fn is_open(&self) -> bool {
        !self.windows.is_empty()
    }

    pub fn close_all(&mut self) {
        self.remove_windows(|_| true);
    }
}

fn stacks(win: &FloatWindow) -> bool {
    win.config.stack && win.config.split == Split::None
}

/// Sits a window of {w} by {h} on the caret cell, and reports whether it
/// landed above the caret.
///
/// The roomier side of the caret wins: a caret near the top of the screen has
/// two rows above it and the whole transcript below. The height is trimmed to
/// that side, and the column pulled left far enough that the whole width lands
/// on screen.
///
/// A stack of these windows grows along the side reported, away from the
/// caret, so the second window clears the first instead of landing back on the
/// input box both were placed off.
fn caret_rect(caret: Position, w: u16, h: u16, area: Rect) -> (Rect, bool) {
    let above = caret.y.saturating_sub(area.y);
    let below = (area.y + area.height).saturating_sub(caret.y + 1);
    let height = h.min(above.max(below));
    let sits_above = above >= below;
    let y = if sits_above {
        caret.y - height
    } else {
        caret.y + 1
    };
    let x = caret.x.clamp(area.x, area.x + area.width - w);
    (Rect::new(x, y, w, height), sits_above)
}

/// The rows {config} really takes on this frame, which is its request for
/// every anchor but [`Anchor::InputCaret`]: that one is trimmed to the side
/// of the caret it sits on.
fn effective_height(config: &FloatConfig, area: Rect, caret: Option<Position>) -> u16 {
    let h = config.height.resolve(area.height).min(area.height);
    match caret {
        Some(caret) if config.anchor == Anchor::InputCaret => {
            caret_rect(caret, float_width(config, area), h, area)
                .0
                .height
        }
        _ => h,
    }
}

/// Widened to fit the title and footer. The footer is often the only place a
/// popup lists its keys, and a key cut off there is one the user never learns.
/// Doing it here also spares every plugin from measuring our footer layout.
fn float_width(config: &FloatConfig, area: Rect) -> u16 {
    config
        .width
        .resolve(area.width)
        .max(chrome_width(config))
        .min(area.width)
}

/// Title and footer are drawn on the border, so a borderless window has none.
fn chrome_width(config: &FloatConfig) -> u16 {
    if config.border == Border::None {
        return 0;
    }
    let footer = match config.footer.is_empty() {
        true => 0,
        false => hint_footer(&config.footer).width(),
    };
    let widest = config.title.as_str().width().max(footer);
    u16::try_from(widest)
        .unwrap_or(u16::MAX)
        .saturating_add(BORDER_CELLS)
}

/// Widened to `i32` before the shift: a column near `u16::MAX` plus a
/// positive {delta} overflows an `i16` and panics in debug, and the clamp
/// that follows brings the result back into `u16` anyway.
fn shift(coord: u16, delta: i16, lo: u16, hi: u16) -> u16 {
    (i32::from(coord) + i32::from(delta)).clamp(i32::from(lo), i32::from(hi)) as u16
}

/// `stack_offset` slides the window along the anchor's vertical direction
/// after `config.row` has been applied, so `row` stays the point the stack
/// grows from. Stacks grow downwards except from the southern anchors and from
/// an [`Anchor::InputCaret`] the host put above the caret: stacking downwards
/// from there would walk the next window back over the caret and into the
/// input box.
///
/// {caret} is where this frame put the chat input caret. Without one,
/// [`Anchor::InputCaret`] falls back to the centred default, because a form, a
/// prompt or a `below` split takes the input box away often enough that
/// erroring would make the anchor unusable.
///
/// `row` and `col` shift the window off whatever origin its anchor picked. For
/// the caret that origin is the corner beside it, or the centre of the screen
/// when there is no caret.
fn resolve_rect(
    config: &FloatConfig,
    area: Rect,
    stack_offset: u16,
    caret: Option<Position>,
) -> Rect {
    let w = float_width(config, area);
    let h = config.height.resolve(area.height).min(area.height);
    let (left, top) = (area.x, area.y);
    let (right, bottom) = (area.x + area.width, area.y + area.height);
    let centred = || {
        (
            left + area.width.saturating_sub(w) / 2,
            top + area.height.saturating_sub(h) / 2,
        )
    };

    let placed = match caret {
        Some(caret) if config.anchor == Anchor::InputCaret => Some(caret_rect(caret, w, h, area)),
        _ => None,
    };
    let stacks_up = match placed {
        Some((_, sits_above)) => sits_above,
        None => matches!(config.anchor, Anchor::SW | Anchor::SE),
    };

    let (x, y, h) = if config.anchor == Anchor::InputCaret {
        let (origin, h) = match placed {
            Some((rect, _)) => ((rect.x, rect.y), rect.height),
            None => (centred(), h),
        };
        (
            shift(origin.0, config.col.unwrap_or(0), left, right),
            shift(origin.1, config.row.unwrap_or(0), top, bottom),
            h,
        )
    } else if config.col.is_none() && config.row.is_none() {
        let (x, y) = centred();
        (x, y, h)
    } else {
        let (c, r) = (config.col.unwrap_or(0), config.row.unwrap_or(0));
        let x = match config.anchor {
            Anchor::NE | Anchor::SE => shift(right - w, c, left, right),
            _ => shift(left, c, left, right),
        };
        let y = match config.anchor {
            Anchor::SW | Anchor::SE => shift(bottom - h, r, top, bottom),
            _ => shift(top, r, top, bottom),
        };
        (x, y, h)
    };

    let y = if stacks_up {
        y.saturating_sub(stack_offset)
    } else {
        y.saturating_add(stack_offset)
    }
    .clamp(top, bottom);

    Rect::new(x, y, w.min(right - x), h.min(bottom - y))
}

fn adjust_scroll(
    cursor: usize,
    scroll_offset: usize,
    scrollable_count: usize,
    viewport_h: u16,
) -> usize {
    let vh = viewport_h as usize;
    if vh == 0 {
        return scroll_offset;
    }
    let max_offset = scrollable_count.saturating_sub(vh);
    let mut offset = scroll_offset.min(max_offset);
    if cursor < offset {
        offset = cursor;
    } else if cursor >= offset + vh {
        offset = cursor + 1 - vh;
    }
    offset
}

fn snapshot_to_line(sline: &SnapshotLine) -> Line<'_> {
    Line::from(sline.spans.iter().map(bake_span).collect::<Vec<_>>())
}

/// Same convention as tool snapshots: spinner-named spans bake to the live
/// animation frame, so plugins animate without redrawing (floats already
/// repaint every tick while open). `"spinner:<style>"` takes `<style>`, so
/// rows can keep the glyph on e.g. their selection background.
pub(crate) fn bake_span(span: &SnapshotSpan) -> Span<'_> {
    match spins_in(&span.style) {
        Some(name) => {
            let frame = spinner_str(animation_elapsed_ms());
            Span::styled(frame, theme::style_by_name(name))
        }
        None => Span::styled(span.text.as_str(), resolve_span_style(&span.style)),
    }
}

/// The name of the style a span spins in, `None` for one that stands still.
pub(crate) fn spins_in(style: &SpanStyle) -> Option<&str> {
    match style {
        SpanStyle::Named(name) if name == SPINNER_STYLE_NAME => Some(name.as_str()),
        SpanStyle::Named(name) => name.strip_prefix(SPINNER_STYLE_PREFIX),
        SpanStyle::Default | SpanStyle::Inline(_) => None,
    }
}

/// Where a caret span should land: its {caret} on {row} of {area}.
struct CaretSpot {
    area: Rect,
    row: usize,
    caret: Caret,
}

/// Finds the first caret span among {snapshot}'s rows, painted as {lines}
/// into {area}. The column comes from the baked line, where a spinner is
/// already the glyph it paints.
fn caret_spot(snapshot: &[SnapshotLine], lines: &[Line<'_>], area: Rect) -> Option<CaretSpot> {
    let (row, idx) = snapshot.iter().enumerate().find_map(|(row, sline)| {
        let idx = sline.spans.iter().position(
            |span| matches!(&span.style, SpanStyle::Named(n) if n == CURSOR_STYLE_NAME),
        )?;
        Some((row, idx))
    })?;
    let spans = &lines.get(row)?.spans;
    let span = &spans[idx];
    let caret = Caret {
        col: painted_width(&spans[..idx]),
        span: Span::styled(span.content.to_string(), span.style),
    };
    Some(CaretSpot { area, row, caret })
}

fn union_rect(a: Rect, b: Rect) -> Rect {
    if a.width == 0 || a.height == 0 {
        return b;
    }
    if b.width == 0 || b.height == 0 {
        return a;
    }
    let x = a.x.min(b.x);
    let y = a.y.min(b.y);
    let x2 = (a.x + a.width).max(b.x + b.width);
    let y2 = (a.y + a.height).max(b.y + b.height);
    Rect::new(x, y, x2 - x, y2 - y)
}

impl Overlay for FloatManager {
    fn is_prompting(&self) -> bool {
        self.needs_input()
    }

    // Unlike the inherent `is_open`, which counts any window, this asks for focus:
    // an unfocused popup never holds the keys. A hidden window keeps the focus but
    // covers nothing, so the chat input stays editable while it is hidden.
    fn is_open(&self) -> bool {
        self.focused_on_screen()
    }

    fn is_modal(&self) -> bool {
        self.focused_id
            .and_then(|id| self.windows.iter().find(|win| win.id == id))
            .is_some_and(|win| win.config.split == Split::None)
    }

    fn close(&mut self) {
        self.close_all();
    }

    fn cadence(&self) -> Cadence {
        self.cadence()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use maki_agent::{LineLayout, SnapshotSpan, SpanColor};
    use maki_lua::Dimension;
    use std::thread::yield_now;
    use std::time::{Duration, Instant};
    use test_case::test_case;

    const EXPECT_OPEN: &str = "expected manager to have open windows";
    const EXPECT_CLOSED: &str = "expected manager to have no open windows";
    const EXPECT_CURSOR: &str = "unexpected cursor position";
    const EXPECT_PASTE_TRUE: &str = "handle_paste should return true when focused";
    const EXPECT_PASTE_FALSE: &str = "handle_paste should return false with no focus";
    const PASTE_TEXT: &str = "hello";
    const CLAIM_NOT_DELIVERED: &str = "the window a key was claimed for never got it";
    const CLAIM_LEAKED: &str = "a key nobody claimed was taken from what is underneath";
    const EXPECT_PAINTED: &str = "a float with cells to fill must be on screen after a frame";
    const EXPECT_HIDDEN_UNPAINTED: &str =
        "a hidden float must be off the screen, footer, claims and all";
    const EXPECT_MODAL: &str = "expected a focused float to be modal";
    const EXPECT_NOT_MODAL: &str = "expected a focused split to not be modal";
    const NO_STACK_OFFSET: u16 = 0;
    const NO_CARET: Option<Position> = None;
    const EXPECT_NAMEABLE: &str = "the test named a key no notation spells";
    const EXPECT_FOCUS_OWNS_KEY: &str = "a focused window spends every key it is handed";
    const EXPECT_NOTHING_SENT: &str = "a key no notation names has no event to send";

    type CaretRow<'a> = &'a [(&'a str, bool)];

    const CARET_WINDOW: Rect = Rect::new(4, 6, 12, 5);
    const CARET_SCREEN: Rect = Rect::new(0, 0, 40, 20);
    const SCROLL_ROWS: usize = 8;
    const LAST_COLUMN_PADDING: &str = "ppppppppppp";
    const SPINNER_PLACEHOLDER: &str = "xxxxx";
    const CARET_PREFIX: &str = "> ";
    const EXPECT_CARET: &str = "a focused window reports the cell of its cursor span";
    const EXPECT_NO_CARET: &str = "no cursor span on a focused, visible cell reports no caret";

    const PROMPT_ROW: &[CaretRow] = &[&[(CARET_PREFIX, false), ("c", true)]];

    fn make_line(text: &str) -> SnapshotLine {
        SnapshotLine {
            spans: vec![SnapshotSpan {
                text: text.to_string(),
                style: SpanStyle::Default,
            }],
            layout: None,
        }
    }

    fn make_config() -> FloatConfig {
        FloatConfig {
            cursor_line: true,
            ..FloatConfig::default()
        }
    }

    fn make_lines(lines: &[&str]) -> Vec<SnapshotLine> {
        lines.iter().map(|line| make_line(line)).collect()
    }

    /// All that happened in window {id} and nobody took yet.
    fn heard(mgr: &FloatManager, id: u32) -> Vec<FloatEvent> {
        let events = mgr.events.iter().filter(|(win, _)| *win == id);
        events.map(|(_, event)| event.clone()).collect()
    }

    fn is_resize(event: &FloatEvent) -> bool {
        matches!(event, FloatEvent::Resize { .. })
    }

    fn set_config(mgr: &mut FloatManager, id: u32, set: impl FnOnce(&mut FloatConfig)) {
        let win = mgr.windows.iter().find(|win| win.id == id).unwrap();
        let mut config = win.config.clone();
        set(&mut config);
        mgr.configure(id, config);
    }

    fn set_visible(mgr: &mut FloatManager, id: u32, visible: bool) {
        set_config(mgr, id, |config| config.visible = visible);
    }

    #[test_case("spinner", "spinner" ; "bare_name_takes_spinner_style")]
    #[test_case("spinner:match_selected", "match_selected" ; "prefixed_name_takes_suffix_style")]
    fn spinner_span_bakes_to_live_glyph(span_style: &str, expected_style: &str) {
        let placeholder = "· ";
        let line = SnapshotLine {
            spans: vec![SnapshotSpan {
                text: placeholder.to_string(),
                style: SpanStyle::Named(span_style.into()),
            }],
            layout: None,
        };
        let baked = snapshot_to_line(&line);
        assert_ne!(baked.spans[0].content, placeholder);
        assert_eq!(baked.spans[0].style, theme::style_by_name(expected_style));
    }

    fn open_with_lines(mgr: &mut FloatManager, lines: &[&str]) -> u32 {
        mgr.open(make_config(), make_lines(lines), Vec::new(), true)
    }

    #[test_case(true ; "visible")]
    #[test_case(false ; "hidden")]
    fn needs_input_requires_visibility(visible: bool) {
        let mut mgr = FloatManager::new();
        let config = FloatConfig {
            visible,
            needs_input: true,
            ..FloatConfig::default()
        };
        mgr.open(config, Vec::new(), Vec::new(), false);
        assert_eq!(mgr.needs_input(), visible);
    }

    const CHROME_AREA_HEIGHT: u16 = 40;
    const NARROW_WIDTH: u16 = 10;
    const LONG_TITLE: &str = "a title wider than the rows under it";

    fn chrome_config(border: Border, title: &str, footer: &[(&str, &str)]) -> FloatConfig {
        FloatConfig {
            width: Dimension::Abs(NARROW_WIDTH),
            height: Dimension::Abs(5),
            border,
            title: title.to_owned(),
            footer: footer
                .iter()
                .map(|(key, desc)| ((*key).to_owned(), (*desc).to_owned()))
                .collect(),
            ..FloatConfig::default()
        }
    }

    #[test_case(Border::Rounded, "", &[("Up/Down", "move"), ("Esc", "close")], 80 => 26 ; "widened_to_its_footer")]
    #[test_case(Border::Rounded, LONG_TITLE, &[], 80 => 38 ; "widened_to_its_title")]
    #[test_case(Border::Rounded, "", &[("Up/Down", "move"), ("Esc", "close")], 20 => 20 ; "the_screen_edge_still_cuts_it")]
    #[test_case(Border::None, LONG_TITLE, &[("Esc", "close")], 80 => NARROW_WIDTH ; "borderless_draws_no_chrome")]
    #[test_case(Border::Rounded, "", &[], 80 => NARROW_WIDTH ; "no_chrome_keeps_the_width_asked_for")]
    fn a_float_fits_its_chrome(
        border: Border,
        title: &str,
        footer: &[(&str, &str)],
        screen_width: u16,
    ) -> u16 {
        let area = Rect::new(0, 0, screen_width, CHROME_AREA_HEIGHT);
        let config = chrome_config(border, title, footer);
        resolve_rect(&config, area, NO_STACK_OFFSET, NO_CARET).width
    }

    const ABS: (Dimension, Dimension) = (Dimension::Abs(20), Dimension::Abs(10));
    const OVERSIZED: (Dimension, Dimension) = (Dimension::Abs(50), Dimension::Abs(50));
    const PERCENT: (Dimension, Dimension) = (Dimension::Percent(50), Dimension::Percent(40));
    const RECT_AREA: Rect = Rect::new(0, 0, 100, 50);

    #[test_case(PERCENT, (None, None), Anchor::NW, Rect::new(0, 0, 200, 100) => Rect::new(50, 30, 100, 40) ; "percent")]
    #[test_case(OVERSIZED, (None, None), Anchor::NW, Rect::new(0, 0, 30, 20) => Rect::new(0, 0, 30, 20) ; "clamps_to_area")]
    #[test_case(ABS, (None, None), Anchor::NW, Rect::new(10, 5, 80, 40) => Rect::new(40, 20, 20, 10) ; "nonzero_area_origin")]
    #[test_case(ABS, (None, None), Anchor::NW, Rect::ZERO => Rect::ZERO ; "zero_size_area")]
    #[test_case(ABS, (Some(5), Some(10)), Anchor::NW, RECT_AREA => Rect::new(10, 5, 20, 10) ; "anchor_nw")]
    #[test_case(ABS, (Some(5), Some(0)), Anchor::NE, RECT_AREA => Rect::new(80, 5, 20, 10) ; "anchor_ne")]
    #[test_case(ABS, (Some(0), Some(5)), Anchor::SW, RECT_AREA => Rect::new(5, 40, 20, 10) ; "anchor_sw")]
    #[test_case(ABS, (Some(0), Some(0)), Anchor::SE, RECT_AREA => Rect::new(80, 40, 20, 10) ; "anchor_se")]
    #[test_case(ABS, (Some(-5), Some(-10)), Anchor::SE, RECT_AREA => Rect::new(70, 35, 20, 10) ; "negative_offset")]
    #[test_case(ABS, (None, Some(10)), Anchor::NW, RECT_AREA => Rect::new(10, 0, 20, 10) ; "col_only_defaults_row_zero")]
    fn resolve_rect_cases(
        (width, height): (Dimension, Dimension),
        (row, col): (Option<i16>, Option<i16>),
        anchor: Anchor,
        area: Rect,
    ) -> Rect {
        let config = FloatConfig {
            width,
            height,
            row,
            col,
            anchor,
            ..FloatConfig::default()
        };
        resolve_rect(&config, area, NO_STACK_OFFSET, NO_CARET)
    }

    const CARET_AREA: Rect = Rect::new(0, 0, 80, 24);
    const CARET_WIDTH: u16 = 30;
    const CARET_HEIGHT: u16 = 7;
    const EXPECT_ON_SCREEN: &str = "the whole window has to land on screen";

    /// {caret_y}, {caret_x}, then the row, column and height the window lands
    /// at. The area is 24 rows, so a caret on row 20 has 20 above it and 3
    /// below, and one on row 2 has 2 above and 21 below.
    #[test_case(20, 5 => (13, 5, CARET_HEIGHT) ; "above_when_the_caret_is_near_the_bottom")]
    #[test_case(2, 5 => (3, 5, CARET_HEIGHT) ; "below_when_the_caret_is_near_the_top")]
    #[test_case(0, 0 => (1, 0, CARET_HEIGHT) ; "below_with_nothing_above")]
    #[test_case(23, 0 => (16, 0, CARET_HEIGHT) ; "above_with_nothing_below")]
    #[test_case(12, 0 => (5, 0, CARET_HEIGHT) ; "above_by_one_row_wins")]
    #[test_case(11, 0 => (12, 0, CARET_HEIGHT) ; "below_by_one_row_wins")]
    #[test_case(5, 60 => (6, 50, CARET_HEIGHT) ; "column_pulled_left_to_fit_the_width")]
    #[test_case(5, 79 => (6, 50, CARET_HEIGHT) ; "column_on_the_last_cell")]
    fn caret_rect_picks_the_roomier_side_and_keeps_the_width_on_screen(
        caret_y: u16,
        caret_x: u16,
    ) -> (u16, u16, u16) {
        let (r, sits_above) = caret_rect(
            Position::new(caret_x, caret_y),
            CARET_WIDTH,
            CARET_HEIGHT,
            CARET_AREA,
        );
        assert!(r.x + r.width <= CARET_AREA.width, "{EXPECT_ON_SCREEN}");
        assert!(r.y + r.height <= CARET_AREA.height, "{EXPECT_ON_SCREEN}");
        assert_eq!(
            sits_above,
            r.y < caret_y,
            "the side reported is the side the window landed on, and a stack grows along it"
        );
        (r.y, r.x, r.height)
    }

    /// Asking for more rows than the side has leaves a window that would run
    /// off the screen, so the height is trimmed to what is there. A caret with
    /// nowhere to go at all resolves to zero rows, which `view` skips.
    #[test_case(2, 40 => (3, 21) ; "trimmed_to_the_room_below")]
    #[test_case(21, 20 => (1, 20) ; "trimmed_to_the_room_above")]
    #[test_case(0, 40 => (1, 23) ; "trimmed_to_the_whole_screen")]
    fn caret_rect_trims_the_height_to_the_side_it_picked(caret_y: u16, h: u16) -> (u16, u16) {
        let (r, _) = caret_rect(Position::new(0, caret_y), CARET_WIDTH, h, CARET_AREA);
        (r.y, r.height)
    }

    /// One row of terminal: neither side of the caret holds anything, and a
    /// zero-height rect is what `view` already drops.
    #[test]
    fn caret_rect_gives_up_when_neither_side_has_a_row() {
        let area = Rect::new(0, 0, 80, 1);
        let (r, _) = caret_rect(Position::new(0, 0), CARET_WIDTH, CARET_HEIGHT, area);
        assert_eq!(r.height, 0);
    }

    fn caret_config() -> FloatConfig {
        FloatConfig {
            width: Dimension::Abs(CARET_WIDTH),
            height: Dimension::Abs(CARET_HEIGHT),
            anchor: Anchor::InputCaret,
            ..FloatConfig::default()
        }
    }

    /// A caret anchor is unusable if it errors the moment a form, a prompt or
    /// a `below` split takes the input box, which is often.
    #[test]
    fn caret_anchor_without_a_caret_falls_back_to_the_default_placement() {
        let config = caret_config();
        let centered = resolve_rect(&config, CARET_AREA, NO_STACK_OFFSET, NO_CARET);
        assert_eq!(
            (centered.x, centered.y),
            (25, 8),
            "no caret means the centred default"
        );

        let anchored = resolve_rect(
            &config,
            CARET_AREA,
            NO_STACK_OFFSET,
            Some(Position::new(5, 2)),
        );
        assert_eq!((anchored.x, anchored.y), (5, 3));
    }

    /// Returning before the stack offset left `stack = true` a no-op on this
    /// anchor, so a second caret window drew exactly on top of the first.
    #[test_case(2, 3, 11 ; "grows_downwards_from_a_window_below_the_caret")]
    #[test_case(21, 14, 6 ; "grows_upwards_from_a_window_above_the_caret")]
    fn caret_anchored_windows_stack_away_from_the_caret(caret_y: u16, first_y: u16, second_y: u16) {
        const OFFSET: u16 = CARET_HEIGHT + STACK_GAP;
        let config = caret_config();
        let caret = Some(Position::new(5, caret_y));

        let first = resolve_rect(&config, CARET_AREA, NO_STACK_OFFSET, caret);
        let second = resolve_rect(&config, CARET_AREA, OFFSET, caret);

        assert_eq!((first.y, second.y), (first_y, second_y));
        assert_eq!(second.x, first.x);
        assert_eq!(
            second.height, CARET_HEIGHT,
            "a stacked window keeps its rows instead of being clipped to a sliver"
        );
        assert!(
            second.y + second.height <= CARET_AREA.height,
            "{EXPECT_ON_SCREEN}"
        );
        assert_eq!(
            first.y.abs_diff(second.y) - CARET_HEIGHT,
            STACK_GAP,
            "{EXPECT_STACK_STEPS}"
        );
        assert!(
            !(second.y..second.y + second.height).contains(&caret_y),
            "a stacked window must leave the caret row, and the input box it is in, alone"
        );
    }

    /// The gap is the rows the earlier window really took. Summing what it
    /// asked for pushes the next one down by every row the caret trim cut.
    #[test]
    fn a_caret_stack_steps_over_the_trimmed_height() {
        const ROOM_ABOVE: u16 = 12;
        const TALLER_THAN_THE_SIDE: u16 = 40;
        let caret = Some(Position::new(0, ROOM_ABOVE));
        let tall = || FloatConfig {
            height: Dimension::Abs(TALLER_THAN_THE_SIDE),
            stack: true,
            ..caret_config()
        };

        let mut mgr = FloatManager::new();
        open_float(&mut mgr, tall());
        let second = open_float(&mut mgr, tall());
        let idx = mgr.windows.iter().position(|w| w.id == second).unwrap();

        assert_eq!(
            mgr.stack_offset(idx, CARET_AREA, caret),
            ROOM_ABOVE + STACK_GAP,
            "{EXPECT_STACK_STEPS}"
        );
    }

    /// The offsets used to apply only when the caret happened to be missing,
    /// so the same config placed the window in two different ways.
    #[test_case(Some(Position::new(5, 2)), 3, 5 ; "from_the_corner_next_to_the_caret")]
    #[test_case(NO_CARET, 8, 25 ; "from_the_centred_fallback")]
    fn caret_anchor_honours_row_and_col(caret: Option<Position>, base_y: u16, base_x: u16) {
        const ROW: i16 = 2;
        const COL: i16 = 1;
        let shifted = FloatConfig {
            row: Some(ROW),
            col: Some(COL),
            ..caret_config()
        };
        let r = resolve_rect(&shifted, CARET_AREA, NO_STACK_OFFSET, caret);
        assert_eq!((r.y, r.x), (base_y + ROW as u16, base_x + COL as u16));
    }

    const STACK_AREA: Rect = Rect::new(0, 0, 100, 50);
    const STACK_ROW: i16 = 1;
    const STACK_HEIGHT: u16 = 4;
    const EXPECT_STACK_STEPS: &str =
        "a stacked float must clear every earlier float in its corner, plus the gap";
    const EXPECT_STACK_CLOSES_GAP: &str = "survivors must take over the closed float's slot";
    const EXPECT_PLAIN_UNSTACKED: &str =
        "a float without stack must neither move nor take up stack room";

    fn stack_config(anchor: Anchor, stack: bool) -> FloatConfig {
        FloatConfig {
            width: Dimension::Abs(20),
            height: Dimension::Abs(STACK_HEIGHT),
            row: Some(STACK_ROW),
            col: Some(0),
            anchor,
            stack,
            ..FloatConfig::default()
        }
    }

    fn open_float(mgr: &mut FloatManager, config: FloatConfig) -> u32 {
        mgr.open(config, make_lines(&["x"]), Vec::new(), false)
    }

    /// Rows the windows would be painted at this frame, keyed by id so the
    /// zindex sort of `windows` cannot make the expectations drift. A hidden
    /// window is not laid out, so it gets no row at all.
    fn rows_by_id(mgr: &FloatManager) -> Vec<(u32, u16)> {
        let mut rows: Vec<(u32, u16)> = mgr
            .laid_out()
            .map(|(idx, win)| {
                let offset = mgr.stack_offset(idx, STACK_AREA, NO_CARET);
                (
                    win.id,
                    resolve_rect(&win.config, STACK_AREA, offset, NO_CARET).y,
                )
            })
            .collect();
        rows.sort_by_key(|(id, _)| *id);
        rows
    }

    #[test_case(Anchor::NE, [1, 6, 11] ; "ne_grows_downwards")]
    #[test_case(Anchor::SE, [47, 42, 37] ; "se_grows_upwards")]
    fn stacked_floats_offset_past_earlier_windows(anchor: Anchor, expected: [u16; 3]) {
        let mut mgr = FloatManager::new();
        for _ in 0..expected.len() {
            open_float(&mut mgr, stack_config(anchor, true));
        }

        let rows: Vec<u16> = rows_by_id(&mgr).into_iter().map(|(_, y)| y).collect();
        assert_eq!(rows, expected, "{EXPECT_STACK_STEPS}");
    }

    #[test]
    fn closing_first_stacked_float_moves_survivors_up() {
        let mut mgr = FloatManager::new();
        let first = open_float(&mut mgr, stack_config(Anchor::NE, true));
        let second = open_float(&mut mgr, stack_config(Anchor::NE, true));
        let third = open_float(&mut mgr, stack_config(Anchor::NE, true));

        mgr.remove_windows(|w| w.id == first);

        assert_eq!(
            rows_by_id(&mgr),
            vec![(second, 1), (third, 6)],
            "{EXPECT_STACK_CLOSES_GAP}",
        );
    }

    /// A hidden float is not drawn, so it holds no slot either: the float
    /// behind it takes the rows it had, the way it would if it had closed.
    #[test]
    fn a_hidden_stacked_float_gives_up_its_slot() {
        let mut mgr = FloatManager::new();
        let first = open_float(&mut mgr, stack_config(Anchor::NE, true));
        open_float(
            &mut mgr,
            FloatConfig {
                visible: false,
                ..stack_config(Anchor::NE, true)
            },
        );
        let last = open_float(&mut mgr, stack_config(Anchor::NE, true));

        assert_eq!(
            rows_by_id(&mgr),
            vec![(first, 1), (last, 6)],
            "{EXPECT_STACK_CLOSES_GAP}",
        );
    }

    #[test]
    fn plain_float_neither_shifts_nor_joins_the_stack() {
        let mut mgr = FloatManager::new();
        let first = open_float(&mut mgr, stack_config(Anchor::NE, true));
        let plain = open_float(&mut mgr, stack_config(Anchor::NE, false));
        let second = open_float(&mut mgr, stack_config(Anchor::NE, true));

        assert_eq!(
            rows_by_id(&mgr),
            vec![(first, 1), (plain, 1), (second, 6)],
            "{EXPECT_PLAIN_UNSTACKED}",
        );
    }

    #[test_case(0, 5, 0, 10 => 0 ; "empty_content")]
    #[test_case(3, 5, 10, 0 => 5 ; "zero_viewport_is_noop")]
    #[test_case(2, 5, 20, 5 => 2 ; "cursor_above_viewport")]
    #[test_case(15, 0, 20, 5 => 11 ; "cursor_below_viewport")]
    #[test_case(7, 0, 10, 1 => 7 ; "single_line_viewport")]
    #[test_case(7, 0, 8, 5 => 3 ; "reserved_bottom_limits_max_offset")]
    #[test_case(4, 0, 10, 5 => 0 ; "cursor_exactly_at_viewport_bottom_edge")]
    #[test_case(5, 0, 10, 5 => 1 ; "cursor_one_past_viewport_bottom")]
    #[test_case(0, 0, 3, 10 => 0 ; "content_smaller_than_viewport")]
    #[test_case(0, 99, 5, 3 => 0 ; "scroll_offset_past_max_cursor_pulls_down")]
    fn adjust_scroll_cases(
        cursor: usize,
        scroll: usize,
        scrollable_count: usize,
        vh: u16,
    ) -> usize {
        adjust_scroll(cursor, scroll, scrollable_count, vh)
    }

    #[test_case(0, 0, 0 => (0, 0, 0) ; "empty_lines")]
    #[test_case(2, 3, 10 => (2, 3, 5) ; "both_fit")]
    #[test_case(5, 5, 6 => (1, 5, 0) ; "bottom_wins_when_tight")]
    #[test_case(5, 10, 3 => (0, 3, 0) ; "bottom_caps_at_line_count")]
    #[test_case(0, 0, 7 => (0, 0, 7) ; "no_chrome")]
    fn layout_chrome_cases(top: usize, bot: usize, lines: usize) -> (usize, usize, usize) {
        let l = Layout::new(top, bot, lines);
        (l.reserved_top, l.reserved_bot, l.scrollable)
    }

    #[test]
    fn open_close_lifecycle() {
        let mut mgr = FloatManager::new();
        assert!(!mgr.is_open(), "{}", EXPECT_CLOSED);

        let id = open_with_lines(&mut mgr, &["hello"]);
        assert!(mgr.is_open(), "{}", EXPECT_OPEN);

        mgr.close_all();
        assert!(!mgr.is_open(), "{}", EXPECT_CLOSED);
        assert_eq!(mgr.take_events(), [(id, FloatEvent::Close)]);
        assert_eq!(mgr.take_events(), []);
    }

    #[test]
    fn unfocused_float_does_not_make_a_focused_split_modal() {
        let mut mgr = FloatManager::new();
        open_with_lines(&mut mgr, &[PASTE_TEXT]);
        let split = FloatConfig {
            split: Split::Below,
            ..make_config()
        };
        mgr.open(split, make_lines(&[PASTE_TEXT]), Vec::new(), true);

        assert!(Overlay::is_open(&mgr), "{EXPECT_OPEN}");
        assert!(!mgr.is_modal(), "{EXPECT_NOT_MODAL}");
    }

    #[test]
    fn focused_float_stays_modal_over_an_unfocused_split() {
        let mut mgr = FloatManager::new();
        let split = FloatConfig {
            split: Split::Below,
            ..make_config()
        };
        mgr.open(split, make_lines(&[PASTE_TEXT]), Vec::new(), true);
        open_with_lines(&mut mgr, &[PASTE_TEXT]);

        assert!(mgr.is_modal(), "{EXPECT_MODAL}");
    }

    #[test]
    fn focus_transfer() {
        let mut mgr = FloatManager::new();

        mgr.open(make_config(), make_lines(&["a"]), Vec::new(), true);
        assert_eq!(mgr.focused_id, Some(0));

        mgr.open(make_config(), make_lines(&["b"]), Vec::new(), false);
        assert_eq!(mgr.focused_id, Some(0), "focus=false keeps old focus");

        mgr.open(make_config(), make_lines(&["c"]), Vec::new(), true);
        assert_eq!(mgr.focused_id, Some(2), "focus=true steals focus");
    }

    #[test]
    fn a_new_config_keeps_what_the_opening_fixed() {
        let mut mgr = FloatManager::new();
        let opened = FloatConfig {
            stack: true,
            reserved_bottom: 1,
            ..make_config()
        };
        let id = mgr.open(opened, make_lines(&["a", "b"]), Vec::new(), true);

        let config = FloatConfig {
            title: "Updated".to_string(),
            zindex: 99,
            ..FloatConfig::default()
        };
        mgr.configure(id, config);

        let config = &mgr.windows[0].config;
        assert_eq!((config.title.as_str(), config.zindex), ("Updated", 99));
        assert_eq!((config.stack, config.reserved_bottom), (true, 1));
    }

    #[test]
    fn needs_input_tracks_window_lifecycle_and_config() {
        let mut mgr = FloatManager::new();
        assert!(!mgr.needs_input());

        let id = open_with_lines(&mut mgr, &["a"]);
        assert!(!mgr.needs_input());

        set_config(&mut mgr, id, |config| config.needs_input = true);
        assert!(mgr.needs_input());

        mgr.close(id);
        assert!(!mgr.needs_input());
    }

    /// A question shown again is a prompt the user has not seen yet, so it
    /// counts as opening once more. Other commands leave the count alone.
    #[test]
    fn prompts_opened_counts_each_time_a_window_starts_needing_input() {
        let mut mgr = FloatManager::new();
        let id = open_with_lines(&mut mgr, &["a"]);
        type Step = fn(&mut FloatConfig);
        let steps: [(Step, u64); 6] = [
            (|config| config.needs_input = true, 1),
            (|config| config.zindex += 1, 1),
            (|config| config.visible = false, 1),
            (|config| config.visible = true, 2),
            (|config| config.needs_input = false, 2),
            (|config| config.needs_input = true, 3),
        ];
        for (step, opened) in steps {
            set_config(&mut mgr, id, step);
            assert_eq!(mgr.prompts_opened(), opened);
        }
    }

    #[test]
    fn a_key_is_told_of_the_focused_window() {
        let mut mgr = FloatManager::new();
        let id = open_with_lines(&mut mgr, &["line1"]);

        let handled = mgr.handle_focused_key(press("a"));
        assert!(handled, "true when a window has focus");
        assert_eq!(heard(&mgr, id), [FloatEvent::Key(key("a"))]);
    }

    #[test]
    fn handle_key_returns_false_when_empty() {
        let mut mgr = FloatManager::new();
        assert!(
            !mgr.handle_focused_key(press("a")),
            "handle_focused_key should return false with no windows"
        );
        assert!(
            !claimed(&mut mgr, press("a")),
            "no window claims anything with no windows"
        );
    }

    /// One frame, which is what arms a claim: a window takes only the keys it
    /// declared *and* painted for.
    fn paint(mgr: &mut FloatManager) {
        let area = Rect::new(0, 0, 80, 40);
        render_into(mgr, area, |m, f| {
            m.view(f, area, NO_CARET);
        });
    }

    fn key(lhs: &str) -> Key {
        Key::parse(lhs).expect(EXPECT_NAMEABLE)
    }

    fn claim(lhs: &str) -> Claim {
        let key = key(lhs);
        Claim { key, mode: None }
    }

    /// The terminal event {lhs} names, which is what the app hands the
    /// manager.
    fn press(lhs: &str) -> KeyEvent {
        key(lhs).into()
    }

    /// An unfocused window that declared {claims}, as the completion popup
    /// opens one: the user goes on typing into the chat input under it.
    fn open_claiming(mgr: &mut FloatManager, claims: &[&str], zindex: u16) -> u32 {
        let config = FloatConfig {
            zindex,
            ..FloatConfig::default()
        };
        let keys = claims.iter().copied().map(claim).collect();
        let id = mgr.open(config, make_lines(&["x"]), keys, false);
        paint(mgr);
        id
    }

    fn claimed(mgr: &mut FloatManager, press: KeyEvent) -> bool {
        let key = Key::from_event(press);
        let mode = InputMode::Insert;
        key.is_some_and(|key| {
            let pressed = FloatEvent::Key(key);
            mgr.take_claimed(key, mode, pressed).is_some()
        })
    }

    fn took_a_key(mgr: &FloatManager, id: u32) -> bool {
        let events = heard(mgr, id);
        events
            .iter()
            .any(|event| matches!(event, FloatEvent::Key(_)))
    }

    /// The one gap the layer machinery existed to close: an unfocused window
    /// has to be able to take the keys its footer advertises, and the key must
    /// not also reach whatever is underneath.
    #[test]
    fn an_unfocused_window_takes_the_keys_it_claimed() {
        let mut mgr = FloatManager::new();
        let events = open_claiming(&mut mgr, &["<Tab>"], 50);

        assert!(claimed(&mut mgr, press("<Tab>")));
        assert!(took_a_key(&mgr, events), "{CLAIM_NOT_DELIVERED}");
    }

    /// Everything else goes on to the chat input, which is where the user is
    /// typing while the popup is up.
    #[test]
    fn an_unfocused_window_leaves_every_other_key_alone() {
        let mut mgr = FloatManager::new();
        let events = open_claiming(&mut mgr, &["<Tab>"], 50);

        assert!(!claimed(&mut mgr, press("a")));
        assert!(!took_a_key(&mgr, events), "{CLAIM_LEAKED}");
    }

    /// Modifiers are compared exactly, the way a keymap binding is, so a
    /// window claiming `<C-n>` never answers a bare `n` the user typed.
    #[test]
    fn a_claim_answers_only_its_own_modifiers() {
        let mut mgr = FloatManager::new();
        let events = open_claiming(&mut mgr, &["<C-n>"], 50);

        assert!(!claimed(&mut mgr, press("n")));
        assert!(!took_a_key(&mgr, events), "{CLAIM_LEAKED}");
    }

    /// Two popups claiming one key is the ordinary stacking question, and the
    /// answer is the one the user is looking at.
    #[test]
    fn the_topmost_claiming_window_takes_the_key() {
        let mut mgr = FloatManager::new();
        let under = open_claiming(&mut mgr, &["<Esc>"], 10);
        let over = open_claiming(&mut mgr, &["<Esc>"], 90);

        assert!(claimed(&mut mgr, press("<Esc>")));
        assert!(took_a_key(&mgr, over), "{CLAIM_NOT_DELIVERED}");
        assert!(!took_a_key(&mgr, under), "{CLAIM_LEAKED}");
    }

    /// Raising a popup over another is one `set_config` away, and z-order
    /// decides the claim as well as the paint order. Without the re-sort the
    /// window drawn in front watched the one underneath go on answering its
    /// key.
    #[test]
    fn raising_a_window_moves_the_claim_with_it() {
        let mut mgr = FloatManager::new();
        let under = open_claiming(&mut mgr, &["<CR>"], 10);
        let over = open_claiming(&mut mgr, &["<CR>"], 90);

        set_config(&mut mgr, under, |config| config.zindex = 99);

        assert!(claimed(&mut mgr, press("<CR>")));
        assert!(took_a_key(&mgr, under), "{CLAIM_NOT_DELIVERED}");
        assert!(!took_a_key(&mgr, over), "{CLAIM_LEAKED}");
    }

    /// The sort is stable, so a patch that only levels two windows leaves the
    /// one opened later in front, which is where the user has been seeing it.
    #[test]
    fn levelling_the_zindex_keeps_open_order() {
        let mut mgr = FloatManager::new();
        let under = open_claiming(&mut mgr, &["<Tab>"], 10);
        let over = open_claiming(&mut mgr, &["<Tab>"], 90);

        set_config(&mut mgr, under, |config| config.zindex = 90);

        assert!(claimed(&mut mgr, press("<Tab>")));
        assert!(took_a_key(&mgr, over), "{CLAIM_NOT_DELIVERED}");
        assert!(!took_a_key(&mgr, under), "{CLAIM_LEAKED}");
    }

    /// A terminal that speaks the kitty protocol reports Shift+Tab as
    /// `Tab + SHIFT` and every other one sends `CSI Z`, i.e. `BackTab`. One
    /// claim has to answer both, or a popup's binding works on half the
    /// terminals in the world.
    #[test_case(KeyCode::Tab, KeyModifiers::SHIFT ; "kitty_reports_tab_with_shift")]
    #[test_case(KeyCode::BackTab, KeyModifiers::NONE ; "everything_else_sends_csi_z")]
    fn a_shift_tab_claim_answers_either_way_the_terminal_spells_it(
        code: KeyCode,
        modifiers: KeyModifiers,
    ) {
        let mut mgr = FloatManager::new();
        let events = open_claiming(&mut mgr, &["<S-Tab>"], 50);

        assert!(claimed(&mut mgr, KeyEvent::new(code, modifiers)));
        assert!(took_a_key(&mgr, events), "{CLAIM_NOT_DELIVERED}");
    }

    #[test]
    fn a_focused_window_spends_a_key_no_notation_names() {
        let mut mgr = FloatManager::new();
        let events = open_with_lines(&mut mgr, &["x"]);

        assert!(
            mgr.handle_focused_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SUPER)),
            "{EXPECT_FOCUS_OWNS_KEY}"
        );
        assert!(!took_a_key(&mgr, events), "{EXPECT_NOTHING_SENT}");
    }

    /// No claim can name the press, so an unfocused window lets it through to
    /// the host, which is the one that knows what `Super` means.
    #[test]
    fn a_claim_never_takes_a_key_no_notation_names() {
        let mut mgr = FloatManager::new();
        let events = open_claiming(&mut mgr, &["<CR>"], 50);

        assert!(!claimed(
            &mut mgr,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::SUPER)
        ));
        assert!(!took_a_key(&mgr, events), "{CLAIM_LEAKED}");
    }

    /// A plugin compares `ev.key` against the notation it claimed, so the
    /// event has to carry exactly that string.
    #[test_case("<C-n>" ; "ctrl_letter")]
    #[test_case("<Space>" ; "space")]
    #[test_case("<S-Tab>" ; "shift_tab")]
    #[test_case("a" ; "plain_char")]
    fn a_delivered_key_carries_its_canonical_notation(lhs: &str) {
        let mut mgr = FloatManager::new();
        let events = open_claiming(&mut mgr, &[lhs], 50);

        assert!(claimed(&mut mgr, press(lhs)));
        let delivered = heard(&mgr, events)
            .into_iter()
            .find_map(|event| match event {
                FloatEvent::Key(key) => Some(key.notation()),
                _ => None,
            })
            .expect(CLAIM_NOT_DELIVERED);
        assert_eq!(delivered, lhs);
    }

    /// What bounds a claim, and the whole reason there is nothing to release:
    /// the list lives on the window and goes out with it.
    #[test]
    fn a_claim_dies_with_the_window() {
        let mut mgr = FloatManager::new();
        let events = open_claiming(&mut mgr, &["<Tab>"], 50);

        mgr.close_all();

        assert!(!claimed(&mut mgr, press("<Tab>")));
        assert!(!took_a_key(&mgr, events), "{CLAIM_LEAKED}");
    }

    /// A window opened hidden is not on screen yet, so the keys it advertises
    /// are advertised to nobody.
    #[test]
    fn a_hidden_window_claims_nothing() {
        let mut mgr = FloatManager::new();
        let config = FloatConfig {
            visible: false,
            ..FloatConfig::default()
        };
        let keys = vec![claim("<Tab>")];
        let id = mgr.open(config, make_lines(&["x"]), keys, false);
        paint(&mut mgr);

        assert!(!claimed(&mut mgr, press("<Tab>")));
        assert!(!took_a_key(&mgr, id), "{CLAIM_LEAKED}");
    }

    /// The other half of the same rule: a window the plugin hides is not drawn
    /// either. While it was, `win:hide()` left a popup on screen advertising
    /// `Esc close` in its footer with the Esc falling through to the chat input
    /// underneath.
    #[test]
    fn hiding_a_window_takes_it_off_the_screen_and_out_of_the_claim() {
        let mut mgr = FloatManager::new();
        let events = open_claiming(&mut mgr, &["<Esc>"], 50);
        assert_eq!(mgr.windows[0].on_screen, Some(true), "{EXPECT_PAINTED}");

        set_visible(&mut mgr, events, false);
        let area = Rect::new(0, 0, 80, 40);
        render_into(&mut mgr, area, |m, f| {
            assert_eq!(
                m.view(f, area, NO_CARET),
                Rect::default(),
                "{EXPECT_HIDDEN_UNPAINTED}"
            );
        });

        assert_eq!(
            mgr.windows[0].on_screen,
            Some(false),
            "{EXPECT_HIDDEN_UNPAINTED}"
        );
        assert!(!claimed(&mut mgr, press("<Esc>")));
        assert!(!took_a_key(&mgr, events), "{CLAIM_LEAKED}");
    }

    /// `visible` is the plugin's own flag and says nothing about geometry. A
    /// window sized to nothing paints nothing, so it can advertise nothing,
    /// and a claim it kept would take `<CR>` and `<Esc>` from the user for the
    /// rest of the run with no footer anywhere to say where they went.
    #[test]
    fn a_window_sized_to_nothing_claims_nothing() {
        let mut mgr = FloatManager::new();
        let config = FloatConfig {
            width: Dimension::Abs(0),
            height: Dimension::Abs(0),
            ..FloatConfig::default()
        };
        let keys = vec![claim("<CR>")];
        let id = mgr.open(config, make_lines(&["x"]), keys, false);
        paint(&mut mgr);

        assert!(!claimed(&mut mgr, press("<CR>")));
        assert!(!took_a_key(&mgr, id), "{CLAIM_LEAKED}");
    }

    /// A claim is armed by the frame that painted it, so a window opened
    /// between two frames holds nothing yet: until the user can see it, the
    /// key still belongs to whatever was already on screen.
    #[test]
    fn a_window_that_has_not_painted_yet_claims_nothing() {
        let mut mgr = FloatManager::new();
        let config = FloatConfig::default();
        let keys = vec![claim("<Tab>")];
        let id = mgr.open(config, make_lines(&["x"]), keys, false);

        assert!(!claimed(&mut mgr, press("<Tab>")));
        assert!(!took_a_key(&mgr, id), "{CLAIM_LEAKED}");

        paint(&mut mgr);

        assert!(claimed(&mut mgr, press("<Tab>")));
        assert!(took_a_key(&mgr, id), "{CLAIM_NOT_DELIVERED}");
    }

    #[test]
    fn new_lines_take_the_place_of_the_old() {
        let mut mgr = FloatManager::new();
        let id = open_with_lines(&mut mgr, &["initial"]);
        assert_eq!(mgr.windows[0].cached_lines.len(), 1);

        mgr.show(id, make_lines(&["initial", "second"]));
        assert_eq!(mgr.windows[0].cached_lines.len(), 2);
    }

    #[test]
    fn cursor_clamps_on_content_shrink() {
        let mut mgr = FloatManager::new();
        let id = open_with_lines(&mut mgr, &["a", "b", "c", "d", "e"]);
        mgr.put_cursor(id, 4);

        mgr.show(id, make_lines(&["only"]));
        assert_eq!(mgr.windows[0].cursor, 0, "{}", EXPECT_CURSOR);
    }

    #[test_case(Rect::ZERO, Rect::new(10, 20, 30, 40) => Rect::new(10, 20, 30, 40) ; "zero_first")]
    #[test_case(Rect::new(10, 20, 30, 40), Rect::ZERO => Rect::new(10, 20, 30, 40) ; "zero_second")]
    #[test_case(Rect::new(10, 10, 20, 20), Rect::new(20, 20, 20, 20) => Rect::new(10, 10, 30, 30) ; "overlapping")]
    #[test_case(Rect::new(0, 0, 5, 5), Rect::new(50, 50, 10, 10) => Rect::new(0, 0, 60, 60) ; "disjoint")]
    #[test_case(Rect::new(0, 0, 100, 100), Rect::new(10, 10, 20, 20) => Rect::new(0, 0, 100, 100) ; "contained")]
    fn union_rect_cases(a: Rect, b: Rect) -> Rect {
        union_rect(a, b)
    }

    #[test]
    fn set_cursor_without_lines() {
        let mut mgr = FloatManager::new();
        let id = open_with_lines(&mut mgr, &[]);

        mgr.put_cursor(id, 5);
        assert_eq!(mgr.windows[0].cursor, 0, "cursor clamps to 0 without lines");
    }

    #[test]
    fn cursor_does_not_enter_reserved_bottom() {
        let mut mgr = FloatManager::new();
        let mut cfg = make_config();
        cfg.reserved_bottom = 2;
        let id = mgr.open(
            cfg,
            make_lines(&["a", "b", "c", "d", "e"]),
            Vec::new(),
            true,
        );

        mgr.put_cursor(id, 99);
        assert_eq!(
            mgr.windows[0].cursor, 2,
            "cursor stops before reserved bottom rows"
        );
    }

    #[test]
    fn reserved_bottom_clamp_on_shrink() {
        let mut mgr = FloatManager::new();
        let mut cfg = make_config();
        cfg.reserved_bottom = 1;
        let id = mgr.open(
            cfg,
            make_lines(&["a", "b", "c", "d", "e"]),
            Vec::new(),
            true,
        );
        mgr.put_cursor(id, 3);

        mgr.show(id, make_lines(&["a", "b"]));
        assert_eq!(
            mgr.windows[0].cursor, 0,
            "cursor clamps accounting for reserved rows"
        );
    }

    #[test]
    fn what_is_typed_only_goes_to_the_focused_window() {
        let mut mgr = FloatManager::new();

        let under = open_with_lines(&mut mgr, &["a"]);
        let over = open_with_lines(&mut mgr, &["b"]);

        mgr.handle_focused_key(press("x"));
        assert!(mgr.handle_paste(PASTE_TEXT), "{EXPECT_PASTE_TRUE}");

        assert_eq!(heard(&mgr, under), [], "unfocused window gets nothing");
        let typed = [
            FloatEvent::Key(key("x")),
            FloatEvent::Paste(PASTE_TEXT.into()),
        ];
        assert_eq!(heard(&mgr, over), typed);
    }

    #[test]
    fn handle_paste_returns_false_when_empty() {
        let mut mgr = FloatManager::new();
        assert!(!mgr.handle_paste("x"), "{EXPECT_PASTE_FALSE}");
    }

    #[test]
    fn reserved_top_clamps_cursor_down() {
        let mut mgr = FloatManager::new();
        let mut cfg = make_config();
        cfg.reserved_top = 2;
        let id = mgr.open(
            cfg,
            make_lines(&["a", "b", "c", "d", "e"]),
            Vec::new(),
            true,
        );

        mgr.put_cursor(id, 0);
        assert_eq!(
            mgr.windows[0].cursor, 2,
            "{EXPECT_CURSOR}: cursor cannot enter reserved top rows",
        );
    }

    #[test]
    fn reserved_top_and_bottom_leave_single_scrollable_row() {
        let mut mgr = FloatManager::new();
        let mut cfg = make_config();
        cfg.reserved_top = 2;
        cfg.reserved_bottom = 2;
        let id = mgr.open(
            cfg,
            make_lines(&["a", "b", "c", "d", "e"]),
            Vec::new(),
            true,
        );

        mgr.put_cursor(id, 99);
        assert_eq!(
            mgr.windows[0].cursor, 2,
            "{EXPECT_CURSOR}: only row 2 is scrollable",
        );
    }

    #[test]
    fn reserved_top_yields_when_bottom_exceeds_content() {
        let mut mgr = FloatManager::new();
        let mut cfg = make_config();
        cfg.reserved_top = 10;
        cfg.reserved_bottom = 10;
        mgr.open(
            cfg,
            make_lines(&["a", "b", "c", "d", "e"]),
            Vec::new(),
            true,
        );

        let layout = mgr.windows[0].layout();
        assert_eq!(
            layout.reserved_top, 0,
            "top yields when bottom consumes everything"
        );
        assert_eq!(layout.reserved_bot, 5);
        assert_eq!(layout.scrollable, 0);
    }

    #[test]
    fn scroll_clamps_at_max_offset_with_reserved_bottom() {
        let mut mgr = FloatManager::new();
        let mut cfg = make_config();
        cfg.reserved_bottom = 3;
        mgr.open(cfg, make_lines(&["line"; 10]), Vec::new(), true);

        mgr.scroll(-1000);

        let win = &mgr.windows[0];
        let expected_max = win.layout().max_offset(win.viewport_h);
        assert_eq!(
            win.scroll_offset, expected_max,
            "scroll_offset must clamp at scrollable - viewport_h",
        );
    }

    #[test]
    fn cadence_spins_while_any_window_is_open_visible_or_not() {
        let mut mgr = FloatManager::new();
        assert_eq!(mgr.cadence(), Cadence::IDLE);

        let id = open_with_lines(&mut mgr, &["a"]);
        assert_eq!(mgr.cadence(), Cadence::SPINNER);

        set_visible(&mut mgr, id, false);
        assert!(!mgr.windows[0].config.visible);
        assert_eq!(mgr.cadence(), Cadence::SPINNER);

        mgr.close_all();
        assert_eq!(mgr.cadence(), Cadence::IDLE);
    }

    #[test]
    fn close_all_is_idempotent() {
        let mut mgr = FloatManager::new();
        open_with_lines(&mut mgr, &["a"]);

        mgr.close_all();
        mgr.close_all();
        assert!(!mgr.is_open(), "{EXPECT_CLOSED}");
        assert_eq!(mgr.focused_id, None);
    }

    const SCROLL_PRESERVED: &str = "refresh_layout must not pull offset toward cursor";
    const CURSOR_VISIBLE: &str = "cursor must be inside the viewport";
    const OFFSET_IN_RANGE: &str = "scroll_offset must be <= max_offset";

    fn make_window_n(line_count: usize) -> FloatWindow {
        let lines = (0..line_count).map(|i| make_line(&format!("l{i}")));
        FloatWindow {
            id: 0,
            config: make_config(),
            keys: Vec::new(),
            scroll_offset: 0,
            cached_lines: Arc::new(lines.collect()),
            row_map: None,
            documents: Documents::default(),
            theme_generation: theme::generation(),
            viewport_h: 1,
            last_content: Rect::default(),
            cursor: 0,
            opened_focused: true,
            painting: false,
            on_screen: None,
        }
    }

    fn assert_invariants(win: &FloatWindow) {
        if !win.cached_lines.is_empty() {
            let row = win.cursor_rows().start;
            assert!(
                row < win.cached_lines.len(),
                "cursor row {row} out of bounds for {} rows",
                win.cached_lines.len(),
            );
        }
        let max_offset = win.layout().max_offset(win.viewport_h);
        assert!(
            win.scroll_offset <= max_offset,
            "{OFFSET_IN_RANGE}: got {} > max {max_offset}",
            win.scroll_offset,
        );
    }

    fn assert_cursor_visible(win: &FloatWindow) {
        let lo = win.layout().reserved_top + win.scroll_offset;
        let hi = lo + win.viewport_h as usize;
        let row = win.cursor_rows().start;
        assert!(
            row >= lo && row < hi,
            "{CURSOR_VISIBLE}: cursor row {row} not in [{lo}, {hi})",
        );
    }

    /// Regression: `view()` used to re-snap the offset toward the cursor on
    /// every frame, so wheel scrolls were silently undone before the next
    /// paint.
    #[test_case(-3 ; "small_delta")]
    #[test_case(-7 ; "large_delta")]
    fn scroll_by_persists_across_refresh_layout(delta: i32) {
        let mut win = make_window_n(20);
        win.refresh_layout(5);
        win.scroll_by(delta);
        let after_scroll = win.scroll_offset;
        assert_eq!(win.cursor, 0, "cursor stayed put");

        win.refresh_layout(5);
        assert_eq!(win.scroll_offset, after_scroll, "{SCROLL_PRESERVED}");
    }

    #[test]
    fn set_cursor_brings_cursor_into_view() {
        let mut win = make_window_n(20);
        win.refresh_layout(5);
        win.set_cursor(19);
        assert_cursor_visible(&win);
    }

    #[test]
    fn bring_cursor_into_view_after_content_grows() {
        let mut win = make_window_n(3);
        win.refresh_layout(3);
        win.set_cursor(2);

        win.cached_lines = Arc::new((0..30).map(|i| make_line(&format!("l{i}"))).collect());
        win.bring_cursor_into_view();

        assert_cursor_visible(&win);
        assert_invariants(&win);
    }

    #[test]
    fn refresh_layout_clamps_when_viewport_grows() {
        let mut win = make_window_n(10);
        win.refresh_layout(3);
        win.scroll_by(-7);
        assert_eq!(win.scroll_offset, 7);

        win.refresh_layout(8);
        assert_eq!(win.scroll_offset, 2, "{OFFSET_IN_RANGE}");
    }

    #[test_case(0, 0, 5 => 0 ; "zero_delta")]
    #[test_case(3, 2, 5 => 1 ; "positive_delta_scrolls_up")]
    #[test_case(1, -2, 5 => 3 ; "negative_delta_scrolls_down")]
    #[test_case(1, 99, 5 => 0 ; "overshoot_up_clamps_to_zero")]
    #[test_case(1, -99, 5 => 5 ; "overshoot_down_clamps_to_max")]
    #[test_case(0, -3, 0 => 0 ; "no_room_to_scroll")]
    fn scroll_by_clamps_at_bounds(initial_offset: usize, delta: i32, max_offset: usize) -> usize {
        let mut win = make_window_n(max_offset + 1);
        win.refresh_layout(1);
        win.scroll_offset = initial_offset;
        win.scroll_by(delta);
        win.scroll_offset
    }

    #[test]
    fn invariants_hold_across_action_sequence() {
        let mut win = make_window_n(20);
        win.refresh_layout(4);

        for op in [
            &|w: &mut FloatWindow| w.scroll_by(-5) as _,
            &|w| w.set_cursor(15),
            &|w| {
                w.refresh_layout(8);
            },
            &|w| w.scroll_by(-100),
            &|w| w.set_cursor(0),
            &|w| {
                w.refresh_layout(2);
            },
            &|w| w.scroll_by(100),
            &|w| {
                w.refresh_layout(30);
            },
            &|w| w.set_cursor(19),
            &|w| w.scroll_by(-3),
        ] as [&dyn Fn(&mut FloatWindow); 10]
        {
            op(&mut win);
            assert_invariants(&win);
        }
    }

    const EXPECT_NO_REQS: &str = "expected no split reqs without a split window";
    const EXPECT_SINGLE_SPLIT: &str = "expected exactly one same-direction window after re-open";
    const EXPECT_SPLIT_DRAWN: &str = "expected the split window to receive its layout rect";

    fn split_config(dir: Split, extent: Dimension) -> FloatConfig {
        FloatConfig {
            width: extent,
            height: extent,
            border: Border::None,
            split: dir,
            ..FloatConfig::default()
        }
    }

    fn open_split(mgr: &mut FloatManager, dir: Split, extent: u16, focus: bool) -> u32 {
        let config = split_config(dir, Dimension::Abs(extent));
        mgr.open(config, make_lines(&["split"]), Vec::new(), focus)
    }

    fn render_into(
        mgr: &mut FloatManager,
        area: Rect,
        f: impl FnOnce(&mut FloatManager, &mut Frame),
    ) {
        let backend = ratatui::backend::TestBackend::new(area.width, area.height);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal.draw(|frame| f(mgr, frame)).unwrap();
    }

    #[test]
    fn split_reqs_empty_without_split_window() {
        let mut mgr = FloatManager::new();
        open_with_lines(&mut mgr, &["a"]);
        let area = Rect::new(0, 0, 80, 40);
        assert!(mgr.split_reqs(area).is_empty(), "{EXPECT_NO_REQS}");
    }

    #[test_case(Split::Below, 10 ; "vertical_uses_height")]
    #[test_case(Split::Left, 30 ; "horizontal_uses_width")]
    fn split_reqs_resolves_extent_per_axis(dir: Split, extent: u16) {
        let mut mgr = FloatManager::new();
        open_split(&mut mgr, dir, extent, true);
        let area = Rect::new(0, 0, 80, 40);
        let reqs = mgr.split_reqs(area);
        assert_eq!(reqs, vec![SplitReq { split: dir, extent }]);
    }

    const EXPECT_SCROLLED: &str = "the scrollbar must reach the window that painted it";
    const SCROLLED_BY: u32 = 5;

    #[test]
    fn a_scrollbar_drag_scrolls_the_window_that_painted_it() {
        let mut mgr = FloatManager::new();
        let config = split_config(Split::Below, Dimension::Abs(10));
        let id = mgr.open(config, make_lines(&["l"; 20]), Vec::new(), false);
        let area = Rect::new(0, 0, 80, 40);
        let rect = Rect::new(0, 30, 80, 10);
        render_into(&mut mgr, area, |m, f| m.view_split(f, Split::Below, rect));

        mgr.scroll_to(id, SCROLLED_BY);

        let idx = mgr
            .split_window_idx(Split::Below)
            .expect(EXPECT_SPLIT_DRAWN);
        assert_eq!(
            mgr.windows[idx].scroll_offset, SCROLLED_BY as usize,
            "{EXPECT_SCROLLED}"
        );
    }

    #[test]
    fn view_skips_split_window() {
        let mut mgr = FloatManager::new();
        let id = open_split(&mut mgr, Split::Below, 10, true);
        let area = Rect::new(0, 0, 80, 40);
        render_into(&mut mgr, area, |m, f| {
            let u = m.view(f, area, NO_CARET);
            assert_eq!(u, Rect::default(), "overlay pass must not draw the split");
        });
        assert!(
            !heard(&mgr, id).iter().any(is_resize),
            "{EXPECT_SPLIT_DRAWN}: overlay pass must leave it undrawn",
        );
    }

    #[test]
    fn view_split_draws_into_given_rect() {
        let mut mgr = FloatManager::new();
        let dir = Split::Below;
        let rect = Rect::new(0, 30, 80, 10);
        let id = open_split(&mut mgr, dir, 10, true);
        let area = Rect::new(0, 0, 80, 40);
        render_into(&mut mgr, area, |m, f| m.view_split(f, dir, rect));

        let Rect { width, height, .. } = rect;
        let resize = FloatEvent::Resize { width, height };
        assert_eq!(heard(&mgr, id), [resize], "{EXPECT_SPLIT_DRAWN}");
        assert!(
            mgr.contains(ratatui::layout::Position::new(rect.x + 1, rect.y + 1)),
            "scroll/contains must target the carved area",
        );
    }

    #[test]
    fn second_split_of_same_direction_replaces_first() {
        let mut mgr = FloatManager::new();
        let dir = Split::Below;
        let replaced = open_split(&mut mgr, dir, 5, true);
        open_split(&mut mgr, dir, 5, true);

        let split_count = mgr.windows.iter().filter(|w| w.config.split == dir).count();
        assert_eq!(split_count, 1, "{EXPECT_SINGLE_SPLIT}");
        assert_eq!(heard(&mgr, replaced), [FloatEvent::Close]);
    }

    #[test]
    fn splits_of_different_directions_coexist() {
        let mut mgr = FloatManager::new();
        let left = open_split(&mut mgr, Split::Left, 20, true);
        open_split(&mut mgr, Split::Below, 10, true);

        assert!(
            mgr.split_window_idx(Split::Left).is_some(),
            "left split must survive opening a below split",
        );
        assert!(mgr.split_window_idx(Split::Below).is_some());
        assert_eq!(heard(&mgr, left), [], "nothing closed it");
    }

    const EXPECT_UNFOCUSED_NO_RECT: &str =
        "an unfocused split must not claim focused_rect (mouse hit-testing target)";
    const EXPECT_FOCUS_RECOVERS: &str =
        "removing the focused window must hand focus to a surviving window";

    #[test]
    fn unfocused_split_does_not_claim_focused_rect() {
        let mut mgr = FloatManager::new();
        open_split(&mut mgr, Split::Below, 10, false);
        let area = Rect::new(0, 0, 80, 40);
        let rect = Rect::new(0, 30, 80, 10);
        render_into(&mut mgr, area, |m, f| m.view_split(f, Split::Below, rect));
        assert!(
            !mgr.contains(ratatui::layout::Position::new(rect.x + 1, rect.y + 1)),
            "{EXPECT_UNFOCUSED_NO_RECT}",
        );
    }

    #[test]
    fn removing_focused_window_recovers_focus_to_survivor() {
        let mut mgr = FloatManager::new();
        let survivor = open_with_lines(&mut mgr, &["a"]);

        open_split(&mut mgr, Split::Below, 5, true);

        mgr.remove_windows(|w| w.config.split == Split::Below);
        assert_eq!(mgr.focused_id, Some(survivor), "{EXPECT_FOCUS_RECOVERS}");
    }

    const EXPECT_NO_PROMOTION: &str =
        "a window opened unfocused must never be handed focus, or it swallows every key";

    /// The completion popup is up while the user types into the chat input
    /// underneath. Handing it the focus a closing modal gave up would turn it
    /// into a key sink: it is handed every key, looks up the few it knows, and
    /// drops the rest, so typing stops arriving with nothing to show why.
    #[test]
    fn a_window_opened_unfocused_is_never_handed_focus() {
        let mut mgr = FloatManager::new();
        let events = open_claiming(&mut mgr, &["<Tab>"], 50);
        let modal = open_with_lines(&mut mgr, &["modal"]);

        mgr.remove_windows(|w| w.id == modal);

        assert_eq!(mgr.focused_id, None, "{EXPECT_NO_PROMOTION}");
        assert!(!mgr.handle_focused_key(press("a")));
        assert!(!took_a_key(&mgr, events), "{CLAIM_LEAKED}");
    }

    const EXPECT_HIDDEN_NO_MOUSE: &str =
        "a hidden window must leave its old cells to the chat's mouse wheel";

    #[test]
    fn a_hidden_focused_split_gives_up_the_mouse() {
        let mut mgr = FloatManager::new();
        let id = open_split(&mut mgr, Split::Below, 10, true);
        let area = Rect::new(0, 0, 80, 40);
        let rect = Rect::new(0, 30, 80, 10);
        let inside = ratatui::layout::Position::new(rect.x + 1, rect.y + 1);
        render_into(&mut mgr, area, |m, f| m.view_split(f, Split::Below, rect));
        assert!(mgr.contains(inside));

        set_visible(&mut mgr, id, false);

        assert!(!mgr.contains(inside), "{EXPECT_HIDDEN_NO_MOUSE}");
    }

    const EXPECT_HIDDEN_NOT_OVERLAY: &str =
        "a hidden focused window must not count as an open overlay over the chat input";

    #[test]
    fn a_hidden_focused_split_is_not_an_open_overlay() {
        let mut mgr = FloatManager::new();
        let id = open_split(&mut mgr, Split::Below, 10, true);
        let area = Rect::new(0, 0, 80, 40);
        let rect = Rect::new(0, 30, 80, 10);
        render_into(&mut mgr, area, |m, f| m.view_split(f, Split::Below, rect));
        assert!(Overlay::is_open(&mgr), "{EXPECT_OPEN}");

        set_visible(&mut mgr, id, false);

        assert!(!Overlay::is_open(&mgr), "{EXPECT_HIDDEN_NOT_OVERLAY}");
    }

    const EXPECT_ZERO_RECT_NOOP: &str =
        "a zero-size rect must skip drawing: no Resize, no focused_rect";
    const EXPECT_CLOSE_TO_SPLIT: &str = "close_all must send Close to the split window";

    #[test_case(Rect::new(0, 30, 80, 0) ; "zero_height")]
    #[test_case(Rect::new(0, 30, 0, 10) ; "zero_width")]
    fn view_split_zero_size_rect_is_noop(rect: Rect) {
        let mut mgr = FloatManager::new();
        let id = open_split(&mut mgr, Split::Below, 10, true);
        let area = Rect::new(0, 0, 80, 40);
        render_into(&mut mgr, area, |m, f| m.view_split(f, Split::Below, rect));

        assert!(
            !heard(&mgr, id).iter().any(is_resize),
            "{EXPECT_ZERO_RECT_NOOP}",
        );
        assert!(
            !mgr.contains(ratatui::layout::Position::new(rect.x, rect.y)),
            "{EXPECT_ZERO_RECT_NOOP}",
        );
    }

    #[test]
    fn view_overlays_float_and_skips_coexisting_split() {
        let mut mgr = FloatManager::new();
        let config = FloatConfig {
            width: Dimension::Abs(20),
            height: Dimension::Abs(10),
            ..FloatConfig::default()
        };
        let float = mgr.open(config, make_lines(&["float"]), Vec::new(), true);
        let split = open_split(&mut mgr, Split::Below, 10, false);

        let area = Rect::new(0, 0, 80, 40);
        render_into(&mut mgr, area, |m, f| {
            let u = m.view(f, area, NO_CARET);
            assert_ne!(u, Rect::default(), "overlay pass must draw the float");
        });

        assert!(
            heard(&mgr, float).iter().any(is_resize),
            "the float must be drawn by the overlay pass",
        );
        assert!(
            !heard(&mgr, split).iter().any(is_resize),
            "{EXPECT_SPLIT_DRAWN}: overlay pass must skip the split",
        );

        let rect = Rect::new(0, 30, 80, 10);
        render_into(&mut mgr, area, |m, f| m.view_split(f, Split::Below, rect));
        assert!(
            heard(&mgr, split).iter().any(is_resize),
            "{EXPECT_SPLIT_DRAWN}: split joins layout via view_split",
        );
    }

    #[test]
    fn close_all_notifies_split_window() {
        let mut mgr = FloatManager::new();
        let id = open_split(&mut mgr, Split::Below, 10, true);

        mgr.close_all();
        assert!(!mgr.is_open(), "{EXPECT_CLOSED}");
        assert_eq!(
            heard(&mgr, id),
            [FloatEvent::Close],
            "{EXPECT_CLOSE_TO_SPLIT}"
        );
    }

    const EXPECT_NO_ROOM: &str = "a hidden window must ask for no room";
    const PROSE: &str = "one two three four five six seven eight nine ten";

    /// A body made for the chat can show in a window too, which has a width of
    /// its own. A narrower one draws more lines, a wider one fewer.
    #[test]
    fn a_markdown_buffer_follows_the_width_of_its_window() {
        let mut mgr = FloatManager::new();
        let line = SnapshotLine {
            layout: Some(LineLayout::Markdown {
                lines: 1,
                max_width: None,
            }),
            ..make_line(PROSE)
        };
        open_lines_in_caret_window(
            &mut mgr,
            vec![line],
            split_config(Split::Below, Dimension::Abs(5)),
            true,
        );

        for (width, lines) in [(80, 1), (30, 2), (24, 3)] {
            draw_one_frame(&mut mgr, Rect::new(0, 0, width, 40));
            let win = &mut mgr.windows[0];
            assert_eq!(win.cached_lines.len(), lines, "{width}");
            assert_invariants(win);
            win.set_cursor(lines - 1);
        }
        draw_one_frame(&mut mgr, Rect::new(0, 0, 80, 40));
        assert_invariants(&mgr.windows[0]);
    }

    /// A question over its choices: a plugin counts the lines it set, whatever
    /// the question takes on screen.
    #[test_case(80, 2 ; "wide")]
    #[test_case(24, 6 ; "narrow")]
    fn a_cursor_and_the_reserved_lines_count_lines_of_the_buffer(width: u16, document: usize) {
        const DOCUMENT_LINES: usize = 3;
        let mut mgr = FloatManager::new();
        let mut lines: Vec<_> = [PROSE, "", PROSE].map(make_line).to_vec();
        lines[0].layout = Some(LineLayout::Markdown {
            lines: DOCUMENT_LINES,
            max_width: None,
        });
        // The blank line between the paragraphs is a row too.
        let document = document + 1;
        lines.extend(["red", "green", "blue", "help"].map(make_line));
        let mut config = split_config(Split::Below, Dimension::Abs(20));
        config.cursor_line = true;
        config.reserved_top = DOCUMENT_LINES;
        config.reserved_bottom = 1;
        open_lines_in_caret_window(&mut mgr, lines, config, true);
        draw_one_frame(&mut mgr, Rect::new(0, 0, width, 40));

        let win = &mut mgr.windows[0];
        assert_eq!(
            (win.layout().reserved_top, win.layout().reserved_bot),
            (document, 1)
        );
        for (line, row) in [
            (0, document),
            (DOCUMENT_LINES + 1, document + 1),
            (99, document + 2),
        ] {
            win.set_cursor(line);
            assert_eq!(win.cursor_rows(), row..row + 1);
            assert_cursor_visible(win);
        }

        win.config.reserved_top = 0;
        win.set_cursor(1);
        assert_eq!(
            win.cursor_rows(),
            0..document,
            "a line of the source stands for it all"
        );
    }

    /// The host cannot say how far a line is from the top, so a cursor set before
    /// the first frame has to be found once the rows are known.
    #[test]
    fn a_cursor_below_a_document_is_in_view_from_the_first_frame() {
        let mut mgr = FloatManager::new();
        let document = SnapshotLine {
            layout: Some(LineLayout::Markdown {
                lines: 1,
                max_width: None,
            }),
            ..make_line(&[PROSE; 20].join(" "))
        };
        let mut config = split_config(Split::Below, Dimension::Abs(5));
        config.cursor_line = true;
        open_lines_in_caret_window(&mut mgr, vec![document, make_line("choice")], config, true);
        mgr.windows[0].set_cursor(1);
        draw_one_frame(&mut mgr, Rect::new(0, 0, 40, 40));
        assert_cursor_visible(&mgr.windows[0]);
    }

    /// The rows were colored for the theme before, and nothing else about the
    /// window changed.
    #[test]
    fn code_in_a_window_takes_the_colors_of_a_new_theme() {
        const THEMES: [&str; 2] = ["dracula", "tokyonight"];
        const COLORS_TIMEOUT: Duration = Duration::from_secs(10);
        const NO_COLORS: &str = "the colors never came";
        let is_colored = |span: &SnapshotSpan| {
            let SpanStyle::Inline(style) = &span.style else {
                return false;
            };
            matches!(style.fg, Some(SpanColor::Rgb(_)))
        };
        let mut lines = ["```rust", "fn main() {}", "```"].map(make_line).to_vec();
        lines[0].layout = Some(LineLayout::Markdown {
            lines: lines.len(),
            max_width: None,
        });
        let mut mgr = FloatManager::new();
        let config = split_config(Split::Below, Dimension::Abs(5));
        mgr.open(config, lines, Vec::new(), true);

        for name in THEMES {
            let before = Arc::clone(&mgr.windows[0].cached_lines);
            theme::set(theme::load_by_name(name).unwrap());
            let deadline = Instant::now() + COLORS_TIMEOUT;
            loop {
                draw_one_frame(&mut mgr, Rect::new(0, 0, 80, 40));
                let drawn = &mgr.windows[0].cached_lines;
                let mut spans = drawn.iter().flat_map(|line| &line.spans);
                if *drawn != before && spans.any(is_colored) {
                    break;
                }
                assert!(Instant::now() < deadline, "{NO_COLORS}: {name}");
                yield_now();
                let _ = mgr.tick();
            }
        }
    }

    const EXPECT_NO_PAINT: &str = "a hidden window must paint nothing";
    const EXPECT_NO_CLAIM: &str = "a hidden window must claim no keys";
    const HIDDEN_EXTENT: u16 = 6;

    /// Draws one frame in the same order the app does: splits, then panels,
    /// then floats. Returns how many splits and panels asked for room.
    fn draw_one_frame(mgr: &mut FloatManager, area: Rect) -> usize {
        let split_reqs = mgr.split_reqs(area);
        let splits = crate::components::split_layout::carve(area, &split_reqs);
        let panels = mgr.panel_reqs();
        let room_asked = split_reqs.len() + panels.len();

        render_into(mgr, area, |m, f| {
            for dir in Split::ALL {
                if let Some(rect) = splits.rect(dir) {
                    m.view_split(f, dir, rect);
                }
            }
            let mut y = splits.inner.y;
            for (idx, h) in panels {
                m.view_panel(f, idx, Rect::new(splits.inner.x, y, splits.inner.width, h));
                y += h;
            }
            m.view(f, splits.inner, NO_CARET);
        });

        room_asked
    }

    /// The claim rides on the paint: a window only gets keys once a frame has
    /// drawn it, so showing it again has to bring back room, paint and keys
    /// together.
    #[test_case(Split::None ; "float")]
    #[test_case(Split::Above ; "split_above")]
    #[test_case(Split::Below ; "split_below")]
    #[test_case(Split::Left ; "split_left")]
    #[test_case(Split::Right ; "split_right")]
    #[test_case(Split::Panel ; "panel")]
    fn a_hidden_window_of_any_kind_is_out_of_the_layout(split: Split) {
        let area = Rect::new(0, 0, 80, 40);
        let mut mgr = FloatManager::new();
        let config = FloatConfig {
            width: Dimension::Abs(HIDDEN_EXTENT),
            height: Dimension::Abs(HIDDEN_EXTENT),
            border: Border::None,
            split,
            visible: false,
            ..FloatConfig::default()
        };
        let keys = vec![claim("<Tab>")];
        let id = mgr.open(config, make_lines(&["x"]), keys, false);

        assert_eq!(draw_one_frame(&mut mgr, area), 0, "{EXPECT_NO_ROOM}");
        assert_eq!(mgr.windows[0].on_screen, Some(false), "{EXPECT_NO_PAINT}");
        assert!(!claimed(&mut mgr, press("<Tab>")), "{EXPECT_NO_CLAIM}");
        assert!(!took_a_key(&mgr, id), "{EXPECT_NO_CLAIM}");

        set_visible(&mut mgr, id, true);

        assert_eq!(
            draw_one_frame(&mut mgr, area) > 0,
            split != Split::None,
            "showing it asks for room again, except a float which never does"
        );
        assert_eq!(
            mgr.windows[0].on_screen,
            Some(true),
            "showing it paints it again"
        );
        assert!(claimed(&mut mgr, press("<Tab>")), "and its claim is back");
        assert!(took_a_key(&mgr, id), "{CLAIM_NOT_DELIVERED}");
    }

    #[test]
    fn panel_reqs_returns_visible_panels_sorted_by_order() {
        let mut mgr = FloatManager::new();
        let cfg1 = FloatConfig {
            split: Split::Panel,
            height: Dimension::Abs(5),
            order: 20,
            ..FloatConfig::default()
        };
        let cfg2 = FloatConfig {
            split: Split::Panel,
            height: Dimension::Abs(3),
            order: 10,
            ..FloatConfig::default()
        };

        mgr.open(cfg1, make_lines(&["a"]), Vec::new(), false);
        mgr.open(cfg2, make_lines(&["b"]), Vec::new(), false);

        let reqs = mgr.panel_reqs();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].1, 3, "order=10 should come first");
        assert_eq!(reqs[1].1, 5, "order=20 should come second");
    }

    #[test]
    fn panel_window_not_evicted_on_second_open() {
        let mut mgr = FloatManager::new();
        let cfg = FloatConfig {
            split: Split::Panel,
            height: Dimension::Abs(3),
            ..FloatConfig::default()
        };

        mgr.open(cfg.clone(), make_lines(&["a"]), Vec::new(), false);
        mgr.open(cfg, make_lines(&["b"]), Vec::new(), false);

        assert_eq!(mgr.panel_reqs().len(), 2);
    }

    #[test]
    fn hidden_panel_excluded_from_reqs() {
        let mut mgr = FloatManager::new();
        let cfg = FloatConfig {
            split: Split::Panel,
            height: Dimension::Abs(5),
            ..FloatConfig::default()
        };

        let id = mgr.open(cfg, make_lines(&["a"]), Vec::new(), false);
        assert_eq!(mgr.panel_reqs().len(), 1);

        set_visible(&mut mgr, id, false);
        assert_eq!(mgr.panel_reqs().len(), 0);

        set_visible(&mut mgr, id, true);
        assert_eq!(mgr.panel_reqs().len(), 1);
    }

    #[test]
    fn focus_fallback_skips_panel_windows() {
        let mut mgr = FloatManager::new();

        let panel_cfg = FloatConfig {
            split: Split::Panel,
            height: Dimension::Abs(5),
            ..FloatConfig::default()
        };
        mgr.open(panel_cfg, make_lines(&["panel"]), Vec::new(), false);
        let modal = open_with_lines(&mut mgr, &["modal"]);
        assert_eq!(mgr.focused_id, Some(modal));

        mgr.close(modal);

        assert_eq!(
            mgr.focused_id, None,
            "focus must not fall back to a panel window"
        );
        assert_eq!(mgr.windows.len(), 1, "panel window must survive");
    }

    fn caret_row(parts: CaretRow) -> SnapshotLine {
        SnapshotLine {
            spans: parts
                .iter()
                .map(|&(text, is_caret)| SnapshotSpan {
                    text: text.to_string(),
                    style: if is_caret {
                        SpanStyle::Named(CURSOR_STYLE_NAME.into())
                    } else {
                        SpanStyle::Default
                    },
                })
                .collect(),
            layout: None,
        }
    }

    fn open_lines_in_caret_window(
        mgr: &mut FloatManager,
        lines: Vec<SnapshotLine>,
        config: FloatConfig,
        focus: bool,
    ) -> u32 {
        mgr.open(config, lines, Vec::new(), focus)
    }

    fn caret_window_config(reserved_top: usize, reserved_bottom: usize) -> FloatConfig {
        FloatConfig {
            reserved_top,
            reserved_bottom,
            ..split_config(Split::Below, Dimension::Abs(CARET_WINDOW.height))
        }
    }

    fn open_caret_window(
        mgr: &mut FloatManager,
        rows: &[CaretRow],
        reserved_top: usize,
        reserved_bottom: usize,
        focus: bool,
    ) -> u32 {
        open_lines_in_caret_window(
            mgr,
            rows.iter().map(|row| caret_row(row)).collect(),
            caret_window_config(reserved_top, reserved_bottom),
            focus,
        )
    }

    fn paint_caret_window(mgr: &mut FloatManager) -> Option<Position> {
        render_into(mgr, CARET_SCREEN, |m, f| {
            m.view_split(f, Split::Below, CARET_WINDOW);
            m.view(f, CARET_SCREEN, NO_CARET);
        });
        mgr.focused_caret()
    }

    fn cell_at(col: u16, row: u16) -> Option<Position> {
        Some(Position::new(CARET_WINDOW.x + col, CARET_WINDOW.y + row))
    }

    #[test_case(PROMPT_ROW, 0, 0 => cell_at(2, 0) ; "ascii_prefix")]
    #[test_case(&[&[("a漢", false), ("b", true)]], 0, 0 => cell_at(3, 0) ; "cjk_before_the_caret")]
    #[test_case(&[&[("body", false)], &[(CARET_PREFIX, false), ("x", true)]], 0, 1 => cell_at(2, 4) ; "pinned_bottom_row")]
    #[test_case(&[&[(CARET_PREFIX, false), ("q", true)], &[("body", false)]], 1, 0 => cell_at(2, 0) ; "pinned_top_row")]
    #[test_case(&[&[("first", true)], &[("second", true)]], 0, 0 => cell_at(0, 0) ; "first_cursor_span_wins")]
    #[test_case(&[&[(CARET_PREFIX, false), ("q", true)], &[("body ", false), ("z", true)]], 1, 0 => cell_at(2, 0) ; "top_band_beats_body")]
    #[test_case(&[&[("body ", false), ("z", true)], &[(CARET_PREFIX, false), ("q", true)]], 0, 1 => cell_at(5, 0) ; "body_beats_bottom_band")]
    #[test_case(&[&[("a\nb", false), ("c", true)]], 0, 0 => cell_at(2, 0) ; "newline_before_the_caret_paints_nothing")]
    #[test_case(&[&[("abcdefghijklmn", false), ("x", true)]], 0, 0 => None ; "clipped_past_the_right_edge")]
    #[test_case(&[&[("abcdefghijk", false), ("漢", true)]], 0, 0 => None ; "wide_caret_cut_by_the_edge")]
    #[test_case(&[&[("no caret here", false)]], 0, 0 => None ; "no_cursor_span")]
    fn focused_window_reports_its_cursor_span(
        rows: &[CaretRow],
        reserved_top: usize,
        reserved_bottom: usize,
    ) -> Option<Position> {
        let mut mgr = FloatManager::new();
        open_caret_window(&mut mgr, rows, reserved_top, reserved_bottom, true);
        paint_caret_window(&mut mgr)
    }

    #[test_case(3, 6 => cell_at(2, 3) ; "caret_row_counts_from_the_scrolled_viewport")]
    #[test_case(0, 6 => None ; "caret_scrolled_below_the_viewport")]
    #[test_case(SCROLL_ROWS, 2 => None ; "caret_scrolled_above_the_viewport")]
    fn scrolled_window_reports_caret_relative_to_the_viewport(
        scroll_offset: usize,
        caret_row_idx: usize,
    ) -> Option<Position> {
        let mut mgr = FloatManager::new();
        let lines = (0..SCROLL_ROWS)
            .map(|i| {
                if i == caret_row_idx {
                    caret_row(&[(CARET_PREFIX, false), ("c", true)])
                } else {
                    make_line("row")
                }
            })
            .collect();
        open_lines_in_caret_window(&mut mgr, lines, caret_window_config(0, 0), true);
        mgr.windows[0].scroll_offset = scroll_offset;
        paint_caret_window(&mut mgr)
    }

    #[test]
    fn caret_under_the_scrollbar_is_not_reported() {
        let mut mgr = FloatManager::new();
        let lines = (0..SCROLL_ROWS)
            .map(|i| {
                if i == 0 {
                    caret_row(&[(LAST_COLUMN_PADDING, false), ("c", true)])
                } else {
                    make_line("row")
                }
            })
            .collect();
        open_lines_in_caret_window(&mut mgr, lines, caret_window_config(0, 0), true);
        assert_eq!(paint_caret_window(&mut mgr), None, "{EXPECT_NO_CARET}");
    }

    #[test]
    fn caret_sits_inside_the_border() {
        let mut mgr = FloatManager::new();
        let config = FloatConfig {
            border: Border::Rounded,
            ..caret_window_config(0, 0)
        };
        let lines = PROMPT_ROW.iter().map(|row| caret_row(row)).collect();
        open_lines_in_caret_window(&mut mgr, lines, config, true);
        assert_eq!(paint_caret_window(&mut mgr), cell_at(3, 1));
    }

    #[test]
    fn caret_is_measured_after_a_spinner_bakes_to_its_glyph() {
        let mut mgr = FloatManager::new();
        let spans = [
            (
                SPINNER_PLACEHOLDER,
                SpanStyle::Named(SPINNER_STYLE_NAME.into()),
            ),
            ("c", SpanStyle::Named(CURSOR_STYLE_NAME.into())),
        ]
        .map(|(text, style)| SnapshotSpan {
            text: text.into(),
            style,
        });
        let line = SnapshotLine {
            spans: spans.to_vec(),
            layout: None,
        };
        open_lines_in_caret_window(&mut mgr, vec![line], caret_window_config(0, 0), true);

        let glyph_cols = spinner_str(animation_elapsed_ms()).width();
        assert_ne!(glyph_cols, SPINNER_PLACEHOLDER.width());
        assert_eq!(
            paint_caret_window(&mut mgr),
            cell_at(u16::try_from(glyph_cols).unwrap(), 0)
        );
    }

    #[test]
    fn unfocused_window_reports_no_caret() {
        let mut mgr = FloatManager::new();
        open_caret_window(&mut mgr, PROMPT_ROW, 0, 0, false);
        assert_eq!(paint_caret_window(&mut mgr), None, "{EXPECT_NO_CARET}");
    }

    #[test]
    fn caret_goes_when_the_span_does() {
        let mut mgr = FloatManager::new();
        let id = open_caret_window(&mut mgr, PROMPT_ROW, 0, 0, true);
        assert_eq!(
            paint_caret_window(&mut mgr),
            cell_at(2, 0),
            "{EXPECT_CARET}"
        );

        let row = caret_row(&[(CARET_PREFIX, false), ("cd", false)]);
        mgr.show(id, vec![row]);
        assert_eq!(paint_caret_window(&mut mgr), None, "{EXPECT_NO_CARET}");
    }

    #[test]
    fn hidden_window_leaves_no_caret_behind() {
        let mut mgr = FloatManager::new();
        open_caret_window(&mut mgr, PROMPT_ROW, 0, 0, true);
        assert_eq!(
            paint_caret_window(&mut mgr),
            cell_at(2, 0),
            "{EXPECT_CARET}"
        );

        mgr.windows[0].config.visible = false;
        assert_eq!(paint_caret_window(&mut mgr), None, "{EXPECT_NO_CARET}");
    }
}
