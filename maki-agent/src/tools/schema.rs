//! Each tool has one `ParamSchema` that drives both the JSON Schema sent to the
//! LLM and the validator that checks its response. One source of truth keeps
//! them from drifting. A few keys (`alias`, `value_alias`, `accept_single`,
//! `hint`) deliberately widen the validator past the advertised schema, so a
//! model that sends the right thing in the wrong shape avoids a round trip.
//!
//! Validation errors are our own types with a single `Display` impl so the
//! model never sees a raw serde message we did not write.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::fmt::{self, Display, Formatter, Write};
use std::slice;
use std::sync::{LazyLock, Mutex};

use serde_json::{Value, json};
use tracing::warn;

pub(crate) const PARAM_PREVIEW_MAX: usize = 120;

const PREVIEW_SUFFIX: &str = "...";
const JSON_ENCODED_ARRAY_HINT: &str = "Pass a JSON array, not a JSON-encoded string.";
const JSON_ENCODED_OBJECT_HINT: &str = "Pass a JSON object, not a JSON-encoded string.";
const ARRAY_MISSING_ITEMS: &str = "array schema missing items";
/// Beyond this many, a missing-parameter error says how many were left out.
const UNKNOWN_KEYS_MAX: usize = 3;
/// Keywords that hold a schema or a list of schemas.
const SUBSCHEMA_KEYS: &[&str] = &[
    "items",
    "additionalProperties",
    "anyOf",
    "oneOf",
    "allOf",
    "not",
];
/// Keywords that hold schemas by name.
const SUBSCHEMA_MAP_KEYS: &[&str] = &["properties", "$defs", "definitions"];

/// Keyed by the schema's JSON text, not `Value` equality, which ignores key
/// order, so a hit always hands the model the property order the plugin wrote.
static SCHEMAS: LazyLock<Mutex<HashMap<String, &'static ParamSchema>>> =
    LazyLock::new(Mutex::default);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamKind {
    Null,
    Bool,
    Integer,
    Number,
    String,
    Array,
    Object,
}

impl ParamKind {
    pub(crate) fn of(v: &Value) -> Self {
        match v {
            Value::Null => Self::Null,
            Value::Bool(_) => Self::Bool,
            Value::Number(n) if n.is_i64() || n.is_u64() => Self::Integer,
            Value::Number(_) => Self::Number,
            Value::String(_) => Self::String,
            Value::Array(_) => Self::Array,
            Value::Object(_) => Self::Object,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::Bool => "boolean",
            Self::Integer => "integer",
            Self::Number => "number",
            Self::String => "string",
            Self::Array => "array",
            Self::Object => "object",
        }
    }
}

impl Display for ParamKind {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// `(name, schema, required, aliases, hint)`, where the hint is guidance for
/// the model when this required property is missing.
pub(crate) type Property = (
    &'static str,
    &'static ParamSchema,
    bool,
    &'static [&'static str],
    &'static str,
);

#[derive(Debug)]
pub enum ParamSchema {
    Primitive {
        kind: ParamKind,
        description: &'static str,
    },
    Enum {
        variants: &'static [&'static str],
        /// Synonym to variant. The model never sees these, so a schema can
        /// take what models say without inviting it.
        aliases: &'static [(&'static str, &'static str)],
        /// Guidance for the model when the value is not a variant.
        hint: &'static str,
        description: &'static str,
    },
    Array {
        items: &'static ParamSchema,
        /// Accept the item itself where the array should be, including at the
        /// parent level when this property is the one that is missing.
        accept_single: bool,
        description: &'static str,
    },
    Object {
        properties: &'static [Property],
        description: &'static str,
    },
    /// `{"type": "object"}` with no `properties`: any object, keys kept as
    /// they come. Unlike `Any`, the model sees the type and a stringified
    /// object still gets decoded.
    OpenObject {
        description: &'static str,
    },
    Any {
        description: &'static str,
    },
}

pub fn to_json_schema(s: &ParamSchema) -> Value {
    let (mut schema, description) = match s {
        ParamSchema::Primitive { kind, description } => {
            (json!({ "type": kind.to_string() }), description)
        }
        ParamSchema::Enum {
            variants,
            description,
            ..
        } => (json!({ "type": "string", "enum": variants }), description),
        ParamSchema::Array {
            items, description, ..
        } => (
            json!({ "type": "array", "items": to_json_schema(items) }),
            description,
        ),
        ParamSchema::Object {
            properties,
            description,
        } => {
            let props: serde_json::Map<String, Value> = properties
                .iter()
                .map(|(name, sub, ..)| ((*name).into(), to_json_schema(sub)))
                .collect();
            let required: Vec<&&str> = properties
                .iter()
                .filter_map(|(name, _, req, ..)| req.then_some(name))
                .collect();
            let mut v = json!({
                "type": "object",
                "properties": props,
                "additionalProperties": false,
            });
            if !required.is_empty() {
                v["required"] = json!(required);
            }
            (v, description)
        }
        ParamSchema::OpenObject { description } => (
            json!({ "type": "object", "additionalProperties": true }),
            description,
        ),
        ParamSchema::Any { description } => (json!({}), description),
    };
    if !description.is_empty() {
        schema["description"] = json!(description);
    }
    schema
}

/// Leaks everything to get `&'static` lifetimes for `ParamSchema`. Each
/// distinct schema leaks once and a `/reload` reuses it, so only an edited
/// schema leaks again. A broken one is not cached and fails on every load.
pub fn try_from_json(v: &Value) -> Result<&'static ParamSchema, String> {
    match SCHEMAS.lock().unwrap().entry(v.to_string()) {
        Entry::Occupied(cached) => Ok(*cached.get()),
        Entry::Vacant(slot) => Ok(*slot.insert(build_schema(v)?)),
    }
}

fn leak(s: &str) -> &'static str {
    Box::leak(Box::from(s))
}

fn leaked_field(schema: &Value, key: &str) -> &'static str {
    schema.get(key).and_then(Value::as_str).map_or("", leak)
}

fn build_schema(v: &Value) -> Result<&'static ParamSchema, String> {
    let description = leaked_field(v, "description");

    let type_str = v.get("type").and_then(|t| t.as_str());

    let schema = match type_str {
        Some("string") if v.get("enum").is_some() => {
            let variants: &'static [&'static str] = Box::leak(
                v["enum"]
                    .as_array()
                    .ok_or("enum must be an array")?
                    .iter()
                    .map(|e| -> Result<&'static str, String> {
                        let s = e.as_str().ok_or("enum variant must be a string")?;
                        Ok(leak(s))
                    })
                    .collect::<Result<Vec<_>, _>>()?
                    .into_boxed_slice(),
            );
            let aliases: &'static [(&'static str, &'static str)] = match v.get("value_alias") {
                None => &[],
                Some(value_alias) => {
                    let map = value_alias
                        .as_object()
                        .ok_or("value_alias must be an object")?;
                    Box::leak(
                        map.iter()
                            .map(
                                |(alias, target)| -> Result<(&'static str, &'static str), String> {
                                    let target = target
                                        .as_str()
                                        .ok_or("value_alias target must be a string")?;
                                    if !variants.contains(&target) {
                                        return Err(format!(
                                            "value_alias target '{target}' is not an enum variant"
                                        ));
                                    }
                                    Ok((leak(alias), leak(target)))
                                },
                            )
                            .collect::<Result<Vec<_>, _>>()?
                            .into_boxed_slice(),
                    )
                }
            };
            ParamSchema::Enum {
                variants,
                aliases,
                hint: leaked_field(v, "hint"),
                description,
            }
        }
        Some("string") => ParamSchema::Primitive {
            kind: ParamKind::String,
            description,
        },
        Some("integer") => ParamSchema::Primitive {
            kind: ParamKind::Integer,
            description,
        },
        Some("number") => ParamSchema::Primitive {
            kind: ParamKind::Number,
            description,
        },
        Some("boolean") => ParamSchema::Primitive {
            kind: ParamKind::Bool,
            description,
        },
        Some("array") => {
            let items_val = v.get("items").ok_or(ARRAY_MISSING_ITEMS)?;
            let items: &'static ParamSchema = build_schema(items_val)?;
            let accept_single = v
                .get("accept_single")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            ParamSchema::Array {
                items,
                accept_single,
                description,
            }
        }
        Some("object") if v.get("properties").is_none() => ParamSchema::OpenObject { description },
        Some("object") => parse_object_schema(v, description)?,
        // A schema that spells out `properties` but forgets `type` is an object
        // and nothing else. Reading it as "any value" used to throw the whole
        // parameter list away, so the tool quietly arrived with no arguments.
        // This is still only a guess though, and the plugins that forget `type`
        // at the root are the same ones that write a sloppy nested schema, so a
        // failure here would newly refuse a plugin that used to load and take
        // all of its tools, commands and hooks with it. We keep the old "any
        // value" answer in that case, which is never worse than before.
        None if v.get("properties").is_some_and(|p| p.is_object()) => {
            parse_object_schema(v, description).unwrap_or_else(|error| {
                warn!(
                    error,
                    "tool schema lists properties but one of them is malformed"
                );
                ParamSchema::Any { description }
            })
        }
        _ => ParamSchema::Any { description },
    };

    Ok(Box::leak(Box::new(schema)))
}

