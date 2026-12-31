use std::collections::HashMap;
use std::fmt::Write;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, OnceLock, RwLock};

use arc_swap::ArcSwap;

use syntect::highlighting::{
    FontStyle, HighlightIterator, HighlightState, Highlighter as SynHighlighter, Style as SynStyle,
    Theme,
};
use syntect::parsing::{ParseState, Scope, ScopeStack, ScopeStackOp, SyntaxReference, SyntaxSet};
use syntect::util::LinesWithEndings;

pub mod pool;

const TOKEN_ALIASES: &[(&str, &str)] = &[
    ("jsx", "js"),
    ("Containerfile", "dockerfile"),
    ("BUILD", "bzl"),
];
pub const TAB_SPACES: &str = "  ";
const BLOCK_CACHE_MAX_BYTES: usize = 16 * 1024 * 1024;
const MAX_HIGHLIGHT_PREFIX_BYTES: usize = 16 * 1024;

/// Bat encodes ANSI palette semantics in the syntect alpha channel, and
/// syntect passes the bytes through untouched. `a = 0` means `r` holds a
/// palette index, `a = 1` means the terminal default.
const ANSI_ALPHA_INDEX: u8 = 0x00;
const ANSI_ALPHA_DEFAULT: u8 = 0x01;
pub const DEFAULT_COLOR_NAME: &str = "default";
const HEX_RGB_LEN: usize = 6;
/// The first atom of a scope that says where code stands and not what it is.
const STRUCTURE_ATOMS: [&str; 3] = ["source", "text", "meta"];

type Rgb = (u8, u8, u8);
pub type BlockSegments = Arc<Vec<Vec<StyledSegment>>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentColor {
    Rgb(Rgb),
    Ansi(u8),
    Default,
}

/// Shaped like a plugin span style, so a lookup goes straight back to Lua.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UiStyle {
    pub fg: Option<SegmentColor>,
    pub bg: Option<SegmentColor>,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub dim: bool,
    pub strikethrough: bool,
    pub reversed: bool,
}

impl SegmentColor {
    pub fn from_syntect(c: syntect::highlighting::Color) -> Self {
        match c.a {
            ANSI_ALPHA_INDEX => Self::Ansi(c.r),
            ANSI_ALPHA_DEFAULT => Self::Default,
            _ => Self::Rgb((c.r, c.g, c.b)),
        }
    }

    pub fn to_syntect(self) -> syntect::highlighting::Color {
        let (r, g, b, a) = match self {
            Self::Rgb((r, g, b)) => (r, g, b, 0xFF),
            Self::Ansi(i) => (i, 0, 0, ANSI_ALPHA_INDEX),
            Self::Default => (0, 0, 0, ANSI_ALPHA_DEFAULT),
        };
        syntect::highlighting::Color { r, g, b, a }
    }

    /// The one reader of the `#rrggbb | index | name | default` grammar, so
    /// themes, syntax scopes and plugin spans cannot drift apart on what they
    /// accept.
    pub fn parse(s: &str) -> Option<Self> {
        if let Some(hex) = s.strip_prefix('#') {
            return parse_hex_rgb(hex).map(Self::Rgb);
        }
        if s == DEFAULT_COLOR_NAME {
            return Some(Self::Default);
        }
        if s.bytes().all(|b| b.is_ascii_digit()) {
            return s.parse().ok().map(Self::Ansi);
        }
        ansi_color_index(s).map(Self::Ansi)
    }
}

/// Rejects the `+4` and `-0` that `u8::from_str` would otherwise accept, and
/// any casing or separator sloppiness, so a spelling either resolves exactly
/// or not at all.
fn parse_hex_rgb(hex: &str) -> Option<Rgb> {
    if hex.len() != HEX_RGB_LEN || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let channel = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).ok();
    Some((channel(0)?, channel(2)?, channel(4)?))
}

/// Resolve a terminal color name to its palette index. These are Helix's
/// palette names, so its themes load unchanged. Spelling is exact:
/// `light-gray` resolves, `lightgray` and `LIGHT-GRAY` do not.
pub fn ansi_color_index(name: &str) -> Option<u8> {
    let index = match name {
        "black" => 0,
        "red" => 1,
        "green" => 2,
        "yellow" => 3,
        "blue" => 4,
        "magenta" => 5,
        "cyan" => 6,
        "gray" => 7,
        "light-gray" => 8,
        "light-red" => 9,
        "light-green" => 10,
        "light-yellow" => 11,
        "light-blue" => 12,
        "light-magenta" => 13,
        "light-cyan" => 14,
        "white" => 15,
        _ => return None,
    };
    Some(index)
}

static SYNTAX_SET: OnceLock<SyntaxSet> = OnceLock::new();
static THEME: LazyLock<ArcSwap<Theme>> = LazyLock::new(ArcSwap::default);
static UI_STYLES: LazyLock<ArcSwap<HashMap<String, UiStyle>>> = LazyLock::new(ArcSwap::default);
static BLOCK_CACHE: LazyLock<RwLock<BlockCache>> = LazyLock::new(RwLock::default);
static THEME_GEN: AtomicU64 = AtomicU64::new(0);
/// Set by [`name_scopes`].
static COLORED_STRUCTURE: OnceLock<Vec<Scope>> = OnceLock::new();

pub fn warmup() {
    syntax_set();
    LazyLock::force(&THEME);
    let mut hl = Highlighter::for_token("bash");
    hl.highlight_line("x");
}

pub fn is_ready() -> bool {
    SYNTAX_SET.get().is_some()
}

pub fn set_theme(theme: Theme) {
    THEME.store(Arc::new(theme));
    // Bump first: a highlight already in flight read the old generation, so its
    // insert lands under a key nobody will look up again.
    THEME_GEN.fetch_add(1, Ordering::Release);
    BLOCK_CACHE
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
}

