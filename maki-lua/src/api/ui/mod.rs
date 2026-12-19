use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use maki_agent::UiWaker;
use maki_agent::tools::compact_duration;
use maki_highlight::{DEFAULT_COLOR_NAME, SegmentColor};
use maki_lua_macro::{lua_fn, lua_table};
use maki_storage::id::{MakiId, MakiIdParseError};
use mlua::{Lua, Result as LuaResult, Table};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::mpsc::unbounded_channel;

use crate::api::action::run_plugin_action;
use crate::api::keymap::{
    CursorShape, CursorStyle, InputMode, accept_key, switch_cursor, switch_mode,
};
use crate::api::util::command::{
    Anchor, Border, BuiltinAction, BuiltinSegment, ChatItem, ChatItemStatus, Dimension,
    FloatConfig, HintEntries, HintEntry, HintWriter, InputDecorate, InputEdit, InputMarks,
    InputRequest, InputSubmit, OverrideEntry, SegmentEntry, Split, TextEdit, TitlePos, UiAction,
    WinCommand, WinEvent, ui_json_roundtrip, ui_roundtrip, ui_send,
};
use crate::api::util::convert::{TableExt, reject_unknown_fields, required};
use crate::api::util::pair::{Pair, err_pair, try_pair};
use crate::docs::{FnDoc, ParamDoc};
use crate::key::Key;
use crate::plugin_permissions::{PluginReach, SENDS_PROMPT, require};
pub(crate) mod blit;
pub(crate) mod buf;
pub(crate) mod marks;
pub(crate) mod syntax;
pub(crate) mod win;

use crate::runtime::{Lineage, highlight_job, plugin_loaded, with_task_bufs};
use marks::{InputRule, InputRuleStore, PatternRule, parse_mark, parse_pushed_mark};
use syntax::parse_syntax;

const CHAT_ITEM_ID_ERR: &str = "chat_item: id must be a non-blank string";
const CHAT_ITEM_SESSION_ERR: &str = "chat_item: 'session' is required";
const CHAT_ITEM_TITLE_ERR: &str = "chat_item: title must be a non-blank string";
const CHAT_ITEM_STATUS_ERR: &str =
    "chat_item: status must be \"running\", \"done\", \"failed\", or \"cancelled\"";
const CHAT_ITEM_DEFAULT_LABEL: &str = "item";
const STATUS_SEGMENT_ID_ERR: &str = "status_segment: id must be a non-blank string";
const STATUS_SEGMENT_TEXT_ERR: &str = "status_segment: 'text' is required unless removing";
const STATUS_SEGMENT_DEFAULT_STYLE: &str = "status_dim";
const STATUS_OVERRIDE_TARGET_ERR: &str = "status_override: 'target' must be a non-blank string";
const STATUS_OVERRIDE_UNKNOWN_TARGET_ERR: &str = "status_override: 'target' must be one of thinking, fast, workflow, restricted, yolo, context, cost, global_cost, cwd, model";
const STATUS_OVERRIDE_TEXT_ERR: &str =
    "status_override: 'text' is required unless 'hide' or 'remove'";
use win::{WinHandle, WinSender};

/// `fg`, `bg` and six modifiers.
const UI_STYLE_FIELDS: usize = 8;
const INPUT_EDIT: &str = "input_edit";
const INPUT_DECORATE: &str = "input_decorate";
const INPUT_SUBMIT: &str = "input_submit";
const OPEN_WIN: &str = "open_win";
const SET_STATUS_HINT: &str = "set_status_hint";
const SESSION_OPT: &str = "session";
const SINGLE_EDIT_KEYS: [&str; 3] = ["start", "stop", "text"];
const NOT_A_LIST_ERR: &str = "is a list of tables, so wrap a single one in {}";
const MIXED_EDIT_SHAPES_ERR: &str =
    "input_edit: pass either 'edits' or 'start'/'stop'/'text', not both";
const MARKS_HALVES_ERR: &str = "input_edit: 'marks' and 'ns' go together";
/// A handler can outlive its load, and the unload that clears its marks has
/// already reached the UI, so marks it pushed then would stay for good.
const UNLOADED_MARKS_ERR: &str = "the plugin is unloaded, so it can push no marks";
const EDIT_OPTIONS: &[&str] = &[
    "edits",
    "start",
    "stop",
    "text",
    "version",
    "session_id",
    "cursor",
    "anchor",
    "strict",
    "marks",
    "ns",
];
const DECORATE_OPTIONS: &[&str] = &["session_id", "version", "ns", "marks"];
/// A `text` field would read as "send this", but what goes out is always the
/// text on screen, so it is refused.
const SUBMIT_OPTIONS: &[&str] = &["session_id", "version"];
const INPUT_RULES: &str = "input_rules";
const RULE_OPTIONS: &[&str] = &["ns", "pattern", "mark", "treesitter"];
const RULE_HALVES_ERR: &str = "input_rules: 'pattern' and 'mark' go together";
const SYNTAX_ALONE_ERR: &str =
    "input_rules: 'treesitter' takes the place of 'pattern' and 'mark', not both";

/// A focused window is handed every key the host does not answer itself, so a
/// list of keys to take on top of that claims nothing it does not already
/// have. Refused rather than ignored: a plugin writing one has the wrong model
/// of who is reading the keyboard, and that is worth an error it can read.
const FOCUSED_CLAIM_ERR: &str =
    "a focused window already receives every key, so `keys` belongs to `focus = false` windows";

/// Each plugin gets one slot that shows in every tab, and one more for each
/// session it names. One plugin serves all the tabs, so without the session
/// in the key a hint about one chat would show up in all of them.
pub(crate) struct HintStore {
    hints: BTreeMap<HintSlot, Vec<(String, String)>>,
    /// Plugin-keyed status bar segments, id-keyed within a plugin and a
    /// session so one id's update never touches another's and removal is
    /// exact.
    segments: BTreeMap<HintSlot, BTreeMap<String, (String, String)>>,
    /// Plugin-keyed overrides of the built-in segments, target-keyed within
    /// a plugin and a session so one target's update never touches another's
    /// and removal is exact.
    overrides: BTreeMap<HintSlot, BTreeMap<BuiltinSegment, OverrideEntry>>,
}

/// A `None` session shows in every tab.
type HintSlot = (Arc<str>, Option<MakiId>);

impl HintStore {
    pub fn new() -> Self {
        Self {
            hints: BTreeMap::new(),
            segments: BTreeMap::new(),
            overrides: BTreeMap::new(),
        }
    }

    /// Empty {spans} clear. Without a session they wipe every slot of the
    /// plugin, so a plain `set_status_hint(nil)` still hides all it shows,
    /// like it did back when a plugin had only one hint.
    pub fn set(&mut self, plugin: Arc<str>, session: Option<MakiId>, spans: Vec<(String, String)>) {
        match (spans.is_empty(), session) {
            (false, _) => {
                self.hints.insert((plugin, session), spans);
            }
            (true, Some(_)) => {
                self.hints.remove(&(plugin, session));
            }
            (true, None) => self.clear_plugin(&plugin),
        }
    }

    pub fn set_segment(
        &mut self,
        plugin: Arc<str>,
        session: Option<MakiId>,
        id: String,
        text: String,
        style: String,
    ) {
        self.segments
            .entry((plugin, session))
            .or_default()
            .insert(id, (text, style));
    }

    /// Removes one id from one slot: the copy of the session it names, or
    /// the copy that shows in every tab. A tab's segment is its own, so
    /// clearing one leaves the other tabs alone.
    pub fn remove_segment(&mut self, plugin: &str, session: Option<MakiId>, id: &str) {
        let slots: Vec<HintSlot> = self
            .segments
            .keys()
            .filter(|(owner, owner_session)| owner.as_ref() == plugin && *owner_session == session)
            .cloned()
            .collect();
        for slot in slots {
            let empty = if let Some(by_id) = self.segments.get_mut(&slot) {
                by_id.remove(id);
                by_id.is_empty()
            } else {
                false
            };
            if empty {
                self.segments.remove(&slot);
            }
        }
    }

    pub fn remove_segments(&mut self, plugin: &str) {
        self.segments
            .retain(|(owner, _), _| owner.as_ref() != plugin);
    }

    pub fn set_override(
        &mut self,
        plugin: Arc<str>,
        session: Option<MakiId>,
        target: BuiltinSegment,
        entry: OverrideEntry,
    ) {
        self.overrides
            .entry((plugin, session))
            .or_default()
            .insert(target, entry);
    }

    /// Removes one target from one slot: the copy of the session it names,
    /// or the copy that applies in every tab. A tab's override is its own, so
    /// clearing one leaves the other tabs alone.
    pub fn remove_override(
        &mut self,
        plugin: &str,
        session: Option<MakiId>,
        target: BuiltinSegment,
    ) {
        let slots: Vec<HintSlot> = self
            .overrides
            .keys()
            .filter(|(owner, owner_session)| owner.as_ref() == plugin && *owner_session == session)
            .cloned()
            .collect();
        for slot in slots {
            let empty = if let Some(by_target) = self.overrides.get_mut(&slot) {
                by_target.remove(&target);
                by_target.is_empty()
            } else {
                false
            };
            if empty {
                self.overrides.remove(&slot);
            }
        }
    }

    pub fn remove_overrides(&mut self, plugin: &str) {
        self.overrides
            .retain(|(owner, _), _| owner.as_ref() != plugin);
    }

    pub fn clear_plugin(&mut self, plugin: &str) {
        self.hints.retain(|(owner, _), _| owner.as_ref() != plugin);
        self.segments
            .retain(|(owner, _), _| owner.as_ref() != plugin);
        self.overrides
            .retain(|(owner, _), _| owner.as_ref() != plugin);
    }

    pub fn clear_session(&mut self, session: MakiId) {
        self.hints.retain(|(_, owner), _| *owner != Some(session));
        self.segments
            .retain(|(_, owner), _| *owner != Some(session));
        self.overrides
            .retain(|(_, owner), _| *owner != Some(session));
    }

    pub fn snapshot_entries(&self) -> HintEntries {
        self.hints
            .iter()
            .map(|((plugin, session), spans)| HintEntry {
                plugin: Arc::clone(plugin),
                session: *session,
                spans: spans.clone(),
            })
            .collect()
    }

    pub fn snapshot_segments(&self) -> Vec<SegmentEntry> {
        self.segments
            .iter()
            .flat_map(|((plugin, session), by_id)| {
                by_id.iter().map(|(id, (text, style))| SegmentEntry {
                    plugin: Arc::clone(plugin),
                    id: id.clone(),
                    session: *session,
                    text: text.clone(),
                    style: style.clone(),
                })
            })
            .collect()
    }

    pub fn snapshot_overrides(&self) -> Vec<OverrideEntry> {
        self.overrides
            .iter()
            .flat_map(|((plugin, session), by_target)| {
                by_target.values().map(|entry| OverrideEntry {
                    plugin: Arc::clone(plugin),
                    target: entry.target,
                    session: *session,
                    hidden: entry.hidden,
                    text: entry.text.clone(),
                    style: entry.style.clone(),
                })
            })
            .collect()
    }
}

/// The windows each plugin has open, so unloading it can take them down.
///
/// A window is the one thing a plugin puts on screen that the host cannot
/// otherwise revoke. The handle lives in the plugin's module table, and a
/// module nobody references any more goes only when the Lua collector next
/// runs. Until then the float is on screen with its key loop cancelled along
/// with the load, and every key it claimed is swallowed on the way to a
/// channel nobody reads: `/reload` would leave the user's `<CR>` doing
/// nothing until a collection they cannot ask for.
#[derive(Default)]
pub(crate) struct WinStore {
    open: BTreeMap<Arc<str>, Vec<WinSender>>,
}

impl WinStore {
    /// Drops the windows that have already gone on the way in, so a plugin
    /// opening and closing one per keystroke does not grow this for the run.
    fn track(&mut self, plugin: Arc<str>, cmd_tx: WinSender) {
        let windows = self.open.entry(plugin).or_default();
        windows.retain(|tx| !tx.is_disconnected());
        windows.push(cmd_tx);
    }

    /// The same command the plugin's own `win:close()` sends, so the window
    /// leaves by the one path every other window leaves by and the plugin's
    /// loop still hears the close it is waiting on.
    pub fn close_plugin(&mut self, plugin: &str) {
        for tx in self.open.remove(plugin).unwrap_or_default() {
            tx.send(WinCommand::Close);
        }
    }
}

/// Hints leave with their session. A tab that moves on to a new chat would
/// inherit them otherwise, and a closed tab would leave them here for good.
pub(crate) fn clear_session_hints(lua: &Lua, session: MakiId) {
    if let Some(mut store) = lua.app_data_mut::<HintStore>() {
        store.clear_session(session);
    }
    publish_hint_snapshot(lua);
}

fn session_opt(func: &str, opts: &Table) -> LuaResult<Option<MakiId>> {
    let Some(raw) = opts.opt::<String>(SESSION_OPT)? else {
        return Ok(None);
    };
    raw.parse().map(Some).map_err(|e: MakiIdParseError| {
        mlua::Error::runtime(format!("{func}: bad {SESSION_OPT} {raw:?}: {e}"))
    })
}

pub(crate) fn publish_hint_snapshot(lua: &Lua) {
    if let Some(store) = lua.app_data_ref::<HintStore>() {
        let entries = store.snapshot_entries();
        let segments = store.snapshot_segments();
        let overrides = store.snapshot_overrides();
        if let Some(writer) = lua.app_data_ref::<HintWriter>() {
            writer.publish(entries, segments, overrides);
        }
    }
}

pub(crate) fn parse_footer(tbl: &Table) -> LuaResult<Vec<(String, String)>> {
    let footer_tbl: Table = match tbl.get("footer") {
        Ok(t) => t,
        Err(_) => return Ok(Vec::new()),
    };
    footer_tbl
        .sequence_values::<Table>()
        .map(|entry| {
            let entry = entry?;
            Ok((entry.get(1)?, entry.get(2)?))
        })
        .collect()
}

/// Creates a new buffer for building UI content. The first buffer
/// created in a task becomes the "live" buffer, streamed to the UI while
/// the tool runs, which is what the tool's own output pane wants. A
/// float that opens during a tool call would take that spot away, so
/// create its buffer with `{ scratch = true }`. It matches nvim's
/// `nvim_create_buf(false, true)`. A buffer belongs to the task that
/// made it, so this throws at a plugin's top level.
///
/// @param opts table? Optional. `scratch` (boolean) keeps the buffer out of the live slot, default false.
/// @return (Buf) Buffer handle.
/// @example
/// -- The tool's output pane:
/// local out = maki.ui.buf()
/// out:line("hello world")
///
/// -- A float raised during a tool call needs its own buffer:
/// local toast = maki.ui.buf({ scratch = true })
/// toast:line("copied!")
#[lua_fn]
fn buf(lua: &Lua, opts: Option<Table>) -> LuaResult<buf::BufHandle> {
    let scratch = opts.and_then(|t| t.opt_bool("scratch")).unwrap_or(false);
    with_task_bufs(lua, |store| {
        if scratch {
            store.create()
        } else {
            store.create_live()
        }
    })
}

/// Looks up a color the syntax theme names, such as "background",
/// "foreground" or "accent". For the styles the UI paints with, use
/// `maki.ui.theme_style`.
///
/// @param name string Syntax theme color name, e.g. "accent" or "background".
/// @return (string|nil) "#rrggbb" for a truecolor theme, a palette index as a
///   string like "4" when the theme names an ANSI color, or "default" for the
///   terminal's own color. Nil only when the name is unknown. Every form can be
///   passed straight to a span's `fg`/`bg`.
/// @example
/// local accent = maki.ui.theme_color("accent")
/// if accent then
///   buf:line({ { "note", { fg = accent, bold = true } } })
/// end
#[lua_fn]
fn theme_color(lua: &Lua, name: String) -> LuaResult<mlua::Value> {
    let Some(color) = maki_highlight::theme_color(&name) else {
        return Ok(mlua::Value::Nil);
    };
    Ok(mlua::Value::String(
        lua.create_string(segment_color_to_lua(color))?,
    ))
}

/// Looks up a named style from the current theme. The names are the ones a span
/// already takes as a string ("dim", "item_selected", "keybind_section",
/// "diff_old", ...), so `{ text, "dim" }` and `theme_style("dim")` paint the
/// same. Reach for the table when you need the parts, say to keep a style's
/// foreground over a background of your own. A span styled "cursor" also marks
/// the caret of a focused window, see the `focus` option of `maki.ui.open_win`.
///
/// @param name string Style name, the same spelling a span accepts.
/// @return (table|nil) `{fg?, bg?, bold?, italic?, underline?, dim?,
///   strikethrough?, reversed?}`, ready to use as a span style. Colors are
///   spelled as in `maki.ui.theme_color`. Nil when the name is unknown, and an
///   empty table when the theme leaves that style unset.
/// @example
/// local sel = maki.ui.theme_style("item_selected")
/// local dim = maki.ui.theme_style("dim")
/// buf:line({ { "note", { fg = dim.fg, bg = sel.bg } } })
#[lua_fn]
fn theme_style(lua: &Lua, name: String) -> LuaResult<mlua::Value> {
    let Some(style) = maki_highlight::ui_style(&name) else {
        return Ok(mlua::Value::Nil);
    };
    let tbl = lua.create_table_with_capacity(0, UI_STYLE_FIELDS)?;
    for (key, color) in [("fg", style.fg), ("bg", style.bg)] {
        if let Some(c) = color {
            tbl.raw_set(key, segment_color_to_lua(c))?;
        }
    }
    for (key, on) in [
        ("bold", style.bold),
        ("italic", style.italic),
        ("underline", style.underline),
        ("dim", style.dim),
        ("strikethrough", style.strikethrough),
        ("reversed", style.reversed),
    ] {
        if on {
            tbl.raw_set(key, true)?;
        }
    }
    Ok(mlua::Value::Table(tbl))
}