// Property order in the schema sent to the model matters. Constrained decoding
// engines build grammars from the schema and can produce malformed tool calls
// when properties appear in unexpected orders. Lua tables with string keys do
// not preserve insertion order during iteration, so the array form
// (`{ name = "key", ... }`) is the only way to guarantee the plugin author's
// intended order reaches the model. The map form is still accepted for
// backwards compatibility.
fn parse_object_schema(v: &Value, description: &'static str) -> Result<ParamSchema, String> {
    let required: Vec<&str> = v
        .get("required")
        .and_then(|r| r.as_array())
        .map(|arr| arr.iter().filter_map(|x| x.as_str()).collect())
        .unwrap_or_default();

    let props_value = v
        .get("properties")
        .ok_or("object schema missing properties")?;

    let props_map = props_value
        .as_object()
        .ok_or("object schema properties must be an object")?;

    let properties: &'static [Property] = Box::leak(
        props_map
            .iter()
            .map(|(name, sub)| -> Result<Property, String> { build_property(name, sub, &required) })
            .collect::<Result<Vec<_>, _>>()?
            .into_boxed_slice(),
    );
    Ok(ParamSchema::Object {
        properties,
        description,
    })
}

fn build_property(name: &str, sub: &Value, required: &[&str]) -> Result<Property, String> {
    let inline_required = sub
        .get("required")
        .and_then(|r| r.as_bool())
        .unwrap_or(false);
    let static_schema: &'static ParamSchema = build_schema(sub)?;
    let is_required = inline_required || required.contains(&name);
    let aliases: &'static [&'static str] = match sub.get("alias") {
        Some(Value::String(s)) => Box::leak(Box::new([leak(s)])),
        Some(Value::Array(arr)) => Box::leak(
            arr.iter()
                .filter_map(|v| v.as_str())
                .map(leak)
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        ),
        _ => &[],
    };
    Ok((
        leak(name),
        static_schema,
        is_required,
        aliases,
        leaked_field(sub, "hint"),
    ))
}

#[derive(Debug, Clone)]
enum PathSeg {
    Field(&'static str),
    Index(usize),
}

#[derive(Debug, Default, Clone)]
pub struct JsonPath(Vec<PathSeg>);

impl JsonPath {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn with_field<R>(&mut self, name: &'static str, f: impl FnOnce(&mut Self) -> R) -> R {
        self.0.push(PathSeg::Field(name));
        let out = f(self);
        self.0.pop();
        out
    }

    fn with_index<R>(&mut self, i: usize, f: impl FnOnce(&mut Self) -> R) -> R {
        self.0.push(PathSeg::Index(i));
        let out = f(self);
        self.0.pop();
        out
    }
}

impl Display for JsonPath {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let mut first = true;
        for seg in &self.0 {
            match seg {
                PathSeg::Field(name) => {
                    if !first {
                        f.write_char('.')?;
                    }
                    f.write_str(name)?;
                }
                PathSeg::Index(i) => write!(f, "[{i}]")?,
            }
            first = false;
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct ToolInputError {
    pub path: JsonPath,
    pub kind: ToolInputErrorKind,
    unknown: Vec<String>,
    hint: &'static str,
}

#[derive(Debug)]
pub enum ToolInputErrorKind {
    Missing {
        expected: &'static str,
        /// The properties of the object the parameter belongs to, so one
        /// error tells the model everything that object requires.
        siblings: &'static [Property],
    },
    TypeMismatch {
        expected: ParamKind,
        got: ParamKind,
        preview: Option<String>,
    },
    NotInEnum {
        expected: &'static [&'static str],
        got: String,
        suggested_variant: Option<&'static str>,
    },
    InternalBug {
        detail: String,
    },
}

impl ToolInputError {
    fn at(path: &JsonPath, kind: ToolInputErrorKind) -> Self {
        Self {
            path: path.clone(),
            kind,
            unknown: Vec::new(),
            hint: "",
        }
    }

    pub(crate) fn missing(
        path: &JsonPath,
        expected: &'static str,
        siblings: &'static [Property],
    ) -> Self {
        Self::at(path, ToolInputErrorKind::Missing { expected, siblings })
    }
}

impl Display for ToolInputError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        if self.path.is_empty() {
            f.write_str("invalid tool input: ")?;
        } else {
            write!(f, "invalid parameter '{}': ", self.path)?;
        }
        match &self.kind {
            ToolInputErrorKind::Missing { expected, siblings } => {
                write!(f, "required, expected {expected}")?;
                let mut required = siblings
                    .iter()
                    .filter(|(_, _, required, _, _)| *required)
                    .map(|(name, ..)| *name);
                if let (Some(first), Some(second)) = (required.next(), required.next()) {
                    write!(f, ". Required: {first}, {second}")?;
                    required.try_for_each(|name| write!(f, ", {name}"))?;
                    f.write_str(".")?;
                }
                Ok(())
            }
            ToolInputErrorKind::TypeMismatch {
                expected,
                got,
                preview,
            } => {
                write!(f, "expected {expected}, got {got}")?;
                if let Some(p) = preview {
                    let encoded = match expected {
                        ParamKind::Array => Some(JSON_ENCODED_ARRAY_HINT),
                        ParamKind::Object => Some(JSON_ENCODED_OBJECT_HINT),
                        _ => None,
                    };
                    if let Some(encoded) = encoded {
                        write!(f, ". {encoded}")?;
                    }
                    write!(f, " Preview: {p}")?;
                }
                Ok(())
            }
            ToolInputErrorKind::NotInEnum {
                expected,
                got,
                suggested_variant,
            } => {
                f.write_str("expected one of [")?;
                for (i, v) in expected.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    f.write_str(v)?;
                }
                write!(f, "], got {got}")?;
                if let Some(variant) = suggested_variant {
                    write!(f, ". Use {} alone.", preview(variant))?;
                }
                Ok(())
            }
            ToolInputErrorKind::InternalBug { detail } => {
                write!(f, "internal validator bug: {detail}")
            }
        }?;
        if !self.unknown.is_empty() {
            f.write_str(" Unknown keys: ")?;
            for (i, key) in self.unknown.iter().take(UNKNOWN_KEYS_MAX).enumerate() {
                if i > 0 {
                    f.write_str(", ")?;
                }
                f.write_str(&preview(key))?;
            }
            let rest = self.unknown.len().saturating_sub(UNKNOWN_KEYS_MAX);
            if rest > 0 {
                write!(f, " and {rest} more")?;
            }
        }
        if !self.hint.is_empty() {
            write!(f, " {}", self.hint)?;
        }
        Ok(())
    }
}

pub(crate) fn preview(s: &str) -> String {
    let mut out = String::with_capacity(s.len().min(PARAM_PREVIEW_MAX) + 4);
    out.push('"');
    let mut written = 0usize;
    for ch in s.chars() {
        let escaped = match ch {
            '\n' => Some("\\n"),
            '\t' => Some("\\t"),
            '\r' => Some("\\r"),
            '\\' => Some("\\\\"),
            '"' => Some("\\\""),
            _ => None,
        };
        let chunk_len = escaped.map_or(ch.len_utf8(), str::len);
        if written + chunk_len > PARAM_PREVIEW_MAX {
            out.push_str(PREVIEW_SUFFIX);
            break;
        }
        match escaped {
            Some(s) => out.push_str(s),
            None => out.push(ch),
        }
        written += chunk_len;
    }
    out.push('"');
    out
}

pub fn validate(schema: &ParamSchema, input: Value) -> Result<Value, ToolInputError> {
    walk(schema, input, &mut JsonPath::default())
}

fn walk(schema: &ParamSchema, value: Value, path: &mut JsonPath) -> Result<Value, ToolInputError> {
    match schema {
        ParamSchema::Any { .. } => Ok(value),
        ParamSchema::Primitive { kind, .. } => validate_primitive(*kind, value, path),
        ParamSchema::Enum {
            variants,
            aliases,
            hint,
            ..
        } => validate_enum(variants, aliases, hint, value, path),
        ParamSchema::Array { items, .. } => validate_array(items, value, path),
        ParamSchema::Object { properties, .. } => validate_object(properties, value, path),
        ParamSchema::OpenObject { .. } => coerce_container(value, ParamKind::Object, path),
    }
}

fn validate_primitive(
    expected: ParamKind,
    value: Value,
    path: &mut JsonPath,
) -> Result<Value, ToolInputError> {
    let got = ParamKind::of(&value);
    if got == expected || (expected == ParamKind::Number && got == ParamKind::Integer) {
        return Ok(value);
    }
    if let Some(coerced) = coerce_primitive(&value, expected) {
        log_coercion(path, got, expected, &value, &coerced);
        return Ok(coerced);
    }
    if got == ParamKind::Number
        && expected == ParamKind::Integer
        && let Some(i) = value.as_f64().and_then(f64_as_i64)
    {
        let coerced = Value::from(i);
        log_coercion(path, got, expected, &value, &coerced);
        return Ok(coerced);
    }
    Err(ToolInputError::at(
        path,
        ToolInputErrorKind::TypeMismatch {
            expected,
            got,
            preview: None,
        },
    ))
}

fn validate_enum(
    variants: &'static [&'static str],
    aliases: &'static [(&'static str, &'static str)],
    hint: &'static str,
    value: Value,
    path: &mut JsonPath,
) -> Result<Value, ToolInputError> {
    match &value {
        Value::String(s) if variants.contains(&s.as_str()) => Ok(value),
        Value::String(s) => {
            if let Some((alias, canonical)) = aliases.iter().find(|(alias, _)| *alias == s.as_str())
            {
                warn!(path = %path, alias = %alias, canonical = %canonical, "resolved enum alias");
                return Ok(Value::String((*canonical).to_owned()));
            }
            let mut err = ToolInputError::at(
                path,
                ToolInputErrorKind::NotInEnum {
                    expected: variants,
                    got: preview(s),
                    suggested_variant: variants.iter().copied().find(|variant| {
                        s.strip_prefix(variant)
                            .is_some_and(|rest| rest.starts_with(char::is_whitespace))
                    }),
                },
            );
            err.hint = hint;
            Err(err)
        }
        other => Err(ToolInputError::at(
            path,
            ToolInputErrorKind::TypeMismatch {
                expected: ParamKind::String,
                got: ParamKind::of(other),
                preview: None,
            },
        )),
    }
}