/// For a process whose clients draw in themes of their own. From now on every
/// [`StyledSegment`] names its scopes, for as long as the process lives.
///
/// `colored` are the scopes of structure a theme can color, like `meta.path`.
/// Nearly all code sits in several of the others, so those are left out.
pub fn name_scopes(colored: Vec<Scope>) {
    let _ = COLORED_STRUCTURE.set(colored);
}

pub fn names_scopes() -> bool {
    COLORED_STRUCTURE.get().is_some()
}

/// How `theme` draws code in `scopes`, see [`StyledSegment::scopes`]. The
/// segment has no text. It goes through every selector of the theme, so a
/// caller with many spans keeps what it got.
pub fn scopes_style(theme: &Theme, scopes: &str) -> StyledSegment {
    let stack: ScopeStack = scopes.parse().unwrap_or_default();
    let style = SynHighlighter::new(theme).style_for_stack(stack.as_slice());
    StyledSegment::from_syntect(style, String::new())
}

/// The scopes of each piece of `text` that [`HighlightIterator`] gives a style,
/// so one for each that is not empty.
fn scope_names(
    mut stack: ScopeStack,
    ops: &[(usize, ScopeStackOp)],
    text: &str,
    colored: &[Scope],
) -> Vec<Box<str>> {
    let mut names = Vec::new();
    let mut start = 0;
    for (end, op) in ops {
        if *end > start {
            names.push(scope_name(&stack, colored));
        }
        start = *end;
        if stack.apply(op).is_err() {
            return names;
        }
    }
    if text.len() > start {
        names.push(scope_name(&stack, colored));
    }
    names
}

/// A theme ranks its selectors by which scope of the stack they match, so
/// leaving out scopes that none of them matches does not change what wins.
fn scope_name(stack: &ScopeStack, colored: &[Scope]) -> Box<str> {
    let mut name = String::new();
    for &scope in stack.as_slice() {
        let text = scope.build_string();
        let root = text.split('.').next().unwrap_or_default();
        let is_colored = || colored.iter().any(|known| known.is_prefix_of(scope));
        if STRUCTURE_ATOMS.contains(&root) && !is_colored() {
            continue;
        }
        if !name.is_empty() {
            name.push(' ');
        }
        name.push_str(&text);
    }
    name.into()
}

/// Bumped by every [`set_theme`]. Anything derived from the theme, like an
/// incremental [`CodeHighlighter`] or a bag of painted lines, is stale once
/// this changes.
pub fn theme_generation() -> u64 {
    THEME_GEN.load(Ordering::Acquire)
}

/// The byte length rides along with the hash, so an accidental hit needs both
/// to collide. A miss only costs a re-highlight, a false hit costs wrong colors.
#[derive(Clone, Copy, Eq, Hash, PartialEq)]
struct BlockKey {
    hash: u64,
    code_bytes: usize,
    theme_gen: u64,
}

impl BlockKey {
    fn new(lang: &str, code: &str) -> Self {
        let mut hasher = DefaultHasher::new();
        lang.hash(&mut hasher);
        code.hash(&mut hasher);
        Self {
            hash: hasher.finish(),
            code_bytes: code.len(),
            theme_gen: theme_generation(),
        }
    }
}

fn segments_bytes(segments: &[Vec<StyledSegment>]) -> usize {
    segments
        .iter()
        .map(|line| {
            size_of::<Vec<StyledSegment>>()
                + line
                    .iter()
                    .map(|seg| {
                        size_of::<StyledSegment>()
                            + seg.text.len()
                            + seg.scopes.as_deref().map_or(0, str::len)
                    })
                    .sum::<usize>()
        })
        .sum()
}

/// Budgeted in bytes, since entries range from a one-liner to a whole file.
///
/// Eviction picks an arbitrary entry on purpose. A resize walks the transcript
/// in order, so an LRU (or dropping a whole generation) always throws out
/// exactly what the walk asks for next and misses every time once the
/// transcript outgrows the budget. Arbitrary eviction keeps a stable subset
/// instead, and the hit rate settles near `budget / working set`.
#[derive(Default)]
struct BlockCache {
    entries: HashMap<BlockKey, (BlockSegments, usize)>,
    bytes: usize,
}

impl BlockCache {
    fn get(&self, key: BlockKey) -> Option<BlockSegments> {
        self.entries.get(&key).map(|(segs, _)| Arc::clone(segs))
    }

    /// Evicts before inserting, so the incoming entry is never its own victim.
    fn insert(&mut self, key: BlockKey, segments: BlockSegments, budget: usize) {
        let bytes = segments_bytes(&segments);
        if bytes > budget {
            return;
        }
        self.remove(key);
        while self.bytes + bytes > budget
            && let Some(&victim) = self.entries.keys().next()
        {
            self.remove(victim);
        }
        self.entries.insert(key, (segments, bytes));
        self.bytes += bytes;
    }

    fn remove(&mut self, key: BlockKey) {
        if let Some((_, bytes)) = self.entries.remove(&key) {
            self.bytes -= bytes;
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }
}

pub fn theme() -> Arc<Theme> {
    THEME.load_full()
}

pub fn set_ui_styles(styles: HashMap<String, UiStyle>) {
    UI_STYLES.store(Arc::new(styles));
}

pub fn ui_style(name: &str) -> Option<UiStyle> {
    UI_STYLES.load().get(name).cloned()
}

/// Colors the syntax theme names itself. UI styles live in [`ui_style`].
pub fn theme_color(name: &str) -> Option<SegmentColor> {
    let settings = &theme().settings;
    let map = serde_json::to_value(settings).ok()?;
    let obj = map.as_object()?.get(name)?.as_object()?;
    let channel = |k: &str| obj.get(k)?.as_u64().map(|v| v as u8);
    Some(SegmentColor::from_syntect(syntect::highlighting::Color {
        r: channel("r")?,
        g: channel("g")?,
        b: channel("b")?,
        a: channel("a")?,
    }))
}

pub fn syntax_set() -> &'static SyntaxSet {
    SYNTAX_SET.get_or_init(two_face::syntax::extra_newlines)
}