/// Syntax-highlights a chunk of source code. Returns a table of styled
/// lines that you can feed into a buffer. Each line is a list of
/// `{text, style}` spans where style is a `{fg, bold?, italic?, underline?}` table.
///
/// `fg` is "#rrggbb" for a truecolor theme, a palette index as a string like
/// "4" when the theme names an ANSI color, or "default" for the terminal's own
/// color. Pass the span straight to `buf:line` and it resolves correctly in
/// every case.
///
/// @param code string Source text to highlight.
/// @param lang string Language identifier, e.g. "rust", "python".
/// @param opts table? Options. Fields:
///   - independent (boolean): highlight each line without cross-line context. Default false.
///   - prefix (string): the lines before `code`, used as token context. A trailing newline is optional. Only the nearest lines fitting within 16 KiB are parsed, so a comment or string opened before them is missed. Default "".
/// @return (table) Lines: `{ { {text, style}, ... }, ... }`. Each style is `{fg, bold?, italic?, underline?}`.
/// @example
/// local lines = maki.ui.highlight("fn main() {}", "rust")
/// for _, spans in ipairs(lines) do
///   buf:line(spans)
/// end
#[lua_fn]
async fn highlight(lua: Lua, code: String, lang: String, opts: Option<Table>) -> LuaResult<Table> {
    let independent = opts
        .as_ref()
        .and_then(|t| t.opt_bool("independent"))
        .unwrap_or(false);
    let prefix = opts
        .and_then(|t| t.get::<String>("prefix").ok())
        .unwrap_or_default();
    let segments = highlight_job(&lua, move || {
        if independent {
            maki_highlight::highlight_lines_independent(&lang, &code)
        } else {
            maki_highlight::highlight_code(&lang, &code, &prefix)
        }
    })
    .await;
    segments_to_lua_lines(&lua, &segments)
}

/// Renders Markdown into styled lines ready to display in a buffer.
/// Each span's style is either a named string ("bold", "heading",
/// "inline_code", etc.) or a `{fg, bold?, italic?, underline?}` table
/// for syntax-highlighted code blocks.
///
/// @param text string Markdown source.
/// @param width integer Wrap width in columns.
/// @return (table) Lines: `{ { {text, style}, ... }, ... }`.
/// @example
/// local size = maki.ui.terminal_size()
/// local lines = maki.ui.markdown("# Hello\n\nSome **bold** text.", size.cols)
/// for _, spans in ipairs(lines) do
///   buf:line(spans)
/// end
#[lua_fn]
async fn markdown(lua: Lua, text: String, width: u16) -> LuaResult<Table> {
    let lines = highlight_job(&lua, move || maki_markdown::render::render(&text, width)).await;
    markdown_lines_to_lua(&lua, &lines)
}

/// Formats a number of seconds into a short, human-friendly string.
/// Useful for displaying elapsed time in status messages.
///
/// @param secs integer Duration in seconds.
/// @return (string) Human-readable duration, e.g. "1m30s".
/// @example
/// maki.ui.humantime(90)   -- "1m30s"
/// maki.ui.humantime(3661) -- "1h1m1s"
#[lua_fn]
fn humantime(_lua: &Lua, secs: u64) -> LuaResult<String> {
    Ok(compact_duration(secs))
}

/// Returns the current terminal size. Handy for sizing floating windows
/// or wrapping text to fit the screen.
///
/// @return (table) `{cols, rows}`, terminal width and height in characters.
/// @example
/// local size = maki.ui.terminal_size()
/// local half_width = math.floor(size.cols / 2)
#[lua_fn]
fn terminal_size(lua: &Lua) -> LuaResult<Table> {
    let (cols, rows) = crossterm::terminal::size().unwrap_or((80, 24));
    let tbl = lua.create_table()?;
    tbl.set("cols", cols)?;
    tbl.set("rows", rows)?;
    Ok(tbl)
}

/// Returns the display width of a string in terminal cells, matching
/// how `ratatui` measures text.
///
/// @param text string The text to measure.
/// @return (integer) Number of display cells the text occupies.
/// @example
/// local w = maki.ui.display_width("hello")
#[lua_fn]
fn display_width(_lua: &Lua, text: String) -> LuaResult<usize> {
    use unicode_width::UnicodeWidthStr;
    Ok(text.width())
}

/// Splits a string at a display-cell boundary.
///
/// @param text string The text to split.
/// @param max_width integer Maximum display cells for the head.
/// @return (table) `{head = string, tail = string}`.
/// @example
/// local t = maki.ui.truncate_text("hello world", 5)
/// -- t.head == "hello", t.tail == " world"
#[lua_fn]
fn truncate_text(lua: &Lua, text: String, max_width: usize) -> LuaResult<Table> {
    use unicode_width::UnicodeWidthChar;
    let mut width = 0;
    let mut idx = 0;
    for (i, c) in text.char_indices() {
        let w = UnicodeWidthChar::width(c).unwrap_or(0);
        if width + w > max_width {
            break;
        }
        width += w;
        idx = i + c.len_utf8();
    }
    let tbl = lua.create_table()?;
    tbl.set("head", &text[..idx])?;
    tbl.set("tail", &text[idx..])?;
    Ok(tbl)
}

/// Shows a short-lived message in the status bar, such as "copied!" or a
/// transient warning. Without a UI, the message goes to the log.
///
/// @param msg string Message text.
/// @return
/// @example
/// maki.ui.flash("Copied to clipboard!")
#[lua_fn]
fn flash(
    _lua: &Lua,
    #[ctx] tx: Option<UnboundedSender<UiAction>>,
    #[ctx] plugin: Arc<str>,
    msg: String,
) -> LuaResult<()> {
    if ui_send(tx.as_ref(), UiAction::Flash(msg.clone())).is_err() {
        tracing::info!(plugin = %plugin, "{msg}");
    }
    Ok(())
}

/// Sets the terminal emulator's window title. Pass an empty string to
/// clear it.
///
/// The title passes through tmux, GNU screen, and zellij untouched, and
/// control characters are stripped, so model text cannot inject escape
/// sequences into the terminal. On exit maki hands the title back to the
/// shell, on terminals that support the title stack.
///
/// @param title string New window title, e.g. `"● 3/5 tests"`.
/// @return
/// @example
/// maki.ui.set_window_title("maki: " .. session_name)
/// -- Give the title back to the shell:
/// maki.ui.set_window_title("")
#[lua_fn]
fn set_window_title(
    _lua: &Lua,
    #[ctx] tx: Option<UnboundedSender<UiAction>>,
    title: String,
) -> LuaResult<()> {
    let _ = ui_send(tx.as_ref(), UiAction::SetWindowTitle(title));
    Ok(())
}

/// Switches the chat input to normal mode (`"n"`) or insert mode (`"i"`),
/// like leaving and entering insert mode in Neovim.
///
/// The mode is global and stays until a plugin switches it again, apart from
/// the times [Modes](/docs/lua-api/#modes) lists. It applies at once:
/// `maki.fn.mode()` returns it and the next key is matched against it. If
/// your plugin unloads while the input is in normal mode, maki switches it
/// back to insert mode.
///
/// Throws on any mode but `"n"` and `"i"`.
///
/// @param mode string `"n"` or `"i"`.
/// @return
/// @example
/// maki.keymap.set("n", "i", function() maki.ui.set_mode("i") end)
#[lua_fn]
fn set_mode(lua: &Lua, #[ctx] plugin: Arc<str>, mode: String) -> LuaResult<()> {
    switch_mode(lua, InputMode::parse(&mode)?, &plugin);
    Ok(())
}

const SET_CURSOR_SHAPE: &str = "set_cursor_shape";
const CURSOR_SHAPE_OPTIONS: &[&str] = &["blink"];

/// Sets the shape of the chat input's cursor, like Neovim's `guicursor`.
///
/// Until a plugin calls this, the cursor looks the way you set up your
/// terminal. `"default"` restores that look, and so does unloading the
/// plugin that set the current shape.
///
/// Terminals set shape and blink together, so any shape other than
/// `"default"` also sets blinking. Leave out `blink` for a steady cursor.
///
/// Throws on an unknown shape or option.
///
/// @param shape string `"block"`, `"bar"`, `"underline"` or `"default"`.
/// @param opts table? Optional. `blink` (boolean) blinks the cursor, default false.
/// @return
/// @example
/// maki.api.create_autocmd("ModeChanged", {
///   callback = function(ev)
///     maki.ui.set_cursor_shape(ev.data.new_mode == "n" and "block" or "bar")
///   end,
/// })
#[lua_fn]
fn set_cursor_shape(
    lua: &Lua,
    #[ctx] plugin: Arc<str>,
    shape: String,
    opts: Option<Table>,
) -> LuaResult<()> {
    if let Some(opts) = &opts {
        reject_unknown_fields(opts, CURSOR_SHAPE_OPTIONS, SET_CURSOR_SHAPE)?;
    }
    let style = CursorStyle::new(
        CursorShape::parse(&shape)?,
        opts.and_then(|t| t.opt_bool("blink")).unwrap_or(false),
    );
    switch_cursor(lua, style, &plugin);
    Ok(())
}

/// Adds or updates a plugin-owned item in the transcript of one chat
/// session. Call with `status = "running"` to create it, then with a
/// terminal status to close it. A terminal call for an id the transcript has
/// not seen creates the item already closed, so no update is lost when the
/// running call never reached the transcript.
///
/// Every call must pass `id`, `session` and `title`. Ids only need to be
/// unique within the plugin, so a plugin need not prefix them with its own
/// name. `title` replaces the row's text on every call, including updates;
/// `detail` is extra text shown only on a terminal status, and omitting it
/// leaves the title as the row text.
///
/// The item lands in the transcript of the session `session` names,
/// whichever tab that session is in; a session with no tab left drops the
/// update quietly. Without a UI there is no transcript, so the call does
/// nothing in headless modes.
///
/// The item is not a tool call: it outlives the turn that started it, so the
/// turn ending and Esc leave it alone. Unlike status segments, items stay in
/// the transcript when the plugin unloads, until the chat itself goes away.
///
/// @param opts table Options:
///   `id` (string) unique within this plugin, no plugin-name prefix needed.
///   `session` (string) the session whose transcript owns the item, e.g. the `data.session_id` an autocmd hands you or `maki.ui.input` reports.
///   `title` (string) headline on the item's row, required on every call.
///   `label` (string) item kind shown next to the status, e.g. `"monitor"`. Default `"item"`; omitting it on an update resets it to `"item"`.
///   `status` (string) `"running"` (the default), `"done"`, `"failed"`, or `"cancelled"`.
///   `detail` (string) terminal text for `done` / `failed` / `cancelled`, e.g. `"exited (code 0)"`. Omitting it keeps the title.
/// @return
/// @example
/// maki.ui.chat_item({ id = id, session = sid, label = "monitor", title = cmd, status = "running" })
/// maki.ui.chat_item({ id = id, session = sid, title = cmd, status = "done", detail = "exited (code 0)" })
#[lua_fn]
fn chat_item(
    _lua: &Lua,
    #[ctx] tx: Option<UnboundedSender<UiAction>>,
    #[ctx] plugin: Arc<str>,
    opts: Table,
) -> LuaResult<()> {
    let id: String = opts
        .opt("id")?
        .ok_or_else(|| mlua::Error::runtime(CHAT_ITEM_ID_ERR))?;
    if id.trim().is_empty() {
        return Err(mlua::Error::runtime(CHAT_ITEM_ID_ERR));
    }
    let session_raw: String = opts
        .opt("session")?
        .ok_or_else(|| mlua::Error::runtime(CHAT_ITEM_SESSION_ERR))?;
    let session: MakiId = session_raw
        .parse()
        .map_err(|e: maki_storage::id::MakiIdParseError| mlua::Error::runtime(e.to_string()))?;
    let title: String = opts
        .opt("title")?
        .ok_or_else(|| mlua::Error::runtime(CHAT_ITEM_TITLE_ERR))?;
    if title.trim().is_empty() {
        return Err(mlua::Error::runtime(CHAT_ITEM_TITLE_ERR));
    }
    let label: Option<String> = opts.opt("label")?;
    let detail: Option<String> = opts.opt("detail")?;
    let status = match opts.opt::<String>("status")? {
        None => ChatItemStatus::Running,
        Some(s) => match s.as_str() {
            "running" => ChatItemStatus::Running,
            "done" => ChatItemStatus::Done,
            "failed" => ChatItemStatus::Failed,
            "cancelled" => ChatItemStatus::Cancelled,
            _ => return Err(mlua::Error::runtime(CHAT_ITEM_STATUS_ERR)),
        },
    };
    let _ = ui_send(
        tx.as_ref(),
        UiAction::ChatItem {
            session,
            item: ChatItem {
                id: format!("{plugin}:{id}").into(),
                label: label
                    .unwrap_or_else(|| CHAT_ITEM_DEFAULT_LABEL.to_string())
                    .into(),
                title,
                status,
                detail,
            },
        },
    );
    Ok(())
}

/// Adds, updates, or removes one of the plugin's status bar segments, the
/// short text spans shown on the right side of the bar in every tab.
///
/// Ids only need to be unique within the plugin, so no plugin-name prefix is
/// needed. With `session` the segment shows only in that session's tab;
/// there it replaces the every-tab segment of the same id, and removing it
/// reveals the every-tab one again.
///
/// Every set must pass `text`, though an empty string is allowed. Pass
/// `remove = true` to drop one id, or `status_segment(nil)` to drop all of
/// the plugin's segments. Omitting `style` on a set resets it to
/// `"status_dim"` rather than keeping the previous style.
///
/// Segments go away when the plugin unloads. Without a UI there is no status
/// bar, so the call does nothing in headless modes.
///
/// @param opts table|nil Options:
///   `id` (string) unique within this plugin, no prefix needed.
///   `text` (string) segment text, rendered as `[ text ]`. Required unless `remove` is true; empty is allowed.
///   `style` (string) theme style name. Default `"status_dim"` on every set.
///   `session` (string?) the session whose tab shows the segment. Default: every tab.
///   `remove` (boolean?) drop this id instead of setting it. Default false.
/// @return
/// @example
/// maki.ui.status_segment({ id = "jobs", text = "3 running" })
/// maki.ui.status_segment({ id = "jobs", remove = true })
/// maki.ui.status_segment(nil) -- remove all of this plugin's
#[lua_fn]
fn status_segment(lua: &Lua, #[ctx] plugin: Arc<str>, opts: Option<Table>) -> LuaResult<()> {
    let Some(opts) = opts else {
        if let Some(mut store) = lua.app_data_mut::<HintStore>() {
            store.remove_segments(&plugin);
        }
        publish_hint_snapshot(lua);
        return Ok(());
    };
    let id: String = opts
        .opt("id")?
        .ok_or_else(|| mlua::Error::runtime(STATUS_SEGMENT_ID_ERR))?;
    if id.trim().is_empty() {
        return Err(mlua::Error::runtime(STATUS_SEGMENT_ID_ERR));
    }
    let remove: bool = opts.opt_bool("remove").unwrap_or(false);
    let text = if remove {
        String::new()
    } else {
        opts.opt("text")?
            .ok_or_else(|| mlua::Error::runtime(STATUS_SEGMENT_TEXT_ERR))?
    };
    let style: Option<String> = if remove { None } else { opts.opt("style")? };
    let session = session_opt("status_segment", &opts)?;
    if let Some(mut store) = lua.app_data_mut::<HintStore>() {
        if remove {
            store.remove_segment(&plugin, session, &id);
        } else {
            store.set_segment(
                Arc::clone(&plugin),
                session,
                id,
                text,
                style.unwrap_or_else(|| STATUS_SEGMENT_DEFAULT_STYLE.to_string()),
            );
        }
    }
    publish_hint_snapshot(lua);
    Ok(())
}

/// Hides or replaces one built-in status bar segment, in every tab or in one
/// session's tab.
///
/// The target names the segment: `mode`, `thinking`, `fast`, `workflow`,
/// `restricted`, `yolo`, `context`, `cost`, `global_cost`, `cwd`, `model`.
/// With `hide = true` the segment renders nowhere; with `text` it renders in
/// place of the built-in one, verbatim, styled with `style` (default
/// `"status_dim"` on every set).
///
/// With `session` the override applies only to that session's tab; there it
/// takes the place of the every-tab override of the same target, and removing
/// it reveals the every-tab one again.
///
/// Pass `remove = true` to drop one target, or `status_override(nil)` to drop
/// all of the plugin's overrides. Overrides go away when the plugin unloads.
/// Without a UI there is no status bar, so the call does nothing in headless
/// modes.
///
/// @param opts table|nil Options:
///   `target` (string) one of the built-in segment names above.
///   `text` (string) replacement text, rendered verbatim. Required unless `hide` or `remove`; empty is allowed.
///   `style` (string) theme style name. Default `"status_dim"` on every set.
///   `session` (string?) the session whose tab shows the override. Default: every tab.
///   `hide` (boolean?) render the target nowhere instead. Default false.
///   `remove` (boolean?) drop this target instead of setting it. Default false.
/// @return
/// @example
/// maki.ui.status_override({ target = "cost", text = "~$0.12 today" })
/// maki.ui.status_override({ target = "thinking", hide = true })
/// maki.ui.status_override({ target = "model", text = "my-model", session = session_id })
/// maki.ui.status_override({ target = "cost", remove = true })
/// maki.ui.status_override(nil) -- remove all of this plugin's
#[lua_fn]
fn status_override(lua: &Lua, #[ctx] plugin: Arc<str>, opts: Option<Table>) -> LuaResult<()> {
    let Some(opts) = opts else {
        if let Some(mut store) = lua.app_data_mut::<HintStore>() {
            store.remove_overrides(&plugin);
        }
        publish_hint_snapshot(lua);
        return Ok(());
    };
    let target: String = opts
        .opt("target")?
        .ok_or_else(|| mlua::Error::runtime(STATUS_OVERRIDE_TARGET_ERR))?;
    if target.trim().is_empty() {
        return Err(mlua::Error::runtime(STATUS_OVERRIDE_TARGET_ERR));
    }
    let Some(target) = BuiltinSegment::parse(&target) else {
        return Err(mlua::Error::runtime(STATUS_OVERRIDE_UNKNOWN_TARGET_ERR));
    };
    let remove: bool = opts.opt_bool("remove").unwrap_or(false);
    let hide: bool = opts.opt_bool("hide").unwrap_or(false);
    let text = if remove || hide {
        String::new()
    } else {
        opts.opt("text")?
            .ok_or_else(|| mlua::Error::runtime(STATUS_OVERRIDE_TEXT_ERR))?
    };
    let style: Option<String> = if remove || hide {
        None
    } else {
        opts.opt("style")?
    };
    let session = session_opt("status_override", &opts)?;
    if let Some(mut store) = lua.app_data_mut::<HintStore>() {
        if remove {
            store.remove_override(&plugin, session, target);
        } else {
            store.set_override(
                Arc::clone(&plugin),
                session,
                target,
                OverrideEntry {
                    plugin,
                    target,
                    session,
                    hidden: hide,
                    text,
                    style: style.unwrap_or_else(|| STATUS_SEGMENT_DEFAULT_STYLE.to_string()),
                },
            );
        }
    }
    publish_hint_snapshot(lua);
    Ok(())
}

