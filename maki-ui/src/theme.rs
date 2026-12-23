use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

use arc_swap::{ArcSwap, Guard};
use maki_agent::types::InlineStyle;
use maki_agent::{SpanColor, SpanStyle, parse_reveal};
use maki_highlight::SegmentColor;
use maki_storage::StateDir;
use maki_storage::id::MakiId;
use ratatui::buffer::Buffer;
use ratatui::style::{Color, Modifier, Style};
use serde::Deserialize;
use syntect::highlighting::{
    Color as SynColor, FontStyle, ScopeSelectors, StyleModifier, ThemeItem, ThemeSettings,
};

const DEFAULT_THEME: &str = "ayu_dark";
/// Matches grep's context lines, and puts red near `tool_annotation` in ayu_dark.
const RESULT_DIM: f32 = 0.3;
const BUNDLED_DEFAULT_THEME_LOADS: &str = "the bundled default theme must parse";
const THEMES_DIR: &str = "themes";
const RESERVED_KEYS: &[&str] = &["palette", "ui", "inherits"];

const HELIX_TO_TEXTMATE: &[(&str, &str)] = &[
    ("comment", "comment, comment punctuation.definition.comment"),
    (
        "comment.line",
        "comment.line, comment.line punctuation.definition.comment",
    ),
    (
        "comment.block",
        "comment.block, comment.block punctuation.definition.comment",
    ),
    (
        "comment.line.documentation",
        "comment.line.documentation, comment.line.documentation punctuation.definition.comment",
    ),
    (
        "comment.block.documentation",
        "comment.block.documentation, comment.block.documentation punctuation.definition.comment",
    ),
    ("string", "string, string punctuation.definition.string"),
    (
        "string.regexp",
        "string.regexp, string.regexp punctuation.definition.string",
    ),
    (
        "string.special",
        "string.special, string.quoted.single punctuation.definition.string, string.quoted.double.raw punctuation.definition.string",
    ),
    ("function", "entity.name.function, variable.function"),
    ("function.builtin", "support.function"),
    (
        "function.call",
        "entity.name.function, variable.function, support.function",
    ),
    (
        "function.macro",
        "entity.name.function.macro, support.macro",
    ),
    (
        "function.method",
        "entity.name.function, meta.function-call",
    ),
    ("constructor", "entity.name.function.constructor"),
    (
        "type",
        "entity.name.type, entity.name.class, entity.name.struct, entity.name.enum, entity.name.trait, entity.name.union, entity.name.impl, support.type, support.class, meta.generic",
    ),
    ("type.builtin", "support.type, storage.type.primitive"),
    ("type.enum.variant", "entity.name.type.enum"),
    ("tag", "entity.name.tag"),
    ("tag.attribute", "entity.other.attribute-name"),
    ("tag.delimiter", "punctuation.definition.tag"),
    ("variable", "variable.other"),
    ("variable.builtin", "variable.language"),
    ("variable.parameter", "variable.parameter"),
    (
        "variable.other.member",
        "variable.other.member, variable.other.property",
    ),
    (
        "constant",
        "constant, variable.other.constant, entity.name.constant",
    ),
    ("constant.builtin", "constant.language"),
    (
        "constant.builtin.boolean",
        "constant.language.boolean, constant.language",
    ),
    (
        "constant.character.escape",
        "constant.character.escape, constant.character.escaped",
    ),
    (
        "keyword.storage.type",
        "storage.type, keyword.declaration, keyword.declaration.function, keyword.declaration.class, keyword.declaration.struct, keyword.declaration.enum, keyword.declaration.trait, keyword.declaration.impl",
    ),
    ("keyword.storage.modifier", "storage.modifier"),
    (
        "keyword.function",
        "keyword.declaration.function, storage.type.function",
    ),
    (
        "keyword.control.import",
        "keyword.control.import, keyword.other",
    ),
    ("keyword.return", "keyword.control.return, keyword.control"),
    ("keyword.directive", "meta.preprocessor"),
    ("keyword.control.exception", "keyword.control.exception"),
    ("punctuation", "punctuation, punctuation.accessor.dot"),
    (
        "punctuation.special",
        "punctuation.section.embedded, punctuation.section.interpolation, punctuation.separator.namespace, punctuation.accessor",
    ),
    ("label", "entity.name.label, storage.modifier.lifetime"),
    (
        "attribute",
        "entity.other.attribute-name, meta.annotation, variable.annotation, meta.annotation punctuation.definition.annotation, meta.annotation punctuation.section.group",
    ),
    (
        "namespace",
        "entity.name.namespace, entity.name.module, meta.path",
    ),
    (
        "markup.raw",
        "markup.raw, markup.raw.inline, markup.raw.block",
    ),
    ("markup.link.url", "markup.underline.link"),
    ("operator", "keyword.operator"),
];

pub struct ThemeEntry {
    pub name: &'static str,
    pub toml: &'static str,
}

macro_rules! bundled_themes {
    ($($name:literal),+ $(,)?) => {
        &[$(ThemeEntry {
            name: $name,
            toml: include_str!(concat!("themes/", $name, ".toml")),
        }),+]
    };
}

pub static BUNDLED_THEMES: &[ThemeEntry] = bundled_themes![
    "ayu_dark",
    "ayu_light",
    "ayu_mirage",
    "carbonfox",
    "catppuccin_frappe",
    "catppuccin_latte",
    "catppuccin_macchiato",
    "catppuccin_mocha",
    "dark_daltonized",
    "dracula",
    "everforest_dark",
    "fleet_dark",
    "github_dark",
    "gruvbox",
    "gruvbox_light",
    "kanagawa",
    "kanagawa_ink",
    "kanagawa_plum",
    "material_darker",
    "monokai_pro",
    "night_owl",
    "nightfox",
    "nord",
    "onedark",
    "rose_pine",
    "rose_pine_dawn",
    "rose_pine_midnight",
    "rose_pine_moon",
    "solarized_dark",
    "solarized_light",
    "system",
    "tokyonight",
    "vscode_dark_plus",
    "zenburn",
];

static THEME: LazyLock<ArcSwap<Theme>> = LazyLock::new(|| {
    ArcSwap::from_pointee(Theme::load_or_bundled(
        user_themes_dir().as_deref(),
        read_theme_name(),
    ))
});

static GENERATION: AtomicU64 = AtomicU64::new(0);

/// The theme as its file describes it, never patched. A repaint re-runs the
/// file's derivation with a plugin layer painted in, and a `Named` override
/// resolves a style name against this.
static FILE: LazyLock<ArcSwap<Theme>> = LazyLock::new(|| ArcSwap::from(THEME.load_full()));

/// One session's plugin paints: `[ui]` key to the style a plugin asked for,
/// with the plugin that asked. A theme switch re-applies them, and an unload
/// drops them from every session.
type Layer = BTreeMap<String, (String, SpanStyle)>;

/// The paints of every live session. The host does not propagate a paint
/// across sessions: the one whose layer shows is the focused session's.
static LAYERS: Mutex<BTreeMap<MakiId, Layer>> = Mutex::new(BTreeMap::new());

/// The session whose layer is showing. `None` before the loop focuses its
/// first session; a paint that early shows directly, since no other layer
/// can be showing and no plugin can paint before the loop starts.
static FOCUSED: Mutex<Option<MakiId>> = Mutex::new(None);

/// The session and layer currently applied, so a focus switch between
/// sessions with identical layers does not rebake the transcript.
static LAST: Mutex<Option<(MakiId, Layer)>> = Mutex::new(None);

/// Names a plugin may override: every style with a field behind it.
pub(crate) fn is_settable_style(name: &str) -> bool {
    STYLE_FIELDS.contains(&name)
}

fn layers_lock() -> MutexGuard<'static, BTreeMap<MakiId, Layer>> {
    LAYERS.lock().unwrap_or_else(|e| e.into_inner())
}

fn focused_lock() -> MutexGuard<'static, Option<MakiId>> {
    FOCUSED.lock().unwrap_or_else(|e| e.into_inner())
}

/// The session whose layer is showing: the focused one, or — before the
/// loop has focused anything — the last one anyone painted.
fn showing_session() -> Option<MakiId> {
    if let Some(focused) = *focused_lock() {
        return Some(focused);
    }
    LAST.lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|(id, _)| *id)
}

fn layer_of(session: MakiId) -> Layer {
    layers_lock().get(&session).cloned().unwrap_or_default()
}

/// Gives `[ui] {name}` the style {style} asks for in {session}, until
/// {plugin} clears it. A name the theme cannot paint is refused, so a typo
/// never reads back as a style the screen does not have.
pub fn set_style_override(
    session: MakiId,
    plugin: &str,
    name: &str,
    style: Option<SpanStyle>,
) -> Result<(), String> {
    if !is_settable_style(name) {
        return Err(format!("{name} is not a style a theme can paint"));
    }
    if let Some(SpanStyle::Named(named)) = &style
        && !STYLE_FIELDS.contains(&named.as_str())
    {
        return Err(format!("{named} is not a style name"));
    }
    let key = canonical_style_name(name).unwrap_or(name);
    let mut layers = layers_lock();
    let overrides = layers.entry(session).or_default();
    // A repaint of the same plugin and style is not repeated: a publish
    // rebuilds the theme and rebakes the transcript, and a plugin may map a
    // key or a tick to one colour.
    let unchanged = match (&style, overrides.get(key)) {
        (None, None) => true,
        // A clear only removes the caller's own override, so another plugin's
        // paint of the same style survives it.
        (None, Some((owner, _))) => owner != plugin,
        (Some(style), Some((owner, current))) => owner == plugin && current == style,
        _ => false,
    };
    let repaint = !unchanged;
    if repaint {
        match style {
            Some(style) => {
                overrides.insert(key.to_owned(), (plugin.to_owned(), style));
            }
            None => {
                overrides.remove(key);
            }
        }
    }
    let layer = overrides.clone();
    drop(layers);
    let showing = match *focused_lock() {
        Some(focused) => focused == session,
        // Nothing is focused yet, so no other layer can be showing.
        None => true,
    };
    if repaint && showing {
        apply(session, layer);
    }
    Ok(())
}

/// Drops every override {plugin} left behind, in every session.
pub fn clear_style_overrides(plugin: &str) {
    let mut layers = layers_lock();
    let mut changed = Vec::new();
    for (session, layer) in layers.iter_mut() {
        let before = layer.len();
        layer.retain(|_, (owner, _)| owner != plugin);
        if layer.len() != before {
            changed.push((*session, layer.clone()));
        }
    }
    layers.retain(|_, layer| !layer.is_empty());
    drop(layers);
    if let Some(showing) = showing_session()
        && let Some((_, layer)) = changed.iter().find(|(session, _)| *session == showing)
    {
        apply(showing, layer.clone());
    }
}

/// The focused session changed: its layer is the one that shows now. A
/// mismatch between {id} and the focused session the caller computed it
/// from is a focus site the host missed, so this self-heals: the live id
/// wins and the theme follows it. Only the layer is compared against the
/// one applied: two sessions with the same (usually empty) layer cost no
/// repaint, whichever of them is focused.
pub fn focus_layer(id: MakiId) {
    *focused_lock() = Some(id);
    let layer = layer_of(id);
    let last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if last
        .as_ref()
        .is_some_and(|(_, last_layer)| *last_layer == layer)
    {
        return;
    }
    drop(last);
    apply(id, layer);
}