pub fn normalize_text(text: &str) -> String {
    text.trim_end_matches('\n').replace('\t', TAB_SPACES)
}

pub fn syntax_for_path(path: &str) -> &'static SyntaxReference {
    syntax_set()
        .find_syntax_for_file(path)
        .ok()
        .flatten()
        .unwrap_or_else(|| {
            let ext = path.rsplit('.').next().unwrap_or(path);
            syntax_for_token(ext)
        })
}

pub fn syntax_for_token(lang: &str) -> &'static SyntaxReference {
    let ss = syntax_set();
    // Aliases go first because syntect matches extensions case-insensitively,
    // and `BUILD` would otherwise hit the NAnt Build File syntax's `build`.
    let token = TOKEN_ALIASES
        .iter()
        .find_map(|&(from, to)| (from == lang).then_some(to))
        .unwrap_or(lang);
    ss.find_syntax_by_token(token)
        .unwrap_or_else(|| ss.find_syntax_plain_text())
}

pub struct Highlighter {
    theme: Arc<Theme>,
    parse_state: ParseState,
    highlight_state: HighlightState,
}

impl Highlighter {
    fn new(syntax: &SyntaxReference, theme: Arc<Theme>) -> Self {
        let syn_hl = SynHighlighter::new(&theme);
        Self {
            highlight_state: HighlightState::new(&syn_hl, ScopeStack::new()),
            parse_state: ParseState::new(syntax),
            theme,
        }
    }

    fn from_state(
        theme: Arc<Theme>,
        highlight_state: HighlightState,
        parse_state: ParseState,
    ) -> Self {
        Self {
            theme,
            highlight_state,
            parse_state,
        }
    }

    pub fn for_path(path: &str) -> Self {
        Self::new(syntax_for_path(path), theme())
    }

    pub fn for_syntax(syntax: &'static SyntaxReference) -> Self {
        Self::new(syntax, theme())
    }

    pub fn for_token(lang: &str) -> Self {
        Self::new(syntax_for_token(lang), theme())
    }

    fn style<'a>(
        &mut self,
        ops: &[(usize, ScopeStackOp)],
        text: &'a str,
    ) -> Vec<(SynStyle, &'a str)> {
        let syn_hl = SynHighlighter::new(&self.theme);
        let iter = HighlightIterator::new(&mut self.highlight_state, ops, text, &syn_hl);
        iter.collect()
    }

    pub fn highlight_line(&mut self, text: &str) -> Vec<StyledSegment> {
        let Ok(ops) = self.parse_state.parse_line(text, syntax_set()) else {
            return vec![StyledSegment::plain(text)];
        };
        let names = COLORED_STRUCTURE.get().map(|colored| {
            let stack = self.highlight_state.path.clone();
            scope_names(stack, &ops, text, colored)
        });
        let mut names = names.unwrap_or_default().into_iter();
        self.style(&ops, text)
            .into_iter()
            .map(|(style, text)| StyledSegment {
                scopes: names.next(),
                ..StyledSegment::from_syntect(style, normalize_text(text))
            })
            .collect()
    }

    pub fn advance(&mut self, text: &str) {
        if let Ok(ops) = self.parse_state.parse_line(text, syntax_set()) {
            self.style(&ops, text);
        }
    }

    pub fn state(self) -> (HighlightState, ParseState) {
        (self.highlight_state, self.parse_state)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct StyledSegment {
    pub text: String,
    pub fg: SegmentColor,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    /// The TextMate scopes it sits in, outermost first and parted by spaces.
    /// Only after [`name_scopes`]. [`scopes_style`] gives the rest back in any
    /// theme.
    pub scopes: Option<Box<str>>,
}

impl StyledSegment {
    fn from_syntect(style: SynStyle, text: String) -> Self {
        Self {
            text,
            fg: SegmentColor::from_syntect(style.foreground),
            bold: style.font_style.contains(FontStyle::BOLD),
            italic: style.font_style.contains(FontStyle::ITALIC),
            underline: style.font_style.contains(FontStyle::UNDERLINE),
            scopes: None,
        }
    }

    /// {text} as highlighting would leave it, without the colors.
    pub fn plain(text: &str) -> Self {
        Self {
            text: normalize_text(text),
            fg: SegmentColor::Default,
            bold: false,
            italic: false,
            underline: false,
            scopes: None,
        }
    }
}

fn bounded_prefix(prefix: &str) -> &str {
    let start = prefix.len().saturating_sub(MAX_HIGHLIGHT_PREFIX_BYTES);
    if start == 0 || prefix.as_bytes()[start - 1] == b'\n' {
        return &prefix[start..];
    }
    // The byte cutoff may split UTF-8. A newline gives us both a character
    // boundary and a line start without parsing the discarded context.
    prefix.as_bytes()[start..]
        .iter()
        .position(|&byte| byte == b'\n')
        .map_or("", |newline| &prefix[start + newline + 1..])
}

/// `prefix` is the lines before `code`, with or without a trailing newline.
/// Only the nearest lines that fit in 16 KiB are parsed, so a comment or
/// string opened before them is missed.
pub fn highlight_code(lang: &str, code: &str, prefix: &str) -> Vec<Vec<StyledSegment>> {
    let mut hl = Highlighter::for_token(lang);
    for line in LinesWithEndings::from(bounded_prefix(prefix)) {
        // Syntaxes close a line comment on its `\n`. Without one, a comment
        // just above `code` would swallow the first line of `code` too.
        if line.ends_with('\n') {
            hl.advance(line);
        } else {
            hl.advance(&format!("{line}\n"));
        }
    }
    LinesWithEndings::from(code)
        .map(|raw| hl.highlight_line(raw))
        .collect()
}

/// Highlights a whole block, memoized on its content.
///
/// Highlighting is by far the most expensive part of a markdown render (syntect
/// burns ~270us of regex per line) and the result does not depend on terminal
/// width, so laying the same text out again after a resize should never pay for
/// it twice. Callers streaming a growing block stay on [`CodeHighlighter`]:
/// it is incremental, and would miss this cache on every token.
pub fn highlight_block(lang: &str, code: &str) -> BlockSegments {
    let key = BlockKey::new(lang, code);
    if let Some(hit) = cached_block(key) {
        return hit;
    }
    let segments: BlockSegments = Arc::new(highlight_code(lang, code, ""));
    BLOCK_CACHE
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key, Arc::clone(&segments), BLOCK_CACHE_MAX_BYTES);
    segments
}