/// Runs a built-in or plugin action by name, and returns whether it handled
/// the request.
///
/// A built-in does what its default key does, so you can move it to another
/// key:
///
/// | Built-in | What it does | `false` when |
/// | --- | --- | --- |
/// | `"file_picker"` | Opens the file picker | |
/// | `"search"` | Opens message search | |
/// | `"help"` | Opens or closes `/help` | |
/// | `"model_picker"` | Opens the model picker | |
/// | `"plan_toggle"` | Opens or closes the plan form | no plan is ready |
/// | `"plan_editor"` | Opens the plan in your editor | there is no plan |
/// | `"edit_input"` | Opens the chat input in your editor | |
/// | `"pop_queue"` | Removes the first queued message | |
/// | `"prev_chat"`, `"next_chat"` | Shows the previous or next chat, with its own draft | |
/// | `"input_raw"` | Switches the input between drawing what plugins conceal and showing the text under it, which is what gets sent | |
/// | `"undo"`, `"redo"` | Undoes or redoes one input edit | nothing to undo or redo |
/// | `"history_prev"`, `"history_next"` | Recalls the previous or next prompt | at either end of the history |
/// | `"newline"` | Inserts a new line | |
/// | `"background"` | Moves running calls to the background, like `Ctrl+B` | no call is running |
///
/// `"undo"`, `"redo"`, `"history_prev"`, `"history_next"` and `"newline"`
/// edit the chat input, also in normal mode. They need the `input`, `agent`
/// and `session_write` permissions, see [chat input](#chat-input), and throw
/// without them like any gated call. They return `false` in a finished subagent's chat, which has
/// no input. `"pop_queue"` needs `session_write`, because it throws away a
/// queued prompt. `"background"` needs `agent`, because each call it moves
/// wakes the chat with its result. The other built-ins need no permission.
///
/// A built-in runs in the UI after your earlier `maki.ui` calls, and
/// `action` waits for its answer. While your plugin loads, it returns `nil`
/// and an error at once.
///
/// A plugin action has a dot in its name, like `"completion.accept"`. It
/// comes from [`maki.api.register_action`](#maki-api-register_action), which
/// also says what permissions a caller needs. It runs at once, also while
/// your plugin loads, and `action` returns what it returned.
///
/// `action` returns `nil` and an error, which an `if` treats as not handled,
/// when:
///
/// - The action's plugin is not loaded.
/// - The action threw.
/// - Your plugin lacks a permission a plugin action needs. The status bar
///   shows this too.
/// - A built-in runs without a UI.
///
/// It throws on a name that cannot be right: no dot and not a built-in, or
/// one its loaded plugin never registered.
///
/// To try several actions on one key, see
/// [Composing keys](/docs/keybindings/#composing-keys). To send the input,
/// use `maki.ui.input_submit`. For slash commands, see `maki.api.run_command`.
///
/// @param name string Action name, e.g. `"file_picker"` or `"completion.accept"`.
/// @return (boolean|nil, string|nil) Whether the action handled it, or nil and an error.
/// @example
/// -- A vim plugin's undo in normal mode, which needs `input`, `agent` and `session_write`:
/// maki.keymap.set("n", "u", function() maki.ui.action("undo") end)
///
/// -- A key for a built-in that has none:
/// maki.keymap.set({ "n", "i" }, "<M-r>", function() maki.ui.action("input_raw") end)
#[lua_fn]
async fn action(
    lua: Lua,
    #[ctx] tx: Option<UnboundedSender<UiAction>>,
    #[ctx] plugin: Arc<str>,
    #[ctx] caller: PluginReach,
    name: String,
) -> LuaResult<Pair<bool>> {
    let Ok(builtin) = name.parse::<BuiltinAction>() else {
        return run_plugin_action(&lua, tx.as_ref(), &name, &plugin, &caller).await;
    };
    for &perm in builtin.needs() {
        require(&lua, caller.permissions(), perm)?;
    }
    let reply = try_pair!(
        ui_roundtrip(tx.as_ref(), |reply_tx| UiAction::Builtin {
            action: builtin,
            caller: caller.now(&lua),
            reply_tx,
        })
        .await
    );
    Ok((Some(reply), None))
}

async fn input_roundtrip(
    lua: Lua,
    tx: Option<&UnboundedSender<UiAction>>,
    req: InputRequest,
) -> LuaResult<Pair<mlua::Value>> {
    ui_json_roundtrip(&lua, tx, |reply_tx| UiAction::Input { req, reply_tx }).await
}

fn input_marks(func: &str, ns: String, marks: Table) -> LuaResult<InputMarks> {
    let marks = table_list(marks, func, "marks")?
        .iter()
        .map(parse_pushed_mark)
        .collect::<LuaResult<_>>()?;
    Ok(InputMarks { ns, marks })
}

/// Reads the chat input of the focused tab.
///
/// The returned table has:
///
/// - `text` (string) the whole value, newlines included.
/// - `cursor` (integer) byte offset of the cursor.
/// - `anchor` (integer|nil) byte offset of the other end of the selection,
///   nil when nothing is selected. The selected bytes run from
///   `math.min(anchor, cursor)` to `math.max(anchor, cursor)`.
/// - `version` (integer) and `session_id` (string), for the calls that
///   write. See [offsets and versions](#offsets-and-versions).
///
/// The table has no line or column. The example works them out. To open a
/// window at the cursor, pass `anchor = "input_caret"` to
/// [`open_win`](#maki-ui-open_win), an option unrelated to the selection
/// `anchor` here.
///
/// @return (table|nil, string|nil) The input state, or nil and an error without a UI.
/// @example
/// local st = maki.ui.input()
/// local before = st.text:sub(1, st.cursor)
/// local line = select(2, before:gsub("\n", "")) -- 0-based
/// local col = #before:match("[^\n]*$") -- in bytes
#[lua_fn(guard = SessionRead)]
async fn input(
    lua: Lua,
    #[ctx] tx: Option<UnboundedSender<UiAction>>,
) -> LuaResult<Pair<mlua::Value>> {
    input_roundtrip(lua, tx.as_ref(), InputRequest::Read).await
}

/// Read as a `Vec`, a table keeps only its list part, so a single item
/// passed in place of the list {key} of {func} would quietly read as none.
fn table_list(list: Table, func: &str, key: &str) -> LuaResult<Vec<Table>> {
    if list.pairs::<mlua::Value, mlua::Value>().count() != list.raw_len() {
        return Err(mlua::Error::runtime(format!(
            "{func}: '{key}' {NOT_A_LIST_ERR}"
        )));
    }
    list.sequence_values().collect()
}

/// Replaces byte ranges of the chat input, as if the user had selected each
/// one and typed its `text`. All edits land as one change, with one new
/// version and one undo step.
///
/// Plan every range against the text at `version`, without counting the
/// other edits in the list. Ranges must not overlap, and no two may start
/// at the same offset. With `edits = {}` the call only moves the cursor or
/// the selection, or replaces the marks in `ns`, so it needs `cursor`,
/// `anchor` or `marks`. It makes no new version and no undo step.
///
/// Besides the cases in [offsets and versions](#offsets-and-versions), an
/// edit fails when:
///
/// - The user typed at or next to one of its ranges since `version`. Two
///   inserts at the same offset count, because no order is right for both.
/// - `cursor` or `anchor` lands inside text changed since `version`.
/// - `strict` is set and `version` is not current.
/// - A range ends past the end of the text, or an offset falls inside a
///   multi-byte character.
///
/// Enter checks the text you write before it runs it, see
/// [chat input](#chat-input). For marks alone, use `input_decorate`, which
/// needs no permission.
///
/// `text` is cleaned the way a paste is: tabs become spaces, carriage
/// returns become newlines, and other control characters are dropped. With
/// `cursor`, `anchor` or `marks` given, text that needs cleaning fails
/// instead, since their offsets would no longer match. `ev.text` of
/// `<Paste>` is already clean.
///
/// It also needs `session_read`, like `maki.ui.input`. Its answer and its
/// errors tell where the user typed since `version`, so a plugin could
/// learn the input from them.
///
/// @param opts table Options:
///   `edits` (table|nil) list of `{ start, stop, text }` tables, `{}` for none. Without it, `start`, `stop` and `text` are read from {opts} as one edit.
///   `start` (integer) byte offset where the range starts.
///   `stop` (integer) byte offset where it ends. Equal to `start` to insert.
///   `text` (string) the new text, `""` to delete the range. Required.
///   `version` (integer) the version the offsets were planned against.
///   `session_id` (string) the tab the offsets were read from.
///   `cursor` (integer|nil) byte offset to leave the cursor at, counted in the text the edits produce, as if nobody else had typed. Default is the end of the new text of the edit with the highest `start`, or the cursor as it is when `edits` is empty.
///   `anchor` (integer|nil) byte offset to select from, up to `cursor`, counted like `cursor`. Without it nothing stays selected.
///   `strict` (boolean|nil) accept only the current version, instead of moving the edits past newer typing. Default false.
///   `marks` (table|nil) [marks](#input-marks) to replace namespace `ns` with, counted like `cursor`. They appear together with the text. A mark that does not fit fails the whole edit.
///   `ns` (string|nil) the namespace for `marks`. Required with `marks`.
/// @return (table|nil, string|nil) `{ version, cursor }` after the edit, or nil and an error. Pass this `version` to a call that follows.
/// @example
/// -- Insert each paste under a chip, in a namespace of its own.
/// local pastes = 0
/// maki.keymap.set("i", "<Paste>", function(ev)
///   local st = ev.input
///   pastes = pastes + 1
///   local done = maki.ui.input_edit({
///     start = st.cursor, stop = st.cursor, text = ev.text,
///     ns = "paste" .. pastes,
///     marks = { { start = st.cursor, stop = st.cursor + #ev.text, conceal = "[pasted text]", atomic = true } },
///     version = st.version, session_id = st.session_id,
///   })
///   if not done then ev.fallback() end
/// end)
///
/// -- Wrap the selection in bold and keep the same words selected:
/// local st = maki.ui.input()
/// if not st.anchor then return end
/// local s, e = math.min(st.anchor, st.cursor), math.max(st.anchor, st.cursor)
/// maki.ui.input_edit({
///   edits = {
///     { start = s, stop = s, text = "**" },
///     { start = e, stop = e, text = "**" },
///   },
///   cursor = e + 2,
///   anchor = s + 2,
///   version = st.version,
///   session_id = st.session_id,
/// })
#[lua_fn(guard = [Input, SessionRead])]
async fn input_edit(
    lua: Lua,
    #[ctx] tx: Option<UnboundedSender<UiAction>>,
    #[ctx] plugin: Arc<str>,
    #[ctx] caller: PluginReach,
    opts: Table,
) -> LuaResult<Pair<mlua::Value>> {
    reject_unknown_fields(&opts, EDIT_OPTIONS, INPUT_EDIT)?;
    let edits = match opts
        .opt::<Table>("edits")?
        .map(|edits| table_list(edits, INPUT_EDIT, "edits"))
        .transpose()?
    {
        None => vec![text_edit(&opts)?],
        Some(_)
            if SINGLE_EDIT_KEYS
                .iter()
                .any(|key| opts.contains_key(*key).unwrap_or(false)) =>
        {
            return Err(mlua::Error::runtime(MIXED_EDIT_SHAPES_ERR));
        }
        Some(edits) => edits
            .iter()
            .map(|edit| {
                reject_unknown_fields(edit, &SINGLE_EDIT_KEYS, INPUT_EDIT)?;
                text_edit(edit)
            })
            .collect::<LuaResult<_>>()?,
    };
    if edits.iter().any(TextEdit::changes_text) {
        for &perm in SENDS_PROMPT {
            require(&lua, caller.permissions(), perm)?;
        }
    }
    let marks = match (opts.opt("ns")?, opts.opt("marks")?) {
        (None, None) => None,
        (Some(ns), Some(marks)) => Some(input_marks(INPUT_EDIT, ns, marks)?),
        _ => return Err(mlua::Error::runtime(MARKS_HALVES_ERR)),
    };
    if marks.is_some() && !plugin_loaded(&lua, &plugin) {
        return Ok(err_pair(UNLOADED_MARKS_ERR));
    }
    let req = InputRequest::Edit(InputEdit {
        edits,
        cursor: opts.opt("cursor")?,
        anchor: opts.opt("anchor")?,
        version: required(&opts, INPUT_EDIT, "version")?,
        strict: opts.opt_bool("strict").unwrap_or_default(),
        session_id: required(&opts, INPUT_EDIT, "session_id")?,
        caller: caller.now(&lua),
        marks,
    });
    input_roundtrip(lua, tx.as_ref(), req).await
}

/// Replaces all the marks your plugin has in namespace `ns` of the chat
/// input. Use it for looks that come from plugin state. When the look follows
/// from the text, a [rule](#maki-ui-input_rules) fits better.
///
/// Keep a look that tracks something live, like ghost text at the cursor, in
/// one namespace and replace it on `InputChanged`. Marks placed once, like
/// the chip over a paste, each need a namespace of their own.
///
/// A mark that the typing since `version` would have
/// [dropped](#input-marks) is skipped, so typing alone never fails the call.
///
/// Besides the cases in [offsets and versions](#offsets-and-versions), the
/// call fails when a mark ends past the end of the text, an offset falls
/// inside a multi-byte character, or `start` is past `stop`.
///
/// @param opts table Options:
///   `ns` (string) the namespace to replace.
///   `marks` (table) list of [marks](#input-marks), `{}` to clear the namespace.
///   `version` (integer) the version the offsets were planned against.
///   `session_id` (string) the tab the offsets were read from.
/// @return (table|nil, string|nil) `{ version }`, the version the marks were placed on, or nil and an error.
/// @example
/// maki.api.create_autocmd("InputChanged", {
///   callback = function(ev)
///     maki.ui.input_decorate({
///       ns = "ghost",
///       marks = { { start = ev.data.cursor, virt_text = { { "complete this", "dim" } }, virt_text_pos = "inline" } },
///       version = ev.data.version,
///       session_id = ev.data.session_id,
///     })
///   end,
/// })
#[lua_fn]
async fn input_decorate(
    lua: Lua,
    #[ctx] tx: Option<UnboundedSender<UiAction>>,
    #[ctx] plugin: Arc<str>,
    opts: Table,
) -> LuaResult<Pair<mlua::Value>> {
    reject_unknown_fields(&opts, DECORATE_OPTIONS, INPUT_DECORATE)?;
    let decorate = InputDecorate {
        version: required(&opts, INPUT_DECORATE, "version")?,
        session_id: required(&opts, INPUT_DECORATE, "session_id")?,
        marks: input_marks(
            INPUT_DECORATE,
            required(&opts, INPUT_DECORATE, "ns")?,
            required(&opts, INPUT_DECORATE, "marks")?,
        )?,
        plugin,
    };
    if !plugin_loaded(&lua, &decorate.plugin) {
        return Ok(err_pair(UNLOADED_MARKS_ERR));
    }
    input_roundtrip(lua, tx.as_ref(), InputRequest::Decorate(decorate)).await
}

/// Sends the chat input the way Enter does, `/` commands, `!` lines, images,
/// the queue and the history included. Only a `\` before the cursor differs:
/// Enter turns it into a new line, and `input_submit` sends it as it is.
///
/// Use it to send what a key handler wrote, since `ev.fallback()` on `<CR>`
/// refuses text that changed after the press, see
/// [`maki.keymap.set`](/docs/lua-api/#maki-keymap-set).
///
/// It sends only while the input still holds `version`, so what goes out is
/// the text your plugin planned against. After your own edit, pass the
/// version `input_edit` returned. In a key handler, `ev.input.version` is
/// the version at the press. Any other change makes the version stale, like
/// an edit of another plugin or a key that landed after the one second keys
/// wait for a handler.
///
/// A send needs the [plugin permissions](/docs/lua-api/#plugin-permissions)
/// that doing the same thing directly needs:
///
/// - A message needs `agent` and `session_write`, like
///   `maki.session.prompt`, also when it waits in the queue or is the retry
///   Enter sends after a login.
/// - A `!` or `!!` line needs `run`.
/// - A `/` command needs what `maki.api.run_command` needs for it, so
///   `/yolo`, `/trust`, `/packupdate` and `/packdel` always fail.
///
/// Besides the cases in [offsets and versions](#offsets-and-versions), the
/// call fails, and the input stays as it is, when:
///
/// - The message queue has the keyboard after `/queue`.
/// - There is nothing to send, or the command palette is open with no
///   command to run.
/// - Your plugin lacks a permission listed above.
/// - A plugin changed the text, and Enter would refuse it for that plugin,
///   see [chat input](#chat-input).
///
/// @param opts table Options:
///   `version` (integer) the version of the text to send, from `maki.ui.input`, `ev.input` or `input_edit`.
///   `session_id` (string) the tab the version was read from.
/// @return (boolean|nil, string|nil) `true` once sent, or nil and an error.
/// @example
/// -- Spell out `lgtm` before sending:
/// maki.keymap.set("i", "<CR>", function(ev)
///   local st = ev.input
///   local s, e = st.text:find("lgtm", 1, true)
///   local version = st.version
///   if s then
///     local r = maki.ui.input_edit({
///       start = s - 1, stop = e, text = "looks good to me",
///       version = st.version, session_id = st.session_id,
///     })
///     if not r then return end
///     version = r.version
///   end
///   maki.ui.input_submit({ version = version, session_id = st.session_id })
/// end)
#[lua_fn]
async fn input_submit(
    lua: Lua,
    #[ctx] tx: Option<UnboundedSender<UiAction>>,
    #[ctx] caller: PluginReach,
    opts: Table,
) -> LuaResult<Pair<mlua::Value>> {
    reject_unknown_fields(&opts, SUBMIT_OPTIONS, INPUT_SUBMIT)?;
    let req = InputRequest::Submit(InputSubmit {
        version: required(&opts, INPUT_SUBMIT, "version")?,
        session_id: required(&opts, INPUT_SUBMIT, "session_id")?,
        caller: caller.now(&lua),
    });
    input_roundtrip(lua, tx.as_ref(), req).await
}