/// A session closed: its layer dies with it, so a reopened session starts
/// clean and a plugin re-applies what it wants there.
pub fn drop_session_layer(id: MakiId) {
    let removed = layers_lock().remove(&id);
    if removed.is_some() && showing_session() == Some(id) {
        // An empty showing layer already left the screen at the theme's own
        // styles, so republishing would rebake the transcript for nothing.
        if removed.is_some_and(|layer| !layer.is_empty()) {
            apply(id, Layer::new());
        }
        if focused_lock().is_none() {
            // Nothing is focused, so no layer shows any more. Leaving LAST on
            // the retired id would keep reporting it as the showing session.
            *LAST.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
    }
}

/// Publishes {layer} as the running theme and records it as applied.
fn apply(session: MakiId, layer: Layer) {
    repaint(&layer);
    *LAST.lock().unwrap_or_else(|e| e.into_inner()) = Some((session, layer));
}

pub fn current() -> Guard<Arc<Theme>> {
    THEME.load()
}

pub fn set(theme: Theme) {
    FILE.store(Arc::new(theme));
    let showing = showing_session();
    publish(rebuild(&showing.map_or_default(layer_of)));
}

/// Repaints the running theme after a plugin changed an override: the file's
/// derivation re-run with the layer painted in, so every fallback consumes
/// the paint exactly as it would a theme-file edit. A style override never
/// changes the syntax theme, so this keeps the block cache.
fn repaint(overrides: &BTreeMap<String, (String, SpanStyle)>) {
    publish_ui(rebuild(overrides));
}

/// The running theme rebuilt from the file's source with {overrides} painted
/// in as one more `[ui]` layer. The name, palette and syntax come from the
/// file theme: a layer moves UI styles only.
fn rebuild(overrides: &BTreeMap<String, (String, SpanStyle)>) -> Theme {
    let file = FILE.load();
    let mut theme = match build(&file.source, overrides) {
        Ok(theme) => theme,
        // A source that no longer parses (it did when the file theme was
        // built) falls back to the file theme with no layer applied.
        Err(_) => (**file).clone(),
    };
    theme.name = file.name.clone();
    theme.palette = file.palette.clone();
    theme.syntax = file.syntax.clone();
    theme
}

/// A style override never changes the syntax theme, so this keeps the block
/// cache. Only the UI styles and the theme generation move.
fn publish_ui(theme: Theme) {
    THEME.store(Arc::new(theme));
    crate::highlight::refresh_ui_styles();
    GENERATION.fetch_add(1, Ordering::Release);
}

fn publish(theme: Theme) {
    // Order matters: install colors before bumping the counter, otherwise a
    // reader could see the new generation but bake with the old palette.
    THEME.store(Arc::new(theme));
    crate::highlight::refresh_syntax_theme();
    GENERATION.fetch_add(1, Ordering::Release);
}

pub fn generation() -> u64 {
    GENERATION.load(Ordering::Acquire)
}

pub fn load_by_name(name: &str) -> Result<Theme, String> {
    load_from(user_themes_dir().as_deref(), name)
}

fn load_from(user_dir: Option<&Path>, name: &str) -> Result<Theme, String> {
    let theme = if let Some(path) = user_dir.map(|dir| dir.join(format!("{name}.toml")))
        && path.is_file()
        && let Ok(toml) = std::fs::read_to_string(&path)
    {
        Theme::from_toml(&toml).map_err(|e| format!("{}: {e}", path.display()))
    } else {
        BUNDLED_THEMES
            .iter()
            .find(|e| e.name == name)
            .map(|e| Theme::from_toml(e.toml))
            .unwrap_or_else(|| Err(format!("unknown theme: {name}")))
    }?;
    Ok(Theme {
        name: name.to_owned(),
        ..theme
    })
}

fn user_themes_dir() -> Option<PathBuf> {
    maki_storage::paths::config_dir()
        .ok()
        .map(|dir| dir.join(THEMES_DIR))
}

pub fn all_theme_names() -> Vec<String> {
    let user_names = user_themes_dir()
        .into_iter()
        .filter_map(|dir| std::fs::read_dir(dir).ok())
        .flatten()
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            if path.extension()? != "toml" {
                return None;
            }
            Some(path.file_stem()?.to_str()?.to_owned())
        });
    merge_theme_names(user_names)
}

fn merge_theme_names(user_names: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut names: Vec<String> = BUNDLED_THEMES.iter().map(|e| e.name.to_owned()).collect();
    names.extend(user_names);
    names.sort_unstable();
    names.dedup();
    names
}

pub fn persist_theme(name: &str) {
    if let Ok(dir) = StateDir::resolve() {
        maki_storage::theme::persist_theme_name(&dir, name);
    }
}

fn read_theme_name() -> Option<String> {
    let dir = StateDir::resolve().ok()?;
    maki_storage::theme::read_theme_name(&dir)
}

pub fn current_theme_name() -> String {
    current().name.clone()
}

/// One list of names feeds both the span lookup and what Lua sees, so a name a
/// plugin can write in a span is always one it can look up too.
macro_rules! named_styles {
    ($t:ident => { $($first:literal $(| $alias:literal)* => $style:expr),+ $(,)? }
     ; derived: { $($($derived:literal)|+ => $derived_style:expr),+ $(,)? }) => {
        pub const STYLE_NAMES: &[&str] = &[$($first $(, $alias)*,)+ $($($derived),+,)+];

        /// The names a plugin may override: the ones with a field to write.
        pub(crate) const STYLE_FIELDS: &[&str] = &[$($first $(, $alias)*,)+];

        /// A `reveal:<key>:<style>` name draws in `<style>`.
        pub fn style_by_name(name: &str) -> Style {
            if let Some((_, inner)) = parse_reveal(name) {
                return style_by_name(inner);
            }
            let $t = current();
            match name {
                $($first $(| $alias)* => $style,)+
                $($($derived)|+ => $derived_style,)+
                _ => Style::default(),
            }
        }

        /// The same lookup against a theme the caller holds, so an override
        /// resolves a name without reading the running theme.
        pub(crate) fn style_in($t: &Theme, name: &str) -> Style {
            match name {
                $($first $(| $alias)* => $style,)+
                $($($derived)|+ => $derived_style,)+
                _ => Style::default(),
            }
        }

        /// The name an alias shares a field with, so two aliases cannot hold
        /// two overrides at once.
        pub(crate) fn canonical_style_name(name: &str) -> Option<&'static str> {
            match name {
                $($first $(| $alias)* => Some($first),)+
                _ => None,
            }
        }
    };
}

named_styles!(t => {
    "dim" | "tool_dim" => t.tool_dim,
    "path" | "tool_path" => t.tool_path,
    "tool" => t.tool,
    "tool_prefix" => t.tool_prefix,
    "tool_success" => t.tool_success,
    "tool_error" => t.tool_error,
    "tool_success_dim" => dim_style(t.tool_success, RESULT_DIM),
    "tool_error_dim" => dim_style(t.tool_error, RESULT_DIM),
    "tool_annotation" => t.tool_annotation,
    "spinner" => t.spinner,
    "thinking" => t.thinking,
    "user" => t.user,
    "user_bg" => t.user_bg,
    "user_text" => t.user_text,
    "assistant" => t.assistant,
    "assistant_prefix" => t.assistant_prefix,
    "tool_bg" => t.tool_bg,
    "status_dim" => t.status_dim,
    "error" => t.error,
    "mode_build" => t.mode_build,
    "mode_plan" => t.mode_plan,
    "mode_bash" => t.mode_bash,
    "bold" => t.bold,
    "italic" => t.italic,
    "bold_italic" => t.bold_italic,
    "inline_code" => t.inline_code,
    "code_block" => t.code_block,
    "strikethrough" => t.strikethrough,
    "heading" => t.heading,
    "list_marker" => t.list_marker,
    "horizontal_rule" => t.horizontal_rule,
    "plan_rule" => t.plan_rule,
    "code_gutter" => t.code_gutter,
    "table_border" => t.table_border,
    "keyword" | "index_keyword" => t.index_keyword,
    "section" | "index_section" => t.index_section,
    "line_nr" | "index_line_nr" => t.index_line_nr,
    "diff_old" => t.diff_old,
    "diff_new" => t.diff_new,
    "diff_old_sign" => t.diff_old_sign,
    "diff_new_sign" => t.diff_new_sign,
    "diff_old_emphasis" => t.diff_old_emphasis,
    "diff_new_emphasis" => t.diff_new_emphasis,
    "diff_line_nr" => t.diff_line_nr,
    "diff_old_line_nr" => t.diff_old_line_nr,
    "diff_new_line_nr" => t.diff_new_line_nr,
    "item" => t.item,
    "item_desc" => t.item_desc,
    "item_selected" | "selected" => t.item_selected,
    "item_match" | "match" => t.item_match,
    "item_match_selected" | "match_selected" => t.item_match_selected,
    "cursor" => t.cursor,
    "panel_border" => t.panel_border,
    "panel_title" => t.panel_title,
    "input_border" => t.input_border,
    "separator" => t.separator.unwrap_or_default(),
    "queue" => t.queue,
    "plan_path" => t.plan_path,
    "status_notice" => t.status_notice,
    "status_retry_error" => t.status_retry_error,
    "status_retry_info" => t.status_retry_info,
    "input_placeholder" => t.input_placeholder,
    "queue_delete" => t.queue_delete,
    "timestamp" => t.timestamp,
    "progress_bar" => t.progress_bar,
    "scrollbar_thumb" => t.scrollbar_thumb,
    "accent" => t.accent,
    "shell_prefix" => t.shell_prefix,
    "active" => t.active,
    "keybind_key" => t.keybind_key,
    "keybind_desc" => t.keybind_desc,
    "keybind_section" => t.keybind_section,
    "success" | "todo_completed" => t.todo_completed,
    "warning" | "todo_in_progress" => t.todo_in_progress,
    "todo_pending" | "pending" => t.todo_pending,
    "todo_cancelled" | "cancelled" => t.todo_cancelled,
}
; derived: {
    "tool_cancelled" => t.tool_cancelled(),
    "background" => Style::new().bg(t.background),
    "foreground" => Style::new().fg(t.foreground),
});

#[derive(Debug, Clone)]
pub struct Theme {
    name: String,
    /// The toml this theme was built from, so an override repaint can re-run
    /// the same derivation with a plugin layer painted in.
    pub(crate) source: Arc<str>,
    pub background: Color,
    pub foreground: Color,