/// What [`highlight_block`] would return without any work, for a thread that
/// must not wait for it.
pub fn highlighted_block(lang: &str, code: &str) -> Option<BlockSegments> {
    cached_block(BlockKey::new(lang, code))
}

fn cached_block(key: BlockKey) -> Option<BlockSegments> {
    BLOCK_CACHE
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(key)
}

pub fn highlight_lines_independent(lang: &str, code: &str) -> Vec<Vec<StyledSegment>> {
    let syntax = syntax_for_token(lang);
    LinesWithEndings::from(code)
        .map(|raw| Highlighter::for_syntax(syntax).highlight_line(raw))
        .collect()
}

pub fn highlight_ansi(lang: &str, code: &str, bg: SegmentColor) -> String {
    let bg_code = match bg {
        SegmentColor::Rgb((r, g, b)) => format!("\x1b[48;2;{r};{g};{b}m"),
        SegmentColor::Ansi(i) => format!("\x1b[48;5;{i}m"),
        SegmentColor::Default => "\x1b[49m".to_owned(),
    };
    let mut hl = Highlighter::for_token(lang);
    let mut out = String::new();
    for line in LinesWithEndings::from(code) {
        out.push_str(&bg_code);
        for seg in hl.highlight_line(line) {
            let bold = if seg.bold { "1;" } else { "" };
            match seg.fg {
                SegmentColor::Ansi(i) => {
                    let _ = write!(out, "\x1b[{bold}38;5;{i}m{}", seg.text);
                }
                SegmentColor::Default => {
                    let _ = write!(out, "\x1b[{bold}39m{}", seg.text);
                }
                SegmentColor::Rgb((r, g, b)) => {
                    let _ = write!(out, "\x1b[{bold}38;2;{r};{g};{b}m{}", seg.text);
                }
            }
        }
        out.push_str("\x1b[K\x1b[0m\n");
    }
    out
}

pub struct CodeHighlighter {
    start_parse: ParseState,
    start_highlight: HighlightState,
    checkpoint_parse: ParseState,
    checkpoint_highlight: HighlightState,
    completed_lines: usize,
    cached_segments: Vec<Vec<StyledSegment>>,
}

impl CodeHighlighter {
    pub fn new(lang: &str) -> Self {
        let syntax = syntax_for_token(lang);
        let t = theme();
        let highlighter = SynHighlighter::new(&t);
        let parse = ParseState::new(syntax);
        let highlight = HighlightState::new(&highlighter, ScopeStack::new());
        Self {
            start_parse: parse.clone(),
            start_highlight: highlight.clone(),
            checkpoint_parse: parse,
            checkpoint_highlight: highlight,
            completed_lines: 0,
            cached_segments: Vec::new(),
        }
    }

    fn set_or_push(&mut self, index: usize, segments: Vec<StyledSegment>) {
        if index < self.cached_segments.len() {
            self.cached_segments[index] = segments;
        } else {
            self.cached_segments.push(segments);
        }
    }

    pub fn update(&mut self, code: &str) -> &[Vec<StyledSegment>] {
        let raw_lines: Vec<&str> = LinesWithEndings::from(code).collect();
        let total = raw_lines.len();
        if total == 0 {
            self.cached_segments.clear();
            self.completed_lines = 0;
            return &[];
        }

        let new_completed = if code.ends_with('\n') {
            total
        } else {
            total - 1
        };

        // The input can shrink. Closing a fence drops the newline before it,
        // so a line that was complete turns back into the partial tail, and the
        // checkpoint already stands past it with no way back to an earlier one.
        // Replaying from the block's start is the cheap way out, and it happens
        // once per block.
        if new_completed < self.completed_lines {
            self.checkpoint_parse = self.start_parse.clone();
            self.checkpoint_highlight = self.start_highlight.clone();
            self.completed_lines = 0;
        }

        if new_completed > self.completed_lines {
            let mut hl = Highlighter::from_state(
                theme(),
                self.checkpoint_highlight.clone(),
                self.checkpoint_parse.clone(),
            );

            for raw in &raw_lines[self.completed_lines..new_completed] {
                self.set_or_push(self.completed_lines, hl.highlight_line(raw));
                self.completed_lines += 1;
            }

            let (hs, ps) = hl.state();
            self.checkpoint_parse = ps;
            self.checkpoint_highlight = hs;
        }

        let line_count = new_completed + usize::from(new_completed < total);
        self.cached_segments.truncate(line_count);

        if new_completed < total {
            let mut hl = Highlighter::from_state(
                theme(),
                self.checkpoint_highlight.clone(),
                self.checkpoint_parse.clone(),
            );
            self.set_or_push(new_completed, hl.highlight_line(raw_lines[new_completed]));
        }

        &self.cached_segments
    }
}

#[cfg(test)]
mod color_names {
    use super::{SegmentColor, ansi_color_index};
    use test_case::test_case;