fn validate_array(
    item_schema: &ParamSchema,
    value: Value,
    path: &mut JsonPath,
) -> Result<Value, ToolInputError> {
    let Value::Array(arr) = coerce_container(value, ParamKind::Array, path)? else {
        unreachable!("coerce_container(_, Array) returns an Array")
    };
    arr.into_iter()
        .enumerate()
        .map(|(i, item)| path.with_index(i, |p| walk(item_schema, item, p)))
        .collect::<Result<Vec<_>, _>>()
        .map(Value::Array)
}

fn schema_type_name(schema: &ParamSchema) -> &'static str {
    match schema {
        ParamSchema::Primitive { kind, .. } => kind.as_str(),
        ParamSchema::Enum { .. } => "string (enum)",
        ParamSchema::Array { .. } => "array",
        ParamSchema::Object { .. } | ParamSchema::OpenObject { .. } => "object",
        ParamSchema::Any { .. } => "any",
    }
}

fn validate_object(
    properties: &'static [Property],
    value: Value,
    path: &mut JsonPath,
) -> Result<Value, ToolInputError> {
    let Value::Object(mut map) = coerce_container(value, ParamKind::Object, path)? else {
        unreachable!("coerce_container(_, Object) returns an Object")
    };
    for &(name, _, _, aliases, _) in properties {
        if map.contains_key(name) {
            for alias in aliases {
                if map.remove(*alias).is_some() {
                    warn!(path = %path, alias = %alias, canonical = %name, "dropped alias (canonical present)");
                }
            }
            continue;
        }
        for alias in aliases {
            if let Some(v) = map.remove(*alias) {
                warn!(path = %path, alias = %alias, canonical = %name, "resolved alias to canonical key");
                map.insert(name.to_owned(), v);
                break;
            }
        }
    }
    let mut out = serde_json::Map::new();
    for (name, sub_schema, required, _, hint) in properties {
        match map.remove(*name) {
            Some(v) if v.is_null() && !required => {}
            Some(v) => {
                let is_null = v.is_null();
                let validated =
                    path.with_field(name, |p| walk(sub_schema, v, p))
                        .map_err(|mut err| {
                            // To a model, null is how you leave a field out.
                            if is_null && err.hint.is_empty() {
                                err.hint = *hint;
                            }
                            err
                        })?;
                out.insert((*name).into(), validated);
            }
            None if *required => {
                if let Some(single) = single_item_array(sub_schema, &map) {
                    map.clear();
                    let validated = path.with_field(name, |p| walk(sub_schema, single, p))?;
                    out.insert((*name).into(), validated);
                    continue;
                }
                let expected = schema_type_name(sub_schema);
                let mut err =
                    path.with_field(name, |p| ToolInputError::missing(p, expected, properties));
                err.unknown = unknown_keys(&map, properties);
                err.hint = *hint;
                return Err(err);
            }
            None => {}
        }
    }
    for (extra_key, _) in map {
        warn!(path = %path, key = %extra_key, "dropped unknown tool parameter");
    }
    Ok(Value::Object(out))
}

/// Keys at this object that the schema does not know, named when a required
/// parameter is missing so the model can see what it sent instead.
fn unknown_keys(
    fields: &serde_json::Map<String, Value>,
    properties: &'static [Property],
) -> Vec<String> {
    fields
        .keys()
        .filter(|key| {
            !properties.iter().any(|(name, _, _, aliases, _)| {
                key.as_str() == *name || aliases.contains(&key.as_str())
            })
        })
        .cloned()
        .collect()
}

/// One item where the schema asks for an array of them, when the item's
/// required fields already sit at the parent level. Opted into per property,
/// so a call that forgot the array around one item still runs.
fn single_item_array(
    schema: &ParamSchema,
    fields: &serde_json::Map<String, Value>,
) -> Option<Value> {
    let ParamSchema::Array {
        items,
        accept_single: true,
        ..
    } = schema
    else {
        return None;
    };
    let ParamSchema::Object { properties, .. } = items else {
        return None;
    };
    let known = |key: &str| {
        properties
            .iter()
            .any(|(name, _, _, aliases, _)| key == *name || aliases.contains(&key))
    };
    let present = |name: &str, aliases: &[&str]| {
        fields.contains_key(name) || aliases.iter().any(|a| fields.contains_key(*a))
    };
    let complete = properties
        .iter()
        .filter(|(_, _, required, ..)| *required)
        .all(|(name, _, _, aliases, _)| present(name, aliases));
    (complete && !fields.is_empty() && fields.keys().all(|key| known(key)))
        .then(|| Value::Array(vec![Value::Object(fields.clone())]))
}

/// Models sometimes stringify arrays and objects, so we try parsing the
/// string as JSON before giving up.
fn coerce_container(
    value: Value,
    expected: ParamKind,
    path: &mut JsonPath,
) -> Result<Value, ToolInputError> {
    if ParamKind::of(&value) == expected {
        return Ok(value);
    }
    if let Value::String(s) = &value
        && let Some(parsed) = coerce_str_to(s, expected)
    {
        log_coercion(path, ParamKind::String, expected, &value, &parsed);
        return Ok(parsed);
    }
    if expected == ParamKind::Array {
        let single = match &value {
            v if ParamKind::of(v) == ParamKind::Object => Some(value.clone()),
            Value::String(s) => coerce_str_to(s, ParamKind::Object),
            _ => None,
        };
        if let Some(obj) = single {
            let wrapped = Value::Array(vec![obj]);
            log_coercion(
                path,
                ParamKind::of(&value),
                ParamKind::Array,
                &value,
                &wrapped,
            );
            return Ok(wrapped);
        }
    }
    let got = ParamKind::of(&value);
    let preview = if let Value::String(s) = &value {
        Some(preview(s))
    } else {
        None
    };
    Err(ToolInputError::at(
        path,
        ToolInputErrorKind::TypeMismatch {
            expected,
            got,
            preview,
        },
    ))
}

fn f64_as_i64(f: f64) -> Option<i64> {
    (f.fract() == 0.0 && f >= i64::MIN as f64 && f <= i64::MAX as f64).then_some(f as i64)
}

fn coerce_primitive(v: &Value, expected: ParamKind) -> Option<Value> {
    let s = v.as_str()?.trim();
    match expected {
        ParamKind::Integer => s
            .parse::<i64>()
            .ok()
            .or_else(|| f64_as_i64(s.parse::<f64>().ok()?))
            .map(Value::from),
        ParamKind::Number => s.parse::<f64>().ok().map(Value::from),
        ParamKind::Bool => parse_bool_like(s).map(Value::Bool),
        _ => None,
    }
}

/// Models stringify booleans, and some capitalize the word, so accept either
/// spelling in any case instead of bouncing the call back.
fn parse_bool_like(s: &str) -> Option<bool> {
    if s.eq_ignore_ascii_case("true") {
        Some(true)
    } else if s.eq_ignore_ascii_case("false") {
        Some(false)
    } else {
        None
    }
}

fn coerce_str_to(s: &str, expected: ParamKind) -> Option<Value> {
    serde_json::from_str::<Value>(s)
        .ok()
        .or_else(|| serde_json::from_str(&escape_raw_controls(s)?).ok())
        .filter(|parsed| ParamKind::of(parsed) == expected)
}

/// Escapes the line breaks and tabs a model left raw inside a string literal.
/// None when the string also holds escapes other than `\"`: the model may have
/// skipped one level of escaping, and then a `\n` meant for the code it writes
/// would silently turn into a line break.
fn escape_raw_controls(json: &str) -> Option<String> {
    let mut out = String::with_capacity(json.len());
    let mut in_string = false;
    let mut chars = json.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => {
                if chars.next() != Some('"') {
                    return None;
                }
                out.push_str("\\\"");
            }
            _ if in_string && ch < ' ' => out.push_str(&format!("\\u{:04x}", u32::from(ch))),
            _ => {
                in_string ^= ch == '"';
                out.push(ch);
            }
        }
    }
    Some(out)
}

fn log_coercion(
    path: &JsonPath,
    from: ParamKind,
    to: ParamKind,
    original: &Value,
    coerced: &Value,
) {
    warn!(
        path = %path,
        from = %from,
        to = %to,
        original = %preview(&original.to_string()),
        coerced = %preview(&coerced.to_string()),
        "coerced tool param type"
    );
}

/// Lua tables with string keys do not preserve insertion order. The array
/// form (`{ name = "key", ... }`) does: mlua converts a Lua list into a JSON
/// array, and this function turns that array into an ordered map, preserving
/// the author's intended order. Recurses into nested schemas.
pub fn normalize_properties(mut schema: Value) -> Result<Value, String> {
    normalize_value_properties(&mut schema)?;
    Ok(schema)
}