    pub user: Style,
    pub user_bg: Style,
    pub user_text: Style,
    pub assistant: Style,
    pub assistant_prefix: Style,
    pub thinking: Style,
    pub tool_bg: Style,
    pub tool: Style,
    pub tool_path: Style,
    pub tool_annotation: Style,
    pub tool_prefix: Style,
    pub tool_success: Style,
    pub tool_error: Style,
    pub tool_dim: Style,
    pub error: Style,
    pub status_dim: Style,
    pub bold: Style,
    pub italic: Style,
    pub bold_italic: Style,
    pub inline_code: Style,
    pub code_block: Style,
    pub code_gutter: Style,
    pub strikethrough: Style,
    pub heading: Style,
    pub list_marker: Style,
    pub horizontal_rule: Style,
    pub plan_rule: Style,
    pub table_border: Style,
    pub diff_old: Style,
    pub diff_new: Style,
    pub diff_old_sign: Style,
    pub diff_new_sign: Style,
    pub diff_old_emphasis: Style,
    pub diff_new_emphasis: Style,
    pub diff_line_nr: Style,
    pub diff_old_line_nr: Style,
    pub diff_new_line_nr: Style,
    pub todo_completed: Style,
    pub todo_in_progress: Style,
    pub todo_pending: Style,
    pub todo_cancelled: Style,
    pub item_selected: Style,
    pub item: Style,
    pub item_desc: Style,
    pub item_match: Style,
    pub item_match_selected: Style,
    pub panel_border: Style,
    pub panel_title: Style,
    pub cursor: Style,
    /// Every `[palette]` entry as the theme file spells it, so a plugin can
    /// offer the theme's own colours. Untouched by a plugin style override.
    pub palette: HashMap<String, String>,
    pub input_border: Style,
    /// The rule under the transcript and around the input box. Unset keeps
    /// the mode colour at rest and `input_border` while the agent works. Set,
    /// it wins in both states, so the busy dim no longer shows. Only an absent
    /// key reads as unset; an entry with no field set still wins over the
    /// mode colour and the busy dim.
    pub separator: Option<Style>,
    pub accent: Style,
    pub active: Style,
    pub keybind_key: Style,
    pub keybind_desc: Style,
    pub keybind_section: Style,
    /// The `[BUILD]` / `[PLAN]` / `[BASH]` label colour. A theme can name a
    /// whole style in `[ui] mode_build`; without one it derives from the
    /// syntax theme, as before.
    pub mode_build: Style,
    pub mode_plan: Style,
    pub mode_bash: Style,
    pub queue: Style,
    pub plan_path: Style,
    pub status_notice: Style,
    pub status_retry_error: Style,
    pub status_retry_info: Style,
    pub input_placeholder: Style,
    pub queue_delete: Style,
    pub timestamp: Style,
    pub spinner: Style,
    pub index_section: Style,
    pub index_line_nr: Style,
    pub index_keyword: Style,
    pub shell_prefix: Style,
    pub progress_bar: Style,
    pub scrollbar_thumb: Style,

    pub syntax: syntect::highlighting::Theme,
}

#[derive(Deserialize)]
struct StyleDef {
    fg: Option<String>,
    bg: Option<String>,
    #[serde(default)]
    modifiers: Vec<String>,
}

fn helix_to_textmate_scope(key: &str) -> &str {
    for &(helix, tm) in HELIX_TO_TEXTMATE {
        if key == helix {
            return tm;
        }
    }
    key
}

fn parse_color(s: &str) -> Option<Color> {
    SegmentColor::parse(s).map(to_color)
}

/// Named variants beat `Indexed(0..=7)` because terminals treat the bold
/// attribute differently for the two, and ANSI themes expect named behaviour.
fn indexed_to_color(i: u8) -> Color {
    match i {
        0 => Color::Black,
        1 => Color::Red,
        2 => Color::Green,
        3 => Color::Yellow,
        4 => Color::Blue,
        5 => Color::Magenta,
        6 => Color::Cyan,
        7 => Color::Gray,
        8 => Color::DarkGray,
        9 => Color::LightRed,
        10 => Color::LightGreen,
        11 => Color::LightYellow,
        12 => Color::LightBlue,
        13 => Color::LightMagenta,
        14 => Color::LightCyan,
        15 => Color::White,
        n => Color::Indexed(n),
    }
}

fn parse_syn_color(s: &str, palette: &HashMap<String, String>) -> Option<SynColor> {
    let resolved = if s.starts_with('#') {
        s
    } else {
        palette.get(s).map(String::as_str).unwrap_or(s)
    };
    SegmentColor::parse(resolved).map(SegmentColor::to_syntect)
}

/// The highlighter speaks [`SegmentColor`], ratatui speaks [`Color`]. Anything
/// the terminal resolves itself (named, indexed, reset) crosses over as a
/// palette index so it stays symbolic.
pub(crate) fn segment_color(c: Color) -> SegmentColor {
    match c {
        Color::Rgb(r, g, b) => SegmentColor::Rgb((r, g, b)),
        Color::Indexed(i) => SegmentColor::Ansi(i),
        Color::Reset => SegmentColor::Default,
        Color::Black => SegmentColor::Ansi(0),
        Color::Red => SegmentColor::Ansi(1),
        Color::Green => SegmentColor::Ansi(2),
        Color::Yellow => SegmentColor::Ansi(3),
        Color::Blue => SegmentColor::Ansi(4),
        Color::Magenta => SegmentColor::Ansi(5),
        Color::Cyan => SegmentColor::Ansi(6),
        Color::Gray => SegmentColor::Ansi(7),
        Color::DarkGray => SegmentColor::Ansi(8),
        Color::LightRed => SegmentColor::Ansi(9),
        Color::LightGreen => SegmentColor::Ansi(10),
        Color::LightYellow => SegmentColor::Ansi(11),
        Color::LightBlue => SegmentColor::Ansi(12),
        Color::LightMagenta => SegmentColor::Ansi(13),
        Color::LightCyan => SegmentColor::Ansi(14),
        Color::White => SegmentColor::Ansi(15),
    }
}

/// Inverse of [`segment_color`]. `Default` becomes [`Color::Reset`] rather
/// than a guess, so the terminal keeps deciding.
pub(crate) fn to_color(c: SegmentColor) -> Color {
    match c {
        SegmentColor::Rgb((r, g, b)) => Color::Rgb(r, g, b),
        SegmentColor::Ansi(i) => indexed_to_color(i),
        SegmentColor::Default => Color::Reset,
    }
}

/// Plugin spans speak [`SpanColor`] because their crate is a wire format that
/// must not pull in the highlighter. Both types are foreign here, so the
/// orphan rule rules out a `From` impl.
pub(crate) fn segment_color_from_span(c: SpanColor) -> SegmentColor {
    match c {
        SpanColor::Rgb(rgb) => SegmentColor::Rgb(rgb),
        SpanColor::Ansi(i) => SegmentColor::Ansi(i),
        SpanColor::Default(_) => SegmentColor::Default,
    }
}

/// A segment asking for the terminal default leaves the slot unset so the
/// enclosing style still shows through, which [`Color::Reset`] would override.
pub(crate) fn segment_slot(c: SegmentColor) -> Option<Color> {
    (c != SegmentColor::Default).then(|| to_color(c))
}

pub(crate) fn segment_style(c: SegmentColor) -> Style {
    segment_slot(c).map_or(Style::new(), |c| Style::new().fg(c))
}

fn resolve_color(name: &str, palette: &HashMap<String, Color>) -> Option<Color> {
    palette.get(name).copied().or_else(|| parse_color(name))
}

fn resolve_modifier(name: &str) -> Modifier {
    match name {
        "bold" => Modifier::BOLD,
        "italic" => Modifier::ITALIC,
        "underlined" => Modifier::UNDERLINED,
        "crossed_out" => Modifier::CROSSED_OUT,
        "dim" => Modifier::DIM,
        "reversed" => Modifier::REVERSED,
        _ => Modifier::empty(),
    }
}

fn resolve_style(def: &StyleDef, palette: &HashMap<String, Color>) -> Style {
    let mut style = Style::new();
    if let Some(fg) = def.fg.as_ref().and_then(|n| resolve_color(n, palette)) {
        style = style.fg(fg);
    }
    if let Some(bg) = def.bg.as_ref().and_then(|n| resolve_color(n, palette)) {
        style = style.bg(bg);
    }
    for m in &def.modifiers {
        style = style.add_modifier(resolve_modifier(m));
    }
    style
}

fn scope_fg(
    full_table: &toml::Table,
    palette: &HashMap<String, Color>,
    scope: &str,
) -> Option<Color> {
    let table = full_table.get(scope)?.as_table()?;
    resolve_color(table.get("fg")?.as_str()?, palette)
}

fn resolve_font_style(modifiers: &[String]) -> FontStyle {
    let mut fs = FontStyle::empty();
    for m in modifiers {
        match m.as_str() {
            "bold" => fs |= FontStyle::BOLD,
            "italic" => fs |= FontStyle::ITALIC,
            "underlined" => fs |= FontStyle::UNDERLINE,
            _ => {}
        }
    }
    fs
}

fn style_def_to_syn(def: &StyleDef, raw_palette: &HashMap<String, String>) -> StyleModifier {
    let has_color = def.fg.is_some() || def.bg.is_some();
    StyleModifier {
        foreground: def
            .fg
            .as_ref()
            .and_then(|n| parse_syn_color(n, raw_palette)),
        background: def
            .bg
            .as_ref()
            .and_then(|n| parse_syn_color(n, raw_palette)),
        font_style: if def.modifiers.is_empty() {
            if has_color {
                Some(FontStyle::empty())
            } else {
                None
            }
        } else {
            Some(resolve_font_style(&def.modifiers))
        },
    }
}

fn build_syntax_theme(
    toml_table: &toml::Table,
    raw_palette: &HashMap<String, String>,
) -> syntect::highlighting::Theme {
    let fg = parse_syn_color("foreground", raw_palette);
    let bg = parse_syn_color("background", raw_palette);

    let settings = ThemeSettings {
        foreground: fg,
        background: bg,
        caret: fg,
        line_highlight: parse_syn_color("current_line", raw_palette)
            .or_else(|| parse_syn_color("selection", raw_palette)),
        selection: parse_syn_color("selection", raw_palette)
            .or_else(|| parse_syn_color("current_line", raw_palette)),
        ..Default::default()
    };

    let mut scopes = Vec::new();

    for (key, value) in toml_table {
        if RESERVED_KEYS.contains(&key.as_str()) || key.starts_with("ui.") {
            continue;
        }

        let Some(table) = value.as_table() else {
            continue;
        };

        let def: StyleDef = match toml::Value::Table(table.clone()).try_into() {
            Ok(d) => d,
            Err(_) => continue,
        };

        let tm_scope = helix_to_textmate_scope(key);

        let Ok(scope) = tm_scope.parse::<ScopeSelectors>() else {
            continue;
        };

        scopes.push(ThemeItem {
            scope,
            style: style_def_to_syn(&def, raw_palette),
        });
    }

    syntect::highlighting::Theme {
        name: None,
        author: None,
        settings,
        scopes,
    }
}

impl Theme {
    pub(crate) fn from_toml(toml_str: &str) -> Result<Self, String> {
        build(toml_str, &BTreeMap::new())
    }
}