    /// Every name in Helix's default palette, which we accept unchanged.
    /// https://docs.helix-editor.com/themes.html#color-palettes
    #[test_case("black", 0)]
    #[test_case("red", 1)]
    #[test_case("green", 2)]
    #[test_case("yellow", 3)]
    #[test_case("blue", 4)]
    #[test_case("magenta", 5)]
    #[test_case("cyan", 6)]
    #[test_case("gray", 7)]
    #[test_case("light-red", 9)]
    #[test_case("light-green", 10)]
    #[test_case("light-yellow", 11)]
    #[test_case("light-blue", 12)]
    #[test_case("light-magenta", 13)]
    #[test_case("light-cyan", 14)]
    #[test_case("light-gray", 8)]
    #[test_case("white", 15)]
    fn helix_palette_names_resolve(name: &str, index: u8) {
        assert_eq!(ansi_color_index(name), Some(index));
    }

    #[test_case("lightgray"; "missing separator")]
    #[test_case("LIGHT-GRAY"; "uppercase")]
    #[test_case("bright-red"; "bright is not a helix name")]
    #[test_case("grey"; "grey is not a helix name")]
    fn sloppy_spellings_are_rejected(name: &str) {
        assert_eq!(ansi_color_index(name), None);
    }

    /// Themes, syntax scopes and plugin spans all read the grammar through
    /// here, so the accepted spellings are pinned once at the source rather
    /// than at each of the three call sites.
    #[test_case("#fda331", SegmentColor::Rgb((0xfd, 0xa3, 0x31)); "lowercase hex")]
    #[test_case("#FDA331", SegmentColor::Rgb((0xfd, 0xa3, 0x31)); "uppercase hex")]
    #[test_case("light-blue", SegmentColor::Ansi(12); "helix name")]
    #[test_case("0", SegmentColor::Ansi(0); "first index")]
    #[test_case("255", SegmentColor::Ansi(255); "last index")]
    #[test_case("default", SegmentColor::Default; "terminal default")]
    fn accepted_spellings(input: &str, expected: SegmentColor) {
        assert_eq!(SegmentColor::parse(input), Some(expected));
    }

    #[test_case("+4"; "signed index")]
    #[test_case("-0"; "negative index")]
    #[test_case("256"; "index out of range")]
    #[test_case("ff0000"; "hex without a hash")]
    #[test_case("#fff"; "three digit hex")]
    #[test_case("#gggggg"; "hex with non hex digits")]
    #[test_case("#ff000000"; "eight digit hex")]
    #[test_case("lightgray"; "sloppy name")]
    #[test_case("LIGHT-GRAY"; "uppercase name")]
    #[test_case(""; "empty")]
    fn rejected_spellings(input: &str) {
        assert_eq!(SegmentColor::parse(input), None);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Mutex, MutexGuard};
    use std::thread;

    use super::*;
    use test_case::test_case;

    const BUDGETED_ENTRIES: usize = 32;
    const RUST: &str = "rust";
    const PYTHON: &str = "python";
    const OPENS_A_STRING: &str = "x = '''";
    const PREFIX_CODE: &str = "*/ let value = 1;";
    const RECENT_COMMENT: &str = "/* recent comment\n";

    /// The theme and the block cache are process globals. Nextest gives every
    /// test its own process, `cargo test` does not, so tests that swap the theme
    /// or read the cache take this first and cannot be tripped up by a sibling.
    fn exclusive_globals() -> MutexGuard<'static, ()> {
        static LOCK: Mutex<()> = Mutex::new(());
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn segments_text(segs: &[StyledSegment]) -> String {
        segs.iter().map(|s| s.text.as_str()).collect()
    }

    fn lines_text(lines: &[Vec<StyledSegment>]) -> Vec<String> {
        lines.iter().map(|l| segments_text(l)).collect()
    }

    /// A closing fence takes the newline before it, so the block's last line
    /// arrives complete and then turns back into the partial tail. Painting it
    /// from the checkpoint that already ate it opens the string twice, and the
    /// line keeps the string's color for the rest of the turn.
    #[test]
    fn the_last_line_of_a_block_keeps_its_colors_when_the_fence_closes() {
        warmup();
        let mut ch = CodeHighlighter::new(PYTHON);
        // The newline gives the line a trailing empty segment the fence takes
        // away again, so only the colors of the text itself are comparable.
        let colors = |lines: &[Vec<StyledSegment>]| {
            lines
                .iter()
                .flatten()
                .filter(|s| !s.text.is_empty())
                .map(|s| (s.text.clone(), s.fg))
                .collect::<Vec<_>>()
        };
        let while_streaming = colors(ch.update(&format!("{OPENS_A_STRING}\n")));
        assert_eq!(while_streaming, colors(ch.update(OPENS_A_STRING)));
    }

    #[test]
    fn highlight_code_line_handling() {
        warmup();
        let single = highlight_code("rust", "fn main() {}\n", "");
        assert_eq!(single.len(), 1);
        assert_eq!(segments_text(&single[0]), "fn main() {}");

        let no_newline = highlight_code("rust", "let x = 1;", "");
        assert_eq!(no_newline.len(), 1);
        assert_eq!(segments_text(&no_newline[0]), "let x = 1;");

        let trailing = highlight_code("rust", "let x = 1;\n\n\n", "");
        assert_eq!(trailing.len(), 3);
        assert_eq!(segments_text(&trailing[1]), "");
    }

    #[test_case("x", "\nnearby\n", "nearby\n"; "nearest_line_after_oversized_line")]
    #[test_case("x", "\none\ntwo\n", "one\ntwo\n"; "nearest_lines")]
    #[test_case("x", "", ""; "oversized_unterminated_line")]
    #[test_case("x", "\n", ""; "oversized_terminated_line")]
    #[test_case("é", "\nx\n", "x\n"; "cutoff_inside_utf8")]
    #[test_case("x", "\r\nnearby\r\n", "nearby\r\n"; "crlf_lines")]
    fn prefix_budget_keeps_nearest_complete_lines(padding: &str, tail: &str, expected: &str) {
        let prefix = format!("{}{tail}", padding.repeat(MAX_HIGHLIGHT_PREFIX_BYTES + 1));
        assert_eq!(bounded_prefix(&prefix), expected);
    }

