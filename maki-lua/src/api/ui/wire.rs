//! Plugin UI in its wire shape: who a request goes to, and the conversions
//! between the host's buffers and float configs and `maki_protocol`'s.

use std::ops::Range;

use maki_agent::command::COMMAND_PREFIX;
use maki_agent::types::{DefaultColor, InlineStyle, SpanColor};
use maki_agent::{LineLayout, SnapshotLine, SnapshotSpan, SpanStyle};
use maki_protocol::{
    BufId, CommandInfo, FloatAnchor, FloatBorder, FloatOptions, FloatPatch, FloatSize, FloatSplit,
    Hint, KeyHint, Keymap, Segment, SessionId, StyledLine, StyledSpan, SubscriptionId,
    TitlePos as WireTitlePos, UiRequest,
};
use maki_protocol::{LineLayout as WireLayout, SpanColor as WireColor, SpanStyle as WireStyle};
use maki_storage::id::MakiId;

use crate::api::keymap::KeymapSnapshot;
use crate::api::util::command::{
    Anchor, Border, Dimension, FloatConfig, FloatConfigPatch, HintSnapshot, LuaCommandSnapshot,
    Split, TitlePos,
};
use crate::key::Key;
use crate::runtime::Lineage;

/// Who a request goes to. UI made for a client's keystroke, command or reply
/// goes to that client alone. UI with no client behind it goes to everyone.
#[derive(Debug, Clone, PartialEq)]
pub enum UiTarget {
    Client(SubscriptionId),
    Every,
}

impl UiTarget {
    pub(crate) fn of(lineage: &Lineage) -> Self {
        Self::from(lineage.client.clone())
    }

    pub fn reaches(&self, client: &SubscriptionId) -> bool {
        match self {
            Self::Client(target) => target == client,
            Self::Every => true,
        }
    }

    /// Whether {client} may answer for this target. `None` is a client with
    /// no subscription id (the in-process TUI until it gets one), and only UI
    /// meant for everyone reaches it.
    pub(crate) fn heard_from(&self, client: Option<&SubscriptionId>) -> bool {
        client.map_or(*self == Self::Every, |client| self.reaches(client))
    }
}