/// The theme its file describes, with {layer} painted in as one more `[ui]`
/// source: a key a plugin owns resolves to the plugin's style before any
/// fallback runs, so a paint behaves exactly like the same edit in the theme
/// file. `Named` resolution builds the file theme from the same toml, so a
/// name resolves to the theme's own value, never to another plugin's
/// override, and `build` stays a function of its arguments.
fn build(toml_str: &str, layer: &BTreeMap<String, (String, SpanStyle)>) -> Result<Theme, String> {
    let full_table: toml::Table = toml::from_str(toml_str).map_err(|e| e.to_string())?;

    let raw_palette: HashMap<String, String> = full_table
        .get("palette")
        .and_then(|v| v.as_table())
        .map(|t| {
            t.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                .collect()
        })
        .unwrap_or_default();

    let palette: HashMap<String, Color> = raw_palette
        .iter()
        .filter_map(|(k, v)| parse_color(v).map(|c| (k.clone(), c)))
        .collect();

    let ui: HashMap<String, StyleDef> = full_table
        .get("ui")
        .and_then(|v| v.as_table())
        .map(|t| {
            t.iter()
                .filter_map(|(k, v)| {
                    let def: StyleDef = v.clone().try_into().ok()?;
                    Some((k.clone(), def))
                })
                .collect()
        })
        .unwrap_or_default();

    // The layer speaks canonical names ("dim"), the file its construction
    // keys ("tool_dim"); canonical_style_name bridges the two.
    let owned = |key: &str| layer.get(canonical_style_name(key).unwrap_or(key));
    // A Named paint resolves against the theme this same toml describes, so
    // build stays a function of its arguments. Built only when the layer
    // holds a name to resolve.
    let named_base = layer
        .values()
        .any(|(_, asked)| matches!(asked, SpanStyle::Named(_)))
        .then(|| build(toml_str, &BTreeMap::new()))
        .transpose()?;
    let resolve_override = |asked: &SpanStyle| -> Style {
        match asked {
            SpanStyle::Default => Style::default(),
            SpanStyle::Named(named) => match &named_base {
                Some(base) => style_in(base, named),
                None => Style::default(),
            },
            SpanStyle::Inline(inline) => inline_style(inline),
        }
    };
    let style = |key: &str| -> Style {
        match owned(key) {
            Some((_, asked)) => resolve_override(asked),
            None => ui
                .get(key)
                .map(|d| resolve_style(d, &palette))
                .unwrap_or_default(),
        }
    };
    // Whether a key is set: the file spells it, or a plugin owns it. A paint
    // that resolves to nothing still counts, so an empty paint and an empty
    // file entry behave the same.
    let has = |key: &str| ui.contains_key(key) || owned(key).is_some();
    let style_or = |key: &str, fallback: &str| -> Style { style(fallback).patch(style(key)) };

    let derived_color = |ui_key: &str, scopes: &[&str]| -> Color {
        if let Some(c) = palette.get(ui_key) {
            return *c;
        }
        for scope in scopes {
            if let Some(c) = scope_fg(&full_table, &palette, scope) {
                return c;
            }
        }
        Color::Reset
    };

    let derived_style = |ui_key: &str, scopes: &[&str], mods: Modifier| -> Style {
        if has(ui_key) {
            return style(ui_key);
        }
        for scope in scopes {
            if let Some(c) = scope_fg(&full_table, &palette, scope) {
                return Style::new().fg(c).add_modifier(mods);
            }
        }
        Style::default()
    };

    let syntax = build_syntax_theme(&full_table, &raw_palette);

    let color = |key: &str| -> Color { palette.get(key).copied().unwrap_or(Color::Reset) };

    let unset_or = |key: &str, fallback: Style| if has(key) { style(key) } else { fallback };
    let accented = |base: &str| {
        style(base)
            .fg(style("accent").fg.unwrap_or_default())
            .add_modifier(Modifier::BOLD)
    };

    let bold_style = derived_style(
        "bold",
        &["markup.bold", "variable.parameter"],
        Modifier::BOLD,
    );

    // The pickers and plugins paint their own carets with `cursor`, so a
    // theme that leaves it unset still gets a visible one.
    let cursor = unset_or("cursor", Style::new().reversed());

    Ok(Theme {
        name: String::new(),
        source: Arc::from(toml_str),
        background: color("background"),
        foreground: color("foreground"),

        user: style("user"),
        user_bg: style("user_bg"),
        user_text: style_or("user_text", "assistant"),
        assistant: style("assistant"),
        assistant_prefix: style("assistant_prefix"),
        thinking: brighten_toward(
            style("thinking"),
            color("comment"),
            color("foreground"),
            0.3,
        ),
        tool_bg: style("tool_bg"),
        tool: style("tool"),
        tool_path: style("tool_path"),
        tool_annotation: style("tool_annotation"),
        tool_prefix: style("tool_prefix"),
        tool_success: style("tool_success"),
        tool_error: style("tool_error"),
        tool_dim: style("tool_dim"),
        error: style("error"),
        status_dim: style("status_dim"),
        bold: bold_style,
        italic: if has("italic") {
            style("italic")
        } else {
            Style::default().add_modifier(Modifier::ITALIC)
        },
        bold_italic: if has("bold_italic") {
            style("bold_italic")
        } else {
            bold_style.add_modifier(Modifier::ITALIC)
        },
        inline_code: derived_style(
            "inline_code",
            &["function.call", "function"],
            Modifier::empty(),
        ),
        code_block: style("code_block"),
        code_gutter: derived_style(
            "code_gutter",
            &["variable.parameter", "string"],
            Modifier::empty(),
        ),
        strikethrough: style("strikethrough"),
        heading: derived_style(
            "heading",
            &["keyword.storage.type", "keyword"],
            Modifier::BOLD,
        ),
        list_marker: derived_style(
            "list_marker",
            &["keyword.storage.type", "keyword"],
            Modifier::empty(),
        ),
        horizontal_rule: style("horizontal_rule"),
        plan_rule: style("plan_rule"),
        table_border: style("table_border"),
        diff_old: style("diff_old"),
        diff_new: style("diff_new"),
        diff_old_sign: style_or("diff_old_sign", "diff_old"),
        diff_new_sign: style_or("diff_new_sign", "diff_new"),
        diff_old_emphasis: style("diff_old_emphasis"),
        diff_new_emphasis: style("diff_new_emphasis"),
        diff_line_nr: style("diff_line_nr"),
        diff_old_line_nr: style_or("diff_old_line_nr", "diff_line_nr"),
        diff_new_line_nr: style_or("diff_new_line_nr", "diff_line_nr"),
        todo_completed: style("todo_completed"),
        todo_in_progress: style("todo_in_progress"),
        todo_pending: style("todo_pending"),
        todo_cancelled: style("todo_cancelled"),
        item_selected: style("item_selected"),
        item: style("item"),
        item_desc: style("item_desc"),
        item_match: unset_or("item_match", accented("item")),
        item_match_selected: unset_or("item_match_selected", accented("item_selected")),
        panel_border: style("panel_border"),
        panel_title: style("panel_title"),
        cursor,
        input_border: style("input_border"),
        separator: has("separator").then(|| style("separator")),
        accent: style("accent"),
        active: unset_or("active", style("accent")),
        keybind_key: style("keybind_key"),
        keybind_desc: style("keybind_desc"),
        keybind_section: style("keybind_section"),
        mode_build: if has("mode_build") {
            style("mode_build")
        } else {
            Style::new().fg(derived_color(
                "mode_build",
                &["keyword.storage.type", "keyword"],
            ))
        },
        mode_plan: if has("mode_plan") {
            style("mode_plan")
        } else {
            Style::new().fg(derived_color(
                "mode_plan",
                &["keyword", "keyword.storage.type"],
            ))
        },
        mode_bash: if has("mode_bash") {
            style("mode_bash")
        } else {
            Style::new().fg(derived_color(
                "mode_bash",
                &["function.builtin", "function"],
            ))
        },
        queue: style("queue"),
        plan_path: style("plan_path"),
        status_notice: style("status_notice"),
        status_retry_error: style("status_retry_error"),
        status_retry_info: style("status_retry_info"),
        input_placeholder: style("input_placeholder"),
        queue_delete: style("queue_delete"),
        timestamp: style("timestamp"),
        spinner: style("spinner"),
        index_section: derived_style(
            "index_section",
            &["keyword.storage.type", "keyword"],
            Modifier::BOLD,
        ),
        index_line_nr: derived_style("index_line_nr", &["comment"], Modifier::empty()),
        index_keyword: derived_style("index_keyword", &["keyword"], Modifier::empty()),
        shell_prefix: derived_style("shell_prefix", &["string"], Modifier::BOLD),
        progress_bar: unset_or("progress_bar", style("accent")),
        scrollbar_thumb: {
            // ListPicker paints highlighted rows over the scrollbar track,
            // so the thumb carries its own bg instead of inheriting row
            // backgrounds. Defaults to the window's own fg/bg colors.
            let s = style("scrollbar_thumb");
            s.fg(s.fg.unwrap_or(color("foreground")))
                .bg(s.bg.unwrap_or(color("background")))
        },
        palette: raw_palette.clone(),
        syntax,
    })
}

impl Theme {
    fn load_or_bundled(user_dir: Option<&Path>, saved_name: Option<String>) -> Self {
        saved_name
            .and_then(|name| load_from(user_dir, &name).ok())
            .or_else(|| load_from(user_dir, DEFAULT_THEME).ok())
            .unwrap_or_else(|| load_from(None, DEFAULT_THEME).expect(BUNDLED_DEFAULT_THEME_LOADS))
    }

    /// The color of a cancelled todo, without its strike, which would run
    /// through the space after a tool's dot as a stray line.
    pub fn tool_cancelled(&self) -> Style {
        self.todo_cancelled.remove_modifier(Modifier::CROSSED_OUT)
    }
}

pub(crate) fn lerp_u8(a: u8, b: u8, t: f32) -> u8 {
    (a as f32 + (b as f32 - a as f32) * t.clamp(0.0, 1.0)) as u8
}

/// Runs on the finished frame, so the theme keeps the real color for `dim_style`
/// and the splash to fade toward.
pub(crate) fn clear_background(buf: &mut Buffer) {
    let background = current().background;
    for cell in &mut buf.content {
        if cell.bg == background {
            cell.bg = Color::Reset;
        }
    }
}

/// A plugin style table as a theme style. A color the terminal owns stays
/// symbolic: an ANSI index stays an ANSI index, and the default leaves the
/// slot unset so the enclosing style shows through.
pub(crate) fn inline_style(inline: &InlineStyle) -> Style {
    let mut style = Style::default();
    if let Some(fg) = inline
        .fg
        .and_then(|c| segment_slot(segment_color_from_span(c)))
    {
        style = style.fg(fg);
    }
    if let Some(bg) = inline
        .bg
        .and_then(|c| segment_slot(segment_color_from_span(c)))
    {
        style = style.bg(bg);
    }
    let modifiers = [
        (inline.bold, Modifier::BOLD),
        (inline.italic, Modifier::ITALIC),
        (inline.underline, Modifier::UNDERLINED),
        (inline.dim, Modifier::DIM),
        (inline.strikethrough, Modifier::CROSSED_OUT),
        (inline.reversed, Modifier::REVERSED),
    ];
    for (on, modifier) in modifiers {
        if on {
            style = style.add_modifier(modifier);
        }
    }
    style
}