    #[test_case(""; "unterminated")]
    #[test_case("\n"; "lf")]
    #[test_case("\r\n"; "crlf")]
    fn prefix_at_byte_limit_keeps_its_first_line(ending: &str) {
        let exact = format!(
            "{}{ending}",
            "x".repeat(MAX_HIGHLIGHT_PREFIX_BYTES - ending.len())
        );
        assert_eq!(bounded_prefix(&exact), exact);
        assert_eq!(bounded_prefix(&format!("discarded\n{exact}")), exact);
    }

    #[test_case(""; "discard_expired_context")]
    #[test_case(RECENT_COMMENT; "retain_nearby_context")]
    fn highlight_code_uses_only_the_bounded_prefix(recent: &str) {
        let _globals = exclusive_globals();
        let prefix = format!("/* {}\n{recent}", "x".repeat(MAX_HIGHLIGHT_PREFIX_BYTES));
        let expected = highlight_code(RUST, PREFIX_CODE, recent);
        assert_eq!(highlight_code(RUST, PREFIX_CODE, &prefix), expected);
        assert_ne!(
            highlight_code(RUST, PREFIX_CODE, RECENT_COMMENT),
            highlight_code(RUST, PREFIX_CODE, "")
        );
    }

    #[test_case(PYTHON, "# note"; "python")]
    #[test_case("js", "// note"; "javascript")]
    fn line_comment_ending_the_prefix_stays_on_its_line(lang: &str, comment: &str) {
        let _globals = exclusive_globals();
        let code = "x = 1\n";
        assert_eq!(
            highlight_code(lang, code, comment),
            highlight_code(lang, code, "")
        );
    }

    #[test]
    fn highlight_lines_independent_ignores_cross_line_state() {
        warmup();
        let context_line = "/* start of block comment\n";
        let target_line = "let x = 42;\n";
        let combined = format!("{context_line}{target_line}");

        let stateful = highlight_code("rust", &combined, "");
        let independent = highlight_lines_independent("rust", &combined);

        assert_eq!(
            stateful.len(),
            independent.len(),
            "both should produce the same number of lines"
        );
        assert_ne!(
            stateful[1], independent[1],
            "inside a block comment the stateful highlighter should parse \
             `let x = 42;` differently than a fresh independent highlighter"
        );
    }

    #[test]
    fn syntax_for_token_fallback() {
        warmup();
        let plain = syntax_set().find_syntax_plain_text();
        assert_eq!(
            syntax_for_token("nonexistent_language_xyz").name,
            plain.name
        );
    }

    #[test]
    fn set_theme_applies_without_panic() {
        let _globals = exclusive_globals();
        warmup();
        for _ in 0..3 {
            set_theme(Theme::default());
        }
        let mut hl = Highlighter::for_token("rust");
        assert!(!hl.highlight_line("let x = 1;\n").is_empty());
    }

    #[test]
    fn code_highlighter_streaming_consistency() {
        warmup();
        let full_code = "fn main() {\n    let x = 42;\n    println!(\"{}\", x);\n}\n";
        let full = highlight_code("rust", full_code, "");

        let mut ch = CodeHighlighter::new("rust");
        ch.update("fn main() {\n");
        ch.update("fn main() {\n    let x = 42;\n");
        let result = ch.update(full_code);

        assert_eq!(lines_text(&full), lines_text(result));
    }

    #[test]
    fn code_highlighter_partial_line() {
        warmup();
        let mut ch = CodeHighlighter::new("rust");

        ch.update("let x");
        let text1 = segments_text(&ch.update("let x")[0]);

        let text2 = segments_text(&ch.update("let x = 42")[0]);
        assert_ne!(
            text1, text2,
            "partial line should be re-highlighted as content changes"
        );
    }

    #[test]
    fn code_highlighter_shrinks() {
        warmup();
        let mut ch = CodeHighlighter::new("rust");
        ch.update("let a = 1;\nlet b = 2;\nlet c = 3;\n");
        let segs = ch.update("let a = 1;\n");
        assert_eq!(segs.len(), 1);
    }

    #[test]
    fn normalize_text_tabs_and_newlines() {
        assert_eq!(normalize_text("\t\t"), format!("{TAB_SPACES}{TAB_SPACES}"));
        assert_eq!(normalize_text("hello\n"), "hello");
        assert_eq!(normalize_text("a\tb"), format!("a{TAB_SPACES}b"));
        assert_eq!(normalize_text("hello world"), "hello world");
        assert_eq!(normalize_text(""), "");
    }

    #[test_case("test.rs" => "Rust"; "rust_extension")]
    #[test_case("test.py" => "Python"; "python_extension")]
    #[test_case("test.go" => "Go"; "go_extension")]
    #[test_case("Makefile" => "Makefile"; "makefile_no_ext")]
    fn syntax_for_path_resolves(path: &str) -> String {
        warmup();
        syntax_for_path(path).name.to_string()
    }

    #[test]
    fn syntax_for_path_unknown_falls_back() {
        warmup();
        let plain = syntax_set().find_syntax_plain_text();
        assert_eq!(syntax_for_path("file.totally_unknown_xyz").name, plain.name);
    }

    #[test]
    fn highlight_ansi_formatting() {
        warmup();
        let out = highlight_ansi(
            "rust",
            "let x = 1;\nlet y = 2;\n",
            SegmentColor::Rgb((30, 30, 30)),
        );
        let bg_count = out.matches("\x1b[48;2;30;30;30m").count();
        assert_eq!(bg_count, 2, "each line should get its own bg escape");
        assert!(out.ends_with("\x1b[K\x1b[0m\n"));
    }