/// Sets a rule that marks the chat input in every tab, from a regex or a
/// tree-sitter query. See [chat input](#chat-input) for when to use one.
///
/// Each `ns` of your plugin holds one rule. Calling again with the same
/// `ns` replaces it, and a call with only `ns` removes it. Rules go away
/// when the plugin unloads. A bad pattern, query or mark throws. Where
/// marks overlap, [input marks](#input-marks) says which draws on top.
///
/// A regex rule marks every match of `pattern` with `mark`. The pattern
/// uses [Rust regex syntax](https://docs.rs/regex/latest/regex/#syntax).
/// Matching runs one line at a time, so a match never spans lines. The
/// pattern still sees the text before its line: `\A` is the start of the
/// input, `$` the end of the line and `(?m)^` the start of one. An empty
/// match marks a point. In `conceal` and the text of `virt_text`, `$1` is
/// capture group 1, `$0` the whole match and `$$` a plain `$`.
///
/// A tree-sitter rule parses the input as `lang` and runs `query` on it, as
/// the `treesitter` fields below describe. Parsing runs in the background,
/// and until it catches up with typing, its marks move with the text like
/// pushed marks.
///
/// @param opts table Options:
///   `ns` (string) the namespace.
///   `pattern` (string|nil) the regex to match.
///   `mark` (table|nil) the [mark](#input-marks) each match gets, without `start` and `stop`. Required with `pattern`.
///   `treesitter` (table|nil) a tree-sitter rule, in place of `pattern` and `mark`.
///   `treesitter.lang` (string) the language the input is parsed as, like `"markdown"`. Only compiled-in languages work, here and in injections.
///   `treesitter.query` (string|table) the query for `lang`, or a table of language = query that gives each language in the input its own. The predicates are those of `maki.treesitter.query`, and `#set!` only takes `injection.language`.
///     - Code captured as `@injection.content` is in the language `@injection.language` caught, or the one `#set! injection.language` names. When the rule has a query for that language, the code is parsed again and that query runs there. Otherwise the code gets a `lang` mark.
///     - A `markdown` rule runs its `markdown_inline` query inside blocks by itself.
///   `treesitter.captures` (table|nil) capture name = template, with the fields of `mark`. Templates are drawn as written, `$` included.
///     - Each capture needs a template, and each template a capture.
///     - `@injection.content` may go without one. `@injection.language` and names starting with `_` take none, since they only name the injected language or feed predicates.
/// @return
/// @example
/// -- Draw `$skill:go` as a ` go ` chip the cursor steps over:
/// maki.ui.input_rules({
///   ns = "skill",
///   pattern = [[\$skill:([\w-]+)]],
///   mark = { conceal = " $1 ", hl = "accent", atomic = true },
/// })
/// -- And remove it again:
/// maki.ui.input_rules({ ns = "skill" })
/// -- Bold text without its stars, unless the cursor is on it:
/// maki.ui.input_rules({
///   ns = "md",
///   treesitter = {
///     lang = "markdown",
///     query = { markdown_inline = [[ (strong_emphasis (emphasis_delimiter) @hidden) @strong ]] },
///     captures = {
///       hidden = { conceal = "", reveal = "cursor" },
///       strong = { hl = { bold = true } },
///     },
///   },
/// })
#[lua_fn]
fn input_rules(lua: &Lua, #[ctx] plugin: Arc<str>, opts: Table) -> LuaResult<()> {
    let fail = |msg: String| mlua::Error::runtime(format!("{INPUT_RULES}: {msg}"));
    reject_unknown_fields(&opts, RULE_OPTIONS, INPUT_RULES)?;
    let ns: String = required(&opts, INPUT_RULES, "ns")?;
    let rule = match (
        opts.opt::<String>("pattern")?,
        opts.opt::<Table>("mark")?,
        opts.opt::<Table>("treesitter")?,
    ) {
        (None, None, None) => None,
        (Some(pattern), Some(mark), None) => Some(InputRule::Pattern(
            PatternRule::new(&pattern, parse_mark(&mark)?).map_err(fail)?,
        )),
        (None, None, Some(syntax)) => Some(InputRule::Syntax(Arc::new(
            parse_syntax(&syntax)?.map_err(fail)?,
        ))),
        (_, _, Some(_)) => return Err(mlua::Error::runtime(SYNTAX_ALONE_ERR)),
        _ => return Err(mlua::Error::runtime(RULE_HALVES_ERR)),
    };
    // A handler from a load that is already gone would leave a rule that
    // nothing ever takes away.
    if !plugin_loaded(lua, &plugin) {
        tracing::debug!(ns = %ns, plugin = %plugin, "input rule dropped: plugin unloaded");
        return Ok(());
    }
    if let Some(mut store) = lua.app_data_mut::<InputRuleStore>() {
        store.set(plugin, ns, rule);
    }
    Ok(())
}

fn text_edit(edit: &Table) -> LuaResult<TextEdit> {
    Ok(TextEdit {
        start: required(edit, INPUT_EDIT, "start")?,
        stop: required(edit, INPUT_EDIT, "stop")?,
        text: required(edit, INPUT_EDIT, "text")?,
    })
}

/// Opens {path} in the user's `$EDITOR` (e.g. vim, nano) and suspends the
/// TUI until the editor exits. An exit code of 0 does not mean the user
/// saved: read the file back to see what changed.
///
/// @param path string File to open.
/// @return (integer) Editor exit code, or -1 if the editor failed to start or there is no UI.
/// @example
/// local code = maki.ui.open_editor("/tmp/scratch.lua")
/// if code ~= 0 then
///   maki.ui.flash("editor exited with " .. code)
/// end
#[lua_fn]
async fn open_editor(
    _lua: Lua,
    #[ctx] tx: Option<UnboundedSender<UiAction>>,
    path: String,
) -> LuaResult<i32> {
    let path = PathBuf::from(path);
    Ok(ui_roundtrip(tx.as_ref(), |reply_tx| UiAction::OpenEditor {
        path,
        reply_tx,
    })
    .await
    .unwrap_or(-1))
}

/// The keys an unfocused window takes while it is on screen, read through the
/// same gate `maki.keymap.set` reads, so the two can never drift.
///
/// Every key is parsed before the window is opened, so a typo leaves the
/// plugin with no window rather than a window holding half a list.
fn parse_claimed_keys(opts: &Table, focus: bool) -> LuaResult<Vec<Key>> {
    let Some(keys) = opts.opt::<Table>("keys")? else {
        return Ok(Vec::new());
    };
    if focus {
        return Err(mlua::Error::runtime(FOCUSED_CLAIM_ERR));
    }
    keys.sequence_values::<String>()
        .map(|lhs| accept_key(&lhs?))
        .collect()
}

/// Opens a floating or split window that displays the contents of {buf}.
/// Returns a Win handle you can use to receive events, update layout,
/// and close the window when you are done.
///
/// A window belongs to one session and shows only while that session's tab is
/// focused. It closes when the session leaves its tab (`/new`, loading another
/// session, closing the tab), or right away if the session is not in any tab.
///
/// @param buf Buf Buffer to display.
/// @param opts table Float configuration. Fields:
///   - width (integer|string): window width. Integer for absolute columns; "N%" for percent of terminal width. Default "60%".
///   - height (integer|string): window height. Integer for absolute rows; "N%" for percent of terminal height. Default "70%".
///   - row (integer?): row offset from the anchor corner. Negative values move up.
///   - col (integer?): column offset from the anchor corner.
///   - anchor (string): corner the (row, col) offset is relative to. One of "NW" (default), "NE", "SW", "SE". Or "input_caret", which sits the window beside the chat input cursor: the host takes the roomier side of the cursor, trims the height to what fits there, keeps the whole width on screen, and re-places it on every redraw, so it follows wraps, resizes and any modal taking focus. `row` and `col` shift the window off that spot, and `stack` grows the next one away from the cursor. With no cursor on screen, because a form, a permission prompt or a `below` split has taken the input box, it falls back to the centred default, `row` and `col` still applying.
///   - border (string): border style. One of "rounded" (default), "single", "double", "none".
///   - title (string): text shown in the top border. Default "".
///   - title_pos (string): title alignment. One of "left" (default), "center", "right".
///   - footer (table): key-hint pairs shown in the bottom border. Each entry is {key, label}. A bordered float is widened to fit its title and footer, up to the screen width.
///   - zindex (integer): stacking order. Default 50.
///   - cursor_line (boolean): highlight the focused row. Default false.
///   - reserved_top (integer): rows reserved at the top of the content area. Default 0.
///   - reserved_bottom (integer): rows reserved at the bottom of the content area. Default 0.
///   - split (string): dock the window to an edge instead of floating. One of "above", "below", "left", "right", "panel", or "" (floating, default).
///   - order (integer): paint order among split windows at the same edge. Default 50.
///   - focus (boolean): whether the window takes keyboard focus on open. Default true. A focused window parks the terminal cursor on its first span styled `cursor`, which is where an input method (IME) shows the text being composed. With no such span on screen, the cursor is not parked.
///   - keys (table): keys this window takes while it is on screen, in `maki.keymap` notation, e.g. `{ "<Tab>", "<CR>" }`. `maki.keymap.set` with `{ buffer = buf }` is the newer way to give a popup keys, with a handler per key, a mode, and `ev.fallback()`. Requires `focus = false`, since a focused window already gets every key. A claimed key goes to this window's `recv` and never reaches the chat input or global `maki.keymap.set` bindings. The window's buffer bindings are asked first. Claims are released automatically when the window closes, and a hidden or zero-size window claims nothing. Host pickers and the slash command palette take keys first while open over the window. `<C-c>` and `<C-z>` are refused.
///   - visible (boolean): whether the window is initially visible. Default true. See `win:hide()` for what hiding does.
///   - needs_input (boolean): whether the window means the session needs user input. Default false.
///   - stack (boolean): offset the window past the other stacked windows sharing its anchor, in open order, with a one row gap. Closing one moves the rest up. Floating windows only. Default false.
///   - session (string): id of the session that owns the window, e.g. `ev.data.session_id` or `ctx:session_id()`. Default: the session of the running tool call, else the focused tab's. A `maki.async.run` task keeps the tool call's session, a `maki.async.spawn` task does not.
/// @return (Win) Window handle.
/// @example
/// local buf = maki.ui.buf()
/// buf:line("Pick an option:")
/// local win = maki.ui.open_win(buf, {
///   title = "Menu",
///   width = "50%",
///   height = 10,
///   cursor_line = true,
///   footer = { { "q", "quit" }, { "Enter", "select" } },
/// })
#[lua_fn]
fn open_win(
    lua: &Lua,
    #[ctx] tx: Option<UnboundedSender<UiAction>>,
    #[ctx] plugin: Arc<str>,
    buf: mlua::AnyUserData,
    opts: Table,
) -> LuaResult<WinHandle> {
    let buf_handle = buf.borrow::<buf::BufHandle>()?;
    let session = session_opt(OPEN_WIN, &opts)?.or_else(|| Lineage::current(lua).session);
    let title: String = opts.get("title").unwrap_or_default();
    let cursor_line = opts.opt_bool("cursor_line").unwrap_or(false);
    let footer = parse_footer(&opts)?;
    let reserved_bottom: usize = opts.get("reserved_bottom").unwrap_or(0);
    let reserved_top: usize = opts.get("reserved_top").unwrap_or(0);
    let focus = opts.opt_bool("focus").unwrap_or(true);
    let keys = parse_claimed_keys(&opts, focus)?;
    let zindex: u16 = opts.get("zindex").unwrap_or(50);

    let width = parse_dimension(&opts, "width", Dimension::Percent(60));
    let height = parse_dimension(&opts, "height", Dimension::Percent(70));
    let row: Option<i16> = opts.opt("row").ok().flatten();
    let col: Option<i16> = opts.opt("col").ok().flatten();
    let anchor = parse_anchor(&opts);
    let border = parse_border(&opts);
    let title_pos = parse_title_pos(&opts);
    let split = parse_split(&opts);
    let order: u16 = opts.get("order").unwrap_or(50);
    let visible = opts.opt_bool("visible").unwrap_or(true);
    let needs_input = opts.opt_bool("needs_input").unwrap_or(false);
    let stack = opts.opt_bool("stack").unwrap_or(false);

    let config = FloatConfig {
        width,
        height,
        row,
        col,
        anchor,
        border,
        title,
        title_pos,
        footer,
        zindex,
        cursor_line,
        reserved_bottom,
        reserved_top,
        split,
        order,
        visible,
        needs_input,
        stack,
        keys,
    };

    let (term_cols, term_rows) = crossterm::terminal::size().unwrap_or((80, 24));
    let border_chrome = match config.border {
        Border::None => 0,
        _ => 2,
    };
    let est_w = config
        .width
        .resolve(term_cols)
        .saturating_sub(border_chrome);
    let est_h = config
        .height
        .resolve(term_rows)
        .saturating_sub(border_chrome);

    // Unbounded on both sides: a full channel would silently drop keys or,
    // worse, a Close command, leaving a zombie modal. Producers are human- or
    // plugin-rate and both ends are drained every tick, so growth is bounded
    // in practice.
    let (event_tx, event_rx) = unbounded_channel::<WinEvent>();
    let (cmd_tx, cmd_rx) = unbounded_channel::<WinCommand>();
    let waker = lua.app_data_ref::<UiWaker>().map(|waker| waker.clone());
    if let Some(waker) = &waker {
        buf_handle.buf.wake_on_change(waker);
    }
    let cmd_tx = WinSender::new(cmd_tx, waker);

    let _ = ui_send(
        tx.as_ref(),
        UiAction::OpenWin {
            session,
            buf: buf_handle.buf.clone(),
            config,
            focus,
            event_tx,
            cmd_rx,
        },
    );

    // Stamped with the plugin that opened it so unloading that plugin closes
    // it, the way its keymaps and hints are cleared. Without the stamp the
    // host has no name on the window and nothing to revoke.
    if let Some(mut store) = lua.app_data_mut::<WinStore>() {
        store.track(plugin, cmd_tx.clone());
    }

    Ok(WinHandle::new(event_rx, cmd_tx, est_w, est_h, visible))
}

#[allow(non_upper_case_globals)]
pub(crate) const set_status_hint__doc: FnDoc = FnDoc {
    name: "set_status_hint",
    args: "{spans}, {opts?}",
    desc: "Shows your plugin's key hints in the status bar. Other plugins' hints are not affected. By default the hints show in every tab, even when set from a tool call. With `opts.session` they show only in that session's tab, replacing your every-tab hints there, and are cleared when the session leaves the tab.",
    params: &[
        ParamDoc {
            name: "{spans}",
            ty: "table|nil",
            desc: "Sequence of {key, label} pairs, e.g. `{{\"q\", \"quit\"}, {\"j\", \"down\"}}`. nil clears your hints for `opts.session`, or all your hints if `opts.session` is not set.",
        },
        ParamDoc {
            name: "{opts}",
            ty: "table?",
            desc: "`session` (string): id of the session whose tab shows the hints, e.g. `ev.data.session_id` or `ctx:session_id()`. Default: every tab.",
        },
    ],
    returns: "",
    guard: None,
    value: false,
    example: "maki.ui.set_status_hint({ {\"q\", \"quit\"}, {\"j\", \"down\"} })\n-- later, clear them:\nmaki.ui.set_status_hint(nil)\n\n-- Only in the tab of the session that is running a turn:\nmaki.api.create_autocmd(\"TurnStart\", {\n  callback = function(ev)\n    maki.ui.set_status_hint({ {\"Esc\", \"cancel\"} }, { session = ev.data.session_id })\n  end,\n})\nmaki.api.create_autocmd(\"TurnEnd\", {\n  callback = function(ev)\n    maki.ui.set_status_hint(nil, { session = ev.data.session_id })\n  end,\n})",
};

