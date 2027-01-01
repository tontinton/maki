//! One conversation every codec's wire snapshot encodes, so the snapshots
//! differ only where the wire formats do.

use serde_json::{Value, json};

use crate::{ContentBlock, ImageMediaType, ImageSource, Message, Role};

pub(crate) const SYSTEM: &str = "sys";
pub(crate) const TOOL_USE_ID: &str = "toolu_1";
pub(crate) const TOOL_SEARCH: &str = "tool_search";
pub(crate) const LOADED_TOOL: &str = "srv__fetch";
pub(crate) const LINK_ON_THE_WIRE: &str =
    "which call an image came from is the transcript's alone, and no request changes for it";
const IMAGE_DATA: &str = "aGVsbG8=";

pub(crate) fn deferred(name: &str) -> Value {
    json!({
        "name": name,
        "description": "Fetch a URL",
        "input_schema": {
            "type": "object",
            "properties": {"url": {"type": "string"}},
            "required": ["url"]
        },
        "defer_loading": true
    })
}

/// One tool round: signed thinking, a tool search, and its result loading a
/// deferred tool.
pub(crate) fn tool_load_turn() -> Vec<Message> {
    vec![
        Message::user("go".into()),
        Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    thinking: "plan".into(),
                    signature: Some("sig".into()),
                    reasoning_id: None,
                    progress_update: false,
                },
                ContentBlock::tool_use(TOOL_USE_ID, TOOL_SEARCH, json!({})),
            ]
            .into(),
            ..Default::default()
        },
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: TOOL_USE_ID.into(),
                content: String::new(),
                is_error: false,
                loaded_tools: vec![LOADED_TOOL.into()],
            }]
            .into(),
            ..Default::default()
        },
    ]
}

/// A result with an image that names its call, or names none as images
/// stored before the link do.
pub(crate) fn image_result(tool_use_id: Option<&str>) -> Vec<Message> {
    vec![Message {
        role: Role::User,
        content: vec![
            ContentBlock::tool_result(TOOL_USE_ID, "[image]", false),
            ContentBlock::Image {
                source: ImageSource::new(ImageMediaType::Png, IMAGE_DATA.into()),
                tool_use_id: tool_use_id.map(str::to_owned),
            },
        ]
        .into(),
        ..Default::default()
    }]
}

pub(crate) fn tools() -> Value {
    json!([
        {
            "name": "read",
            "description": "Read a file",
            "input_schema": {
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "required": ["path"]
            }
        },
        deferred(LOADED_TOOL)
    ])
}
