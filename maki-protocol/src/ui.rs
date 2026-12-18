use serde::{Deserialize, Serialize};
use serde_json::Value;
use strum::VariantNames;

use crate::ids::BufId;
use crate::open_enum::open_enum;

/// Plugin UI the host asks subscribers to show. WP16 fills in the rest of `UiAction`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", tag = "type", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum UiRequest {
    Flash {
        text: String,
    },
    #[serde(skip)]
    Unknown(Value),
}

/// A subscriber's input to plugin UI. WP16 fills in keys, input and replies.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, VariantNames)]
#[serde(remote = "Self", tag = "type", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum UiEvent {
    /// Closing a float closes it for every subscriber.
    Closed { buf: BufId },
    #[serde(skip)]
    Unknown(Value),
}

/// The plugin UI a subscriber can render. WP16 grows it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiSupport {
    pub floats: bool,
}

open_enum!(UiRequest, UiEvent);