lua_table! {
    /// Functions for building interactive UI. Create buffers to hold
    /// content, open floating or split windows to display them, highlight
    /// code, render markdown, and show status hints.
    ///
    /// ```lua
    /// local buf = maki.ui.buf()
    /// buf:line("hello from my plugin!")
    /// local win = maki.ui.open_win(buf, { title = "Greeting", width = "50%", height = 5 })
    /// ```
    ///
    /// Without a UI (`maki -p`, the sdk, ACP), buffers and the text helpers
    /// still work. The calls that need a screen behave like this:
    ///
    /// - `input`, `input_edit`, `input_decorate`, `input_submit`, and `action`
    ///   on a built-in name return `nil, "no interactive UI attached"`.
    ///   Plugin actions still run.
    /// - `open_editor` returns -1.
    /// - `flash` writes to the log.
    /// - `open_win`, `set_status_hint`, `set_window_title`, `set_mode`, `set_cursor_shape` and `input_rules` have no effect.
    ///   `input_rules` still throws on a bad rule, so a plugin's tests catch it.
    ///
    /// ### Chat input
    ///
    /// Plugins can read, style, change and send the chat input:
    ///
    /// | Job | Call |
    /// | --- | --- |
    /// | Read the text, the cursor and the selection | [`input`](#maki-ui-input) |
    /// | Style text by what it says, like a `$skill:go` chip | [`input_rules`](#maki-ui-input_rules) |
    /// | Style text from plugin state, like ghost text or diagnostics | [`input_decorate`](#maki-ui-input_decorate) |
    /// | Change the text, the cursor or the selection | [`input_edit`](#maki-ui-input_edit) |
    /// | Send the input, as Enter does | [`input_submit`](#maki-ui-input_submit) |
    /// | React when the input changes | the `InputChanged` [event](#maki-api-create_autocmd) |
    /// | Switch to normal mode for a vim mode | [`set_mode`](#maki-ui-set_mode), see [Modes](/docs/lua-api/#modes) |
    /// | Change the cursor shape, like a block in normal mode | [`set_cursor_shape`](#maki-ui-set_cursor_shape) |
    ///
    /// A key that types `TODO: ` at the cursor:
    ///
    /// ```lua
    /// maki.keymap.set("i", "<M-t>", function(ev)
    ///   local st = ev.input
    ///   maki.ui.input_edit({
    ///     start = st.cursor, stop = st.cursor, text = "TODO: ",
    ///     version = st.version, session_id = st.session_id,
    ///   })
    /// end)
    /// ```
    ///
    /// When the look follows from the text, prefer `input_rules`. A rule runs
    /// no Lua per keystroke, and its marks are right again after undo, redo,
    /// a history recall or a chat switch.
    ///
    /// The calls other than `input_rules` wait for the UI to answer. They work
    /// from any callback, like a key handler or an autocmd. While your plugin
    /// loads, they return `nil` and an error.
    ///
    /// Moving the cursor or the selection needs the `input`
    /// [permission](#plugin-permissions), because your next key lands at the
    /// cursor. Changing the text needs `agent` and `session_write` as well,
    /// what sending a message needs, because your next Enter sends it. This
    /// covers `input_edit` and the built-in [actions](#maki-ui-action) that
    /// edit, like `undo` or a history recall. `input_edit` needs
    /// `session_read` too. Without them they raise `permission denied`.
    ///
    /// Reading the input needs `session_read`. This covers `maki.ui.input`,
    /// `ev.input` and `ev.text` in a key handler, and a binding on a key that
    /// types text, see
    /// [`maki.keymap.set`](#maki-keymap-set). Styling the input needs no
    /// permission.
    ///
    /// A plugin that may change the text may write any text. Before Enter
    /// runs or sends it, it checks each plugin that wrote it:
    ///
    /// | Text starts with | Each plugin that wrote it needs |
    /// | --- | --- |
    /// | `!` | `run` |
    /// | a `/` command | what that command needs from a plugin, see [`maki.api.run_command`](#maki-api-run_command). Only the user can run some commands, like `/yolo` |
    /// | anything else | `agent` and `session_write`, like [`input_submit`](#maki-ui-input_submit) |
    ///
    /// If one of them falls short, Enter leaves the text where it is and the
    /// status bar names that plugin. The text becomes the user's again once
    /// it is sent or cleared, once another text replaces it, like a history
    /// recall, or once the user replaces all of it, like selecting everything
    /// and typing.
    ///
    /// A draft a plugin wrote, restored after a restart, counts as written by
    /// an unnamed plugin that holds `agent` and `session_write` at most,
    /// which the status bar calls `a plugin`. So does a rewound or forked
    /// turn that starts with `/` or `!`, or is `exit`.
    ///
    /// ### Offsets and versions
    ///
    /// Offsets count bytes from 0, and a range leaves out `stop`. So the
    /// range `start, stop` is `text:sub(start + 1, stop)`, and
    /// `text:sub(1, cursor)` is everything before the cursor. A newline is
    /// one byte.
    ///
    /// A tab is one open session, named by its `session_id`. Its chats, the
    /// main agent's and each subagent's, share one chat input, and each chat
    /// keeps its own draft.
    ///
    /// The calls work on the input of the focused tab. `input`, the
    /// `InputChanged` event and `ev.input` of a key handler report its
    /// `version` and `session_id`. Pass both to `input_edit`,
    /// `input_decorate` and `input_submit`. Each tab counts versions from
    /// zero, so a version alone cannot tell two tabs apart.
    ///
    /// The user may type between your read and your call. `input_edit` and
    /// `input_decorate` then move your offsets past what was typed, and
    /// `input_submit` fails. All three fail when:
    ///
    /// - `session_id` names a tab that is not focused.
    /// - The text was replaced since: a history recall, a chat switch that
    ///   swapped in another draft, a change made in `$EDITOR`, or a send.
    /// - So much changed since `version` that the offsets can no longer be
    ///   moved.
    ///
    /// `input_edit` and `input_submit` also fail while the chat input is
    /// hidden, since the user could not read what gets sent. It is hidden
    /// while a permission prompt, the plan form or a `below` split takes its
    /// place, or while a picker, a modal or a focused plugin window covers
    /// it. `input_decorate` still works then.
    ///
    /// A failed call returns `nil` and an error message. Read the input again
    /// and retry. Bad arguments, like a missing or an unknown field, throw.
    ///
    /// ### Input marks
    ///
    /// A mark styles a byte range of the input. `input_rules` puts one on
    /// every match, and `input_decorate` and `input_edit` push marks at the
    /// offsets you give. Marks and rules live in namespaces, named by `ns`.
    /// Each plugin has its own namespaces, so two plugins can use the same
    /// name. A mark has these fields:
    ///
    /// | Field | Type | Effect |
    /// | --- | --- | --- |
    /// | `start`, `stop` | integer | The range, for pushed marks only. Without `stop` the mark is a point, which only `virt_text` shows. |
    /// | `hl` | string or table | A theme style name like `"accent"`, or `{ fg, bg, bold, italic, underline, dim, strikethrough, reversed }`. |
    /// | `conceal` | string | Text drawn in place of the range. `""` hides it. |
    /// | `reveal` | string | `"cursor"` shows the raw text while the cursor is inside the range or on its edge. |
    /// | `atomic` | boolean | The cursor steps over the range, a selection takes it whole, and a delete that cuts into it removes all of it. |
    /// | `virt_text` | table | Spans drawn but never part of the text, `{ { text, hl? }, ... }`. |
    /// | `virt_text_pos` | string | `"eol"` (default) draws `virt_text` after the line, `"inline"` before `start`. |
    /// | `lang` | string | Highlights the range as code in this language. |
    ///
    /// The text of `conceal` and `virt_text` must not hold control
    /// characters, newlines included. A mark never edits the text, so a send
    /// carries the raw text, concealed ranges included.
    ///
    /// Where marks overlap:
    ///
    /// - A pushed mark draws over every rule, and a mark pushed later over
    ///   one pushed earlier.
    /// - A rule whose `ns` was first set later draws over one set earlier.
    ///   Replacing a rule keeps its place.
    /// - Within a tree-sitter rule, a later pattern draws over an earlier
    ///   one, and `markdown_inline` over `markdown`.
    /// - Within one pattern, a capture whose name first appears later in the
    ///   query draws over one that appears earlier. In
    ///   `(inline_link (link_text) @text) @link`, `@link` draws over `@text`.
    ///
    /// Pushed marks move with the text: a range keeps covering the same
    /// words, and a point stays after text typed at it. A range is dropped
    /// once its text is gone, or when an edit lands inside it while it
    /// conceals or is atomic. Undo brings back the text without its marks, so
    /// undoing the delete of a chip shows its raw text. Marks stay with their
    /// draft across chat switches, go away when the plugin unloads, and are
    /// not saved.
    extend "maki.ui" => pub(crate) fn add_ui_fns(), DOCS [
        buf, theme_color, theme_style, highlight, markdown, humantime, terminal_size,
        display_width, truncate_text,
        manual set_mode, manual set_cursor_shape, manual flash, manual action, manual open_editor, manual open_win, manual set_status_hint,
        manual set_window_title, manual input, manual input_rules, manual input_decorate,
        manual input_edit, manual input_submit, manual chat_item, manual status_segment,
        manual status_override,
    ]
}

pub(crate) fn create_ui_table(
    lua: &Lua,
    ui_action_tx: Option<UnboundedSender<UiAction>>,
    plugin: Arc<str>,
    reach: PluginReach,
) -> LuaResult<Table> {
    let t = lua.create_table()?;
    add_ui_fns(&t, lua)?;

    flash__register(&t, lua, ui_action_tx.clone(), Arc::clone(&plugin))?;
    set_window_title__register(&t, lua, ui_action_tx.clone())?;
    set_mode__register(&t, lua, Arc::clone(&plugin))?;
    set_cursor_shape__register(&t, lua, Arc::clone(&plugin))?;
    chat_item__register(&t, lua, ui_action_tx.clone(), Arc::clone(&plugin))?;
    status_segment__register(&t, lua, Arc::clone(&plugin))?;
    status_override__register(&t, lua, Arc::clone(&plugin))?;
    action__register(
        &t,
        lua,
        ui_action_tx.clone(),
        Arc::clone(&plugin),
        reach.clone(),
    )?;
    open_editor__register(&t, lua, ui_action_tx.clone())?;
    input__register(&t, lua, reach.permissions(), ui_action_tx.clone())?;
    input_edit__register(
        &t,
        lua,
        reach.permissions(),
        ui_action_tx.clone(),
        Arc::clone(&plugin),
        reach.clone(),
    )?;
    input_decorate__register(&t, lua, ui_action_tx.clone(), Arc::clone(&plugin))?;
    input_rules__register(&t, lua, Arc::clone(&plugin))?;
    input_submit__register(&t, lua, ui_action_tx.clone(), reach)?;
    open_win__register(&t, lua, ui_action_tx, Arc::clone(&plugin))?;

    let p = Arc::clone(&plugin);
    t.set(
        SET_STATUS_HINT,
        lua.create_function(move |lua, (value, opts): (mlua::Value, Option<Table>)| {
            let session = match &opts {
                Some(opts) => {
                    reject_unknown_fields(opts, &[SESSION_OPT], SET_STATUS_HINT)?;
                    session_opt(SET_STATUS_HINT, opts)?
                }
                None => None,
            };
            let spans = match value {
                mlua::Value::Nil => Vec::new(),
                mlua::Value::Table(tbl) => tbl
                    .sequence_values::<Table>()
                    .map(|entry| {
                        let entry = entry?;
                        Ok((
                            entry.get::<String>(1)?,
                            entry.get::<String>(2).unwrap_or_default(),
                        ))
                    })
                    .collect::<LuaResult<_>>()?,
                _ => {
                    return Err(mlua::Error::runtime(
                        "set_status_hint expects a table or nil",
                    ));
                }
            };
            if let Some(mut store) = lua.app_data_mut::<HintStore>() {
                store.set(Arc::clone(&p), session, spans);
            }
            publish_hint_snapshot(lua);
            Ok(())
        })?,
    )?;

    Ok(t)
}

pub(crate) fn try_parse_dimension(tbl: &Table, key: &str) -> Option<Dimension> {
    if let Ok(s) = tbl.get::<String>(key)
        && let Some(pct) = s.strip_suffix('%')
        && let Ok(v) = pct.parse::<u16>()
    {
        return Some(Dimension::Percent(v));
    }
    if let Ok(v) = tbl.get::<u16>(key) {
        return Some(Dimension::Abs(v));
    }
    None
}

pub(crate) fn parse_dimension(tbl: &Table, key: &str, default: Dimension) -> Dimension {
    try_parse_dimension(tbl, key).unwrap_or(default)
}

fn parse_anchor(tbl: &Table) -> Anchor {
    tbl.get::<String>("anchor")
        .map(|s| Anchor::parse(&s))
        .unwrap_or_default()
}

fn parse_split(tbl: &Table) -> Split {
    tbl.get::<String>("split")
        .map(|s| Split::parse(&s))
        .unwrap_or_default()
}

fn parse_border(tbl: &Table) -> Border {
    tbl.get::<String>("border")
        .map(|s| Border::parse(&s))
        .unwrap_or_default()
}

fn parse_title_pos(tbl: &Table) -> TitlePos {
    tbl.get::<String>("title_pos")
        .map(|s| TitlePos::parse(&s))
        .unwrap_or_default()
}

/// Palette colors stay symbolic (`"4"`, `"12"`, `"default"`) so the terminal
/// picks the actual shade; only true RGB is written as hex. Every spelling
/// here round-trips back through a span's `fg`/`bg`.
fn segment_color_to_lua(c: SegmentColor) -> String {
    match c {
        SegmentColor::Rgb((r, g, b)) => format!("#{r:02x}{g:02x}{b:02x}"),
        SegmentColor::Ansi(i) => i.to_string(),
        SegmentColor::Default => DEFAULT_COLOR_NAME.to_owned(),
    }
}

fn segments_to_lua_lines(
    lua: &Lua,
    lines: &[Vec<maki_highlight::StyledSegment>],
) -> LuaResult<Table> {
    let result = lua.create_table_with_capacity(lines.len(), 0)?;
    for (i, segs) in lines.iter().enumerate() {
        let line_tbl = lua.create_table_with_capacity(segs.len(), 0)?;
        for (j, seg) in segs.iter().enumerate() {
            let span = lua.create_table_with_capacity(2, 0)?;
            span.raw_set(1, seg.text.as_str())?;
            let style = lua.create_table_with_capacity(0, 4)?;
            style.raw_set("fg", segment_color_to_lua(seg.fg))?;
            if seg.bold {
                style.raw_set("bold", true)?;
            }
            if seg.italic {
                style.raw_set("italic", true)?;
            }
            if seg.underline {
                style.raw_set("underline", true)?;
            }
            span.raw_set(2, style)?;
            line_tbl.raw_set(i32::try_from(j + 1).unwrap(), span)?;
        }
        result.raw_set(i32::try_from(i + 1).unwrap(), line_tbl)?;
    }
    Ok(result)
}

/// Most spans become a named style string. `Highlight` tokens carry their
/// own rgb, so they become an inline `{fg, bold, italic, underline}` table.
///
/// No wildcard arm on `StyleToken`: adding a variant is a compile error
/// here, so we can't forget to map it.
fn span_style_to_lua(lua: &Lua, span: &maki_markdown::render::Span) -> LuaResult<mlua::Value> {
    use maki_markdown::render::StyleToken;

    let v = match &span.style {
        StyleToken::Text => {
            let name = emphasis_style_name(span.emphasis);
            mlua::Value::String(lua.create_string(name)?)
        }
        StyleToken::InlineCode => mlua::Value::String(lua.create_string("inline_code")?),
        StyleToken::Highlight {
            fg,
            bold,
            italic,
            underline,
        } => {
            let tbl = lua.create_table()?;
            tbl.set("fg", segment_color_to_lua(*fg))?;
            if *bold {
                tbl.set("bold", true)?;
            }
            if *italic {
                tbl.set("italic", true)?;
            }
            if *underline {
                tbl.set("underline", true)?;
            }
            mlua::Value::Table(tbl)
        }
        StyleToken::CodeBar => mlua::Value::String(lua.create_string("code_gutter")?),
        StyleToken::Heading => mlua::Value::String(lua.create_string("heading")?),
        StyleToken::ListMarker => mlua::Value::String(lua.create_string("list_marker")?),
        StyleToken::TableBorder => mlua::Value::String(lua.create_string("table_border")?),
        StyleToken::HorizontalRule => mlua::Value::String(lua.create_string("horizontal_rule")?),
    };
    Ok(v)
}

/// Flatten `Emphasis` to a single named style. Strike wins over bold/italic
/// (the Lua theme has no combined slot). Underline only appears in
/// `Highlight` tokens, not here.
fn emphasis_style_name(e: maki_markdown::Emphasis) -> &'static str {
    if e.strike {
        "strikethrough"
    } else if e.bold && e.italic {
        "bold_italic"
    } else if e.bold {
        "bold"
    } else if e.italic {
        "italic"
    } else {
        ""
    }
}

