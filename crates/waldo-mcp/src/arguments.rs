//! How a tool's arguments are described to an agent, and read from it.

use schemars::{JsonSchema, Schema, generate::SchemaSettings, transform::RecursiveTransform};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use waldo_protocol::{ErrorCode, ProtocolError};

/// What is wrong with a call's arguments, a line for each fault found.
#[derive(Debug, Default)]
pub(crate) struct Faults(Vec<String>);

impl Faults {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn extend(&mut self, others: Self) {
        self.0.extend(others.0);
    }

    /// Adds that each of `places` holds something other than an object with one
    /// property, where the property's name says which of `T`'s alternatives it
    /// is. The names are told once for all the places, as there can be many of
    /// both. Serde would say only that it wants a map with a single key.
    pub(crate) fn add_unnamed<T: JsonSchema>(&mut self, places: &[String]) {
        if places.is_empty() {
            return;
        }
        let schema = schema::<T>();
        let names: Vec<_> = schema
            .get("properties")
            .and_then(Value::as_object)
            .into_iter()
            .flat_map(Map::keys)
            .map(|name| format!("`{name}`"))
            .collect();
        self.0.push(format!(
            "`{}`: expected an object with one property, whose name is one of {}",
            places.join("`, `"),
            names.join(", ")
        ));
    }
}

impl From<Faults> for ProtocolError {
    fn from(faults: Faults) -> Self {
        Self {
            code: ErrorCode::InvalidRequest,
            message: format!(
                "nothing was done, as the arguments are not what this tool takes: {}",
                faults.0.join("; ")
            ),
            retryable: false,
        }
    }
}

/// Whether `value` is an object with one property, as each alternative of an
/// enum is sent.
pub(crate) fn has_one_property(value: &Value) -> bool {
    value.as_object().is_some_and(|object| object.len() == 1)
}

/// Reads one value an agent sent, which stands at `place` in its arguments, or
/// says which part of it is wrong and what was expected there.
pub(crate) fn decode<T: DeserializeOwned>(value: Value, place: &str) -> Result<T, Faults> {
    serde_path_to_error::deserialize(value).map_err(|error| {
        let path = error.path().to_string();
        let place = match path.as_str() {
            "." => place.to_owned(),
            path if place.is_empty() || path.starts_with('[') => format!("{place}{path}"),
            path => format!("{place}.{path}"),
        };
        let fault = without_text_values(&error.into_inner().to_string());
        Faults(vec![if place.is_empty() {
            fault
        } else {
            format!("`{place}`: {fault}")
        }])
    })
}

/// Serde's account of a fault, with the name it did not know kept and a text
/// that stood where another kind of value goes left out: that could be what was
/// to be typed or put on the clipboard, which no result repeats.
fn without_text_values(fault: &str) -> String {
    for mismatch in ["invalid type: string", "invalid value: string"] {
        if fault.starts_with(mismatch)
            && let Some(expected) = fault.rfind(", expected ")
        {
            return format!("{mismatch}{}", &fault[expected..]);
        }
    }
    fault.to_owned()
}

/// The schema a tool is listed with: what `T` takes, in as little room as says
/// it, since a client may pass on no more than so much.
///
/// It leaves out what an agent has no use for: how a number is stored, and that
/// a field which is not listed is refused.
pub(crate) fn schema<T: JsonSchema>() -> Schema {
    let mut settings = SchemaSettings::draft2020_12();
    settings.meta_schema = None;
    settings
        .with_transform(RecursiveTransform(leave_out_what_no_agent_uses))
        .with_transform(RecursiveTransform(join_alternatives_of_one_key))
        .into_generator()
        .into_root_schema_for::<T>()
}

fn leave_out_what_no_agent_uses(schema: &mut Schema) {
    schema.remove("title");
    schema.remove("format");
    if schema.get("additionalProperties") == Some(&json!(false)) {
        schema.remove("additionalProperties");
    }
    if schema.get("minimum") == Some(&json!(0)) {
        schema.remove("minimum");
    }
    if schema.get("maximum") == Some(&json!(u8::MAX)) {
        schema.remove("maximum");
    }
}

