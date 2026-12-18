//! Serde for protocol enums that an older peer can still read.
//!
//! A tag this build does not know decodes to `Unknown(Value)` and encodes
//! back unchanged, so a relay can pass on what it does not understand.
//!
//! An enum opts in with `#[serde(remote = "Self")]`, which turns the derive
//! into plain functions that the impls below wrap. It also derives
//! `strum::VariantNames` with the same `rename_all`, to tell known tags from
//! new ones, and has one `#[serde(skip)] Unknown(Value)` variant. Enums with
//! data must be tagged with `"type"`, because that is the field `tag` reads.
//!
//! A known tag with a bad body is still an error. `ContentBlock` would keep
//! it as `Unknown`, but a protocol peer that sends one is broken, and hiding
//! that would turn a bug into silence.

use serde_json::Value;

pub const TAG: &str = "type";
/// `VariantNames` lists `Unknown` under this name, but serde skips it. So a
/// peer that sends it as a tag gets `Unknown` back, like any new tag.
pub const UNKNOWN: &str = "unknown";

pub fn tag(raw: &Value) -> Option<&str> {
    raw.as_str().or_else(|| raw.get(TAG)?.as_str())
}

pub fn is_known(raw: &Value, variants: &[&str]) -> bool {
    tag(raw).is_some_and(|tag| tag != UNKNOWN && variants.contains(&tag))
}

macro_rules! open_enum {
    ($($name:ident),+ $(,)?) => {$(
        impl<'de> ::serde::Deserialize<'de> for $name {
            fn deserialize<D: ::serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let raw = <::serde_json::Value as ::serde::Deserialize>::deserialize(deserializer)?;
                if $crate::open_enum::is_known(&raw, <Self as ::strum::VariantNames>::VARIANTS) {
                    Self::deserialize(&raw).map_err(<D::Error as ::serde::de::Error>::custom)
                } else {
                    Ok(Self::Unknown(raw))
                }
            }
        }

        impl ::serde::Serialize for $name {
            fn serialize<S: ::serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                match self {
                    Self::Unknown(raw) => ::serde::Serialize::serialize(raw, serializer),
                    known => Self::serialize(known, serializer),
                }
            }
        }
    )+};
}

pub(crate) use open_enum;