fn normalize_value_properties(value: &mut Value) -> Result<(), String> {
    let Value::Object(map) = value else {
        return Ok(());
    };

    // Normalize `properties` if it's an array.
    if let Some(props) = map.get_mut("properties") {
        let items: Option<Vec<(usize, Value)>> = match props {
            Value::Array(arr) => Some(arr.drain(..).enumerate().collect()),
            _ => None,
        };
        if let Some(items) = items {
            let mut new_map = serde_json::Map::new();
            for (idx, item) in items {
                let Value::Object(mut obj) = item else {
                    return Err(format!("properties[{idx}] must be an object"));
                };
                let Some(name) = obj
                    .remove("name")
                    .and_then(|v| v.as_str().map(String::from))
                else {
                    return Err(format!("properties[{idx}].name must be a string"));
                };
                new_map.insert(name, Value::Object(obj));
            }
            *props = Value::Object(new_map);
        }
    }

    // Recurse into nested schemas.
    for key in ["items", "additionalProperties"] {
        if let Some(val) = map.get_mut(key) {
            normalize_value_properties(val)?;
        }
    }
    if let Some(Value::Object(props)) = map.get_mut("properties") {
        for (_, v) in props.iter_mut() {
            normalize_value_properties(v)?;
        }
    }
    Ok(())
}

/// Sanitize a tool input schema to comply with what strict providers require.
///
/// OpenAI requires the top-level `parameters` of every function to be an object
/// schema with `properties` and `required` as an array. MCP servers and plugins
/// can return schemas that break these rules, so this function repairs them
/// before they are sent to a provider. Gemini also wants a `type` on every
/// schema, see `infer_literal_types`.
///
/// A root without `type` is always made an object. The root describes the named
/// arguments of a function, so nothing else fits, and strict providers (MiniMax,
/// Kimi) reject a function whose `parameters` is `{}`. Nested schemas keep their
/// own shape, where an empty `{}` still means "any value".
pub fn sanitize_tool_input_schema(mut schema: Value) -> Value {
    let original = schema.clone();
    if let Value::Object(map) = &mut schema {
        map.entry("type").or_insert_with(|| json!("object"));
    } else {
        schema = json!({ "type": "object" });
    }
    sanitize_property_schema(&mut schema);
    infer_literal_types(&mut schema);
    if schema != original {
        tracing::debug!(
            from = %original,
            to = %schema,
            "sanitized tool input schema"
        );
    }
    schema
}

fn sanitize_object_schema(map: &mut serde_json::Map<String, Value>) {
    if !map.contains_key("type") {
        map.insert("type".to_string(), json!("object"));
    }
    if !map.contains_key("properties") {
        // A schema with no properties is an open object, not a closed empty
        // one: without `additionalProperties` a schema-following generator
        // can only ever emit `{}` for it.
        map.insert(
            "properties".to_string(),
            Value::Object(serde_json::Map::new()),
        );
        map.entry("additionalProperties")
            .or_insert_with(|| json!(true));
    }
    sanitize_required(map);

    if let Some(props) = map.get_mut("properties").and_then(|p| p.as_object_mut()) {
        for (_, prop_schema) in props {
            sanitize_property_schema(prop_schema);
        }
    }
}

/// The one JSON type every literal of an `enum` (or the `const` value) can
/// have, or `None` when they disagree or are not primitives.
fn literal_type(map: &serde_json::Map<String, Value>) -> Option<&'static str> {
    let values = match map.get("enum") {
        Some(Value::Array(values)) if !values.is_empty() => values.as_slice(),
        _ => slice::from_ref(map.get("const")?),
    };
    let mut inferred: Option<&'static str> = None;
    for value in values {
        let kind = match value {
            Value::String(_) => "string",
            Value::Bool(_) => "boolean",
            Value::Number(n) if n.is_i64() || n.is_u64() => "integer",
            Value::Number(_) => "number",
            _ => return None,
        };
        inferred = match (inferred, kind) {
            (None, kind) => Some(kind),
            (Some(prev), kind) if prev == kind => Some(prev),
            (Some("integer" | "number"), "integer" | "number") => Some("number"),
            _ => return None,
        };
    }
    inferred
}

/// Gemini and Vertex reject a schema without `type`, but a bare
/// `{"enum": [...]}` or `{"const": ...}` is legal JSON Schema and common in MCP
/// servers. The literals already pin the type, so spelling it out never changes
/// what the schema accepts, and it is safe anywhere, even in `not` or a union
/// branch. Mixed literals stay typeless rather than guessing wrong.
fn infer_literal_types(schema: &mut Value) {
    match schema {
        Value::Object(map) => {
            if !map.contains_key("type")
                && let Some(inferred) = literal_type(map)
            {
                map.insert("type".to_string(), json!(inferred));
            }
            for key in SUBSCHEMA_KEYS {
                if let Some(subschema) = map.get_mut(*key) {
                    infer_literal_types(subschema);
                }
            }
            for key in SUBSCHEMA_MAP_KEYS {
                if let Some(subschemas) = map.get_mut(*key).and_then(Value::as_object_mut) {
                    subschemas.values_mut().for_each(infer_literal_types);
                }
            }
        }
        Value::Array(schemas) => schemas.iter_mut().for_each(infer_literal_types),
        _ => {}
    }
}

fn sanitize_property_schema(schema: &mut Value) {
    match schema {
        Value::Object(map) => {
            let type_str = map.get("type").and_then(|v| v.as_str());

            if type_str == Some("object") || (type_str.is_none() && map.contains_key("properties"))
            {
                sanitize_object_schema(map);
            } else if type_str == Some("array") || map.contains_key("prefixItems") {
                if map.get("type").is_none_or(Value::is_string) {
                    map.insert("type".to_string(), json!("array"));
                }
                sanitize_array_schema(map);
            }
            // Anything else (primitives, enums, type unions, anyOf/$ref, ...)
            // is left untouched: OpenAI is called with strict:false, so
            // unusual schemas pass and guessing only corrupts them.
        }
        Value::Array(arr) => {
            for item in arr {
                sanitize_property_schema(item);
            }
        }
        _ => {}
    }
}

fn sanitize_array_schema(map: &mut serde_json::Map<String, Value>) {
    // OpenAI provider does not support tuple items (prefixItems).
    // Only the first element is kept; multi-element tuples are a non-goal
    // for the current tool schema boundary.
    if let Some(prefix) = map.remove("prefixItems") {
        map.insert("items".to_string(), first_item(prefix));
    }

    match map.get_mut("items") {
        Some(items) if items.is_array() => *items = first_item(items.take()),
        Some(items) => sanitize_property_schema(items),
        None => {
            map.insert("items".to_string(), json!({}));
        }
    }
}

fn first_item(tuple: Value) -> Value {
    let Value::Array(items) = tuple else {
        return json!({});
    };
    items.into_iter().next().map_or_else(
        || json!({}),
        |mut first| {
            sanitize_property_schema(&mut first);
            first
        },
    )
}

fn sanitize_required(map: &mut serde_json::Map<String, Value>) {
    let prop_keys: HashSet<String> = match map.get("properties") {
        Some(Value::Object(p)) => p.keys().cloned().collect(),
        _ => HashSet::new(),
    };

    match map.get_mut("required") {
        Some(req_val) if req_val.is_object() => {
            map["required"] = Value::Array(Vec::new());
        }
        Some(Value::Array(arr)) => {
            arr.retain(|v| v.as_str().is_some_and(|s| prop_keys.contains(s)));
        }
        Some(_) => {
            map["required"] = Value::Array(Vec::new());
        }
        None => {}
    }
}

#[cfg(test)]
pub(crate) const BOUNDED_ERR_MAX: usize = 400;

#[cfg(test)]
mod tests {
    use std::ptr;

    use serde_json::json;
    use test_case::test_case;

    use super::*;

    const MSG_MISSING: &str = "required, expected";
    const MSG_REQUIRED_PREFIX: &str = ". Required: ";
    const MSG_REQUIRED_LIST: &str = "end, range, start.";
    const MSG_EXPECTED_ARRAY: &str = "expected array";
    const MSG_JSON_ENCODED_HINT: &str = "Pass a JSON array";
    const MSG_ENUM_ERROR: &str =
        "invalid tool input: expected one of [research, general], got \"human\"";
    const MSG_ENUM_ARGUMENTS_HINT: &str = ". Use \"research\" alone.";
    const MSG_ARRAY_ITEM_MISSING_NAME: &str = "properties[0].name must be a string";

    const ANY_DESCRIPTION: &str = "Any value";
    const ANY_PROP: &str = "value";
    const PATH_PROP: &str = "path";
    const TYPELESS_KEEPS_PROPERTIES: &str =
        "a schema that lists properties must keep them, whatever its type says";
    const ROOT_IS_NEVER_EMPTY: &str =
        "strict providers reject a function whose parameters is not an object schema";
    const TYPELESS_ROOT_NEVER_FAILS: &str =
        "guessing an object root must not fail the parse and take the whole plugin down";
    const EXPLICIT_OBJECT_STILL_FAILS: &str =
        "a schema that declares type object must still be rejected when it is malformed";

    const STR_PRIM: ParamSchema = ParamSchema::Primitive {
        kind: ParamKind::String,
        description: "",
    };
    const BOOL_PRIM: ParamSchema = ParamSchema::Primitive {
        kind: ParamKind::Bool,
        description: "",
    };

    const EDIT_ENTRY: ParamSchema = ParamSchema::Object {
        properties: &[
            ("old_string", &STR_PRIM, true, &[], ""),
            ("new_string", &STR_PRIM, true, &[], ""),
            ("replace_all", &BOOL_PRIM, false, &[], ""),
        ],
        description: "",
    };

    const EDITS_ARRAY: ParamSchema = ParamSchema::Array {
        items: &EDIT_ENTRY,
        accept_single: false,
        description: "",
    };

    const MULTIEDIT_LIKE: ParamSchema = ParamSchema::Object {
        properties: &[
            ("path", &STR_PRIM, true, &[], ""),
            ("edits", &EDITS_ARRAY, true, &[], ""),
        ],
        description: "",
    };