/// A palette color has no numeric value to blend toward the background, so
/// those themes fall back to the terminal's own dim attribute.
pub(crate) fn dim_style(style: Style, factor: f32) -> Style {
    match (style.fg, current().background) {
        (Some(Color::Rgb(fr, fg, fb)), Color::Rgb(br, bg, bb)) => style.fg(Color::Rgb(
            lerp_u8(fr, br, factor),
            lerp_u8(fg, bg, factor),
            lerp_u8(fb, bb, factor),
        )),
        _ => style.add_modifier(Modifier::DIM),
    }
}

fn brighten_toward(style: Style, from: Color, to: Color, t: f32) -> Style {
    match (from, to) {
        (Color::Rgb(fr, fg, fb), Color::Rgb(tr, tg, tb)) => style.fg(Color::Rgb(
            lerp_u8(fr, tr, t),
            lerp_u8(fg, tg, t),
            lerp_u8(fb, tb, t),
        )),
        _ => style,
    }
}

/// Serializes tests that touch the crate-global theme state, across every
/// test module in the crate.
#[cfg(test)]
pub(crate) static TEST_LOCK: Mutex<()> = Mutex::new(());

/// Drops every override, whatever plugin left it, so a test starts from the
/// theme's own styles. Only for tests: a real unload clears per plugin.
#[cfg(test)]
pub(crate) fn clear_all_style_overrides_for_test() {
    layers_lock().clear();
    *focused_lock() = None;
    *LAST.lock().unwrap_or_else(|e| e.into_inner()) = None;
    repaint(&Layer::new());
}