/// `None` is UI no client asked for, which every client gets.
impl From<Option<SubscriptionId>> for UiTarget {
    fn from(client: Option<SubscriptionId>) -> Self {
        client.map_or(Self::Every, Self::Client)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Routed {
    pub to: UiTarget,
    pub request: UiRequest,
}

pub(crate) fn session_id(id: MakiId) -> SessionId {
    SessionId(id.to_string())
}

/// The plugins' lists in wire shape. They are session state a client folds
/// from `SessionEvent::Keymaps`, `Hints` and `Commands`, which the session
/// host publishes into each session's log (decision 23).
impl HintSnapshot {
    pub fn wire_hints(&self) -> Vec<Hint> {
        self.entries
            .iter()
            .map(|entry| Hint {
                plugin: entry.plugin.to_string(),
                session: entry.session.map(session_id),
                keys: wire_footer(&entry.spans),
            })
            .collect()
    }

    pub fn wire_segments(&self) -> Vec<Segment> {
        self.segments
            .iter()
            .map(|segment| Segment {
                plugin: segment.plugin.to_string(),
                id: segment.id.clone(),
                session: segment.session.map(session_id),
                text: segment.text.clone(),
                style: segment.style.clone(),
            })
            .collect()
    }
}

impl KeymapSnapshot {
    pub fn wire_keymaps(&self) -> Vec<Keymap> {
        self.entries
            .iter()
            .map(|entry| Keymap {
                id: entry.id,
                key: entry.key.notation(),
                mode: entry.mode.letter().to_owned(),
                buf: entry.buf(),
                plugin: entry.plugin.to_string(),
                desc: entry.desc.clone(),
            })
            .collect()
    }
}

/// Named as the catalog names every command, after the `/`.
impl LuaCommandSnapshot {
    pub fn wire_commands(&self) -> Vec<CommandInfo> {
        self.commands
            .iter()
            .map(|command| CommandInfo {
                name: command
                    .name
                    .strip_prefix(COMMAND_PREFIX)
                    .unwrap_or(&command.name)
                    .to_owned(),
                description: command.description.to_string(),
                hint: None,
                plugin: Some(command.plugin.to_string()),
                max_args: Some(wire_count(command.max_args)),
            })
            .collect()
    }
}

/// The smallest `BufLines` that turns {old} into {new}. The lines both
/// start and end with stay. `None` when nothing changed.
pub(crate) fn lines_patch(
    buf: BufId,
    old: &[SnapshotLine],
    new: &[SnapshotLine],
) -> Option<UiRequest> {
    let (gone, added) = changed_lines(old, new, 0);
    if gone.is_empty() && added.is_empty() {
        return None;
    }
    Some(UiRequest::BufLines {
        buf,
        start: wire_count(gone.start),
        end: wire_count(gone.end),
        lines: new[added].iter().map(styled_line).collect(),
    })
}

/// The lines of {old} that make way for lines of {new}, and those lines. Both
/// start at the first line that differs, and are empty when none does. The
/// caller knows the first {same} lines to be equal, so they are not compared.
pub fn changed_lines(
    old: &[SnapshotLine],
    new: &[SnapshotLine],
    same: usize,
) -> (Range<usize>, Range<usize>) {
    let same = same.min(old.len()).min(new.len());
    let equal = |(a, b): &(&SnapshotLine, &SnapshotLine)| a == b;
    let start = same
        + old[same..]
            .iter()
            .zip(&new[same..])
            .take_while(equal)
            .count();
    let kept = old[start..]
        .iter()
        .rev()
        .zip(new[start..].iter().rev())
        .take_while(equal)
        .count();
    (start..old.len() - kept, start..new.len() - kept)
}

pub(crate) fn wire_count(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

pub fn styled_line(line: &SnapshotLine) -> StyledLine {
    StyledLine {
        spans: line
            .spans
            .iter()
            .map(|span| StyledSpan {
                text: span.text.clone(),
                style: wire_style(&span.style),
            })
            .collect(),
        layout: line.layout.as_ref().map(wire_layout),
    }
}

fn wire_layout(layout: &LineLayout) -> WireLayout {
    match *layout {
        LineLayout::Markdown { lines, max_width } => WireLayout::Markdown {
            lines: wire_count(lines),
            max_width: max_width.map(u32::from),
        },
        LineLayout::Fold {
            lines,
            max_lines,
            open_lines,
            tail,
            dropped,
        } => WireLayout::Fold {
            lines: wire_count(lines),
            max_lines: wire_count(max_lines),
            open_lines: open_lines.map(wire_count),
            tail,
            dropped: wire_count(dropped),
        },
    }
}

fn wire_style(style: &SpanStyle) -> WireStyle {
    match style {
        SpanStyle::Default => WireStyle::Default,
        SpanStyle::Named(name) => WireStyle::Named { name: name.clone() },
        SpanStyle::Inline(inline) => WireStyle::Inline {
            fg: inline.fg.map(wire_color),
            bg: inline.bg.map(wire_color),
            bold: inline.bold,
            italic: inline.italic,
            underline: inline.underline,
            dim: inline.dim,
            strikethrough: inline.strikethrough,
            reversed: inline.reversed,
        },
    }
}

fn wire_color(color: SpanColor) -> WireColor {
    match color {
        SpanColor::Rgb((r, g, b)) => WireColor::Rgb { r, g, b },
        SpanColor::Ansi(index) => WireColor::Ansi { index },
        SpanColor::Default(_) => WireColor::Terminal,
    }
}

/// A style or layout this build cannot name draws as plain text, so the words
/// still show.
pub fn snapshot_line(line: StyledLine) -> SnapshotLine {
    SnapshotLine {
        spans: line
            .spans
            .into_iter()
            .map(|span| SnapshotSpan {
                text: span.text,
                style: local_style(span.style),
            })
            .collect(),
        layout: line.layout.and_then(local_layout),
    }
}

fn local_layout(layout: WireLayout) -> Option<LineLayout> {
    Some(match layout {
        WireLayout::Markdown { lines, max_width } => LineLayout::Markdown {
            lines: lines as usize,
            max_width: max_width.map(|cols| u16::try_from(cols).unwrap_or(u16::MAX)),
        },
        WireLayout::Fold {
            lines,
            max_lines,
            open_lines,
            tail,
            dropped,
        } => LineLayout::Fold {
            lines: lines as usize,
            max_lines: max_lines as usize,
            open_lines: open_lines.map(|lines| lines as usize),
            tail,
            dropped: dropped as usize,
        },
        WireLayout::Unknown(_) => return None,
    })
}

fn local_style(style: WireStyle) -> SpanStyle {
    match style {
        WireStyle::Named { name } => SpanStyle::Named(name),
        WireStyle::Inline {
            fg,
            bg,
            bold,
            italic,
            underline,
            dim,
            strikethrough,
            reversed,
        } => SpanStyle::Inline(InlineStyle {
            fg: fg.and_then(local_color),
            bg: bg.and_then(local_color),
            bold,
            italic,
            underline,
            dim,
            strikethrough,
            reversed,
        }),
        WireStyle::Default | WireStyle::Unknown(_) => SpanStyle::Default,
    }
}

fn local_color(color: WireColor) -> Option<SpanColor> {
    Some(match color {
        WireColor::Rgb { r, g, b } => SpanColor::Rgb((r, g, b)),
        WireColor::Ansi { index } => SpanColor::Ansi(index),
        WireColor::Terminal => SpanColor::Default(DefaultColor::Default),
        WireColor::Unknown(_) => return None,
    })
}

pub(crate) fn float_options(config: &FloatConfig) -> FloatOptions {
    FloatOptions {
        width: wire_size(config.width),
        height: wire_size(config.height),
        row: config.row,
        col: config.col,
        anchor: wire_anchor(config.anchor),
        border: wire_border(config.border),
        title: config.title.clone(),
        title_pos: wire_title_pos(config.title_pos),
        footer: wire_footer(&config.footer),
        zindex: config.zindex,
        cursor_line: config.cursor_line,
        reserved_top: wire_count(config.reserved_top),
        reserved_bottom: wire_count(config.reserved_bottom),
        split: wire_split(config.split),
        order: config.order,
        visible: config.visible,
        needs_input: config.needs_input,
        stack: config.stack,
        keys: config.keys.iter().map(Key::notation).collect(),
    }
}

/// Lua cannot ask to clear `row` or `col`, so a patch only ever sets them.
pub(crate) fn float_patch(patch: FloatConfigPatch) -> FloatPatch {
    FloatPatch {
        width: patch.width.map(wire_size),
        height: patch.height.map(wire_size),
        row: patch.row.flatten(),
        col: patch.col.flatten(),
        anchor: patch.anchor.map(wire_anchor),
        border: patch.border.map(wire_border),
        title: patch.title,
        title_pos: patch.title_pos.map(wire_title_pos),
        footer: patch.footer.as_deref().map(wire_footer),
        zindex: patch.zindex,
        cursor_line: patch.cursor_line,
        reserved_top: patch.reserved_top.map(wire_count),
        reserved_bottom: patch.reserved_bottom.map(wire_count),
        split: patch.split.map(wire_split),
        order: patch.order,
        visible: patch.visible,
        needs_input: patch.needs_input,
    }
}

/// A value this build cannot name falls back to the default Lua gets for a
/// misspelt one, so an older client still shows the float.
pub(crate) fn float_config(options: FloatOptions) -> FloatConfig {
    let defaults = FloatConfig::default();
    FloatConfig {
        width: local_size(options.width, defaults.width),
        height: local_size(options.height, defaults.height),
        row: options.row,
        col: options.col,
        anchor: local_anchor(options.anchor),
        border: local_border(options.border),
        title: options.title,
        title_pos: local_title_pos(options.title_pos),
        footer: local_footer(options.footer),
        zindex: options.zindex,
        cursor_line: options.cursor_line,
        reserved_top: options.reserved_top as usize,
        reserved_bottom: options.reserved_bottom as usize,
        split: local_split(options.split),
        order: options.order,
        visible: options.visible,
        needs_input: options.needs_input,
        stack: options.stack,
        keys: options
            .keys
            .iter()
            .filter_map(|key| Key::parse(key).ok())
            .collect(),
    }
}

pub(crate) fn config_patch(patch: FloatPatch) -> FloatConfigPatch {
    let defaults = FloatConfig::default();
    FloatConfigPatch {
        width: patch.width.map(|size| local_size(size, defaults.width)),
        height: patch.height.map(|size| local_size(size, defaults.height)),
        row: patch.row.map(Some),
        col: patch.col.map(Some),
        anchor: patch.anchor.map(local_anchor),
        border: patch.border.map(local_border),
        title: patch.title,
        title_pos: patch.title_pos.map(local_title_pos),
        footer: patch.footer.map(local_footer),
        zindex: patch.zindex,
        cursor_line: patch.cursor_line,
        reserved_top: patch.reserved_top.map(|rows| rows as usize),
        reserved_bottom: patch.reserved_bottom.map(|rows| rows as usize),
        split: patch.split.map(local_split),
        order: patch.order,
        visible: patch.visible,
        needs_input: patch.needs_input,
    }
}

fn wire_footer(footer: &[(String, String)]) -> Vec<KeyHint> {
    footer
        .iter()
        .map(|(key, label)| KeyHint {
            key: key.clone(),
            label: label.clone(),
        })
        .collect()
}

fn local_footer(footer: Vec<KeyHint>) -> Vec<(String, String)> {
    footer
        .into_iter()
        .map(|hint| (hint.key, hint.label))
        .collect()
}

fn wire_size(size: Dimension) -> FloatSize {
    match size {
        Dimension::Abs(n) => FloatSize::Cells { n },
        Dimension::Percent(n) => FloatSize::Percent { n },
    }
}

fn local_size(size: FloatSize, default: Dimension) -> Dimension {
    match size {
        FloatSize::Cells { n } => Dimension::Abs(n),
        FloatSize::Percent { n } => Dimension::Percent(n),
        FloatSize::Unknown(_) => default,
    }
}

fn wire_anchor(anchor: Anchor) -> FloatAnchor {
    match anchor {
        Anchor::NW => FloatAnchor::Nw,
        Anchor::NE => FloatAnchor::Ne,
        Anchor::SW => FloatAnchor::Sw,
        Anchor::SE => FloatAnchor::Se,
        Anchor::InputCaret => FloatAnchor::InputCaret,
    }
}

fn local_anchor(anchor: FloatAnchor) -> Anchor {
    match anchor {
        FloatAnchor::Ne => Anchor::NE,
        FloatAnchor::Sw => Anchor::SW,
        FloatAnchor::Se => Anchor::SE,
        FloatAnchor::InputCaret => Anchor::InputCaret,
        FloatAnchor::Nw | FloatAnchor::Unknown(_) => Anchor::NW,
    }
}

fn wire_border(border: Border) -> FloatBorder {
    match border {
        Border::None => FloatBorder::None,
        Border::Single => FloatBorder::Single,
        Border::Double => FloatBorder::Double,
        Border::Rounded => FloatBorder::Rounded,
    }
}

fn local_border(border: FloatBorder) -> Border {
    match border {
        FloatBorder::None => Border::None,
        FloatBorder::Single => Border::Single,
        FloatBorder::Double => Border::Double,
        FloatBorder::Rounded | FloatBorder::Unknown(_) => Border::Rounded,
    }
}

fn wire_split(split: Split) -> FloatSplit {
    match split {
        Split::None => FloatSplit::None,
        Split::Above => FloatSplit::Above,
        Split::Below => FloatSplit::Below,
        Split::Left => FloatSplit::Left,
        Split::Right => FloatSplit::Right,
        Split::Panel => FloatSplit::Panel,
    }
}

fn local_split(split: FloatSplit) -> Split {
    match split {
        FloatSplit::Above => Split::Above,
        FloatSplit::Below => Split::Below,
        FloatSplit::Left => Split::Left,
        FloatSplit::Right => Split::Right,
        FloatSplit::Panel => Split::Panel,
        FloatSplit::None | FloatSplit::Unknown(_) => Split::None,
    }
}

fn wire_title_pos(pos: TitlePos) -> WireTitlePos {
    match pos {
        TitlePos::Left => WireTitlePos::Left,
        TitlePos::Center => WireTitlePos::Center,
        TitlePos::Right => WireTitlePos::Right,
    }
}

fn local_title_pos(pos: WireTitlePos) -> TitlePos {
    match pos {
        WireTitlePos::Center => TitlePos::Center,
        WireTitlePos::Right => TitlePos::Right,
        WireTitlePos::Left | WireTitlePos::Unknown(_) => TitlePos::Left,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use test_case::test_case;

    use super::*;

    const CLIENT_A: &str = "s-a";
    const CLIENT_B: &str = "s-b";

    fn line(text: &str) -> SnapshotLine {
        SnapshotLine::plain(text.into())
    }

    fn lines(texts: &[&str]) -> Vec<SnapshotLine> {
        texts.iter().copied().map(line).collect()
    }

    fn client(id: &str) -> SubscriptionId {
        SubscriptionId(id.into())
    }

    #[test_case(Some(CLIENT_A), CLIENT_A, true  ; "caused_by_a_reaches_a")]
    #[test_case(Some(CLIENT_A), CLIENT_B, false ; "caused_by_a_skips_b")]
    #[test_case(None,           CLIENT_B, true  ; "autonomous_reaches_everyone")]
    fn ui_goes_to_the_client_that_caused_it(cause: Option<&str>, to: &str, reached: bool) {
        let lineage = Lineage {
            client: cause.map(client),
            ..Lineage::default()
        };
        assert_eq!(UiTarget::of(&lineage).reaches(&client(to)), reached);
    }

    #[test_case(Some(CLIENT_A), Some(CLIENT_A), true  ; "asked_client_answers")]
    #[test_case(Some(CLIENT_A), Some(CLIENT_B), false ; "other_client_cannot")]
    #[test_case(Some(CLIENT_A), None,           false ; "idless_client_cannot")]
    #[test_case(None,           Some(CLIENT_B), true  ; "anyone_answers_autonomous")]
    #[test_case(None,           None,           true  ; "idless_answers_autonomous")]
    fn only_the_client_asked_answers(asked: Option<&str>, from: Option<&str>, heard: bool) {
        let target = UiTarget::from(asked.map(client));
        assert_eq!(target.heard_from(from.map(client).as_ref()), heard);
    }

    #[test_case(&["a", "b"], &["a", "b"], None                        ; "unchanged")]
    #[test_case(&["a"],      &["a", "b"], Some((1, 1, vec!["b"]))     ; "append")]
    #[test_case(&["a", "b", "c"], &["a", "x", "c"], Some((1, 2, vec!["x"])) ; "middle_rewrite")]
    #[test_case(&["a", "b"], &[],         Some((0, 2, vec![]))        ; "cleared")]
    #[test_case(&["a", "a"], &["a"],      Some((1, 2, vec![]))        ; "repeated_lines_shrink_once")]
    #[test_case(&["a", "b", "c", "d"], &["a", "x", "y", "d", "e"], Some((1, 4, vec!["x", "y", "d", "e"])) ; "two_runs_in_one_patch")]
    fn lines_patch_sends_only_what_changed(
        old: &[&str],
        new: &[&str],
        expected: Option<(u32, u32, Vec<&str>)>,
    ) {
        let buf = BufId(1);
        let patch = lines_patch(buf, &lines(old), &lines(new));
        let expected = expected.map(|(start, end, texts)| UiRequest::BufLines {
            buf,
            start,
            end,
            lines: texts.iter().map(|text| styled_line(&line(text))).collect(),
        });
        assert_eq!(patch, expected);

        if let Some(UiRequest::BufLines {
            start,
            end,
            lines: changed,
            ..
        }) = patch
        {
            let mut applied = lines(old);
            applied.splice(
                start as usize..end as usize,
                changed.into_iter().map(snapshot_line),
            );
            assert_eq!(applied, lines(new), "the patch turns old into new");
        }
    }

    #[test_case(None ; "as_it_is")]
    #[test_case(Some(LineLayout::Markdown { lines: 3, max_width: Some(80) }) ; "markdown")]
    #[test_case(Some(LineLayout::Fold { lines: 3, max_lines: 2, open_lines: Some(9), tail: true, dropped: 4 }) ; "fold")]
    fn styled_lines_survive_the_wire(layout: Option<LineLayout>) {
        let line = SnapshotLine {
            spans: vec![
                SnapshotSpan {
                    text: "fn".into(),
                    style: SpanStyle::Named("keyword".into()),
                },
                SnapshotSpan {
                    text: " main".into(),
                    style: SpanStyle::Inline(InlineStyle {
                        fg: Some(SpanColor::Rgb((1, 2, 3))),
                        bg: Some(SpanColor::Default(DefaultColor::Default)),
                        bold: true,
                        ..InlineStyle::default()
                    }),
                },
            ],
            layout,
        };
        assert_eq!(snapshot_line(styled_line(&line)), line);
    }

    #[test]
    fn a_style_from_a_newer_host_draws_plain() {
        let line = StyledLine {
            spans: vec![StyledSpan {
                text: "x".into(),
                style: WireStyle::Unknown(json!({ "type": "_sh.maki/sparkle" })),
            }],
            layout: Some(WireLayout::Unknown(json!({ "type": "_sh.maki/ruby" }))),
        };
        assert_eq!(snapshot_line(line), SnapshotLine::plain("x".into()));
    }

    #[test]
    fn float_config_survives_the_wire() {
        let config = FloatConfig {
            width: Dimension::Abs(40),
            anchor: Anchor::InputCaret,
            border: Border::Double,
            split: Split::Panel,
            title_pos: TitlePos::Right,
            footer: vec![("q".into(), "quit".into())],
            keys: vec![Key::parse("<Tab>").unwrap()],
            reserved_top: 2,
            ..FloatConfig::default()
        };
        assert_eq!(float_config(float_options(&config)), config);
    }

    #[test]
    fn a_float_patch_survives_the_wire() {
        let patch = FloatConfigPatch {
            title: Some("t".into()),
            row: Some(Some(-2)),
            height: Some(Dimension::Percent(30)),
            visible: Some(false),
            ..FloatConfigPatch::default()
        };
        assert_eq!(config_patch(float_patch(patch.clone())), patch);
    }
}