    const MODE_ENUM: ParamSchema = ParamSchema::Enum {
        variants: &["research", "general"],
        aliases: &[],
        hint: "",
        description: "",
    };

    #[test]
    fn param_kind_distinguishes_integer_from_number() {
        assert_eq!(ParamKind::of(&json!(3)), ParamKind::Integer);
        assert_eq!(ParamKind::of(&json!(1.5)), ParamKind::Number);
    }

    #[test]
    fn to_json_schema_omits_required_when_empty() {
        const ALL_OPTIONAL: ParamSchema = ParamSchema::Object {
            properties: &[("hint", &STR_PRIM, false, &[], "")],
            description: "",
        };
        let v = to_json_schema(&ALL_OPTIONAL);
        assert!(
            v.get("required").is_none(),
            "empty required should be omitted, got: {v}"
        );
    }

    #[test]
    fn to_json_schema_object_is_closed_with_required_and_nested_items() {
        let v = to_json_schema(&MULTIEDIT_LIKE);
        assert_eq!(v["type"], "object");
        assert_eq!(v["additionalProperties"], false);
        let req: Vec<&str> = v["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_str().unwrap())
            .collect();
        assert_eq!(req, vec!["path", "edits"]);
        assert_eq!(v["properties"]["edits"]["type"], "array");
        assert_eq!(v["properties"]["edits"]["items"]["type"], "object");
        assert_eq!(
            v["properties"]["edits"]["items"]["additionalProperties"],
            false
        );
    }

    #[test]
    fn validate_missing_required_nested_has_dotted_path_and_display() {
        let err = validate(
            &MULTIEDIT_LIKE,
            json!({"path": "/x", "edits": [{"old_string": "a"}]}),
        )
        .unwrap_err();
        assert!(matches!(err.kind, ToolInputErrorKind::Missing { .. }));
        assert_eq!(err.path.to_string(), "edits[0].new_string");
        let rendered = err.to_string();
        assert!(rendered.contains(MSG_MISSING), "render: {rendered}");
    }

    #[test]
    fn missing_required_names_the_unknown_keys_and_the_property_hint() {
        let schema_json = json!({
            "type": "object",
            "properties": {
                "old_string": {
                    "type": "string",
                    "required": true,
                    "hint": "Use multiedit for several edits.",
                },
                "new_string": {
                    "type": "string",
                    "required": true,
                    "hint": "Use multiedit for several edits.",
                },
            },
        });
        let schema = try_from_json(&schema_json).unwrap();
        let err = validate(schema, json!({"edits": [{"old_string": "a"}]})).unwrap_err();
        let rendered = err.to_string();
        assert!(rendered.contains(MSG_MISSING), "render: {rendered}");
        assert!(
            rendered.contains("Unknown keys: \"edits\""),
            "render: {rendered}"
        );
        assert!(
            rendered.ends_with("Use multiedit for several edits."),
            "render: {rendered}"
        );
    }

    #[test_case(json!({"end": 2}), Some(MSG_REQUIRED_LIST) ; "every_required_parameter")]
    #[test_case(json!({"start": 1, "end": 2, "range": {}}), None ; "nothing_for_a_lone_required_parameter")]
    fn missing_required_lists_what_the_object_requires(input: Value, listed: Option<&str>) {
        let integer = json!({ "type": "integer", "required": true });
        let schema_json = json!({
            "type": "object",
            "properties": {
                "end": integer,
                "note": { "type": "string" },
                "range": {
                    "type": "object",
                    "required": true,
                    "properties": { "path": { "type": "string", "required": true } },
                },
                "start": integer,
            },
        });
        let schema = try_from_json(&schema_json).unwrap();
        let rendered = validate(schema, input).unwrap_err().to_string();
        assert_eq!(
            rendered
                .split_once(MSG_REQUIRED_PREFIX)
                .map(|(_, list)| list),
            listed,
            "render: {rendered}"
        );
    }

    #[test]
    fn missing_required_omits_the_unknown_list_when_there_is_none() {
        let err = validate(&MULTIEDIT_LIKE, json!({"path": "/x"})).unwrap_err();
        assert!(!err.to_string().contains("Unknown keys"), "render: {err}");
    }

    #[test]
    fn unknown_key_list_is_capped_and_says_how_many_are_left_out() {
        let schema_json = json!({
            "type": "object",
            "properties": { "path": { "type": "string", "required": true } },
        });
        let schema = try_from_json(&schema_json).unwrap();
        let input = json!({"aaaa": 1, "bbbb": 2, "cccc": 3, "dddd": 4, "eeee": 5});
        let err = validate(schema, input).unwrap_err();
        let rendered = err.to_string();
        assert!(
            rendered.contains(r#"Unknown keys: "aaaa", "bbbb", "cccc" and 2 more"#),
            "render: {rendered}"
        );
    }

    #[test]
    fn coerce_stringified_json_array_is_accepted() {
        let input = json!({
            "path": "/x",
            "edits": r#"[{"old_string": "a", "new_string": "b"}]"#
        });
        let out = validate(&MULTIEDIT_LIKE, input).unwrap();
        assert_eq!(out["edits"][0]["old_string"], "a");
    }

    #[test]
    fn coerce_stringified_array_with_bad_inner_item_reports_nested_path() {
        let input = json!({
            "path": "/x",
            "edits": r#"[{"old_string": "a"}]"#
        });
        let err = validate(&MULTIEDIT_LIKE, input).unwrap_err();
        assert_eq!(err.path.to_string(), "edits[0].new_string");
        assert!(matches!(err.kind, ToolInputErrorKind::Missing { .. }));
    }

    #[test]
    fn huge_string_for_array_has_bounded_error_with_hint() {
        let huge: String = "x".repeat(50 * 1024);
        let input = json!({"path": "/x", "edits": huge});
        let err = validate(&MULTIEDIT_LIKE, input).unwrap_err();
        let rendered = err.to_string();
        assert!(rendered.len() < BOUNDED_ERR_MAX, "too long: {rendered}");
        assert!(rendered.contains(MSG_EXPECTED_ARRAY));
        assert!(rendered.contains(MSG_JSON_ENCODED_HINT));
    }

    #[test_case(json!("30"),                     ParamKind::Integer, Some(json!(30))   ; "string_to_integer")]
    #[test_case(json!(" 42"),                    ParamKind::Integer, Some(json!(42))   ; "whitespace_trimmed")]
    #[test_case(json!("-5"),                     ParamKind::Integer, Some(json!(-5))   ; "negative")]
    #[test_case(json!(""),                       ParamKind::Integer, None              ; "empty_string")]
    #[test_case(json!("30, \"offset\": 2075"),   ParamKind::Integer, None              ; "embedded_trailing_fields_rejected")]
    #[test_case(json!("-3-5"),                   ParamKind::Integer, None              ; "malformed_number_rejected")]
    #[test_case(json!("20.0"),                    ParamKind::Integer, Some(json!(20))   ; "float_string_to_integer")]
    #[test_case(json!("20.5"),                    ParamKind::Integer, None              ; "fractional_float_string_rejected")]
    #[test_case(json!("NaN"),                     ParamKind::Integer, None              ; "nan_string_rejected")]
    #[test_case(json!("inf"),                     ParamKind::Integer, None              ; "inf_string_rejected")]
    #[test_case(json!("1.25"),                   ParamKind::Number,  Some(json!(1.25)) ; "string_to_float")]
    #[test_case(json!("true"),                   ParamKind::Bool,    Some(json!(true)) ; "string_to_true")]
    #[test_case(json!("false"),                  ParamKind::Bool,    Some(json!(false)) ; "string_to_false")]
    #[test_case(json!("True"),                   ParamKind::Bool,    Some(json!(true)) ; "capitalized_string_to_true")]
    #[test_case(json!("FALSE"),                  ParamKind::Bool,    Some(json!(false)) ; "uppercase_string_to_false")]
    #[test_case(json!("yes"),                    ParamKind::Bool,    None              ; "non_bool_word_rejected")]
    #[test_case(json!(30),                       ParamKind::Integer, None              ; "already_correct_type_no_coercion")]
    fn coerce_primitive_cases(value: Value, expected: ParamKind, wanted: Option<Value>) {
        assert_eq!(coerce_primitive(&value, expected), wanted);
    }

    #[test]
    fn preview_escapes_and_truncates_on_char_boundary() {
        assert_eq!(preview("a\nb\"c"), "\"a\\nb\\\"c\"");

        let long: String = "\u{1F600}".repeat(PARAM_PREVIEW_MAX);
        let out = preview(&long);
        assert!(out.ends_with(&format!("{PREVIEW_SUFFIX}\"")));
        assert!(out.len() <= PARAM_PREVIEW_MAX + PREVIEW_SUFFIX.len() + 2);
    }

    #[test]
    fn enum_errors_report_type_mismatch_and_render_variants() {
        let type_err = validate(&MODE_ENUM, json!(42)).unwrap_err();
        assert!(matches!(
            type_err.kind,
            ToolInputErrorKind::TypeMismatch {
                expected: ParamKind::String,
                got: ParamKind::Integer,
                ..
            }
        ));

        let value_err = validate(&MODE_ENUM, json!("human")).unwrap_err();
        let rendered = value_err.to_string();
        assert_eq!(rendered, MSG_ENUM_ERROR);
    }

    #[test]
    fn enum_error_carries_the_schema_hint() {
        let schema_json = json!({
            "type": "string",
            "enum": ["list", "read"],
            "hint": "Use the command that matches what you need.",
        });
        let schema = try_from_json(&schema_json).unwrap();
        let rendered = validate(schema, json!("search")).unwrap_err().to_string();
        assert!(
            rendered.ends_with("Use the command that matches what you need."),
            "render: {rendered}"
        );
    }

    #[test_case("research notes.md tags: [a]", true ; "space_separated_arguments")]
    #[test_case("research\tnotes.md", true ; "tab_separated_arguments")]
    #[test_case("research\nnotes.md", true ; "newline_separated_arguments")]
    #[test_case("research\u{2003}notes.md", true ; "unicode_whitespace")]
    #[test_case("research ", true ; "trailing_whitespace")]
    #[test_case("researcher notes.md", false ; "partial_variant")]
    #[test_case("research=notes.md", false ; "no_whitespace")]
    #[test_case("human notes.md", false ; "unknown_variant")]
    fn enum_errors_hint_when_arguments_follow_a_variant(input: &str, has_hint: bool) {
        let err = validate(&MODE_ENUM, json!(input)).unwrap_err();
        assert!(matches!(err.kind, ToolInputErrorKind::NotInEnum { .. }));
        assert_eq!(err.to_string().contains(MSG_ENUM_ARGUMENTS_HINT), has_hint);
    }

    #[test]
    fn enum_accepts_exact_multiword_variant() {
        const SCHEMA: ParamSchema = ParamSchema::Enum {
            variants: &["research", "research notes"],
            aliases: &[],
            hint: "",
            description: "",
        };
        let input = json!("research notes");
        assert_eq!(validate(&SCHEMA, input.clone()).unwrap(), input);
    }

    #[test]
    fn value_alias_resolves_and_stays_out_of_the_advertised_enum() {
        let schema_json = json!({
            "type": "string",
            "enum": ["pending", "completed"],
            "value_alias": {"done": "completed"},
        });
        let schema = try_from_json(&schema_json).unwrap();
        assert_eq!(validate(schema, json!("done")).unwrap(), json!("completed"));
        assert_eq!(
            to_json_schema(schema),
            json!({"type": "string", "enum": ["pending", "completed"]})
        );
    }

    #[test]
    fn value_alias_target_must_be_a_variant() {
        let schema_json = json!({
            "type": "string",
            "enum": ["pending"],
            "value_alias": {"done": "finished"},
        });
        let err = try_from_json(&schema_json).unwrap_err();
        assert!(err.contains("is not an enum variant"), "err: {err}");
    }

    #[test]
    fn optional_null_treated_as_absent() {
        const SCHEMA: ParamSchema = ParamSchema::Object {
            properties: &[
                ("name", &STR_PRIM, true, &[], ""),
                ("hint", &STR_PRIM, false, &[], ""),
            ],
            description: "",
        };
        let out = validate(&SCHEMA, json!({"name": "x", "hint": null})).unwrap();
        assert_eq!(out["name"], "x");
        assert!(out.get("hint").is_none());
    }

    #[test]
    fn validate_float_number_coerced_to_integer() {
        const INT_PRIM: ParamSchema = ParamSchema::Primitive {
            kind: ParamKind::Integer,
            description: "",
        };
        assert_eq!(validate(&INT_PRIM, json!(20.0)).unwrap(), json!(20));
        assert!(validate(&INT_PRIM, json!(20.5)).is_err());
    }

    #[test]
    fn extra_keys_dropped() {
        const SCHEMA: ParamSchema = ParamSchema::Object {
            properties: &[("name", &STR_PRIM, true, &[], "")],
            description: "",
        };
        let out = validate(&SCHEMA, json!({"name": "x", "extra": 42})).unwrap();
        assert!(out.get("extra").is_none());
    }

    #[test_case(ParamKind::String,  json!("hello"), json!(42)    ; "string_accepts_string_rejects_int")]
    #[test_case(ParamKind::Integer, json!(7),        json!("no") ; "integer_accepts_int_rejects_string")]
    #[test_case(ParamKind::Bool,    json!(true),     json!(1)    ; "bool_accepts_bool_rejects_int")]
    fn roundtrip_primitive(kind: ParamKind, good: Value, bad: Value) {
        let schema = ParamSchema::Primitive {
            kind,
            description: "",
        };
        let json_schema = to_json_schema(&schema);
        let recovered = try_from_json(&json_schema).expect("try_from_json failed");
        assert!(validate(recovered, good).is_ok());
        assert!(validate(recovered, bad).is_err());
    }

    #[test]
    fn roundtrip_object() {
        const INT_PRIM: ParamSchema = ParamSchema::Primitive {
            kind: ParamKind::Integer,
            description: "",
        };
        const SCHEMA: ParamSchema = ParamSchema::Object {
            properties: &[
                ("name", &STR_PRIM, true, &[], ""),
                ("count", &INT_PRIM, false, &[], ""),
            ],
            description: "",
        };
        let json_schema = to_json_schema(&SCHEMA);
        let recovered = try_from_json(&json_schema).expect("try_from_json failed");
        assert!(validate(recovered, json!({"name": "x", "count": 3})).is_ok());
        assert!(validate(recovered, json!({"name": "x"})).is_ok());
        assert!(validate(recovered, json!({"count": 3})).is_err());
    }

    #[test]
    fn try_from_json_inline_required() {
        let schema_json = json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "required": true },
                "hint": { "type": "string" },
            }
        });
        let schema = try_from_json(&schema_json).unwrap();
        assert!(validate(schema, json!({"path": "/x"})).is_ok());
        assert!(validate(schema, json!({"hint": "y"})).is_err());
    }

    #[test]
    fn try_from_json_typeless_with_properties_is_an_object() {
        let schema_json = json!({
            "properties": { PATH_PROP: { "type": "string" } },
            "required": [PATH_PROP],
        });
        let schema = try_from_json(&schema_json).unwrap();
        assert_eq!(
            to_json_schema(schema)["properties"][PATH_PROP]["type"],
            json!("string"),
            "{TYPELESS_KEEPS_PROPERTIES}"
        );
        assert!(validate(schema, json!({})).is_err());
    }

    #[test]
    fn try_from_json_typeless_root_with_broken_property_degrades_to_any() {
        let properties = json!({ ANY_PROP: {"type": "array"} });
        let typeless = try_from_json(&json!({ "properties": properties })).unwrap();
        assert!(
            matches!(typeless, ParamSchema::Any { .. }),
            "{TYPELESS_ROOT_NEVER_FAILS}"
        );

        let explicit = try_from_json(&json!({ "type": "object", "properties": properties }));
        assert!(explicit.is_err(), "{EXPLICIT_OBJECT_STILL_FAILS}");
    }

    #[test_case(json!({"a": 1}) ; "object_passes_through")]
    #[test_case(json!("{\"a\": 1}") ; "stringified_object_is_decoded")]
    fn open_object_keeps_keys_and_decodes_strings(value: Value) {
        let schema = try_from_json(&json!({ "type": "object" })).unwrap();
        assert_eq!(
            to_json_schema(schema),
            json!({ "type": "object", "additionalProperties": true })
        );
        assert_eq!(validate(schema, value).unwrap(), json!({"a": 1}));
        assert!(validate(schema, json!([1])).is_err());
    }

    #[test]
    fn try_from_json_leaks_a_schema_once() {
        let schema_json =
            json!({ "type": "object", "properties": { PATH_PROP: { "type": "string" } } });
        let first = try_from_json(&schema_json).unwrap();
        assert!(ptr::eq(first, try_from_json(&schema_json).unwrap()));
    }

    #[test]
    fn try_from_json_does_not_cache_a_broken_schema() {
        let broken = json!({ "type": "array" });
        assert_eq!(try_from_json(&broken).unwrap_err(), ARRAY_MISSING_ITEMS);
        assert_eq!(try_from_json(&broken).unwrap_err(), ARRAY_MISSING_ITEMS);
    }

    #[test_case(json!({}) ; "empty_schema")]
    #[test_case(json!({"description": ANY_DESCRIPTION}) ; "description_only")]
    fn try_from_json_without_properties_is_any(schema_json: Value) {
        let schema = try_from_json(&schema_json).unwrap();
        assert!(matches!(schema, ParamSchema::Any { .. }));
        assert!(validate(schema, json!({"anything": 1})).is_ok());
    }

    #[test]
    fn coerce_stringified_array_with_escaped_inner_quotes() {
        let edits = r#"[{"old_string": "const x = { \"color\": 1 };", "new_string": "fixed"}]"#;
        let input = json!({"path": "/x", "edits": edits});
        let out = validate(&MULTIEDIT_LIKE, input).unwrap();
        assert_eq!(out["edits"][0]["new_string"], "fixed");
    }

    #[test]
    fn coerce_single_object_wrapped_as_array() {
        let input = json!({
            "path": "/x",
            "edits": {"old_string": "a", "new_string": "b"}
        });
        let out = validate(&MULTIEDIT_LIKE, input).unwrap();
        assert_eq!(out["edits"][0]["old_string"], "a");
    }

    /// The shape models send to `question` when they flatten one question.
    fn question_like() -> &'static ParamSchema {
        try_from_json(&json!({
            "type": "object",
            "required": ["questions"],
            "properties": {
                "questions": {
                    "type": "array",
                    "accept_single": true,
                    "items": {
                        "type": "object",
                        "required": ["question"],
                        "properties": {
                            "question": { "type": "string" },
                            "header": { "type": "string" },
                            "options": {
                                "type": "array",
                                "items": {
                                    "type": "object",
                                    "required": ["label"],
                                    "properties": { "label": { "type": "string" } },
                                },
                            },
                        },
                    },
                },
            },
        }))
        .unwrap()
    }

    #[test]
    fn accept_single_wraps_a_flattened_item() {
        let out = validate(
            question_like(),
            json!({
                "question": "Pick a color",
                "header": "Color",
                "options": r#"[{"label": "Red"}]"#,
            }),
        )
        .unwrap();
        assert_eq!(out["questions"][0]["question"], "Pick a color");
        assert_eq!(out["questions"][0]["options"][0]["label"], "Red");
    }

    #[test]
    fn accept_single_needs_every_required_item_field() {
        let err = validate(question_like(), json!({"header": "Color"})).unwrap_err();
        assert!(matches!(err.kind, ToolInputErrorKind::Missing { .. }));
        assert_eq!(err.path.to_string(), "questions");
    }

    #[test]
    fn coerce_stringified_single_object_wrapped_as_array() {
        let input = json!({
            "path": "/x",
            "edits": r#"{"old_string": "a", "new_string": "b"}"#
        });
        let out = validate(&MULTIEDIT_LIKE, input).unwrap();
        assert_eq!(out["edits"][0]["old_string"], "a");
    }

    #[test_case("[{\"old_string\": \"a\n\tb\", \"new_string\": \"c\"}]",        "a\n\tb"   ; "line_break_and_tab")]
    #[test_case("[\n\t{\"old_string\": \"a\r\nb\", \"new_string\": \"c\"}\n]",   "a\r\nb"   ; "whitespace_between_tokens_is_kept")]
    #[test_case("[{\"old_string\": \"\\\"a\nb\\\"\", \"new_string\": \"c\"}]", "\"a\nb\"" ; "next_to_escaped_quotes")]
    fn raw_control_characters_in_stringified_json_are_kept(edits: &str, old_string: &str) {
        let out = validate(&MULTIEDIT_LIKE, json!({"path": "/x", "edits": edits})).unwrap();
        assert_eq!(out["edits"][0]["old_string"], old_string);
    }

    #[test]
    fn prose_string_where_array_expected_still_errors() {
        let input = json!({"path": "/x", "edits": "please edit the file"});
        let err = validate(&MULTIEDIT_LIKE, input).unwrap_err();
        assert!(matches!(
            err.kind,
            ToolInputErrorKind::TypeMismatch {
                expected: ParamKind::Array,
                ..
            }
        ));
    }

    #[test_case(&EDIT_ENTRY,  r#"{"tool": "bash">"#,                          ParamKind::Object ; "truncated_object")]
    #[test_case(&EDITS_ARRAY, r#"[{"tool": "bash">"#,                         ParamKind::Array  ; "truncated_array")]
    #[test_case(&EDIT_ENTRY,  r#"{"a": "b"c" >"#,                             ParamKind::Object ; "stray_quote_then_punctuation")]
    #[test_case(&EDIT_ENTRY,  r#"{"old_string": "a", "new_string": "\d+"}"#,  ParamKind::Object ; "invalid_escape")]
    #[test_case(&EDIT_ENTRY,  "{\"old_string\": \"a\\\n\", \"new_string\": \"b\"}", ParamKind::Object ; "backslash_before_a_raw_line_break")]
    #[test_case(&EDIT_ENTRY,  "{\"old_string\": \"a\", \"new_string\": \"'\\n'\nb\"}", ParamKind::Object ; "raw_line_break_next_to_an_ambiguous_escape")]
    fn malformed_stringified_json_is_a_type_error(
        schema: &ParamSchema,
        malformed: &str,
        wanted: ParamKind,
    ) {
        let err = validate(schema, json!(malformed)).unwrap_err();
        assert!(
            matches!(
                err.kind,
                ToolInputErrorKind::TypeMismatch {
                    expected,
                    got: ParamKind::String,
                    ..
                } if expected == wanted
            ),
            "render: {err}"
        );
    }

    const ALIAS_SCHEMA: ParamSchema = ParamSchema::Object {
        properties: &[
            ("path", &STR_PRIM, true, &["file_path"], ""),
            ("content", &STR_PRIM, true, &[], ""),
        ],
        description: "",
    };

    #[test_case(json!({"file_path": "/x", "content": "hi"}), "/x" ; "alias_resolves_to_canonical")]
    #[test_case(json!({"path": "/real", "file_path": "/alias", "content": "hi"}), "/real" ; "canonical_wins_over_alias")]
    fn alias_resolution(input: Value, expected_path: &str) {
        let out = validate(&ALIAS_SCHEMA, input).unwrap();
        assert_eq!(out["path"], expected_path);
    }

    #[test_case(json!({"alias": "file_path"}), json!({"file_path": "/x"}) ; "single_string_alias")]
    #[test_case(json!({"alias": ["file_path", "fp"]}), json!({"fp": "/x"}) ; "array_alias")]
    fn try_from_json_alias_parsing(alias_field: Value, input: Value) {
        let mut schema_json = json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "required": true },
            }
        });
        schema_json["properties"]["path"]
            .as_object_mut()
            .unwrap()
            .extend(alias_field.as_object().unwrap().clone());
        let schema = try_from_json(&schema_json).unwrap();
        assert!(validate(schema, input).is_ok());
    }

    #[test_case(json!({"type": "string"}) ; "type_string_root")]
    #[test_case(json!({"type": "integer"}) ; "type_integer_root")]
    #[test_case(json!({"type": "boolean"}) ; "type_boolean_root")]
    #[test_case(json!({"type": "array", "items": {"type": "string"}}) ; "type_array_root")]
    fn sanitize_typed_root_is_unchanged(input: Value) {
        let result = sanitize_tool_input_schema(input.clone());
        assert_eq!(result, input);
    }

    #[test_case(json!({}), json!({"type": "object", "properties": {}, "additionalProperties": true}) ; "empty_root")]
    #[test_case(json!(null), json!({"type": "object", "properties": {}, "additionalProperties": true}) ; "missing_root")]
    #[test_case(json!({"description": ANY_DESCRIPTION}), json!({"description": ANY_DESCRIPTION, "type": "object", "properties": {}, "additionalProperties": true}) ; "description_only_root")]
    #[test_case(json!({"required": ["path"]}), json!({"type": "object", "properties": {}, "required": [], "additionalProperties": true}) ; "typeless_root")]
    #[test_case(json!({"enum": [1, 2, 3]}), json!({"enum": [1, 2, 3], "type": "object", "properties": {}, "additionalProperties": true}) ; "enum_root")]
    fn sanitize_forces_object_root(input: Value, expected: Value) {
        let result = sanitize_tool_input_schema(input);
        assert_eq!(result, expected, "{ROOT_IS_NEVER_EMPTY}");
    }

    #[test_case(json!({}) ; "empty_schema_any")]
    #[test_case(json!({"description": ANY_DESCRIPTION}) ; "description_only_any")]
    fn sanitize_keeps_nested_any_open(any_schema: Value) {
        let input = json!({"type": "object", "properties": { ANY_PROP: any_schema }});
        assert_eq!(sanitize_tool_input_schema(input.clone()), input);
    }

    #[test_case(json!({"type": "object", "required": {}}), json!({"type": "object", "properties": {}, "required": [], "additionalProperties": true}) ; "required_object")]
    #[test_case(json!({"type": "object", "required": {"foo": true}}), json!({"type": "object", "properties": {}, "required": [], "additionalProperties": true}) ; "required_object_with_content")]
    fn sanitize_required_object_to_array(input: Value, expected: Value) {
        let result = sanitize_tool_input_schema(input);
        assert_eq!(result, expected);
    }

    #[test_case(json!({"type": "array", "prefixItems": [{"type": "string"}]}), json!({"type": "array", "items": {"type": "string"}}) ; "prefixitems_to_items")]
    fn sanitize_prefixitems_to_items(input: Value, expected: Value) {
        let result = sanitize_tool_input_schema(input);
        assert_eq!(result, expected);
    }

    #[test_case(json!({"type": "object", "properties": {"foo": {"type": "string"}}, "required": ["foo", "bar"]}), json!({"type": "object", "properties": {"foo": {"type": "string"}}, "required": ["foo"]}) ; "required_filters_missing_props")]
    fn sanitize_required_filters_missing_properties(input: Value, expected: Value) {
        let result = sanitize_tool_input_schema(input);
        assert_eq!(result, expected);
    }

    #[test_case(json!({"type": "object", "properties": {"foo": {"type": "string", "prefixItems": [{"type": "integer"}]}}}), json!({"type": "object", "properties": {"foo": {"type": "array", "items": {"type": "integer"}}}}) ; "nested_prefixitems")]
    fn sanitize_nested_prefixitems(input: Value, expected: Value) {
        let result = sanitize_tool_input_schema(input);
        assert_eq!(result, expected);
    }

    #[test]
    fn sanitize_does_not_wrap_primitive_properties() {
        let input = json!({
            "type": "object",
            "properties": {
                "command": {"type": "string"},
                "timeout": {"type": "integer"}
            },
            "required": ["command"],
            "additionalProperties": false
        });
        let result = sanitize_tool_input_schema(input.clone());
        assert_eq!(result, input);
    }

    #[test]
    fn sanitize_preserves_valid_schema() {
        let valid = json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "count": {"type": "integer"}
            },
            "required": ["path"],
            "additionalProperties": false
        });
        let result = sanitize_tool_input_schema(valid.clone());
        assert_eq!(result, valid);
    }

    #[test]
    fn sanitize_leaves_primitive_with_description_unchanged() {
        let input = json!({
            "type": "string",
            "description": "A string value"
        });
        let result = sanitize_tool_input_schema(input.clone());
        assert_eq!(result, input);
    }

    #[test_case(json!({"type": ["string", "null"]}) ; "type_union")]
    #[test_case(json!({"type": ["object", "null"], "properties": {}}) ; "nullable_object_union")]
    #[test_case(json!({"type": ["array", "null"], "items": {"type": "string"}}) ; "nullable_array_union")]
    #[test_case(json!({"type": ["string", "null"], "enum": ["a"]}) ; "nullable_enum_union")]
    fn sanitize_leaves_unrecognized_untouched(input: Value) {
        let result = sanitize_tool_input_schema(input.clone());
        assert_eq!(result, input);
    }

    #[test_case(json!({"enum": ["wire_to_labels", "labels_to_wire"]}), json!({"type": "string", "enum": ["wire_to_labels", "labels_to_wire"]}) ; "string_enum")]
    #[test_case(json!({"enum": [1, 2, 3]}), json!({"type": "integer", "enum": [1, 2, 3]}) ; "integer_enum")]
    #[test_case(json!({"enum": [true, false]}), json!({"type": "boolean", "enum": [true, false]}) ; "boolean_enum")]
    #[test_case(json!({"const": "fast"}), json!({"type": "string", "const": "fast"}) ; "string_const")]
    #[test_case(json!({"enum": [1, 2.5]}), json!({"type": "number", "enum": [1, 2.5]}) ; "number_enum")]
    #[test_case(json!({"type": "object", "additionalProperties": {"enum": ["a", "b"]}}), json!({"type": "object", "properties": {}, "additionalProperties": {"type": "string", "enum": ["a", "b"]}}) ; "additional_properties_enum")]
    #[test_case(json!({"not": {"enum": ["a", "b"]}}), json!({"not": {"type": "string", "enum": ["a", "b"]}}) ; "not_enum")]
    #[test_case(json!({"$defs": {"Mode": {"enum": ["a", "b"]}}}), json!({"$defs": {"Mode": {"type": "string", "enum": ["a", "b"]}}}) ; "defs_enum")]
    #[test_case(json!({"definitions": {"Mode": {"enum": ["a", "b"]}}}), json!({"definitions": {"Mode": {"type": "string", "enum": ["a", "b"]}}}) ; "definitions_enum")]
    fn sanitize_infers_type_for_typeless_literals(input: Value, expected: Value) {
        let nested = json!({"type": "object", "properties": { ANY_PROP: input }});
        let result = sanitize_tool_input_schema(nested);
        assert_eq!(result["properties"][ANY_PROP], expected);
    }

    #[test]
    fn sanitize_infers_type_inside_combinators() {
        let input = json!({
            "type": "object",
            "properties": {
                "mode": {"anyOf": [{"enum": ["fast", "slow"]}, {"type": "boolean"}]}
            }
        });
        let result = sanitize_tool_input_schema(input);
        assert_eq!(
            result["properties"]["mode"]["anyOf"],
            json!([{"type": "string", "enum": ["fast", "slow"]}, {"type": "boolean"}])
        );
    }

    #[test]
    fn sanitize_keeps_oneof_branch_required_lists() {
        let input = json!({
            "type": "object",
            "properties": {
                "target": {
                    "oneOf": [
                        {"type": "object", "required": ["path"]},
                        {"type": "object", "required": ["url"]}
                    ]
                }
            }
        });
        let result = sanitize_tool_input_schema(input.clone());
        assert_eq!(result, input);
    }

    #[test]
    fn sanitize_keeps_allof_extension_fields() {
        let input = json!({
            "type": "object",
            "properties": {
                "config": {
                    "allOf": [
                        {"type": "object", "properties": {"base": {"type": "string"}}, "required": ["base"]},
                        {"type": "object", "properties": {"extra": {"enum": ["a", "b"]}}}
                    ]
                }
            }
        });
        let result = sanitize_tool_input_schema(input.clone());
        assert_eq!(
            result["properties"]["config"]["allOf"][1]["properties"]["extra"],
            json!({"type": "string", "enum": ["a", "b"]})
        );
        assert_eq!(
            result["properties"]["config"]["allOf"][0],
            input["properties"]["config"]["allOf"][0]
        );
    }

    #[test_case(json!({"enum": ["fast", 1]}) ; "mixed_enum")]
    #[test_case(json!({"enum": ["fast", null]}) ; "nullable_enum")]
    #[test_case(json!({"enum": [{}]}) ; "object_enum")]
    #[test_case(json!({"const": null}) ; "null_const")]
    fn sanitize_leaves_ambiguous_literals_typeless(literals: Value) {
        let input = json!({"type": "object", "properties": { ANY_PROP: literals }});
        assert_eq!(sanitize_tool_input_schema(input.clone()), input);
    }

    #[test]
    fn sanitize_leaves_nested_unrecognized_untouched() {
        let input = json!({
            "type": "object",
            "properties": {
                "mode": {"enum": ["fast", 1]},
                "name": {"type": ["string", "null"]},
                "tags": {"items": {"type": "string"}}
            }
        });
        let result = sanitize_tool_input_schema(input.clone());
        assert_eq!(result, input);
    }

    #[test]
    fn sanitize_keeps_type_union_when_converting_prefix_items() {
        let input = json!({
            "type": "object",
            "properties": {
                "pair": {"type": ["array", "null"], "prefixItems": [{"type": "string"}]}
            }
        });
        let result = sanitize_tool_input_schema(input);
        assert_eq!(
            result["properties"]["pair"],
            json!({"type": ["array", "null"], "items": {"type": "string"}})
        );
    }

    #[test_case(json!({"type": "object"}), json!({"type": "object", "properties": {}, "additionalProperties": true}) ; "open_object_root")]
    #[test_case(json!({"type": "object", "properties": {"a": {"type": "string"}}}), json!({"type": "object", "properties": {"a": {"type": "string"}}}) ; "declared_properties_untouched")]
    #[test_case(json!({"type": "object", "additionalProperties": false}), json!({"type": "object", "properties": {}, "additionalProperties": false}) ; "explicitly_closed_kept")]
    #[test_case(json!({"type": "object", "additionalProperties": {"type": "string"}}), json!({"type": "object", "properties": {}, "additionalProperties": {"type": "string"}}) ; "map_value_schema_kept")]
    fn sanitize_marks_propertyless_objects_open(input: Value, expected: Value) {
        let result = sanitize_tool_input_schema(input);
        assert_eq!(result, expected);
    }

    #[test]
    fn map_properties_still_work() {
        let schema = json!({
            "type": "object",
            "properties": {
                "question": {"type": "string"},
                "header": {"type": "string"}
            },
            "required": ["question"]
        });
        let param_schema = try_from_json(&schema).unwrap();
        let json_schema = to_json_schema(param_schema);
        let props = json_schema["properties"].as_object().unwrap();
        assert!(props.contains_key("question"));
        assert!(props.contains_key("header"));
    }

    #[test]
    fn normalize_properties_converts_array_to_ordered_map() {
        let schema = json!({
            "type": "object",
            "properties": [
                {"name": "question", "type": "string"},
                {"name": "header", "type": "string"},
                {"name": "options", "type": "array", "items": {"type": "string"}},
                {"name": "multiSelect", "type": "boolean"}
            ]
        });
        let result = normalize_properties(schema).unwrap();
        let props = result["properties"].as_object().unwrap();
        let keys: Vec<&str> = props.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            vec!["question", "header", "options", "multiSelect"],
            "array-form properties must preserve their declared order"
        );
        assert!(props["question"].get("name").is_none());
    }

    #[test]
    fn normalize_properties_leaves_numeric_key_map_unchanged() {
        // Property names that parse as numbers are still a map: mlua turns
        // Lua lists into JSON arrays, so only arrays are the array form.
        let schema = json!({
            "type": "object",
            "properties": {
                "2024": {"type": "string"},
                "2025": {"type": "string"}
            }
        });
        let result = normalize_properties(schema.clone()).unwrap();
        assert_eq!(result, schema);
    }

    #[test]
    fn normalize_properties_recurses_into_nested_schemas() {
        let schema = json!({
            "type": "object",
            "properties": [
                {
                    "name": "questions",
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": [
                            {"name": "question", "type": "string"},
                            {"name": "header", "type": "string"}
                        ]
                    }
                }
            ]
        });
        let result = normalize_properties(schema).unwrap();
        let nested = &result["properties"]["questions"]["items"]["properties"];
        let keys: Vec<&str> = nested
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, vec!["question", "header"]);
    }

    #[test]
    fn normalize_properties_leaves_map_unchanged() {
        let schema = json!({
            "type": "object",
            "properties": {
                "question": {"type": "string"},
                "header": {"type": "string"}
            }
        });
        let result = normalize_properties(schema.clone()).unwrap();
        assert_eq!(result, schema);
    }

    #[test]
    fn normalize_properties_map_outside_list_inside() {
        // Top-level properties is a map, but a nested schema uses the list form.
        // The recursion must still convert the nested list.
        let schema = json!({
            "type": "object",
            "properties": {
                "questions": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": [
                            {"name": "question", "type": "string"},
                            {"name": "header", "type": "string"}
                        ]
                    }
                }
            }
        });
        let result = normalize_properties(schema).unwrap();
        let nested = &result["properties"]["questions"]["items"]["properties"];
        let keys: Vec<&str> = nested
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, vec!["question", "header"]);
    }

    #[test]
    fn array_properties_require_name_field() {
        let schema = json!({
            "type": "object",
            "properties": [
                {"type": "string"}
            ]
        });
        let error = normalize_properties(schema).unwrap_err();
        assert_eq!(error, MSG_ARRAY_ITEM_MISSING_NAME);
    }
}
