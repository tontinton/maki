//! Styled text on the wire, as tool bodies and headers carry it. The client
//! draws it in its own theme and lays out what needs a width.

use std::ops::Not;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use strum::VariantNames;

use crate::open_enum::open_enum;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StyledLine {
    pub spans: Vec<StyledSpan>,
    /// What the client lays out from here for its own screen. Without it, or
    /// for one the client cannot name, the line is drawn as it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout: Option<LineLayout>,
}

/// The part of a body that needs a width, which only the client that draws it
/// has. It counts lines, so it holds wherever a plugin moves them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", tag = "type", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum LineLayout {
    /// This line and those below it, `lines` in all, are the source of one
    /// markdown document. The last span of each is source. What stands before
    /// it on the first line goes ahead of the first row drawn, and every other
    /// row is indented as far.
    Markdown {
        lines: u32,
        /// Columns the document takes at most.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_width: Option<u32>,
    },
    /// Of what the `lines` above this one draw, at most `max_lines` show. This
    /// line stands for the rest: its spans go ahead of a note that counts it.
    Fold {
        lines: u32,
        max_lines: u32,
        /// What `max_lines` becomes once somebody opens the fold, which then
        /// shows the first lines. `None` for one that opens no further, so its
        /// note offers no click.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        open_lines: Option<u32>,
        /// The last lines show, below the note, instead of the first ones.
        #[serde(default, skip_serializing_if = "Not::not")]
        tail: bool,
        /// Lines the plugin had no room to keep. The note counts them too.
        #[serde(default, skip_serializing_if = "is_zero")]
        dropped: u32,
    },
    /// One row of the screen. The last `tail` spans always show, and what
    /// stands before them is cut with an ellipsis if it does not fit.
    Row {
        tail: u32,
        /// The tail sits at the right edge, or else right behind the rest.
        #[serde(default, skip_serializing_if = "Not::not")]
        flush: bool,
    },
    #[serde(skip)]
    Unknown(Value),
}

fn is_zero(count: &u32) -> bool {
    *count == 0
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StyledSpan {
    pub text: String,
    pub style: SpanStyle,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", tag = "type", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum SpanStyle {
    Default,
    /// A theme style, like `keyword`.
    Named {
        name: String,
    },
    Inline {
        fg: Option<SpanColor>,
        bg: Option<SpanColor>,
        bold: bool,
        italic: bool,
        underline: bool,
        dim: bool,
        strikethrough: bool,
        reversed: bool,
    },
    #[serde(skip)]
    Unknown(Value),
}

/// `Ansi` and `Terminal` stay symbolic up to the client's renderer, so the
/// user's palette decides what they look like.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", tag = "type", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum SpanColor {
    Rgb {
        r: u8,
        g: u8,
        b: u8,
    },
    Ansi {
        index: u8,
    },
    Terminal,
    #[serde(skip)]
    Unknown(Value),
}

open_enum!(LineLayout, SpanStyle, SpanColor);