/// TEST_LOCK held for a test, clearing the layer state on the way out: a
/// layer test must not leak its paints into the `theme::set` callers that
/// take no lock, and `set` re-applies the showing session's layer. That
/// isolation is why the layer tests run under nextest, which gives each
/// test its own process: plain `cargo test` shares one process, where an
/// unlocked `theme::set` caller can race a layer test.
#[cfg(test)]
pub(crate) struct ThemeLock(#[allow(dead_code)] MutexGuard<'static, ()>);

#[cfg(test)]
impl Drop for ThemeLock {
    fn drop(&mut self) {
        clear_all_style_overrides_for_test();
    }
}

#[cfg(test)]
pub(crate) fn theme_test_lock() -> ThemeLock {
    ThemeLock(TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use maki_agent::{SpanStyle, reveal_style};
    use maki_highlight::UiStyle;
    use ratatui::layout::Rect;
    use tempfile::TempDir;
    use test_case::test_case;

    const REVEAL_KEY: u64 = 7;
    const ZENBURN: &str = "zenburn";
    const ZENBURN_BG: Color = Color::Rgb(0x3f, 0x3f, 0x3f);
    const UNKNOWN_THEME: &str = "nonexistent";
    const BROKEN_TOML: &str = "not valid {{{{";
    const BLACK_TOML: &str = "[palette]\nbackground = \"black\"";

    #[test_case(Color::Rgb(1, 2, 3), SegmentColor::Rgb((1, 2, 3)); "truecolor")]
    #[test_case(Color::Indexed(200), SegmentColor::Ansi(200); "indexed")]
    #[test_case(Color::Reset, SegmentColor::Default; "reset")]
    #[test_case(Color::LightBlue, SegmentColor::Ansi(12); "named maps to its palette index")]
    fn ratatui_colors_convert_to_segment_colors(color: Color, expected: SegmentColor) {
        assert_eq!(segment_color(color), expected);
    }

    #[test]
    fn dim_style_falls_back_to_the_dim_modifier_for_palette_colors() {
        let dimmed = dim_style(Style::new().fg(Color::Blue), 0.4);
        assert_eq!(dimmed.fg, Some(Color::Blue), "palette color stays symbolic");
        assert!(dimmed.add_modifier.contains(Modifier::DIM));
    }

    fn dracula_toml() -> &'static str {
        BUNDLED_THEMES
            .iter()
            .find(|e| e.name == "dracula")
            .expect("dracula theme must exist")
            .toml
    }

    fn dracula() -> Theme {
        Theme::from_toml(dracula_toml()).unwrap()
    }

    #[test]
    fn dracula_theme_fields() {
        let t = dracula();
        assert_eq!(t.background, Color::Rgb(0x28, 0x2a, 0x36));
        assert_eq!(t.foreground, Color::Rgb(0xf8, 0xf8, 0xf2));
        assert_eq!(t.user.fg, Some(Color::Rgb(0x8b, 0xe9, 0xfd)));
        assert_eq!(t.user_text.fg, Some(Color::Rgb(0xf8, 0xf8, 0xf2)));
        assert_eq!(t.error.fg, Some(Color::Rgb(0xff, 0x55, 0x55)));
        assert!(t.bold.add_modifier.contains(Modifier::BOLD));
        assert!(t.thinking.add_modifier.contains(Modifier::ITALIC));
        assert!(t.strikethrough.add_modifier.contains(Modifier::CROSSED_OUT));
        assert_eq!(t.diff_old.bg, Some(Color::Rgb(0x4D, 0x1F, 0x1F)));
        assert_eq!(t.diff_new.bg, Some(Color::Rgb(0x1F, 0x3D, 0x1F)));
        assert_eq!(t.input_border.fg, Some(Color::Rgb(0x62, 0x72, 0xa4)));
    }

    #[test]
    fn dracula_derivations() {
        let t = dracula();
        assert_eq!(t.mode_build.fg, Some(Color::Rgb(0x8b, 0xe9, 0xfd)));
        assert_eq!(t.mode_plan.fg, Some(Color::Rgb(0xff, 0x79, 0xc6)));
        assert_eq!(t.heading.fg, Some(Color::Rgb(0x8b, 0xe9, 0xfd)));
        assert!(t.heading.add_modifier.contains(Modifier::BOLD));
        assert_eq!(t.inline_code.fg, Some(Color::Rgb(0x50, 0xfa, 0x7b)));
        assert_eq!(t.code_gutter.fg, Some(Color::Rgb(0xff, 0xb8, 0x6c)));
        assert_eq!(t.list_marker.fg, Some(Color::Rgb(0x8b, 0xe9, 0xfd)));
        assert_eq!(t.bold.fg, Some(Color::Rgb(0xff, 0xb8, 0x6c)));
    }

    #[test]
    fn system_theme_keeps_colors_symbolic() {
        let t = load_by_name("system").expect("system theme must exist");
        assert_eq!(t.background, Color::Reset);
        assert_eq!(t.foreground, Color::Reset);
        assert_eq!(t.user.fg, Some(Color::Cyan));
        assert_eq!(
            t.syntax.settings.background,
            Some(SegmentColor::Default.to_syntect())
        );
    }

    #[test]
    fn dracula_syntax_scopes() {
        let t = dracula();
        assert!(!t.syntax.scopes.is_empty());
        assert!(t.syntax.settings.foreground.is_some());
        assert!(t.syntax.settings.background.is_some());
    }

    const COMMENT_COLOR: SynColor = SynColor {
        r: 0x62,
        g: 0x72,
        b: 0xa4,
        a: 0xFF,
    };
    const STRING_COLOR: SynColor = SynColor {
        r: 0xf1,
        g: 0xfa,
        b: 0x8c,
        a: 0xFF,
    };
    const PINK_COLOR: SynColor = SynColor {
        r: 0xff,
        g: 0x79,
        b: 0xc6,
        a: 0xFF,
    };
    const CYAN_COLOR: SynColor = SynColor {
        r: 0x8b,
        g: 0xe9,
        b: 0xfd,
        a: 0xFF,
    };

    fn resolve_color_for_scope(
        theme: &syntect::highlighting::Theme,
        scope_str: &str,
    ) -> Option<SynColor> {
        use syntect::parsing::ScopeStack;

        let stack: ScopeStack = scope_str.parse().unwrap();
        let mut best_item: Option<&ThemeItem> = None;
        let mut best_score: f64 = 0.0;
        for item in &theme.scopes {
            if let Some(score) = item.scope.does_match(stack.as_slice())
                && score.0 > best_score
            {
                best_score = score.0;
                best_item = Some(item);
            }
        }
        best_item.and_then(|item| item.style.foreground)
    }

    #[test]
    fn scope_resolution_maps_helix_to_textmate() {
        let t = dracula();
        let cases: &[(&str, SynColor)] = &[
            (
                "source.rust comment.line.double-slash.rust punctuation.definition.comment.rust",
                COMMENT_COLOR,
            ),
            ("source.rust comment.line.double-slash.rust", COMMENT_COLOR),
            (
                "source.rust string.quoted.double.rust punctuation.definition.string.begin.rust",
                STRING_COLOR,
            ),
            ("source.rust meta.generic.rust", CYAN_COLOR),
            (
                "source.rust meta.path.rust punctuation.accessor.rust",
                PINK_COLOR,
            ),
        ];
        for (scope, expected) in cases {
            assert_eq!(
                resolve_color_for_scope(&t.syntax, scope),
                Some(*expected),
                "scope {scope} should resolve correctly"
            );
        }
    }

    #[test]
    fn a_theme_without_colors_keeps_the_terminal_default_thumb() {
        let theme = Theme::from_toml("[palette]\n[ui]\n").unwrap();
        assert_eq!(
            theme.scrollbar_thumb,
            Style::new().fg(Color::Reset).bg(Color::Reset)
        );
    }

    #[test]
    fn scrollbar_thumb_defaults_to_the_theme_window_colors() {
        let t = dracula();
        assert_eq!(
            t.scrollbar_thumb,
            Style::new()
                .fg(Color::Rgb(0xf8, 0xf8, 0xf2))
                .bg(Color::Rgb(0x28, 0x2a, 0x36))
        );
    }

    #[test]
    fn scrollbar_thumb_keeps_its_own_explicit_colors() {
        let toml = r##"
[palette]
magenta = "#ff00ff"
[ui]
scrollbar_thumb = { fg = "magenta", bg = "default" }
"##;
        let t = Theme::from_toml(toml).unwrap();
        assert_eq!(t.scrollbar_thumb.fg, Some(Color::Rgb(0xff, 0x00, 0xff)));
        assert_eq!(t.scrollbar_thumb.bg, Some(Color::Reset));
    }

    #[test]
    fn missing_ui_key_defaults_to_empty_style() {
        let toml = r#"
[palette]
[ui]
"#;
        let theme = Theme::from_toml(toml).unwrap();
        assert_eq!(theme.user, Style::default());
        assert_eq!(theme.user_bg, Style::default());
        assert_eq!(theme.user_text, theme.assistant);
    }

    #[test]
    fn invalid_toml_returns_error() {
        assert!(Theme::from_toml("not valid {{{{").is_err());
    }

    #[test]
    fn all_bundled_themes_parse() {
        for entry in BUNDLED_THEMES {
            let result = Theme::from_toml(entry.toml);
            assert!(
                result.is_ok(),
                "theme '{}' failed to parse: {}",
                entry.name,
                result.unwrap_err()
            );
        }
    }

    /// Every `[ui]` key with a field behind it must reach a plugin, or a
    /// documented name like `panel_border` is refused at run time.
    #[test]
    fn every_style_field_is_settable() {
        const NAMES: &[&str] = &[
            "user",
            "assistant",
            "assistant_prefix",
            "tool_bg",
            "status_dim",
            "code_block",
            "plan_rule",
            "diff_old_emphasis",
            "diff_new_emphasis",
            "panel_border",
            "panel_title",
            "queue",
            "plan_path",
            "status_notice",
            "status_retry_error",
            "status_retry_info",
            "input_placeholder",
            "queue_delete",
            "timestamp",
            "progress_bar",
            "scrollbar_thumb",
        ];
        for name in NAMES {
            assert!(is_settable_style(name), "{name} must be settable");
            assert!(
                STYLE_NAMES.contains(name),
                "{name} must be readable from Lua"
            );
        }
    }

    #[test]
    fn load_by_name_unknown() {
        assert!(load_by_name(UNKNOWN_THEME).is_err());
    }

    /// A mode colour is a style like any other, so a modifier a plugin asks
    /// for lands too.
    #[test]
    fn a_mode_colour_takes_a_whole_style() {
        let mut overrides = BTreeMap::new();
        overrides.insert(
            "mode_build".to_owned(),
            (
                "test".to_owned(),
                SpanStyle::Inline(InlineStyle {
                    fg: Some(SpanColor::Rgb((1, 2, 3))),
                    bold: true,
                    ..Default::default()
                }),
            ),
        );
        let painted = build(dracula_toml(), &overrides).unwrap();
        assert_eq!(painted.mode_build.fg, Some(Color::Rgb(1, 2, 3)));
        assert!(painted.mode_build.add_modifier.contains(Modifier::BOLD));
    }

    const PARITY_BASE: &str = r##"
[palette]
background = "#000000"
foreground = "#ffffff"

[ui]
item = { fg = "foreground" }
item_selected = { fg = "background", bg = "foreground" }
diff_old = { fg = "#ff0000" }
"##;
    const PARITY_HEX: &str = "#010203";

    fn layer_of(name: &str, style: SpanStyle) -> BTreeMap<String, (String, SpanStyle)> {
        BTreeMap::from([(name.to_owned(), ("test".to_owned(), style))])
    }

    fn parity_paint(name: &str, style: SpanStyle) -> Theme {
        build(PARITY_BASE, &layer_of(name, style)).unwrap()
    }

    fn rgb_hex(r: u8, g: u8, b: u8) -> SpanStyle {
        SpanStyle::Inline(InlineStyle {
            fg: Some(SpanColor::Rgb((r, g, b))),
            ..Default::default()
        })
    }

    /// The acceptance bar of the layer design: a paint of a key is
    /// field-identical to editing that key in the theme file, because the
    /// derivations re-run and consume the painted value.
    #[test]
    fn a_paint_matches_the_same_theme_file_edit() {
        let edited = build(
            &format!("{PARITY_BASE}\naccent = {{ fg = \"{PARITY_HEX}\" }}\n"),
            &BTreeMap::new(),
        )
        .unwrap();
        let painted = parity_paint("accent", rgb_hex(1, 2, 3));

        assert_eq!(painted.accent, edited.accent);
        assert_eq!(painted.active, edited.active, "active derives from accent");
        assert_eq!(
            painted.progress_bar, edited.progress_bar,
            "the progress bar derives from accent"
        );
        assert_eq!(
            painted.item_match, edited.item_match,
            "picker matches derive from accent"
        );
        assert_eq!(painted.item_match_selected, edited.item_match_selected);

        let edited = build(
            &format!("{PARITY_BASE}\ndiff_old_sign = {{ fg = \"{PARITY_HEX}\" }}\n"),
            &BTreeMap::new(),
        )
        .unwrap();
        let painted = parity_paint("diff_old_sign", rgb_hex(1, 2, 3));
        assert_eq!(painted.diff_old_sign, edited.diff_old_sign);

        let edited = build(
            &format!("{PARITY_BASE}\nitalic = {{ fg = \"{PARITY_HEX}\" }}\n"),
            &BTreeMap::new(),
        )
        .unwrap();
        let painted = parity_paint("italic", rgb_hex(1, 2, 3));
        assert_eq!(
            painted.italic, edited.italic,
            "italic reads the layer, not just the file"
        );
    }

    /// An empty paint counts as set, like an empty file entry: the sentinel
    /// fallbacks stay off, and a `style_or` key lets its fallback show
    /// through, exactly as the same file edit would.
    #[test]
    fn an_empty_paint_behaves_like_an_empty_file_entry() {
        let empty = SpanStyle::Default;

        let painted = parity_paint("cursor", empty.clone());
        assert_eq!(painted.cursor, Style::default(), "no reversed fallback");

        let file = build(&format!("{PARITY_BASE}\ncursor = {{}}\n"), &BTreeMap::new()).unwrap();
        assert_eq!(file.cursor, Style::default(), "the file entry agrees");

        let painted = parity_paint("italic", empty.clone());
        assert_eq!(painted.italic, Style::default(), "no italic fallback");

        let painted = parity_paint("diff_old_sign", empty);
        assert_eq!(
            painted.diff_old_sign, painted.diff_old,
            "the fallback shows through, like the file edit"
        );
    }

    #[test]
    fn a_theme_file_separator_is_some_and_an_absent_one_is_none() {
        let with = build(
            &format!("{PARITY_BASE}\nseparator = {{ fg = \"{PARITY_HEX}\" }}\n"),
            &BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(
            with.separator.map(|s| s.fg),
            Some(Some(Color::Rgb(1, 2, 3)))
        );

        let without = build(PARITY_BASE, &BTreeMap::new()).unwrap();
        assert_eq!(without.separator, None);
    }

    /// The theme and its overrides are global and the suite runs in parallel,
    /// so this test builds its own themes instead of installing one. A
    /// `Named` paint resolves against the file theme, so this one installs
    /// dracula first to give the resolution a base.
    #[test]
    fn a_plugin_override_writes_the_field_it_names() {
        let _lock = lock();
        set(dracula());
        let mut overrides = BTreeMap::new();
        overrides.insert(
            "separator".to_owned(),
            ("test".to_owned(), SpanStyle::Named("error".into())),
        );
        let painted = build(dracula_toml(), &overrides).unwrap();
        assert_eq!(painted.separator.unwrap().fg, painted.error.fg);
        assert_eq!(
            build(dracula_toml(), &BTreeMap::new()).unwrap().separator,
            None,
            "the file theme is untouched"
        );

        overrides.insert(
            "mode_build".to_owned(),
            (
                "test".to_owned(),
                SpanStyle::Inline(InlineStyle {
                    fg: Some(SpanColor::Rgb((1, 2, 3))),
                    ..Default::default()
                }),
            ),
        );
        let painted = build(dracula_toml(), &overrides).unwrap();
        assert_eq!(painted.mode_build.fg, Some(Color::Rgb(1, 2, 3)));

        assert!(is_settable_style("separator"), "a field is settable");
        assert!(is_settable_style("mode_build"), "a mode colour is settable");
        assert!(!is_settable_style("background"), "a derived style is not");
        assert!(!is_settable_style("nope"));
    }

    const TEST_SESSION: &str = "11111111-1111-1111-1111-111111111111";

    fn test_session() -> MakiId {
        TEST_SESSION.parse().unwrap()
    }

    fn lock() -> ThemeLock {
        theme_test_lock()
    }

    fn rgb(r: u8) -> SpanStyle {
        SpanStyle::Inline(InlineStyle {
            fg: Some(SpanColor::Rgb((r, 0, 0))),
            ..Default::default()
        })
    }
    #[test]
    fn a_cleared_override_gives_the_theme_value_back() {
        let _lock = lock();
        set(dracula());
        set_style_override(test_session(), "plugin", "separator", Some(rgb(1))).unwrap();
        assert_eq!(current().separator.unwrap().fg, Some(Color::Rgb(1, 0, 0)));

        set_style_override(test_session(), "plugin", "separator", None).unwrap();
        assert_eq!(current().separator, None);
    }

    #[test]
    fn a_foreign_clear_keeps_the_owners_override() {
        let _lock = lock();
        set(dracula());
        set_style_override(test_session(), "a", "separator", Some(rgb(1))).unwrap();

        set_style_override(test_session(), "b", "separator", None).unwrap();
        assert_eq!(current().separator.unwrap().fg, Some(Color::Rgb(1, 0, 0)));

        set_style_override(test_session(), "a", "separator", None).unwrap();
        assert_eq!(current().separator, None);
    }

    #[test]
    fn the_last_plugin_to_set_a_name_wins() {
        let _lock = lock();
        set(dracula());
        set_style_override(test_session(), "a", "separator", Some(rgb(1))).unwrap();
        set_style_override(test_session(), "b", "separator", Some(rgb(2))).unwrap();
        assert_eq!(current().separator.unwrap().fg, Some(Color::Rgb(2, 0, 0)));
    }

    #[test]
    fn an_alias_uses_the_field_it_shares() {
        let _lock = lock();
        set(dracula());
        set_style_override(test_session(), "a", "tool_dim", Some(rgb(2))).unwrap();
        set_style_override(test_session(), "a", "dim", Some(rgb(1))).unwrap();
        assert_eq!(current().tool_dim.fg, Some(Color::Rgb(1, 0, 0)));
    }

    /// The host does not propagate paints across sessions: the layer that
    /// shows is the focused session's, and switching between sessions with
    /// the same (usually empty) layer costs no repaint.
    #[test]
    fn a_paint_shows_only_in_its_session() {
        let _lock = lock();
        clear_all_style_overrides_for_test();
        set(dracula());
        let a = test_session();
        let b: MakiId = "22222222-2222-2222-2222-222222222222".parse().unwrap();

        crate::theme::focus_layer(b);
        set_style_override(a, "plugin", "separator", Some(rgb(1))).unwrap();
        assert_eq!(current().separator, None, "session b shows no paint of a's");

        crate::theme::focus_layer(a);
        assert_eq!(current().separator.unwrap().fg, Some(Color::Rgb(1, 0, 0)));

        crate::theme::focus_layer(b);
        assert_eq!(current().separator, None);

        crate::theme::focus_layer(a);
        let before = generation();
        crate::theme::focus_layer(a);
        assert_eq!(
            generation(),
            before,
            "focusing the session whose layer already shows repaints nothing"
        );

        let c: MakiId = "33333333-3333-3333-3333-333333333333".parse().unwrap();
        crate::theme::focus_layer(c);
        let before = generation();
        crate::theme::focus_layer(b);
        assert_eq!(
            generation(),
            before,
            "two sessions with the same empty layer cost no repaint"
        );
    }

    #[test]
    fn unloading_a_plugin_drops_only_its_overrides() {
        let _lock = lock();
        set(dracula());
        set_style_override(test_session(), "a", "separator", Some(rgb(1))).unwrap();
        set_style_override(test_session(), "b", "accent", Some(rgb(2))).unwrap();

        clear_style_overrides("a");
        assert_eq!(current().separator, None);
        assert_eq!(current().accent.fg, Some(Color::Rgb(2, 0, 0)));
    }

    /// A theme switch re-applies overrides, so a paint survives it and a
    /// `Named` one resolves against the new base.
    #[test]
    fn an_override_survives_a_theme_switch() {
        let _lock = lock();
        clear_all_style_overrides_for_test();
        set(dracula());
        set_style_override(test_session(), "plugin", "separator", Some(rgb(1))).unwrap();
        set_style_override(
            test_session(),
            "plugin",
            "error",
            Some(SpanStyle::Named("dim".into())),
        )
        .unwrap();

        let zenburn = BUNDLED_THEMES
            .iter()
            .find(|e| e.name == ZENBURN)
            .expect("zenburn theme must exist");
        set(Theme::from_toml(zenburn.toml).unwrap());

        assert_eq!(current().separator.unwrap().fg, Some(Color::Rgb(1, 0, 0)));
        assert_eq!(
            current().error,
            current().status_dim,
            "a named style follows the new base"
        );
    }

    /// Unload clears a plugin's paints in every session, not just the
    /// focused one, and a closed session's layer dies with it.
    #[test]
    fn unload_clears_every_session_and_close_drops_the_layer() {
        let _lock = lock();
        clear_all_style_overrides_for_test();
        set(dracula());
        let a = test_session();
        let b: MakiId = "22222222-2222-2222-2222-222222222222".parse().unwrap();

        let file_accent = current().accent;
        set_style_override(a, "plugin", "separator", Some(rgb(1))).unwrap();
        set_style_override(b, "plugin", "accent", Some(rgb(2))).unwrap();

        clear_style_overrides("plugin");
        assert_eq!(current().separator, None);
        crate::theme::focus_layer(b);
        assert_eq!(current().accent, file_accent, "b's paint died too");

        set_style_override(b, "plugin", "separator", Some(rgb(3))).unwrap();
        assert_eq!(current().separator.unwrap().fg, Some(Color::Rgb(3, 0, 0)));
        crate::theme::drop_session_layer(b);
        assert_eq!(
            current().separator,
            None,
            "the closed session's layer died with it"
        );
    }

    #[test]
    fn an_identical_override_does_not_publish() {
        let _lock = lock();
        set(dracula());
        set_style_override(test_session(), "a", "separator", Some(rgb(1))).unwrap();
        let before = generation();
        set_style_override(test_session(), "a", "separator", Some(rgb(1))).unwrap();
        assert_eq!(generation(), before);
    }

    #[test]
    fn a_bad_name_or_style_is_refused() {
        let _lock = lock();
        set(dracula());
        assert!(set_style_override(test_session(), "a", "nope", Some(rgb(1))).is_err());
        assert!(
            set_style_override(test_session(), "a", "nope", None).is_err(),
            "a clear of a name the theme cannot paint is refused too"
        );
        assert!(
            set_style_override(
                test_session(),
                "a",
                "separator",
                Some(SpanStyle::Named("nope".into()))
            )
            .is_err()
        );
        assert!(
            set_style_override(
                test_session(),
                "a",
                "separator",
                Some(SpanStyle::Named("background".into()))
            )
            .is_err(),
            "a bare color is not a style a theme can paint with"
        );
    }

    #[test]
    fn merge_theme_names_dedups_user_override_and_sorts_in_custom() {
        let names = merge_theme_names(["dracula".to_owned(), "aaa_custom".to_owned()]);
        assert_eq!(names.iter().filter(|n| *n == "dracula").count(), 1);
        assert_eq!(names.first().map(String::as_str), Some("aaa_custom"));
    }

    #[test]
    fn current_theme_name_follows_the_set_theme() {
        for name in [DEFAULT_THEME, ZENBURN] {
            set(load_by_name(name).expect(name));
            assert_eq!(current_theme_name(), name);
        }
    }

    #[test_case(BROKEN_TOML, None, DEFAULT_THEME, DEFAULT_BG ; "nothing_saved")]
    #[test_case(BROKEN_TOML, Some(DEFAULT_THEME), DEFAULT_THEME, DEFAULT_BG ; "broken_default_saved")]
    #[test_case(BROKEN_TOML, Some(UNKNOWN_THEME), DEFAULT_THEME, DEFAULT_BG ; "unknown_saved")]
    #[test_case(BROKEN_TOML, Some(ZENBURN), ZENBURN, ZENBURN_BG ; "bundled_saved")]
    #[test_case(BLACK_TOML, None, DEFAULT_THEME, Color::Black ; "user_default_beats_bundled")]
    fn startup_loads_saved_then_user_default_then_bundled_default(
        user_default: &str,
        saved: Option<&str>,
        expected_name: &str,
        expected_background: Color,
    ) {
        let user_dir = TempDir::new().unwrap();
        std::fs::write(
            user_dir.path().join(format!("{DEFAULT_THEME}.toml")),
            user_default,
        )
        .unwrap();

        let theme = Theme::load_or_bundled(Some(user_dir.path()), saved.map(str::to_owned));

        assert_eq!(theme.name, expected_name);
        assert_eq!(theme.background, expected_background);
    }

    #[test]
    fn helix_theme_loads_without_ui_section() {
        let toml = r##"
"keyword" = { fg = "pink" }
"string" = { fg = "yellow" }
"comment" = { fg = "comment" }

[palette]
foreground = "#f8f8f2"
background = "#282a36"
pink = "#ff79c6"
yellow = "#f1fa8c"
comment = "#6272a4"
"##;
        let theme = Theme::from_toml(toml).unwrap();
        assert!(!theme.syntax.scopes.is_empty());
        assert_eq!(theme.background, Color::Rgb(0x28, 0x2a, 0x36));
    }

    #[test]
    fn ui_override_takes_precedence_over_derivation() {
        let toml = r##"
"keyword.storage.type" = { fg = "cyan" }
"keyword" = { fg = "pink" }
"function.call" = { fg = "green" }

[palette]
foreground = "#f8f8f2"
background = "#282a36"
cyan = "#8be9fd"
pink = "#ff79c6"
green = "#50fa7b"
custom = "#aabbcc"

[ui]
heading = { fg = "custom", modifiers = ["bold"] }
"##;
        let theme = Theme::from_toml(toml).unwrap();
        assert_eq!(theme.heading.fg, Some(Color::Rgb(0xaa, 0xbb, 0xcc)));
        assert_eq!(theme.mode_build.fg, Some(Color::Rgb(0x8b, 0xe9, 0xfd)));
    }

    #[test]
    fn derivation_without_ui_section() {
        let toml = r##"
"keyword.storage.type" = { fg = "#8be9fd" }
"keyword" = { fg = "#ff79c6" }
"constant" = { fg = "#bd93f9" }
"function.call" = { fg = "#50fa7b" }
"variable.parameter" = { fg = "#ffb86c" }
"markup.bold" = { fg = "#ffb86c" }

[palette]
foreground = "#f8f8f2"
background = "#282a36"
"##;
        let theme = Theme::from_toml(toml).unwrap();
        assert_eq!(theme.mode_build.fg, Some(Color::Rgb(0x8b, 0xe9, 0xfd)));
        assert_eq!(theme.mode_plan.fg, Some(Color::Rgb(0xff, 0x79, 0xc6)));
        assert_eq!(theme.heading.fg, Some(Color::Rgb(0x8b, 0xe9, 0xfd)));
        assert!(theme.heading.add_modifier.contains(Modifier::BOLD));
        assert_eq!(theme.inline_code.fg, Some(Color::Rgb(0x50, 0xfa, 0x7b)));
        assert_eq!(theme.code_gutter.fg, Some(Color::Rgb(0xff, 0xb8, 0x6c)));
    }

    #[test]
    fn palette_override_takes_precedence_for_color() {
        let toml = r##"
"keyword.storage.type" = { fg = "#8be9fd" }

[palette]
foreground = "#f8f8f2"
background = "#282a36"
mode_build = "#112233"
"##;
        let theme = Theme::from_toml(toml).unwrap();
        assert_eq!(theme.mode_build.fg, Some(Color::Rgb(0x11, 0x22, 0x33)));
    }

    #[test]
    fn diff_sign_and_line_nr_fall_back_to_legacy_keys_when_unset() {
        let toml = r##"
[palette]
foreground = "#f8f8f2"
background = "#282a36"
red = "#ff5555"
green = "#50fa7b"
grey = "#6272a4"

[ui]
diff_old = { fg = "red" }
diff_new = { fg = "green" }
diff_line_nr = { fg = "grey" }
"##;
        let t = Theme::from_toml(toml).unwrap();
        assert_eq!(t.diff_old_sign, t.diff_old);
        assert_eq!(t.diff_new_sign, t.diff_new);
        assert_eq!(t.diff_old_line_nr, t.diff_line_nr);
        assert_eq!(t.diff_new_line_nr, t.diff_line_nr);
    }

    #[test]
    fn diff_sign_and_line_nr_keys_override_legacy_fallback() {
        let toml = r##"
[palette]
foreground = "#f8f8f2"
background = "#282a36"
red = "#ff5555"
green = "#50fa7b"
grey = "#6272a4"
old_sign = "#aa1111"
new_sign = "#11aa11"
old_nr = "#222222"
new_nr = "#333333"

[ui]
diff_old = { fg = "red" }
diff_new = { fg = "green" }
diff_line_nr = { fg = "grey" }
diff_old_sign = { fg = "old_sign" }
diff_new_sign = { fg = "new_sign" }
diff_old_line_nr = { fg = "old_nr" }
diff_new_line_nr = { fg = "new_nr" }
"##;
        let t = Theme::from_toml(toml).unwrap();
        assert_eq!(t.diff_old_sign.fg, Some(Color::Rgb(0xaa, 0x11, 0x11)));
        assert_ne!(t.diff_old_sign, t.diff_old);
        assert_eq!(t.diff_new_sign.fg, Some(Color::Rgb(0x11, 0xaa, 0x11)));
        assert_ne!(t.diff_new_sign, t.diff_new);
        assert_eq!(t.diff_old_line_nr.fg, Some(Color::Rgb(0x22, 0x22, 0x22)));
        assert_ne!(t.diff_old_line_nr, t.diff_line_nr);
        assert_eq!(t.diff_new_line_nr.fg, Some(Color::Rgb(0x33, 0x33, 0x33)));
        assert_ne!(t.diff_new_line_nr, t.diff_line_nr);
    }

    #[test]
    fn diff_sign_and_line_nr_keys_merge_over_legacy_fallback() {
        let toml = r##"
[palette]
foreground = "#f8f8f2"
background = "#282a36"
red = "#ff5555"
old_bg = "#4d1f1f"
new_bg = "#1f4d1f"
grey_bg = "#333333"

[ui]
diff_old = { bg = "old_bg" }
diff_new = { bg = "new_bg" }
diff_line_nr = { bg = "grey_bg" }
diff_old_sign = { fg = "red" }
diff_new_line_nr = { fg = "red" }
"##;
        let t = Theme::from_toml(toml).unwrap();
        assert_eq!(t.diff_old_sign.fg, Some(Color::Rgb(0xff, 0x55, 0x55)));
        assert_eq!(t.diff_old_sign.bg, t.diff_old.bg);
        assert_eq!(t.diff_new_line_nr.fg, Some(Color::Rgb(0xff, 0x55, 0x55)));
        assert_eq!(t.diff_new_line_nr.bg, t.diff_line_nr.bg);
    }

    #[test]
    fn style_by_name_resolves() {
        set(dracula());
        let t = current();
        assert_eq!(style_by_name("user_bg"), t.user_bg);
        assert_eq!(style_by_name("user_text"), t.user_text);
        assert_eq!(style_by_name("dim"), t.tool_dim);
        assert_eq!(style_by_name("tool_dim"), t.tool_dim);
        assert_eq!(style_by_name("path"), t.tool_path);
        assert_eq!(style_by_name("tool_path"), t.tool_path);
        assert_eq!(style_by_name("keyword"), t.index_keyword);
        assert_eq!(style_by_name("index_keyword"), t.index_keyword);
        assert_eq!(style_by_name("section"), t.index_section);
        assert_eq!(style_by_name("index_section"), t.index_section);
        assert_eq!(style_by_name("line_nr"), t.index_line_nr);
        assert_eq!(style_by_name("index_line_nr"), t.index_line_nr);
        assert_eq!(style_by_name("tool"), t.tool);
        assert_eq!(style_by_name("error"), t.error);
        assert_eq!(style_by_name("bold"), t.bold);
        assert_eq!(style_by_name("italic"), t.italic);
        assert_eq!(style_by_name("bold_italic"), t.bold_italic);
        assert_eq!(style_by_name("diff_old"), t.diff_old);
        assert_eq!(style_by_name("diff_new"), t.diff_new);
        assert_eq!(style_by_name("diff_old_sign"), t.diff_old_sign);
        assert_eq!(style_by_name("diff_new_sign"), t.diff_new_sign);
        assert_eq!(style_by_name("diff_line_nr"), t.diff_line_nr);
        assert_eq!(style_by_name("diff_old_line_nr"), t.diff_old_line_nr);
        assert_eq!(style_by_name("diff_new_line_nr"), t.diff_new_line_nr);
        assert_eq!(style_by_name("item_selected"), t.item_selected);
        assert_eq!(style_by_name("item"), t.item);
        assert_eq!(style_by_name("item_desc"), t.item_desc);
        assert_eq!(style_by_name("cursor"), t.cursor);
        assert_eq!(style_by_name("accent"), t.accent);
        assert_eq!(style_by_name("active"), t.active);
        assert_eq!(style_by_name("foreground"), Style::new().fg(t.foreground));
        assert_eq!(style_by_name("keybind_key"), t.keybind_key);
        assert_eq!(style_by_name("keybind_desc"), t.keybind_desc);
        assert_eq!(style_by_name("keybind_section"), t.keybind_section);
        assert_eq!(style_by_name("selected"), t.item_selected);
        assert_eq!(style_by_name("success"), t.todo_completed);
        assert_eq!(style_by_name("warning"), t.todo_in_progress);
        assert_eq!(style_by_name("match"), t.item_match);
        assert_eq!(style_by_name("match_selected"), t.item_match_selected);
        assert_eq!(style_by_name("thinking"), t.thinking);
        assert_eq!(style_by_name("tool_cancelled"), t.tool_cancelled());
    }

    #[test_case("thinking" ; "plain_style")]
    #[test_case("tool_error_dim" ; "dimmed_style")]
    fn reveal_name_resolves_to_its_inner_style(inner: &str) {
        let SpanStyle::Named(name) = reveal_style(REVEAL_KEY, inner) else {
            panic!("reveal_style must name a style");
        };
        assert_eq!(style_by_name(&name), style_by_name(inner));
        assert_ne!(style_by_name(&name), Style::default());
    }

    #[test_case("nonexistent_style")]
    #[test_case("")]
    #[test_case("typo_keyword")]
    fn style_by_name_unknown_returns_default(name: &str) {
        assert_eq!(style_by_name(name), Style::default());
    }

    const DEFAULT_BG: Color = Color::Rgb(0x0d, 0x10, 0x17);
    const DRACULA_BG: Color = Color::Rgb(0x28, 0x2a, 0x36);
    const TOKYONIGHT_BG: Color = Color::Rgb(0x1a, 0x1b, 0x26);

    fn tokyonight() -> Theme {
        load_by_name("tokyonight").expect("tokyonight theme must exist")
    }

    #[test]
    fn set_advances_generation() {
        let before = generation();
        set(dracula());
        assert!(generation() > before);
    }

    #[test]
    fn set_installs_theme_before_generation_observed() {
        let theme = tokyonight();
        let expected_syntax_bg = theme.syntax.settings.background;
        let before = generation();

        set(theme);

        let observed = generation();
        assert!(observed > before);
        assert_eq!(current().background, TOKYONIGHT_BG);
        assert_eq!(
            maki_highlight::theme().settings.background,
            expected_syntax_bg,
            "syntax palette must reflect the new theme once generation advances",
        );
    }

    #[test]
    fn clear_background_resets_only_the_theme_background() {
        set(tokyonight());
        let mut buf = Buffer::empty(Rect::new(0, 0, 3, 1));
        buf.content[0].bg = TOKYONIGHT_BG;
        buf.content[1].bg = DRACULA_BG;
        buf.content[2].fg = TOKYONIGHT_BG;

        clear_background(&mut buf);

        assert_eq!(buf.content[0].bg, Color::Reset);
        assert_eq!(buf.content[1].bg, DRACULA_BG);
        assert_eq!(buf.content[2].fg, TOKYONIGHT_BG);
    }

    #[test]
    fn set_publishes_every_named_style_to_lua() {
        set(tokyonight());

        for name in STYLE_NAMES {
            let style = style_by_name(name);
            let published = maki_highlight::ui_style(name)
                .unwrap_or_else(|| panic!("{name} must be published"));
            let has = |m: Modifier| style.add_modifier.contains(m);
            assert_eq!(published.fg, style.fg.map(segment_color), "{name} fg");
            assert_eq!(published.bg, style.bg.map(segment_color), "{name} bg");
            assert_eq!(published.bold, has(Modifier::BOLD), "{name} bold");
            assert_eq!(published.italic, has(Modifier::ITALIC), "{name} italic");
            assert_eq!(published.dim, has(Modifier::DIM), "{name} dim");
        }
    }

    // The Lua picker tints its peer rows out of these, so a renamed theme field
    // breaks here and not in a plugin.
    #[test_case("item_selected", |s: &UiStyle| s.bg ; "selection background")]
    #[test_case("background", |s: &UiStyle| s.bg ; "window background")]
    #[test_case("item", |s: &UiStyle| s.fg ; "item foreground")]
    #[test_case("keybind_section", |s: &UiStyle| s.fg ; "section foreground")]
    #[test_case("dim", |s: &UiStyle| s.fg ; "dim foreground")]
    fn set_colors_the_styles_the_picker_reads(
        name: &str,
        slot: fn(&UiStyle) -> Option<SegmentColor>,
    ) {
        set(tokyonight());

        let published =
            maki_highlight::ui_style(name).unwrap_or_else(|| panic!("{name} must be published"));
        assert!(
            slot(&published).is_some(),
            "{name} must be styled by the theme"
        );
    }

    #[test]
    fn set_generation_is_monotonic_across_switches() {
        let g0 = generation();
        set(dracula());
        let g1 = generation();
        assert!(g1 > g0);
        assert_eq!(current().background, DRACULA_BG);

        set(tokyonight());
        let g2 = generation();
        assert!(g2 > g1);
        assert_eq!(current().background, TOKYONIGHT_BG);
        assert_eq!(
            maki_highlight::theme().settings.background,
            tokyonight().syntax.settings.background,
        );
    }

    #[test_case("light-gray", Color::DarkGray; "name")]
    #[test_case("4", Color::Blue; "low index prefers the named variant")]
    #[test_case("42", Color::Indexed(42); "high index stays indexed")]
    #[test_case("#fda331", Color::Rgb(0xfd, 0xa3, 0x31); "hex")]
    fn theme_accepts_documented_spellings(input: &str, expected: Color) {
        assert_eq!(parse_color(input), Some(expected));
    }

    #[test_case("lightgray"; "missing separator")]
    #[test_case("256"; "index out of range")]
    fn theme_rejects_sloppy_spellings(input: &str) {
        assert_eq!(parse_color(input), None);
    }

    #[test]
    fn ansi_syntax_scopes_encode_palette_markers() {
        let toml = r##"
"keyword" = { fg = "magenta" }
"comment" = { fg = "default" }
"type"    = { fg = "#fda331" }

[palette]
background = "black"
foreground = "white"
magenta    = "magenta"
"##;
        let t = Theme::from_toml(toml).unwrap();

        let fg = t
            .syntax
            .settings
            .foreground
            .expect("foreground must resolve");
        assert_eq!(
            SegmentColor::from_syntect(fg),
            SegmentColor::Ansi(15),
            "white is palette 15"
        );

        let bg = t
            .syntax
            .settings
            .background
            .expect("background must resolve");
        assert_eq!(
            SegmentColor::from_syntect(bg),
            SegmentColor::Ansi(0),
            "black is palette 0"
        );

        let scope = |name: &str| {
            let item = t
                .syntax
                .scopes
                .iter()
                .find(|i| format!("{:?}", i.scope).contains(name))
                .unwrap_or_else(|| panic!("scope {name} must exist"));
            item.style.foreground.expect("scope fg must resolve")
        };

        let kw = scope("keyword");
        assert_eq!(SegmentColor::from_syntect(kw), SegmentColor::Ansi(5));

        let comment = scope("comment");
        assert_eq!(
            SegmentColor::from_syntect(comment),
            SegmentColor::Default,
            "default means terminal default"
        );

        let ty = scope("type");
        assert_eq!((ty.r, ty.g, ty.b, ty.a), (0xfd, 0xa3, 0x31, 0xFF));
    }

    #[test]
    fn item_match_selected_keeps_todays_default_and_yields_to_an_override() {
        let t = Theme::from_toml(
            r##"
[palette]
item_fg = "#010203"
item_bg = "#040506"

[ui]
item_selected = { fg = "item_fg", bg = "item_bg" }
accent = { fg = "#ff0000" }
"##,
        )
        .unwrap();
        assert_eq!(
            t.item_match_selected.fg, t.accent.fg,
            "an unset match keeps today's accent ink so no theme changes without opting in"
        );
        assert_eq!(t.item_match_selected.bg, t.item_selected.bg);

        let t = Theme::from_toml(
            r##"
[ui]
item_selected = { fg = "#010203", bg = "#040506" }
item_match_selected = { fg = "#040506", bg = "#010203", modifiers = ["underlined"] }
"##,
        )
        .unwrap();
        assert_eq!(t.item_match_selected.fg, Some(Color::Rgb(4, 5, 6)));
        assert!(
            t.item_match_selected
                .add_modifier
                .contains(Modifier::UNDERLINED)
        );
    }

    #[test]
    fn ui_entries_resolve_through_the_palette() {
        let toml = r##"
[palette]
background = "black"
orange = "light-red"

[ui]
accent = { fg = "orange" }
error = { fg = "red" }
"##;
        let t = Theme::from_toml(toml).unwrap();
        assert_eq!(t.background, Color::Black);
        assert_eq!(t.accent.fg, Some(Color::LightRed), "via palette key");
        assert_eq!(
            t.error.fg,
            Some(Color::Red),
            "direct name, no palette entry"
        );
    }
}