/// Lists alternatives that are each an object with one key of its own, as an
/// enum's are, as the properties of one object that has one of them. It says
/// the same in about half the room.
fn join_alternatives_of_one_key(schema: &mut Schema) {
    let Some(Value::Array(alternatives)) = schema.get("oneOf") else {
        return;
    };
    let Some(properties) = alternatives
        .iter()
        .map(only_property)
        .collect::<Option<Map<_, _>>>()
    else {
        return;
    };
    schema.remove("oneOf");
    schema.insert("type".into(), "object".into());
    schema.insert("properties".into(), properties.into());
    schema.insert("maxProperties".into(), 1.into());
}

/// The key and value of an object schema that requires one property and has no
/// other, with what the object's description says of it.
fn only_property(alternative: &Value) -> Option<(String, Value)> {
    let properties = alternative.get("properties")?.as_object()?;
    let (key, value) = properties.iter().next()?;
    if properties.len() != 1 || alternative.get("required")? != &json!([key]) {
        return None;
    }
    let mut value = value.clone();
    if let Some(description) = alternative.get("description") {
        value
            .as_object_mut()?
            .insert("description".into(), description.clone());
    }
    Some((key.clone(), value))
}

#[cfg(test)]
mod tests {
    use schemars::JsonSchema;
    use serde_json::json;
    use waldo_protocol::{ProtocolError, QueryRequest};

    use super::{Faults, decode, schema};

    /// What an agent is told of `value`, sent for a `T`.
    fn refusal<T: serde::de::DeserializeOwned>(value: serde_json::Value) -> String {
        let Err(faults) = decode::<T>(value, "") else {
            panic!("the value was taken");
        };
        ProtocolError::from(faults).message
    }

    #[test]
    fn a_refusal_names_what_was_sent_and_what_was_expected() {
        let unknown = refusal::<QueryRequest>(json!({"include_windows": true, "screen": 1}));
        assert!(unknown.contains("unknown field `screen`"), "{unknown}");
        assert!(unknown.contains("`desktop`"), "{unknown}");

        let mistyped = refusal::<QueryRequest>(json!({"include_windows": 7}));
        assert!(
            mistyped.contains("`include_windows`: invalid type: integer `7`, expected a boolean"),
            "{mistyped}"
        );
    }

    #[test]
    fn a_text_in_the_wrong_place_is_not_repeated() {
        let refused = refusal::<QueryRequest>(json!({"include_windows": "hunter2, expected x"}));
        assert!(
            refused.contains("`include_windows`: invalid type: string, expected a boolean"),
            "{refused}"
        );
        assert!(!refused.contains("hunter2"), "{refused}");
    }

    #[test]
    fn every_fault_is_told_in_one_refusal() {
        let mut faults = Faults::default();
        for index in 0..2 {
            faults.extend(decode::<u8>(json!(null), &format!("[{index}]")).unwrap_err());
        }
        let message = ProtocolError::from(faults).message;
        assert!(message.contains("`[0]`: "), "{message}");
        assert!(message.contains("`[1]`: "), "{message}");
    }

    #[test]
    fn alternatives_of_one_key_are_listed_as_one_object() {
        #[derive(JsonSchema)]
        #[schemars(rename_all = "snake_case")]
        #[expect(dead_code, reason = "only its schema is looked at")]
        enum Choice {
            /// One number.
            Number(u8),
            Pair {
                left: u8,
                right: u8,
            },
        }

        assert_eq!(
            serde_json::to_value(schema::<Choice>()).unwrap(),
            json!({
                "type": "object",
                "maxProperties": 1,
                "properties": {
                    "number": {"type": "integer", "description": "One number."},
                    "pair": {
                        "type": "object",
                        "properties": {
                            "left": {"type": "integer"},
                            "right": {"type": "integer"}
                        },
                        "required": ["left", "right"]
                    }
                }
            })
        );
    }
}