    #[test]
    fn highlighter_advance_and_state_roundtrip() {
        warmup();
        let mut hl = Highlighter::for_token("rust");
        hl.advance("fn main() {\n");
        let (hs, ps) = hl.state();

        let mut from_state = Highlighter::from_state(theme(), hs, ps);
        let seg_from_state = from_state.highlight_line("    let x = 1;\n");

        let mut fresh = Highlighter::for_token("rust");
        fresh.advance("fn main() {\n");
        let seg_fresh = fresh.highlight_line("    let x = 1;\n");

        assert_eq!(seg_from_state, seg_fresh);
    }

    #[test_case(RUST, "fn main() {\n    let x = 1;\n}\n"; "rust_block")]
    #[test_case(RUST, ""; "empty_code")]
    #[test_case("totally_unknown_xyz", "!!! not a language !!!\n"; "unknown_language")]
    fn highlight_block_matches_an_uncached_highlight(lang: &str, code: &str) {
        let _globals = exclusive_globals();
        warmup();
        assert_eq!(*highlight_block(lang, code), highlight_code(lang, code, ""));
    }

    #[test]
    fn highlight_block_memoizes_per_language() {
        let _globals = exclusive_globals();
        warmup();
        const CODE: &str = "x = 1\n";
        let rust = highlight_block(RUST, CODE);
        assert!(
            Arc::ptr_eq(&rust, &highlight_block(RUST, CODE)),
            "the same block must hand back the same allocation"
        );
        assert!(
            !Arc::ptr_eq(&rust, &highlight_block("python", CODE)),
            "the language is part of the key"
        );
    }

    /// Hashing the language and the code into one stream would make
    /// `("rust", "x")` and `("rus", "tx")` the same key, and a false hit paints
    /// a block with another block's colors.
    #[test_case((RUST, "x"), ("rus", "tx"); "language_code_boundary")]
    #[test_case((RUST, "let a = 1;\n"), (RUST, "let b = 2;\n"); "equal_length_bodies")]
    fn distinct_blocks_get_distinct_keys(left: (&str, &str), right: (&str, &str)) {
        assert!(BlockKey::new(left.0, left.1) != BlockKey::new(right.0, right.1));
    }

    /// `set_theme` bumps the generation before clearing, so a highlight that
    /// started earlier and finishes after the clear lands under a key no later
    /// lookup can mint. Bumping after the clear would leave that insert
    /// reachable, serving the old palette until the next theme change.
    #[test]
    fn a_theme_change_orphans_the_blocks_highlighted_before_it() {
        const CODE: &str = "let themed = 1;\n";
        let _globals = exclusive_globals();
        warmup();
        let stale_key = BlockKey::new(RUST, CODE);
        highlight_block(RUST, CODE);

        set_theme(Theme::default());
        assert_eq!(
            BLOCK_CACHE.read().unwrap().bytes,
            0,
            "set_theme must clear the cache"
        );

        let racing = one_line();
        BLOCK_CACHE
            .write()
            .unwrap()
            .insert(stale_key, Arc::clone(&racing), BLOCK_CACHE_MAX_BYTES);
        assert!(
            !Arc::ptr_eq(&racing, &highlight_block(RUST, CODE)),
            "an insert under a key minted before the bump must be unreachable"
        );
    }

    fn block_of(lines: usize) -> BlockSegments {
        Arc::new(vec![vec![StyledSegment::plain("x")]; lines])
    }

    fn one_line() -> BlockSegments {
        block_of(1)
    }

    fn assert_bytes_match_entries(cache: &BlockCache) {
        assert_eq!(
            cache.bytes,
            cache
                .entries
                .values()
                .map(|(segs, _)| segments_bytes(segs))
                .sum::<usize>(),
            "the byte tally must track the entries it holds"
        );
    }

    /// A budget that fits exactly `BUDGETED_ENTRIES` of [`one_line`].
    fn tiny_budget() -> usize {
        segments_bytes(&one_line()) * BUDGETED_ENTRIES
    }

    /// Replays what a resize does: walk every block in order, over and over.
    /// Returns hits per pass.
    fn tiny_cache_scan(blocks: usize, passes: usize) -> (Vec<usize>, BlockCache) {
        let budget = tiny_budget();
        let mut cache = BlockCache::default();
        let mut hits = Vec::new();
        for _ in 0..passes {
            let mut pass_hits = 0;
            for i in 0..blocks {
                let key = BlockKey::new(RUST, &i.to_string());
                if cache.get(key).is_some() {
                    pass_hits += 1;
                } else {
                    cache.insert(key, one_line(), budget);
                }
            }
            hits.push(pass_hits);
        }
        (hits, cache)
    }

    /// Arbitrary eviction is the whole point: an LRU or a generational rotation
    /// would score a flat zero once the walk outgrows the budget. How far above
    /// zero we land is `HashMap` iteration order talking, so only the floor is
    /// ours to assert.
    #[test_case(BUDGETED_ENTRIES, BUDGETED_ENTRIES; "a_scan_that_fits_stays_fully_warm")]
    #[test_case(BUDGETED_ENTRIES * 4, 1; "a_scan_that_overflows_still_hits")]
    fn a_repeated_scan_keeps_hitting_within_budget(blocks: usize, min_hits: usize) {
        const PASSES: usize = 3;
        let (hits, cache) = tiny_cache_scan(blocks, PASSES);
        assert_eq!(hits[0], 0, "nothing is warm on the first pass");
        assert!(
            hits[1..].iter().all(|&pass| pass >= min_hits),
            "a scan of {blocks} blocks must keep serving at least {min_hits}, got {hits:?}"
        );
        assert!(cache.bytes <= tiny_budget(), "{} over budget", cache.bytes);
        assert_bytes_match_entries(&cache);
    }