fn markdown_lines_to_lua(lua: &Lua, lines: &[maki_markdown::render::Line]) -> LuaResult<Table> {
    let result = lua.create_table_with_capacity(lines.len(), 0)?;
    for (i, rendered) in lines.iter().enumerate() {
        let line_tbl = lua.create_table_with_capacity(rendered.spans.len(), 0)?;
        for (j, sp) in rendered.spans.iter().enumerate() {
            let span_tbl = lua.create_table_with_capacity(2, 0)?;
            span_tbl.raw_set(1, sp.text.as_str())?;
            span_tbl.raw_set(2, span_style_to_lua(lua, sp)?)?;
            line_tbl.raw_set(i32::try_from(j + 1).unwrap(), span_tbl)?;
        }
        result.raw_set(i32::try_from(i + 1).unwrap(), line_tbl)?;
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::ui::marks::CONTROL_CHAR_ERR;
    use crate::api::util::command::{HintSnapshot, NO_UI_ERR, UiReply};
    use crate::api::util::convert::{REQUIRED_ERR, UNKNOWN_FIELD_ERR, lua_to_json};
    use crate::plugin_permissions::{Permission, PluginPermissions, denied_error};
    use crate::runtime::mark_loaded;
    use maki_highlight::StyledSegment;
    use mlua::Lua;
    use test_case::test_case;
    use tokio::sync::mpsc::UnboundedSender;
    use tokio::sync::mpsc::unbounded_channel;

    const MISSING_KEY: &str = "missing";
    const ORANGE_HEX: &str = "#ff8000";

    fn footer_entry(lua: &Lua, key: &str, label: &str) -> Table {
        let t = lua.create_table().unwrap();
        t.raw_set(1, key).unwrap();
        t.raw_set(2, label).unwrap();
        t
    }

    #[test]
    fn parse_footer_missing_returns_empty() {
        let lua = Lua::new();
        let tbl = lua.create_table().unwrap();
        assert!(parse_footer(&tbl).unwrap().is_empty());
    }

    #[test]
    fn parse_footer_non_table_value_returns_empty() {
        let lua = Lua::new();
        let tbl = lua.create_table().unwrap();
        tbl.raw_set("footer", "not a table").unwrap();
        assert!(parse_footer(&tbl).unwrap().is_empty());
    }

    #[test]
    fn parse_footer_preserves_entry_order() {
        let lua = Lua::new();
        let tbl = lua.create_table().unwrap();
        let entries = lua.create_table().unwrap();
        entries.raw_set(1, footer_entry(&lua, "q", "quit")).unwrap();
        entries.raw_set(2, footer_entry(&lua, "j", "down")).unwrap();
        entries.raw_set(3, footer_entry(&lua, "k", "up")).unwrap();
        tbl.raw_set("footer", entries).unwrap();

        let parsed = parse_footer(&tbl).unwrap();
        assert_eq!(
            parsed,
            vec![
                ("q".into(), "quit".into()),
                ("j".into(), "down".into()),
                ("k".into(), "up".into()),
            ]
        );
    }

    #[test]
    fn parse_footer_missing_label_errors() {
        let lua = Lua::new();
        let tbl = lua.create_table().unwrap();
        let entries = lua.create_table().unwrap();
        let one_elem = lua.create_table().unwrap();
        one_elem.raw_set(1, "q").unwrap();
        entries.raw_set(1, one_elem).unwrap();
        tbl.raw_set("footer", entries).unwrap();

        assert!(parse_footer(&tbl).is_err());
    }

    #[test]
    fn parse_footer_non_string_element_errors() {
        let lua = Lua::new();
        let tbl = lua.create_table().unwrap();
        let entries = lua.create_table().unwrap();
        let bad = lua.create_table().unwrap();
        bad.raw_set(1, "q").unwrap();
        bad.raw_set(2, lua.create_table().unwrap()).unwrap();
        entries.raw_set(1, bad).unwrap();
        tbl.raw_set("footer", entries).unwrap();

        assert!(parse_footer(&tbl).is_err());
    }

    /// A window with {claims} in its `keys`, as `open_win` reads it.
    fn claim_opts(lua: &Lua, claims: &[&str]) -> Table {
        let opts = lua.create_table().unwrap();
        let keys = lua.create_table().unwrap();
        for (i, key) in claims.iter().enumerate() {
            keys.raw_set(i + 1, *key).unwrap();
        }
        opts.raw_set("keys", keys).unwrap();
        opts
    }

    #[test]
    fn claimed_keys_are_parsed_in_the_notation_keymaps_use() {
        let lua = Lua::new();
        let opts = claim_opts(&lua, &["<Tab>", "<C-n>"]);

        assert_eq!(
            parse_claimed_keys(&opts, false).unwrap(),
            vec![Key::parse("<Tab>").unwrap(), Key::parse("<C-n>").unwrap()]
        );
    }

    #[test]
    fn a_window_with_no_keys_claims_none() {
        let lua = Lua::new();
        let opts = lua.create_table().unwrap();

        assert!(parse_claimed_keys(&opts, true).unwrap().is_empty());
    }

    /// The same two keys `maki.keymap.set` refuses, from the same list. A
    /// window claiming one would publish a key the host answers first, which
    /// is a popup that never sees it and a user who cannot quit.
    #[test_case("<C-c>" ; "quit")]
    #[test_case("<C-z>" ; "suspend")]
    fn a_window_cannot_claim_a_key_the_host_reserves(lhs: &str) {
        let lua = Lua::new();
        let opts = claim_opts(&lua, &[lhs]);

        let err = parse_claimed_keys(&opts, false).unwrap_err().to_string();
        assert!(
            err.contains(lhs),
            "the error has to name the key, got: {err}"
        );
    }

    /// A focused window is handed every key already, so a list of keys to take
    /// on top of that is an author with the wrong model of who is reading the
    /// keyboard, not a redundant option to quietly drop.
    #[test]
    fn claiming_keys_on_a_focused_window_is_an_error() {
        let lua = Lua::new();
        let opts = claim_opts(&lua, &["<Tab>"]);

        let err = parse_claimed_keys(&opts, true).unwrap_err().to_string();
        assert!(err.contains(FOCUSED_CLAIM_ERR), "got: {err}");
    }

    #[test]
    fn try_parse_dimension_numeric_is_abs() {
        let lua = Lua::new();
        let tbl = lua.create_table().unwrap();
        tbl.raw_set("width", 42u16).unwrap();
        assert_eq!(try_parse_dimension(&tbl, "width"), Some(Dimension::Abs(42)));
    }

    #[test_case("0%", Dimension::Percent(0) ; "zero_percent")]
    #[test_case("50%", Dimension::Percent(50) ; "half_percent")]
    #[test_case("100%", Dimension::Percent(100) ; "full_percent")]
    #[test_case("200%", Dimension::Percent(200) ; "over_hundred_accepted")]
    fn try_parse_dimension_percent_strings(input: &str, expected: Dimension) {
        let lua = Lua::new();
        let tbl = lua.create_table().unwrap();
        tbl.raw_set("width", input).unwrap();
        assert_eq!(try_parse_dimension(&tbl, "width"), Some(expected));
    }

    #[test]
    fn try_parse_dimension_missing_key_is_none() {
        let lua = Lua::new();
        let tbl = lua.create_table().unwrap();
        assert!(try_parse_dimension(&tbl, MISSING_KEY).is_none());
    }

    #[test]
    fn try_parse_dimension_non_numeric_string_is_none() {
        let lua = Lua::new();
        let tbl = lua.create_table().unwrap();
        tbl.raw_set("width", "abc").unwrap();
        assert!(try_parse_dimension(&tbl, "width").is_none());
    }

    #[test]
    fn try_parse_dimension_malformed_percent_is_none() {
        let lua = Lua::new();
        let tbl = lua.create_table().unwrap();
        tbl.raw_set("width", "xx%").unwrap();
        assert!(try_parse_dimension(&tbl, "width").is_none());
    }

    #[test]
    fn parse_dimension_missing_key_uses_default() {
        let lua = Lua::new();
        let tbl = lua.create_table().unwrap();
        let default = Dimension::Percent(60);
        assert_eq!(parse_dimension(&tbl, MISSING_KEY, default), default);
    }

    #[test]
    fn parse_dimension_invalid_value_uses_default() {
        let lua = Lua::new();
        let tbl = lua.create_table().unwrap();
        tbl.raw_set("width", "garbage").unwrap();
        let default = Dimension::Abs(80);
        assert_eq!(parse_dimension(&tbl, "width", default), default);
    }

    #[test_case("NW", Anchor::NW ; "nw")]
    #[test_case("NE", Anchor::NE ; "ne")]
    #[test_case("SW", Anchor::SW ; "sw")]
    #[test_case("SE", Anchor::SE ; "se")]
    #[test_case("input_caret", Anchor::InputCaret ; "input_caret")]
    #[test_case("garbage", Anchor::NW ; "invalid_falls_back_to_default")]
    fn parse_anchor_cases(input: &str, expected: Anchor) {
        let lua = Lua::new();
        let tbl = lua.create_table().unwrap();
        tbl.raw_set("anchor", input).unwrap();
        assert_eq!(parse_anchor(&tbl), expected);
    }

    #[test]
    fn parse_anchor_missing_uses_default() {
        let lua = Lua::new();
        let tbl = lua.create_table().unwrap();
        assert_eq!(parse_anchor(&tbl), Anchor::default());
    }

    #[test_case("none", Border::None ; "none")]
    #[test_case("single", Border::Single ; "single")]
    #[test_case("double", Border::Double ; "double")]
    #[test_case("rounded", Border::Rounded ; "rounded")]
    #[test_case("garbage", Border::Rounded ; "invalid_falls_back_to_default")]
    fn parse_border_cases(input: &str, expected: Border) {
        let lua = Lua::new();
        let tbl = lua.create_table().unwrap();
        tbl.raw_set("border", input).unwrap();
        assert_eq!(parse_border(&tbl), expected);
    }

    #[test]
    fn parse_border_missing_uses_default() {
        let lua = Lua::new();
        let tbl = lua.create_table().unwrap();
        assert_eq!(parse_border(&tbl), Border::default());
    }

    #[test_case("left", TitlePos::Left ; "left")]
    #[test_case("center", TitlePos::Center ; "center")]
    #[test_case("right", TitlePos::Right ; "right")]
    #[test_case("garbage", TitlePos::Left ; "invalid_falls_back_to_default")]
    fn parse_title_pos_cases(input: &str, expected: TitlePos) {
        let lua = Lua::new();
        let tbl = lua.create_table().unwrap();
        tbl.raw_set("title_pos", input).unwrap();
        assert_eq!(parse_title_pos(&tbl), expected);
    }

    fn seg(text: &str, bold: bool) -> StyledSegment {
        StyledSegment {
            text: text.into(),
            fg: SegmentColor::Rgb((255, 128, 0)),
            bold,
            italic: false,
            underline: false,
        }
    }

    #[test]
    fn segments_to_lua_lines_empty_input() {
        let lua = Lua::new();
        let result = segments_to_lua_lines(&lua, &[]).unwrap();
        assert_eq!(result.len().unwrap(), 0);
    }

    #[test]
    fn segments_to_lua_lines_shape_and_fg_hex() {
        let lua = Lua::new();
        let lines = vec![vec![seg("fn ", true), seg("main", false)]];
        let result = segments_to_lua_lines(&lua, &lines).unwrap();

        assert_eq!(result.len().unwrap(), 1);
        let line: Table = result.get(1).unwrap();
        assert_eq!(line.len().unwrap(), 2);

        let span: Table = line.get(1).unwrap();
        let text: String = span.get(1).unwrap();
        assert_eq!(text, "fn ");
        let style: Table = span.get(2).unwrap();
        let fg: String = style.get("fg").unwrap();
        assert_eq!(fg, ORANGE_HEX);
        let bold: bool = style.get("bold").unwrap();
        assert!(bold);
        assert!(style.get::<Option<bool>>("italic").unwrap().is_none());

        let span2: Table = line.get(2).unwrap();
        let text2: String = span2.get(1).unwrap();
        assert_eq!(text2, "main");
        let style2: Table = span2.get(2).unwrap();
        assert!(style2.get::<Option<bool>>("bold").unwrap().is_none());
    }

    #[test]
    fn segments_to_lua_lines_preserves_utf8() {
        let lua = Lua::new();
        let utf8 = "héllo 🦀 ✨";
        let lines = vec![vec![seg(utf8, false)]];
        let result = segments_to_lua_lines(&lua, &lines).unwrap();
        let line: Table = result.get(1).unwrap();
        let span: Table = line.get(1).unwrap();
        let text: String = span.get(1).unwrap();
        assert_eq!(text, utf8);
    }

    const STYLE_BOLD: &str = "bold";
    const STYLE_BOLD_ITALIC: &str = "bold_italic";
    const STYLE_HEADING: &str = "heading";
    const STYLE_LIST_MARKER: &str = "list_marker";
    const STYLE_HR: &str = "horizontal_rule";
    const STYLE_PLAIN: &str = "";
    const STYLE_CODE: &str = "inline_code";
    const STYLE_CODE_BAR: &str = "code_gutter";
    const STYLE_ITALIC: &str = "italic";
    const STYLE_STRIKE: &str = "strikethrough";
    const STYLE_TABLE_BORDER: &str = "table_border";
    const MD_WIDTH: u16 = 80;

    fn render_markdown(lua: &Lua, input: &str) -> Table {
        let lines = maki_markdown::render::render(input, MD_WIDTH);
        markdown_lines_to_lua(lua, &lines).unwrap()
    }

    fn span_style(line: &Table, idx: usize) -> String {
        let span: Table = line.get(idx).unwrap();
        match span.get::<mlua::Value>(2).unwrap() {
            mlua::Value::String(s) => s.to_str().unwrap().to_string(),
            other => panic!("expected string style, got {other:?}"),
        }
    }

    fn span_text(line: &Table, idx: usize) -> String {
        let span: Table = line.get(idx).unwrap();
        span.get::<String>(1).unwrap()
    }

    #[test]
    fn markdown_returns_named_styles() {
        let lua = Lua::new();
        let result = render_markdown(&lua, "hello **world**");
        let line: Table = result.get(1).unwrap();
        assert_eq!(span_text(&line, 1), "hello ");
        assert_eq!(span_style(&line, 1), STYLE_PLAIN);
        assert_eq!(span_text(&line, 2), "world");
        assert_eq!(span_style(&line, 2), STYLE_BOLD);
    }

    #[test]
    fn markdown_bold_italic_emits_bold_italic_not_collapsed_to_bold() {
        let lua = Lua::new();
        let result = render_markdown(&lua, "***x***");
        let line: Table = result.get(1).unwrap();
        assert_eq!(span_style(&line, 1), STYLE_BOLD_ITALIC);
    }

    #[test]
    fn markdown_unknown_constructs_fall_through_as_plain() {
        let lua = Lua::new();
        let result = render_markdown(&lua, "a*b");
        let line: Table = result.get(1).unwrap();
        for i in 1..=line.len().unwrap() {
            assert_eq!(span_style(&line, i as usize), STYLE_PLAIN);
        }
    }

    #[test]
    fn markdown_code_span_uses_inline_code_style() {
        let lua = Lua::new();
        let result = render_markdown(&lua, "x `y` z");
        let line: Table = result.get(1).unwrap();
        assert_eq!(span_style(&line, 2), STYLE_CODE);
    }

    #[test]
    fn markdown_heading_overrides_inline_emphasis_with_heading_style() {
        let lua = Lua::new();
        let result = render_markdown(&lua, "# hello **world**");
        let line: Table = result.get(1).unwrap();
        for i in 1..=line.len().unwrap() {
            assert_eq!(
                span_style(&line, i as usize),
                STYLE_HEADING,
                "span {i} should be heading-styled"
            );
        }
    }

    #[test]
    fn markdown_list_marker_styled_separately_from_item_content() {
        let lua = Lua::new();
        let result = render_markdown(&lua, "- **item**");
        let line: Table = result.get(1).unwrap();
        assert_eq!(span_style(&line, 1), STYLE_LIST_MARKER);
        assert_eq!(span_text(&line, 1), "• ");
        assert_eq!(span_style(&line, 2), STYLE_BOLD);
        assert_eq!(span_text(&line, 2), "item");
    }

    #[test]
    fn markdown_horizontal_rule_emits_hr_span_filled_to_width() {
        let lua = Lua::new();
        let result = render_markdown(&lua, "---");
        let line: Table = result.get(1).unwrap();
        assert_eq!(line.len().unwrap(), 1);
        assert_eq!(span_style(&line, 1), STYLE_HR);
        let text = span_text(&line, 1);
        assert_eq!(text.chars().count(), MD_WIDTH as usize);
        assert!(text.chars().all(|c| c == '─'));
    }

    #[test]
    fn markdown_code_inside_bold_collapses_to_inline_code_at_lua_boundary() {
        let lua = Lua::new();
        let result = render_markdown(&lua, "**`code`**");
        let line: Table = result.get(1).unwrap();
        assert_eq!(span_style(&line, 1), STYLE_CODE);
    }

    #[test]
    fn markdown_multiline_emits_one_lua_line_per_logical_line() {
        let lua = Lua::new();
        let result = render_markdown(&lua, "line one\nline two\nline three");
        assert_eq!(result.len().unwrap(), 3);
        let l1: Table = result.get(1).unwrap();
        let l2: Table = result.get(2).unwrap();
        let l3: Table = result.get(3).unwrap();
        assert_eq!(span_text(&l1, 1), "line one");
        assert_eq!(span_text(&l2, 1), "line two");
        assert_eq!(span_text(&l3, 1), "line three");
    }

    #[test]
    fn markdown_italic_alone_surfaces_as_italic_style() {
        let lua = Lua::new();
        let result = render_markdown(&lua, "*italic*");
        let line: Table = result.get(1).unwrap();
        assert_eq!(span_text(&line, 1), "italic");
        assert_eq!(span_style(&line, 1), STYLE_ITALIC);
    }

    #[test]
    fn markdown_strikethrough_surfaces_as_strikethrough_style() {
        let lua = Lua::new();
        let result = render_markdown(&lua, "~~gone~~");
        let line: Table = result.get(1).unwrap();
        assert_eq!(span_text(&line, 1), "gone");
        assert_eq!(span_style(&line, 1), STYLE_STRIKE);
    }

    #[test]
    fn markdown_ordered_list_marker_text_and_style() {
        let lua = Lua::new();
        let result = render_markdown(&lua, "1. foo");
        let line: Table = result.get(1).unwrap();
        assert_eq!(span_text(&line, 1), "1. ");
        assert_eq!(span_style(&line, 1), STYLE_LIST_MARKER);
        assert_eq!(span_text(&line, 2), "foo");
        assert_eq!(span_style(&line, 2), STYLE_PLAIN);
    }

    #[test]
    fn markdown_ordered_list_marker_keeps_list_marker_style_with_bold_content() {
        let lua = Lua::new();
        let result = render_markdown(&lua, "1. **item**");
        let line: Table = result.get(1).unwrap();
        assert_eq!(span_style(&line, 1), STYLE_LIST_MARKER);
        assert_eq!(span_style(&line, 2), STYLE_BOLD);
        assert_eq!(span_text(&line, 2), "item");
    }

    #[test]
    fn markdown_code_fence_emits_code_bar_prefix_with_highlight_span_tables() {
        let lua = Lua::new();
        let result = render_markdown(&lua, "```rust\nfn x() {}\n```");
        let lines = result.len().unwrap();
        let code_line: Table = (1..=lines)
            .find_map(|i| {
                let line: Table = result.get(i).ok()?;
                (line.len().ok()? > 0
                    && line
                        .get::<Table>(1)
                        .and_then(|s| s.get::<String>(2))
                        .ok()
                        .is_some_and(|s| s == STYLE_CODE_BAR))
                .then_some(line)
            })
            .expect("code bar line");
        assert_eq!(span_style(&code_line, 1), STYLE_CODE_BAR);
        let content_span: Table = code_line.get(2).unwrap();
        let style = content_span.get::<mlua::Value>(2).unwrap();
        assert!(
            matches!(style, mlua::Value::Table(_)),
            "highlight span style must be an inline table"
        );
    }

    #[test_case("# a" ; "h1")]
    #[test_case("## a" ; "h2")]
    #[test_case("### a" ; "h3")]
    #[test_case("###### a" ; "h6")]
    fn markdown_heading_levels_all_surface_as_heading_style(input: &str) {
        let lua = Lua::new();
        let result = render_markdown(&lua, input);
        let line: Table = result.get(1).unwrap();
        assert_eq!(span_style(&line, 1), STYLE_HEADING);
    }

    fn seg_full(text: &str, bold: bool, italic: bool, underline: bool) -> StyledSegment {
        StyledSegment {
            text: text.into(),
            fg: SegmentColor::Rgb((255, 128, 0)),
            bold,
            italic,
            underline,
        }
    }

    #[test]
    fn segments_to_lua_lines_modifier_flags_only_present_when_true() {
        let lua = Lua::new();
        let lines = vec![vec![
            seg_full("a", false, true, true),
            seg_full("b", false, false, false),
        ]];
        let result = segments_to_lua_lines(&lua, &lines).unwrap();
        let line: Table = result.get(1).unwrap();
        let s1: Table = line.get(1).unwrap();
        let st1: Table = s1.get(2).unwrap();
        assert!(st1.get::<bool>("italic").unwrap());
        assert!(st1.get::<bool>("underline").unwrap());
        let s2: Table = line.get(2).unwrap();
        let st2: Table = s2.get(2).unwrap();
        assert!(st2.get::<Option<bool>>("italic").unwrap().is_none());
        assert!(st2.get::<Option<bool>>("underline").unwrap().is_none());
    }

    #[test]
    fn segments_to_lua_lines_preserves_line_order() {
        let lua = Lua::new();
        let lines = vec![vec![seg("a", false)], vec![seg("b", false)]];
        let result = segments_to_lua_lines(&lua, &lines).unwrap();
        assert_eq!(result.len().unwrap(), 2);
        let l1: Table = result.get(1).unwrap();
        let l2: Table = result.get(2).unwrap();
        let s1: Table = l1.get(1).unwrap();
        let s2: Table = l2.get(1).unwrap();
        assert_eq!(s1.get::<String>(1).unwrap(), "a");
        assert_eq!(s2.get::<String>(1).unwrap(), "b");
    }

    #[test]
    fn markdown_table_has_border_and_data_spans() {
        let lua = Lua::new();
        let result = render_markdown(&lua, "| col1 | col2 |\n|------|------|\n| a    | b    |");
        let mut saw_border = false;
        let mut saw_plain = false;
        for i in 1..=result.len().unwrap() {
            let line: Table = result.get(i).unwrap();
            for j in 1..=line.len().unwrap() {
                let span: Table = line.get(j).unwrap();
                if let mlua::Value::String(s) = span.get::<mlua::Value>(2).unwrap() {
                    let s = s.to_str().unwrap();
                    if s == STYLE_TABLE_BORDER {
                        saw_border = true;
                    } else if s == STYLE_PLAIN {
                        saw_plain = true;
                    }
                }
            }
        }
        assert!(saw_border, "table must have border spans");
        assert!(saw_plain, "table must have data/content spans");
    }

    #[test]
    fn markdown_large_input_does_not_panic() {
        let lua = Lua::new();
        let mut input = String::with_capacity(2048);
        for i in 0..200 {
            input.push_str(&format!(
                "# h{i}\n\npara **b{i}** *i{i}* `c{i}` ~~s{i}~~\n\n- item {i}\n\n"
            ));
        }
        assert!(input.len() >= 2000);
        let result = render_markdown(&lua, &input);
        assert!(result.len().unwrap() > 0);
    }

    #[test]
    fn markdown_code_inside_heading_keeps_inline_code_style() {
        let lua = Lua::new();
        let result = render_markdown(&lua, "# foo `bar`");
        let line: Table = result.get(1).unwrap();
        let bar_idx = (1..=line.len().unwrap())
            .find(|&i| span_text(&line, i as usize) == "bar")
            .expect("bar span");
        assert_eq!(span_style(&line, bar_idx as usize), STYLE_CODE);
        let foo_idx = (1..=line.len().unwrap())
            .find(|&i| span_text(&line, i as usize).contains("foo"))
            .expect("foo span");
        assert_eq!(span_style(&line, foo_idx as usize), STYLE_HEADING);
    }

    #[test_case(false, false, false, false, "" ; "default_emphasis_is_empty")]
    #[test_case(true, false, false, false, "bold" ; "bold_only")]
    #[test_case(false, true, false, false, "italic" ; "italic_only")]
    #[test_case(true, true, false, false, "bold_italic" ; "bold_and_italic")]
    #[test_case(false, false, true, false, "strikethrough" ; "strike_only")]
    #[test_case(true, false, true, false, "strikethrough" ; "strike_wins_over_bold")]
    #[test_case(false, true, true, false, "strikethrough" ; "strike_wins_over_italic")]
    #[test_case(false, false, false, true, "" ; "underline_alone_not_surfaced")]
    #[test_case(true, false, false, true, "bold" ; "underline_ignored_with_bold")]
    fn emphasis_style_name_combos(
        bold: bool,
        italic: bool,
        strike: bool,
        underline: bool,
        expected: &str,
    ) {
        let e = maki_markdown::Emphasis {
            bold,
            italic,
            strike,
            underline,
        };
        assert_eq!(emphasis_style_name(e), expected);
    }

    #[test]
    fn span_style_to_lua_highlight() {
        let lua = Lua::new();
        for (bold, italic, underline) in [(true, false, false), (true, true, true)] {
            let span = maki_markdown::render::Span {
                text: "tok".into(),
                style: maki_markdown::render::StyleToken::Highlight {
                    fg: SegmentColor::Rgb((255, 128, 0)),
                    bold,
                    italic,
                    underline,
                },
                emphasis: maki_markdown::Emphasis::default(),
            };
            let val = span_style_to_lua(&lua, &span).unwrap();
            let tbl = match val {
                mlua::Value::Table(t) => t,
                other => panic!("expected table, got {other:?}"),
            };
            assert_eq!(tbl.get::<String>("fg").unwrap(), ORANGE_HEX);
            assert_eq!(tbl.get::<bool>("bold").unwrap(), bold);
            assert_eq!(
                tbl.get::<Option<bool>>("italic").unwrap().unwrap_or(false),
                italic
            );
            assert_eq!(
                tbl.get::<Option<bool>>("underline")
                    .unwrap()
                    .unwrap_or(false),
                underline
            );
        }
    }

    #[test]
    fn markdown_mixed_document_routes_styles_per_block_kind() {
        let lua = Lua::new();
        let result = render_markdown(&lua, "# Title\n\nBody **bold** here.\n\n- item");
        assert!(result.len().unwrap() >= 5);

        let heading_line: Table = result.get(1).unwrap();
        for i in 1..=heading_line.len().unwrap() {
            assert_eq!(span_style(&heading_line, i as usize), STYLE_HEADING);
        }

        let body_line: Table = result.get(3).unwrap();
        let mut saw_bold = false;
        for i in 1..=body_line.len().unwrap() {
            if span_style(&body_line, i as usize) == STYLE_BOLD {
                assert_eq!(span_text(&body_line, i as usize), "bold");
                saw_bold = true;
            }
        }
        assert!(saw_bold, "body line should contain a bold span");

        let list_line: Table = result.get(5).unwrap();
        assert_eq!(span_style(&list_line, 1), STYLE_LIST_MARKER);
    }

    #[test_case(false, &[] ; "without_session_clears_every_slot")]
    #[test_case(true, &[None] ; "with_session_clears_only_its_slot")]
    fn hint_store_empty_spans_clear(with_session: bool, left: &[Option<MakiId>]) {
        let mut store = HintStore::new();
        let session = MakiId::generate();
        store.set(Arc::from("plug"), None, spans("a"));
        store.set(Arc::from("plug"), Some(session), spans("b"));

        store.set(
            Arc::from("plug"),
            with_session.then_some(session),
            Vec::new(),
        );

        let sessions: Vec<_> = store.snapshot_entries().iter().map(|e| e.session).collect();
        assert_eq!(sessions, left);
    }

    #[test]
    fn hint_store_deterministic_order() {
        let mut store = HintStore::new();
        store.set(Arc::from("zzz"), None, spans("z"));
        store.set(Arc::from("aaa"), None, spans("a"));
        let entries = store.snapshot_entries();
        assert_eq!(entries[0].plugin.as_ref(), "aaa");
        assert_eq!(entries[1].plugin.as_ref(), "zzz");
    }

    fn spans(text: &str) -> Vec<(String, String)> {
        vec![(text.into(), String::new())]
    }

    const SEGMENT_TEXT: &str = "3 running";
    const SEGMENT_STYLE: &str = "status_dim";

    fn segment_texts(store: &HintStore) -> Vec<String> {
        store
            .snapshot_segments()
            .into_iter()
            .map(|segment| segment.text)
            .collect()
    }

    #[test]
    fn segment_updates_and_removes_by_exact_id() {
        let mut store = HintStore::new();
        store.set_segment(
            Arc::from("plug"),
            None,
            "jobs".into(),
            SEGMENT_TEXT.into(),
            SEGMENT_STYLE.into(),
        );
        store.set_segment(
            Arc::from("plug"),
            None,
            "ci".into(),
            "ci ok".into(),
            SEGMENT_STYLE.into(),
        );
        assert_eq!(store.snapshot_segments().len(), 2);

        store.remove_segment("plug", None, "jobs");
        assert_eq!(
            segment_texts(&store),
            vec!["ci ok".to_string()],
            "the documented removal path drops exactly one id"
        );
    }

    #[test]
    fn a_segment_belongs_to_one_session() {
        let mut store = HintStore::new();
        let session = MakiId::generate();
        store.set_segment(
            Arc::from("plug"),
            Some(session),
            "jobs".into(),
            SEGMENT_TEXT.into(),
            SEGMENT_STYLE.into(),
        );
        store.set_segment(
            Arc::from("plug"),
            None,
            "jobs".into(),
            "every tab".into(),
            SEGMENT_STYLE.into(),
        );
        store.set_segment(
            Arc::from("plug"),
            None,
            "ci".into(),
            "ci ok".into(),
            SEGMENT_STYLE.into(),
        );

        let snapshot = HintSnapshot {
            entries: Vec::new(),
            segments: store.snapshot_segments(),
            overrides: Vec::new(),
        };
        let shown: Vec<&str> = snapshot
            .visible_segments(session)
            .map(|segment| segment.text.as_str())
            .collect();
        assert_eq!(
            shown,
            vec!["ci ok", SEGMENT_TEXT],
            "the session's own segment takes the place of the every-tab one of the same id"
        );

        let other = MakiId::generate();
        let shown: Vec<&str> = snapshot
            .visible_segments(other)
            .map(|segment| segment.text.as_str())
            .collect();
        assert_eq!(
            shown,
            vec!["ci ok", "every tab"],
            "another tab shows the every-tab segment"
        );

        store.clear_session(session);
        assert_eq!(
            segment_texts(&store),
            vec!["ci ok".to_string(), "every tab".to_string()],
            "a segment leaves with its session"
        );
    }

    /// Clearing one tab's segment leaves the other tabs alone.
    #[test]
    fn clearing_a_segment_leaves_the_other_tabs_alone() {
        let mut store = HintStore::new();
        let session = MakiId::generate();
        for owner in [None, Some(session)] {
            store.set_segment(
                Arc::from("plug"),
                owner,
                "jobs".into(),
                SEGMENT_TEXT.into(),
                SEGMENT_STYLE.into(),
            );
        }

        store.remove_segment("plug", Some(session), "jobs");
        assert_eq!(
            segment_texts(&store),
            vec![SEGMENT_TEXT.to_string()],
            "the other tab keeps its segment"
        );

        store.remove_segment("plug", None, "jobs");
        assert!(
            store.snapshot_segments().is_empty(),
            "the every-tab segment goes with its own call"
        );
    }

    #[test]
    fn clearing_one_plugins_segments_never_takes_a_prefix_neighbor() {
        let mut store = HintStore::new();
        for plugin in ["git", "github"] {
            store.set_segment(
                Arc::from(plugin),
                None,
                "jobs".into(),
                SEGMENT_TEXT.into(),
                SEGMENT_STYLE.into(),
            );
        }

        store.clear_plugin("git");
        assert_eq!(
            segment_texts(&store),
            vec![SEGMENT_TEXT.to_string()],
            "clearing `git` must not touch `github`"
        );

        store.remove_segments("github");
        assert!(store.snapshot_segments().is_empty());
    }

    #[test]
    fn unloading_a_plugin_loses_its_segments_and_hints_together() {
        let mut store = HintStore::new();
        store.set(Arc::from("plug"), None, vec![("a".into(), "b".into())]);
        store.set_segment(
            Arc::from("plug"),
            None,
            "jobs".into(),
            SEGMENT_TEXT.into(),
            SEGMENT_STYLE.into(),
        );

        store.clear_plugin("plug");
        assert!(store.snapshot_entries().is_empty());
        assert!(store.snapshot_segments().is_empty());
    }

    #[test]
    fn chat_item_requires_session_and_title_and_accepts_cancelled() {
        let (tx, mut rx) = unbounded_channel();
        let lua = lua_with_ui(Some(tx));
        let sid = MakiId::generate().to_string();

        let missing_session = lua
            .load("ui.chat_item({ id = 'x', title = 't' })")
            .exec()
            .unwrap_err();
        assert!(missing_session.to_string().contains(CHAT_ITEM_SESSION_ERR));
        let missing_title = lua
            .load(format!("ui.chat_item({{ id = 'x', session = '{sid}' }})"))
            .exec()
            .unwrap_err();
        assert!(missing_title.to_string().contains(CHAT_ITEM_TITLE_ERR));

        lua.load(format!(
            "ui.chat_item({{ id = 'x', session = '{sid}', title = 't', status = 'cancelled' }})"
        ))
        .exec()
        .unwrap();
        let UiAction::ChatItem { item, .. } = rx.try_recv().unwrap() else {
            panic!("expected a chat item");
        };
        assert_eq!(item.status, ChatItemStatus::Cancelled);
    }

    #[test]
    fn status_segment_requires_text_unless_removing() {
        let lua = lua_with_ui(None);
        lua.set_app_data(HintStore::new());

        let missing_text = lua
            .load("ui.status_segment({ id = 'jobs' })")
            .exec()
            .unwrap_err();
        assert!(missing_text.to_string().contains(STATUS_SEGMENT_TEXT_ERR));

        lua.load("ui.status_segment({ id = 'jobs', text = '' })")
            .exec()
            .unwrap();
        assert_eq!(
            lua.app_data_ref::<HintStore>()
                .unwrap()
                .snapshot_segments()
                .len(),
            1,
            "empty text is a valid segment"
        );

        lua.load("ui.status_segment({ id = 'jobs', remove = true })")
            .exec()
            .unwrap();
        assert!(
            lua.app_data_ref::<HintStore>()
                .unwrap()
                .snapshot_segments()
                .is_empty()
        );
    }

    fn override_texts(store: &HintStore) -> Vec<String> {
        store
            .snapshot_overrides()
            .into_iter()
            .map(|entry| entry.text)
            .collect()
    }

    #[test]
    fn override_updates_and_removes_by_exact_target() {
        let mut store = HintStore::new();
        store.set_override(
            Arc::from("plug"),
            None,
            BuiltinSegment::Cost,
            OverrideEntry {
                plugin: Arc::from("plug"),
                target: BuiltinSegment::Cost,
                session: None,
                hidden: true,
                text: String::new(),
                style: STATUS_SEGMENT_DEFAULT_STYLE.into(),
            },
        );
        store.set_override(
            Arc::from("plug"),
            None,
            BuiltinSegment::Context,
            OverrideEntry {
                plugin: Arc::from("plug"),
                target: BuiltinSegment::Context,
                session: None,
                hidden: true,
                text: String::new(),
                style: STATUS_SEGMENT_DEFAULT_STYLE.into(),
            },
        );
        assert_eq!(store.snapshot_overrides().len(), 2);

        store.remove_override("plug", None, BuiltinSegment::Cost);
        assert_eq!(
            override_texts(&store),
            vec![String::new()],
            "the documented removal path drops exactly one target"
        );
    }

    #[test]
    fn an_override_belongs_to_one_session() {
        let mut store = HintStore::new();
        let session = MakiId::generate();
        store.set_override(
            Arc::from("plug"),
            Some(session),
            BuiltinSegment::Model,
            OverrideEntry {
                plugin: Arc::from("plug"),
                target: BuiltinSegment::Model,
                session: Some(session),
                hidden: false,
                text: "session".into(),
                style: STATUS_SEGMENT_DEFAULT_STYLE.into(),
            },
        );
        store.set_override(
            Arc::from("plug"),
            None,
            BuiltinSegment::Model,
            OverrideEntry {
                plugin: Arc::from("plug"),
                target: BuiltinSegment::Model,
                session: None,
                hidden: false,
                text: "every tab".into(),
                style: STATUS_SEGMENT_DEFAULT_STYLE.into(),
            },
        );
        store.set_override(
            Arc::from("plug"),
            None,
            BuiltinSegment::Cwd,
            OverrideEntry {
                plugin: Arc::from("plug"),
                target: BuiltinSegment::Cwd,
                session: None,
                hidden: true,
                text: String::new(),
                style: STATUS_SEGMENT_DEFAULT_STYLE.into(),
            },
        );

        let snapshot = HintSnapshot {
            entries: Vec::new(),
            segments: Vec::new(),
            overrides: store.snapshot_overrides(),
        };
        let shown: Vec<&str> = snapshot
            .visible_overrides(session)
            .map(|entry| entry.text.as_str())
            .collect();
        assert_eq!(
            shown,
            vec!["", "session"],
            "the session's own override takes the place of the every-tab one of the same target"
        );

        let other = MakiId::generate();
        let shown: Vec<&str> = snapshot
            .visible_overrides(other)
            .map(|entry| entry.text.as_str())
            .collect();
        assert_eq!(
            shown,
            vec!["", "every tab"],
            "another tab shows the every-tab override"
        );

        store.clear_session(session);
        assert_eq!(
            override_texts(&store),
            vec![String::new(), "every tab".into()],
            "an override leaves with its session"
        );
    }

    #[test]
    fn unloading_a_plugin_loses_its_overrides() {
        let mut store = HintStore::new();
        store.set_override(
            Arc::from("plug"),
            None,
            BuiltinSegment::Cost,
            OverrideEntry {
                plugin: Arc::from("plug"),
                target: BuiltinSegment::Cost,
                session: None,
                hidden: true,
                text: String::new(),
                style: STATUS_SEGMENT_DEFAULT_STYLE.into(),
            },
        );

        store.clear_plugin("plug");
        assert!(
            store.snapshot_overrides().is_empty(),
            "unloading a plugin drops its overrides from the published snapshot"
        );
    }

    #[test]
    fn status_override_requires_target_text_and_style_defaults() {
        let lua = lua_with_ui(None);
        lua.set_app_data(HintStore::new());

        let missing_target = lua
            .load("ui.status_override({ text = 'x' })")
            .exec()
            .unwrap_err();
        assert!(
            missing_target
                .to_string()
                .contains(STATUS_OVERRIDE_TARGET_ERR)
        );

        let unknown_target = lua
            .load("ui.status_override({ target = 'nonexistent', text = 'x' })")
            .exec()
            .unwrap_err();
        assert!(
            unknown_target
                .to_string()
                .contains(STATUS_OVERRIDE_UNKNOWN_TARGET_ERR)
        );

        let missing_text = lua
            .load("ui.status_override({ target = 'cost' })")
            .exec()
            .unwrap_err();
        assert!(missing_text.to_string().contains(STATUS_OVERRIDE_TEXT_ERR));

        lua.load("ui.status_override({ target = 'cost', text = '' })")
            .exec()
            .unwrap();
        let entries = lua
            .app_data_ref::<HintStore>()
            .unwrap()
            .snapshot_overrides();
        assert_eq!(
            entries.len(),
            1,
            "empty text is a valid override, rendered as an empty segment"
        );
        assert_eq!(entries[0].style, STATUS_SEGMENT_DEFAULT_STYLE);
        assert!(!entries[0].hidden);
    }

    #[test]
    fn status_override_hide_remove_and_nil_clear() {
        let lua = lua_with_ui(None);
        lua.set_app_data(HintStore::new());

        lua.load("ui.status_override({ target = 'cost', hide = true })")
            .exec()
            .unwrap();
        assert!(
            lua.app_data_ref::<HintStore>()
                .unwrap()
                .snapshot_overrides()[0]
                .hidden
        );

        lua.load("ui.status_override({ target = 'context', hide = true })")
            .exec()
            .unwrap();
        lua.load("ui.status_override({ target = 'cost', remove = true })")
            .exec()
            .unwrap();
        let targets: Vec<_> = lua
            .app_data_ref::<HintStore>()
            .unwrap()
            .snapshot_overrides()
            .into_iter()
            .map(|entry| entry.target)
            .collect();
        assert_eq!(
            targets,
            vec![BuiltinSegment::Context],
            "removing one override leaves the other"
        );

        lua.load("ui.status_override(nil)").exec().unwrap();
        assert!(
            lua.app_data_ref::<HintStore>()
                .unwrap()
                .snapshot_overrides()
                .is_empty(),
            "nil clears all of the plugin's overrides"
        );
    }

    #[test]
    fn status_override_session_scoping() {
        let lua = lua_with_ui(None);
        lua.set_app_data(HintStore::new());
        let session = MakiId::generate();

        lua.load("ui.status_override({ target = 'model', text = 'every tab' })")
            .exec()
            .unwrap();
        lua.load(format!(
            "ui.status_override({{ target = 'model', text = 'this tab', session = '{session}' }})"
        ))
        .exec()
        .unwrap();

        let snapshot = HintSnapshot {
            entries: Vec::new(),
            segments: Vec::new(),
            overrides: lua
                .app_data_ref::<HintStore>()
                .unwrap()
                .snapshot_overrides(),
        };
        let in_session: Vec<&str> = snapshot
            .visible_overrides(session)
            .map(|entry| entry.text.as_str())
            .collect();
        assert_eq!(in_session, vec!["this tab"]);

        let in_other: Vec<&str> = snapshot
            .visible_overrides(MakiId::generate())
            .map(|entry| entry.text.as_str())
            .collect();
        assert_eq!(in_other, vec!["every tab"]);
    }

    const WIN_PLUGIN: &str = "plug";
    const OTHER_WIN_PLUGIN: &str = "other";
    const WINDOW_LEFT_OPEN: &str =
        "unloading a plugin has to close the window it left on screen holding keys";
    const WINDOW_TAKEN_DOWN: &str = "another plugin's window must survive the unload";

    /// What `/reload` costs without this: the float stays up with its key loop
    /// cancelled, so every key it claimed is taken from the user and dropped
    /// until the Lua collector happens to run.
    #[test]
    fn unloading_a_plugin_closes_the_windows_it_opened() {
        let mut store = WinStore::default();
        let (mine, mut mine_rx) = unbounded_channel::<WinCommand>();
        let (theirs, mut theirs_rx) = unbounded_channel::<WinCommand>();
        store.track(Arc::from(WIN_PLUGIN), WinSender::new(mine, None));
        store.track(Arc::from(OTHER_WIN_PLUGIN), WinSender::new(theirs, None));

        store.close_plugin(WIN_PLUGIN);

        assert!(
            matches!(mine_rx.try_recv(), Ok(WinCommand::Close)),
            "{WINDOW_LEFT_OPEN}"
        );
        assert!(theirs_rx.try_recv().is_err(), "{WINDOW_TAKEN_DOWN}");
    }

    /// A popup opened and closed on every keystroke must not grow the list it
    /// is tracked in for the rest of the run.
    #[test]
    fn a_window_already_gone_is_forgotten_on_the_next_open() {
        let mut store = WinStore::default();
        let (gone, gone_rx) = unbounded_channel::<WinCommand>();
        store.track(Arc::from(WIN_PLUGIN), WinSender::new(gone, None));
        drop(gone_rx);

        let (live, _live_rx) = unbounded_channel::<WinCommand>();
        store.track(Arc::from(WIN_PLUGIN), WinSender::new(live, None));

        assert_eq!(store.open[WIN_PLUGIN].len(), 1);
    }

    const STALE_RANGE_ERR: &str = "stop 99 is past the end of the input (5)";
    const READ_SESSION_ID: &str = "11111111-1111-1111-1111-111111111111";
    const INPUT_PLUGIN: &str = "test";

    /// Stands in for the focused session's input box: reads answer with a
    /// snapshot, edits answer with whatever {edit} decides.
    fn ui_with_input(edit: fn(InputEdit) -> UiReply) -> Lua {
        ui_with_input_granted(edit, PluginPermissions::trusted())
    }

    fn ui_with_input_granted(edit: fn(InputEdit) -> UiReply, grants: PluginPermissions) -> Lua {
        let lua = ui_with_input_of_unloaded(edit, grants);
        mark_loaded(&lua, INPUT_PLUGIN);
        lua
    }

    /// [`ui_with_input`] for a plugin whose load is gone.
    fn ui_with_input_of_unloaded(edit: fn(InputEdit) -> UiReply, grants: PluginPermissions) -> Lua {
        let (tx, mut rx) = unbounded_channel::<UiAction>();
        std::thread::spawn(move || {
            while let Some(UiAction::Input { req, reply_tx }) = rx.blocking_recv() {
                let reply = match req {
                    InputRequest::Read => Ok(serde_json::json!({
                        "session_id": READ_SESSION_ID,
                        "text": "hello",
                        "cursor": 5,
                        "version": 7,
                    })),
                    InputRequest::Edit(edit_req) => edit(edit_req),
                    InputRequest::Decorate(req) => Ok(serde_json::json!({
                        "marks": marks_json(Some(&req.marks)),
                        "version": req.version,
                        "session_id": req.session_id,
                        "plugin": req.plugin,
                    })),
                    InputRequest::Submit(_) => Ok(serde_json::json!(true)),
                };
                let _ = reply_tx.send(reply);
            }
        });
        lua_with_ui_granted(Some(tx), grants)
    }

    fn lua_with_ui(tx: Option<UnboundedSender<UiAction>>) -> Lua {
        lua_with_ui_granted(tx, PluginPermissions::trusted())
    }

    fn lua_with_ui_granted(
        tx: Option<UnboundedSender<UiAction>>,
        grants: PluginPermissions,
    ) -> Lua {
        let lua = Lua::new();
        let reach = PluginReach::new(grants).owned_by(Arc::from(INPUT_PLUGIN));
        let t = create_ui_table(&lua, tx, Arc::from(INPUT_PLUGIN), reach).unwrap();
        lua.globals().set("ui", t).unwrap();
        lua
    }

    /// Echoes the request back, so a test can assert on what the UI would have
    /// been asked to do.
    fn echo_edit(edit: InputEdit) -> UiReply {
        let edits: Vec<_> = edit
            .edits
            .iter()
            .map(|e| serde_json::json!({ "start": e.start, "stop": e.stop, "text": e.text }))
            .collect();
        Ok(serde_json::json!({
            "edits": edits,
            "cursor": edit.cursor,
            "version": edit.version,
            "strict": edit.strict,
            "session_id": edit.session_id,
            "plugin": edit.caller.owner(),
            "marks": marks_json(edit.marks.as_ref()),
        }))
    }

    fn marks_json(marks: Option<&InputMarks>) -> serde_json::Value {
        let Some(InputMarks { ns, marks, .. }) = marks else {
            return serde_json::Value::Null;
        };
        let marks: Vec<_> = marks
            .iter()
            .map(|mark| {
                serde_json::json!({
                    "start": mark.start,
                    "stop": mark.stop,
                    "conceal": mark.decoration.conceal,
                    "atomic": mark.decoration.atomic,
                })
            })
            .collect();
        serde_json::json!({ "ns": ns, "marks": marks })
    }

    const PUSHED_MARKS: &str = r#"ns = "chip", marks = { { start = 5 }, { start = 0, stop = 2, conceal = "[h]", atomic = true } }"#;

    fn decorate_script(fields: &str) -> String {
        format!(
            r#"local st = ui.input()
               return ui.input_decorate({{
                 {fields},
                 version = st.version, session_id = st.session_id,
               }})"#
        )
    }

    /// Both guards reach the UI, or a call planned against text that moved on
    /// lands anyway. The host stamps on the plugin name, so a caller cannot
    /// claim another plugin's.
    #[test_case(decorate_script(PUSHED_MARKS) ; "input_decorate")]
    #[test_case(edit_script(&format!(r#"start = 0, stop = 0, text = "x", {PUSHED_MARKS}"#)) ; "input_edit")]
    #[tokio::test]
    async fn marks_reach_the_ui_with_the_guards_and_the_plugin(script: String) {
        let lua = ui_with_input(echo_edit);
        let (val, err) = eval(&lua, &script).await;
        assert_eq!(err, None);
        assert_eq!(
            serde_json::json!({
                "marks": val["marks"],
                "version": val["version"],
                "session_id": val["session_id"],
                "plugin": val["plugin"],
            }),
            serde_json::json!({
                "marks": {
                    "ns": "chip",
                    "marks": [
                        { "start": 5, "atomic": false },
                        { "start": 0, "stop": 2, "conceal": "[h]", "atomic": true },
                    ],
                },
                "version": 7,
                "session_id": READ_SESSION_ID,
                "plugin": INPUT_PLUGIN,
            })
        );
    }

    /// The unload that clears a plugin's marks has already reached the UI, so
    /// marks pushed after it would stay for good.
    #[test_case(decorate_script(PUSHED_MARKS) ; "input_decorate")]
    #[test_case(edit_script(&format!(r#"start = 0, stop = 0, text = "x", {PUSHED_MARKS}"#)) ; "input_edit")]
    #[tokio::test]
    async fn a_plugin_whose_load_is_gone_pushes_no_marks(script: String) {
        let lua = ui_with_input_of_unloaded(echo_edit, PluginPermissions::trusted());
        let (val, err) = eval(&lua, &script).await;
        assert_eq!(val, serde_json::Value::Null);
        assert_eq!(err.as_deref(), Some(UNLOADED_MARKS_ERR));
    }

    /// Each of these would otherwise go quietly wrong. A table read as a list
    /// keeps only its list part, so a single edit in place of `edits` reads
    /// as none, and a single mark in place of `marks` wipes `ns`. A misspelled
    /// option drops what it asks for, like `strict`. A `text` to send reads
    /// as "send this", while what goes out is the text on screen.
    #[test_case(decorate_script(r#"ns = "a", marks = {}, strict = true"#), UNKNOWN_FIELD_ERR ; "decorate_an_option_it_does_not_take")]
    #[test_case(decorate_script(r#"ns = "a", marks = { start = 0, stop = 1 }"#), NOT_A_LIST_ERR ; "decorate_a_single_mark_in_place_of_the_list")]
    #[test_case(decorate_script(r#"ns = "a", marks = { { stop = 1 } }"#), REQUIRED_ERR ; "decorate_a_mark_without_start")]
    #[test_case(decorate_script(r#"ns = "a", marks = { { start = 0, stopp = 1 } }"#), UNKNOWN_FIELD_ERR ; "decorate_a_misspelled_mark_field")]
    #[test_case(decorate_script(r#"ns = "a", marks = { { start = 0, conceal = "a\nb" } }"#), CONTROL_CHAR_ERR ; "decorate_a_control_char_in_drawn_text")]
    #[test_case(edit_script(r#"start = 0, stop = 0, text = "x", marks = {}"#), MARKS_HALVES_ERR ; "edit_marks_without_ns")]
    #[test_case(edit_script(r#"start = 0, stop = 0, text = "x", ns = "a""#), MARKS_HALVES_ERR ; "edit_ns_without_marks")]
    #[test_case(edit_script(r#"edits = { start = 0, stop = 0, text = "x" }, cursor = 1"#), NOT_A_LIST_ERR ; "edit_a_single_edit_in_place_of_the_list")]
    #[test_case(edit_script(r#"edits = { { start = 0, stop = 0, text = "x" }, cursor = 1 }"#), NOT_A_LIST_ERR ; "edit_an_option_inside_the_list")]
    #[test_case(edit_script(r#"start = 0, stop = 0, text = "x", ns = "a", marks = { start = 0, stop = 1 }"#), NOT_A_LIST_ERR ; "edit_a_single_mark_in_place_of_the_marks")]
    #[test_case(edit_script(r#"edits = { { start = 0, stop = 0, text = "a" } }, text = "b""#), MIXED_EDIT_SHAPES_ERR ; "edit_an_edits_list_next_to_a_single_edit")]
    #[test_case(edit_script(r#"start = 0, stop = 0, text = "x", strcit = true"#), UNKNOWN_FIELD_ERR ; "edit_a_misspelled_option")]
    #[test_case(edit_script(r#"edits = { { start = 0, stop = 0, text = "x", cursor = 1 } }"#), UNKNOWN_FIELD_ERR ; "edit_an_option_inside_an_edit")]
    #[test_case(r#"return ui.input_submit({ version = 7, session_id = "s", text = "hi" })"#.to_owned(), UNKNOWN_FIELD_ERR ; "submit_a_text_to_send")]
    #[tokio::test]
    async fn input_calls_throw_on(script: String, expected: &str) {
        let lua = ui_with_input(echo_edit);
        let err = eval_err(&lua, &script).await;
        assert!(err.contains(expected), "{err}");
    }

    #[test_case(r#"ui.input_decorate({ ns = "a", marks = {}, version = 0, session_id = "s" })"# ; "input_decorate")]
    #[test_case(r#"ui.input_submit({ version = 0, session_id = "s" })"# ; "input_submit")]
    #[tokio::test]
    async fn without_a_ui_answers_the_error_slot(call: &str) {
        let lua = lua_with_ui(None);
        mark_loaded(&lua, INPUT_PLUGIN);
        let (val, err) = eval(&lua, &format!("return {call}")).await;
        assert_eq!(val, serde_json::Value::Null);
        assert_eq!(err.as_deref(), Some(NO_UI_ERR));
    }

    /// Enter sends the text, so changing it costs what sending a message
    /// does, and a plugin without that learns at the call. Moving the cursor
    /// only needs `input`.
    #[test_case(r#"start = 0, stop = 0, text = "x""# => true ; "inserting_text")]
    #[test_case(r#"start = 0, stop = 5, text = """# => true ; "deleting_text")]
    #[test_case(r#"edits = {}, cursor = 2"# => false ; "moving_the_cursor")]
    #[tokio::test]
    async fn changing_the_text_needs_what_a_message_needs(range: &str) -> bool {
        let grants = PluginPermissions::from_approved(["input", "session_read"]);
        let lua = ui_with_input_granted(echo_edit, grants);
        let denied = denied_error(Permission::Agent).to_string();
        lua.load(edit_script(range))
            .eval_async::<mlua::Value>()
            .await
            .is_err_and(|err| err.to_string().contains(&denied))
    }

    /// Both guards are required, so a test only ever varies the range.
    fn edit_script(range: &str) -> String {
        format!(
            r#"local st = ui.input()
               return ui.input_edit({{
                 {range},
                 version = st.version, session_id = st.session_id,
               }})"#
        )
    }

    async fn eval(lua: &Lua, script: &str) -> (serde_json::Value, Option<String>) {
        let (val, err): (mlua::Value, Option<String>) =
            lua.load(script).eval_async().await.unwrap();
        (lua_to_json(lua, &val).unwrap(), err)
    }

    async fn eval_err(lua: &Lua, script: &str) -> String {
        lua.load(script)
            .eval_async::<mlua::Value>()
            .await
            .unwrap_err()
            .to_string()
    }

    #[tokio::test]
    async fn input_reports_text_cursor_and_version() {
        let lua = ui_with_input(echo_edit);
        let (val, err) = eval(&lua, "return ui.input()").await;
        assert_eq!(err, None);
        assert_eq!(val["text"], "hello");
        assert_eq!(val["cursor"], 5);
        assert_eq!(val["version"], 7);
        assert_eq!(val["session_id"], READ_SESSION_ID);
    }

    #[test_case(
        r#"start = 1, stop = 3, text = "xy""#,
        serde_json::json!({ "edits": [{ "start": 1, "stop": 3, "text": "xy" }], "cursor": null, "strict": false })
        ; "single_edit_with_defaults"
    )]
    #[test_case(
        r#"edits = { { start = 0, stop = 0, text = "**" }, { start = 5, stop = 5, text = "**" } }, cursor = 7, strict = true"#,
        serde_json::json!({
            "edits": [{ "start": 0, "stop": 0, "text": "**" }, { "start": 5, "stop": 5, "text": "**" }],
            "cursor": 7,
            "strict": true,
        })
        ; "edits_list_with_options"
    )]
    #[test_case(
        "edits = {}, cursor = 2",
        serde_json::json!({ "edits": [], "cursor": 2, "strict": false })
        ; "no_edits_with_a_cursor"
    )]
    #[tokio::test]
    async fn input_edit_forwards_the_edits_and_options(fields: &str, expected: serde_json::Value) {
        let lua = ui_with_input(echo_edit);
        let (val, err) = eval(&lua, &edit_script(fields)).await;
        assert_eq!(err, None);
        assert_eq!(
            serde_json::json!({ "edits": val["edits"], "cursor": val["cursor"], "strict": val["strict"] }),
            expected
        );
    }

    /// Leaving a required key out has to fail loudly instead of writing
    /// unguarded, and that includes {text}: a misspelled key defaulting to
    /// the empty string would delete the range the call meant to replace.
    #[test_case("version" ; "version")]
    #[test_case("session_id" ; "session_id")]
    #[test_case("text" ; "text")]
    #[tokio::test]
    async fn input_edit_refuses_to_write_without_a_required_key(missing: &str) {
        let lua = ui_with_input(echo_edit);
        let kept = [
            "version = st.version",
            "session_id = st.session_id",
            r#"text = "x""#,
        ]
        .iter()
        .filter(|key| !key.starts_with(missing))
        .copied()
        .collect::<Vec<_>>()
        .join(", ");
        let err = eval_err(
            &lua,
            &format!(
                r#"local st = ui.input()
                   return ui.input_edit({{ start = 0, stop = 5, {kept} }})"#
            ),
        )
        .await;
        assert!(err.contains(missing), "the error has to name it: {err}");
    }

    /// A handler writes after the key that woke it, so a range the user has
    /// typed past comes back as an error instead of landing somewhere else.
    #[tokio::test]
    async fn input_edit_answers_a_stale_range_in_the_error_slot() {
        let lua = ui_with_input(|_| Err(STALE_RANGE_ERR.into()));
        let (val, err) = eval(&lua, &edit_script("start = 0, stop = 99, text = \"x\"")).await;
        assert_eq!(val, serde_json::Value::Null);
        assert_eq!(err.as_deref(), Some(STALE_RANGE_ERR));
    }

    /// An action is priced like the API doing the same thing, so binding a
    /// key to it cannot reach further than calling that API would.
    #[test_case("plan_toggle", None ; "plan_toggle_is_free")]
    #[test_case("pop_queue", Some(Permission::SessionWrite) ; "pop_queue_needs_session_write")]
    #[test_case("file_picker", None ; "file_picker_is_free")]
    #[tokio::test]
    async fn action_charges_what_its_api_would(name: &str, needed: Option<Permission>) {
        let (tx, mut rx) = unbounded_channel::<UiAction>();
        std::thread::spawn(move || {
            while let Some(action) = rx.blocking_recv() {
                if let UiAction::Builtin { reply_tx, .. } = action {
                    let _ = reply_tx.send(true);
                }
            }
        });
        let run = async |perms: &PluginPermissions| {
            let lua = Lua::new();
            let reach = PluginReach::new(perms.clone());
            let t =
                create_ui_table(&lua, Some(tx.clone()), Arc::from(INPUT_PLUGIN), reach).unwrap();
            lua.globals().set("ui", t).unwrap();
            lua.load(format!("return ui.action('{name}')"))
                .eval_async::<Option<bool>>()
                .await
                .map_err(|e| e.to_string())
        };
        let denied = run(&PluginPermissions::denied()).await;
        let Some(perm) = needed else {
            assert_eq!(denied, Ok(Some(true)));
            return;
        };
        let err = denied.unwrap_err();
        assert!(err.contains(&denied_error(perm).to_string()), "{err}");
        let mut granted = PluginPermissions::denied();
        granted.set(perm, true);
        assert_eq!(run(&granted).await, Ok(Some(true)));
    }
}
