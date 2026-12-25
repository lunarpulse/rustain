//! The load boundary: what a scene file must look like before it is decoded into
//! the typed model.
//!
//! Two things `serde_json::Value` and serde's derives forgive that the published
//! schema (`scene-v1.schema.json`) does not:
//!
//! * a duplicate object member, where the later one silently replaces the earlier;
//! * a shape that is not the schema's: a struct written as a positional array, a
//!   string enum written as `{"variant": null}`, an operation or persona field
//!   written as an explicit `null` (which reads as "absent").
//!
//! [`parse`] rejects the first while reading the text, and [`check_shapes`] walks the
//! parsed tree against the schema's structural shapes. Unknown *fields* are left to
//! the typed model, whose structs deny them.

use std::fmt;

use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value};

/// Parse one JSON document, rejecting a duplicate member anywhere in it.
///
/// # Errors
/// Malformed JSON, or an object that names a member twice.
pub(super) fn parse(json: &str) -> Result<Value, serde_json::Error> {
    serde_json::from_str::<NoDuplicates>(json).map(|value| value.0)
}

struct NoDuplicates(Value);

impl<'de> Deserialize<'de> for NoDuplicates {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(ValueVisitor).map(Self)
    }
}

struct ValueVisitor;

impl<'de> Visitor<'de> for ValueVisitor {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any JSON value")
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
        Ok(Value::Bool(v))
    }

    fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
        Ok(Value::Number(v.into()))
    }

    fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
        Ok(Value::Number(v.into()))
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Value, E> {
        Number::from_f64(v)
            .map(Value::Number)
            .ok_or_else(|| E::custom("a number JSON cannot represent"))
    }

    fn visit_str<E>(self, v: &str) -> Result<Value, E> {
        Ok(Value::String(v.to_owned()))
    }

    fn visit_string<E>(self, v: String) -> Result<Value, E> {
        Ok(Value::String(v))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut items = Vec::new();
        while let Some(NoDuplicates(item)) = seq.next_element()? {
            items.push(item);
        }
        Ok(Value::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Value, A::Error> {
        let mut map = Map::new();
        while let Some(key) = access.next_key::<String>()? {
            if map.contains_key(&key) {
                return Err(de::Error::custom(format!("duplicate member `{key}`")));
            }
            let NoDuplicates(value) = access.next_value()?;
            map.insert(key, value);
        }
        Ok(Value::Object(map))
    }
}

/// The structural shape of one value. No shape accepts `null`: the schema has no
/// nullable position.
enum Shape {
    /// A JSON object. Members named here must have their shape; others are the typed model's.
    Object(&'static [(&'static str, Shape)]),
    Array(&'static Shape),
    String,
    Number,
    /// A literal string, or an object holding `ref`.
    Operand,
}

const OPERAND_REF: Shape = Shape::Object(&[("ref", Shape::String)]);
const AWAIT: Shape = Shape::Object(&[
    ("kind", Shape::String),
    ("text", Shape::String),
    ("as", Shape::String),
    ("ref", Shape::String),
    ("timeout_ms", Shape::Number),
]);
const INPUT: Shape = Shape::Object(&[
    ("kind", Shape::String),
    ("value", Shape::Operand),
    ("ref", Shape::String),
    ("choice", Shape::String),
]);
const TRANSFER: Shape = Shape::Object(&[("ref", Shape::String), ("to", Shape::String)]);
const COMMAND: Shape = Shape::Object(&[("kind", Shape::String), ("peer", Shape::String)]);
const STEP: Shape = Shape::Object(&[
    ("side", Shape::String),
    ("await", AWAIT),
    ("input", INPUT),
    ("transfer", TRANSFER),
    ("command", COMMAND),
]);
const BLOCK: Shape = Shape::Object(&[
    ("type", Shape::String),
    ("text", Shape::String),
    ("name", Shape::String),
    ("input", Shape::Object(&[])),
]);
const TURN: Shape = Shape::Object(&[
    ("expect", Shape::Operand),
    ("content", Shape::Array(&BLOCK)),
    ("stop_reason", Shape::String),
    (
        "usage",
        Shape::Object(&[
            ("input_tokens", Shape::Number),
            ("output_tokens", Shape::Number),
        ]),
    ),
]);
const PERSONA: Shape = Shape::Object(&[("turns", Shape::Array(&TURN))]);
const SCENE: Shape = Shape::Object(&[
    ("version", Shape::Number),
    ("id", Shape::Number),
    ("scene", Shape::String),
    ("requires", Shape::Array(&Shape::Number)),
    (
        "playbook",
        Shape::Object(&[
            ("type", Shape::String),
            ("expect", Shape::String),
            ("proves", Shape::String),
        ]),
    ),
    ("steps", Shape::Array(&STEP)),
    (
        "personas",
        Shape::Object(&[("hq", PERSONA), ("srv", PERSONA)]),
    ),
]);

/// The room pack's scene (`scene-v2.schema.json`): version 1's steps and turns, the
/// closed set of four persona keys.
const ROOM_SCENE: Shape = Shape::Object(&[
    ("version", Shape::Number),
    ("id", Shape::Number),
    ("scene", Shape::String),
    ("requires", Shape::Array(&Shape::Number)),
    (
        "playbook",
        Shape::Object(&[
            ("type", Shape::String),
            ("expect", Shape::String),
            ("proves", Shape::String),
        ]),
    ),
    ("steps", Shape::Array(&STEP)),
    (
        "personas",
        Shape::Object(&[
            ("dev", PERSONA),
            ("test", PERSONA),
            ("docs", PERSONA),
            ("design", PERSONA),
        ]),
    ),
]);

/// Check a parsed scene against the schema's structural shapes.
///
/// # Errors
/// The first position whose JSON type is not the schema's, with its path.
pub(super) fn check_shapes(scene: &Value) -> Result<(), String> {
    walk("", scene, &SCENE)
}

/// Check a parsed room scene against the version 2 schema's structural shapes.
///
/// # Errors
/// The first position whose JSON type is not the schema's, with its path.
pub(super) fn check_room_shapes(scene: &Value) -> Result<(), String> {
    walk("", scene, &ROOM_SCENE)
}

const fn kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

fn walk(at: &str, value: &Value, shape: &Shape) -> Result<(), String> {
    let wrong = |wanted: &str| {
        let place = if at.is_empty() { "the scene" } else { at };
        Err(format!("{place} must be {wanted}, found {}", kind(value)))
    };
    match shape {
        Shape::String if value.is_string() => Ok(()),
        Shape::String => wrong("a string"),
        Shape::Number if value.is_number() => Ok(()),
        Shape::Number => wrong("a number"),
        Shape::Operand => match value {
            Value::String(_) => Ok(()),
            Value::Object(_) => walk(at, value, &OPERAND_REF),
            _ => wrong("a string or an object with `ref`"),
        },
        Shape::Array(item) => {
            let Value::Array(items) = value else {
                return wrong("an array");
            };
            items
                .iter()
                .enumerate()
                .try_for_each(|(index, child)| walk(&format!("{at}[{index}]"), child, item))
        }
        Shape::Object(fields) => {
            let Value::Object(map) = value else {
                return wrong("a JSON object");
            };
            for (name, child_shape) in *fields {
                if let Some(child) = map.get(*name) {
                    let path = if at.is_empty() {
                        (*name).to_owned()
                    } else {
                        format!("{at}.{name}")
                    };
                    walk(&path, child, child_shape)?;
                }
            }
            Ok(())
        }
    }
}