    /// An entry too big for even an empty cache gets dropped, rather than spun
    /// through the eviction loop until the cache is empty and it still does not
    /// fit.
    #[test]
    fn block_cache_drops_an_entry_bigger_than_the_budget() {
        const OVERSIZED_LINES: usize = BUDGETED_ENTRIES + 1;
        let budget = tiny_budget();
        let mut cache = BlockCache::default();
        let resident = BlockKey::new(RUST, "resident");
        cache.insert(resident, one_line(), budget);
        let bytes_before = cache.bytes;

        cache.insert(
            BlockKey::new(RUST, "oversized"),
            block_of(OVERSIZED_LINES),
            budget,
        );

        assert!(
            cache.get(BlockKey::new(RUST, "oversized")).is_none(),
            "an entry over the whole budget must not be cached"
        );
        assert!(
            cache.get(resident).is_some(),
            "a rejected insert must not evict what already fits"
        );
        assert_eq!(cache.bytes, bytes_before);
    }

    /// Without the `remove` before the insert, the replaced value's bytes stay
    /// on the tally forever. A block streamed at growing lengths would then
    /// drift up to the budget and evict everything on every insert while
    /// holding almost nothing.
    #[test]
    fn reinserting_a_key_does_not_double_count_its_bytes() {
        const GROWN_LINES: usize = 4;
        let budget = tiny_budget();
        let mut cache = BlockCache::default();
        let key = BlockKey::new(RUST, "same");

        cache.insert(key, one_line(), budget);
        cache.insert(key, block_of(GROWN_LINES), budget);
        cache.insert(key, one_line(), budget);

        assert_eq!(cache.entries.len(), 1);
        assert_bytes_match_entries(&cache);
    }

    /// The eviction loop picks an arbitrary key, so inserting first would let it
    /// pick the incoming one and hand the caller a value the cache never holds.
    #[test]
    fn eviction_spares_the_entry_being_inserted() {
        let budget = tiny_budget();
        let mut cache = BlockCache::default();
        for i in 0..BUDGETED_ENTRIES {
            cache.insert(BlockKey::new(RUST, &i.to_string()), one_line(), budget);
        }
        assert_eq!(cache.bytes, budget, "the cache must start out exactly full");

        let incoming = BlockKey::new(RUST, "incoming");
        cache.insert(incoming, block_of(BUDGETED_ENTRIES), budget);

        assert!(
            cache.get(incoming).is_some(),
            "the entry that forced the eviction must survive it"
        );
        assert_eq!(cache.entries.len(), 1, "it takes the budget on its own");
        assert_bytes_match_entries(&cache);
    }

    /// `highlight_block` drops the read lock before taking the write lock, so a
    /// theme change can slip in between, and whatever comes back must still be
    /// an honest highlight of its own input. The theme swapped in here is the
    /// one already installed, so `highlight_code` stays a valid expectation
    /// while the generation churns underneath.
    #[test]
    fn concurrent_blocks_survive_a_theme_change() {
        const THREADS: usize = 4;
        const ITERATIONS: usize = 8;
        let _globals = exclusive_globals();
        warmup();

        thread::scope(|scope| {
            for _ in 0..THREADS {
                scope.spawn(|| {
                    for i in 0..ITERATIONS {
                        let code = format!("let v{i} = {i};\n");
                        assert_eq!(
                            *highlight_block(RUST, &code),
                            highlight_code(RUST, &code, "")
                        );
                    }
                });
            }
            scope.spawn(|| {
                for _ in 0..THREADS * ITERATIONS {
                    set_theme(Theme::default());
                }
            });
        });

        assert_bytes_match_entries(&BLOCK_CACHE.read().unwrap());
    }

    #[test_case("jsx", "js"; "jsx_alias")]
    #[test_case("Makefile", "mk"; "makefile_name")]
    #[test_case("GNUmakefile", "mk"; "gnumakefile_name")]
    #[test_case("Dockerfile", "dockerfile"; "dockerfile_name")]
    #[test_case("Containerfile", "dockerfile"; "containerfile_name")]
    #[test_case("BUILD", "bzl"; "bazel_build_name")]
    fn token_alias_resolves(alias: &str, canonical: &str) {
        warmup();
        let aliased = syntax_for_token(alias);
        let canonical_syntax = syntax_set().find_syntax_by_token(canonical).unwrap();
        assert_eq!(aliased.name, canonical_syntax.name);
    }

    #[test_case(ANSI_ALPHA_INDEX, SegmentColor::Ansi(9); "index marker")]
    #[test_case(ANSI_ALPHA_DEFAULT, SegmentColor::Default; "default marker")]
    #[test_case(0xFF, SegmentColor::Rgb((9, 2, 3)); "opaque rgb")]
    fn alpha_marker_decodes_to_segment_color(alpha: u8, expected: SegmentColor) {
        let c = syntect::highlighting::Color {
            r: 9,
            g: 2,
            b: 3,
            a: alpha,
        };
        assert_eq!(SegmentColor::from_syntect(c), expected);
    }

    #[test_case(SegmentColor::Rgb((9, 2, 3)); "rgb")]
    #[test_case(SegmentColor::Ansi(9); "palette index")]
    #[test_case(SegmentColor::Default; "terminal default")]
    fn segment_color_survives_a_syntect_roundtrip(color: SegmentColor) {
        assert_eq!(SegmentColor::from_syntect(color.to_syntect()), color);
    }

    #[test_case(SegmentColor::Ansi(4), "\x1b[48;5;4m"; "palette background")]
    #[test_case(SegmentColor::Default, "\x1b[49m"; "terminal default background")]
    fn highlight_ansi_keeps_non_rgb_backgrounds_symbolic(bg: SegmentColor, expected: &str) {
        warmup();
        let out = highlight_ansi("rust", "let x = 1;\n", bg);
        assert!(out.contains(expected), "{out:?}");
    }
}
