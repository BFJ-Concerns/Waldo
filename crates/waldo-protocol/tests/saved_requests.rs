//! Requests as callers of this schema major write them, which every later
//! build of the same major has to read and write alike.
//!
//! They are saved in `every-request.json`, in the corpus directory named for
//! the major. A failure here on a change to a wire type means the change
//! breaks callers already in use: `SCHEMA_MAJOR_VERSION` says what goes with
//! that. A new operation or optional field breaks none, and is added to the
//! file.

use std::{collections::BTreeSet, env, fs};

use serde_json::{Map, Value};
use waldo_protocol::{ClientMessage, SCHEMA_MAJOR_VERSION, published_schema};

fn saved_requests() -> Vec<Value> {
    // Cargo runs integration tests from the package directory.
    let path = env::current_dir()
        .expect("the test has a working directory")
        .join(format!(
            "../waldo-verification/corpus/v{SCHEMA_MAJOR_VERSION}/every-request.json"
        ));
    let text = fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{} is readable: {error}", path.display()));
    serde_json::from_str(&text).expect("the saved requests are a JSON array")
}

/// `value` without the fields it leaves null, as a caller may write it.
fn without_nulls(value: &Value) -> Value {
    match value {
        Value::Object(fields) => fields
            .iter()
            .filter(|(_, field)| !field.is_null())
            .map(|(name, field)| (name.clone(), without_nulls(field)))
            .collect::<Map<_, _>>()
            .into(),
        Value::Array(items) => items.iter().map(without_nulls).collect(),
        other => other.clone(),
    }
}

#[test]
fn every_saved_request_is_read_and_written_as_it_was() {
    for saved in saved_requests() {
        let read: ClientMessage = serde_json::from_value(saved.clone())
            .unwrap_or_else(|error| panic!("no longer read: {error}: {saved}"));
        // A field written that was not is one an earlier controller refuses.
        assert_eq!(serde_json::to_value(&read).unwrap(), saved);
        let brief = without_nulls(&saved);
        let read_brief: ClientMessage = serde_json::from_value(brief.clone())
            .unwrap_or_else(|error| panic!("an unset field is now required: {error}: {brief}"));
        assert_eq!(read_brief, read, "an unset field changed the request");
    }
}

/// A part of the published request schema: what a value of it can be, by
/// name, and the parts a value of it holds.
struct Part<'a> {
    definitions: &'a Value,
    name: String,
    schema: &'a Value,
}

impl<'a> Part<'a> {
    /// The part `schema` stands for, following a reference and passing over
    /// the null an optional field allows.
    fn of(definitions: &'a Value, within: &str, schema: &'a Value) -> Self {
        if let Some(reference) = schema["$ref"].as_str() {
            let name = reference.trim_start_matches("#/$defs/");
            return Self::of(definitions, name, &definitions[name]);
        }
        if let Some(choices) = schema["anyOf"].as_array() {
            let mut set = choices.iter().filter(|choice| choice["type"] != "null");
            let (Some(only), None) = (set.next(), set.next()) else {
                panic!("{within} is a choice this test cannot follow: {schema}");
            };
            return Self::of(definitions, within, only);
        }
        if schema["items"].is_object() {
            return Self::of(definitions, within, &schema["items"]);
        }
        Self {
            definitions,
            name: within.to_owned(),
            schema,
        }
    }

    /// The forms a value can take, each with its name: the variants of an
    /// enum, or the one form of anything else.
    fn forms(&self) -> Vec<(String, &'a Value)> {
        match self.schema["oneOf"].as_array() {
            Some(variants) if self.words().is_empty() => variants
                .iter()
                .map(|variant| {
                    let tag = variant["properties"]["type"]["const"]
                        .as_str()
                        .unwrap_or_else(|| panic!("a {} names its type: {variant}", self.name));
                    (format!("{}::{tag}", self.name), variant)
                })
                .collect(),
            _ => vec![(self.name.clone(), self.schema)],
        }
    }

    /// The fields of one of the forms, each with its full name.
    fn fields(&self, form: &str, schema: &'a Value) -> Vec<(&'a str, String, Self)> {
        let fields = schema["properties"].as_object();
        fields
            .into_iter()
            .flatten()
            .filter(|(field, _)| *field != "type")
            .map(|(field, schema)| {
                let name = format!("{form}.{field}");
                let part = Self::of(self.definitions, &name, schema);
                (field.as_str(), name, part)
            })
            .collect()
    }

    /// The words a value can be, where it is one of a set. The schema lists them
    /// bare, or each beside its description where they have one.
    fn words(&self) -> Vec<String> {
        let bare = self.schema["enum"].as_array().into_iter().flatten();
        let described = self.schema["oneOf"].as_array().into_iter().flatten();
        bare.chain(described.filter_map(|variant| variant.get("const")))
            .map(|word| format!("{}::{}", self.name, word.as_str().expect("a word")))
            .collect()
    }

    /// Adds the name of every form, field and word there is.
    fn collect(&self, all: &mut BTreeSet<String>) {
        all.extend(self.words());
        for (form, schema) in self.forms() {
            if all.insert(form.clone()) {
                for (_, name, part) in self.fields(&form, schema) {
                    all.insert(name);
                    part.collect(all);
                }
            }
        }
    }

    /// Adds the name of every form, field and word that `value` uses.
    fn collect_used(&self, value: &Value, used: &mut BTreeSet<String>) {
        if let Some(items) = value.as_array() {
            items.iter().for_each(|item| self.collect_used(item, used));
            return;
        }
        if !self.words().is_empty() {
            used.insert(format!("{}::{}", self.name, value.as_str().unwrap()));
        }
        let forms = self.forms();
        let (form, schema) = forms
            .iter()
            .find(|(_, schema)| {
                let tag = &schema["properties"]["type"]["const"];
                tag.is_null() || *tag == value["type"]
            })
            .unwrap_or_else(|| panic!("no {} is {value}", self.name));
        used.insert(form.clone());
        for (field, name, part) in self.fields(form, schema) {
            if let Some(value) = value.get(field).filter(|value| !value.is_null()) {
                used.insert(name);
                part.collect_used(value, used);
            }
        }
    }
}

#[test]
fn the_saved_requests_use_everything_a_request_can_hold() {
    let schema = serde_json::to_value(published_schema().client_messages).unwrap();
    let request = Part::of(&schema["$defs"], "ClientMessage", &schema);
    let (mut all, mut used) = (BTreeSet::new(), BTreeSet::new());
    request.collect(&mut all);
    for saved in saved_requests() {
        request.collect_used(&saved, &mut used);
    }
    for expected in [
        "ClientMessage::handover",
        "HandoverRequest.desktop",
        "PointerButton::back",
        "Predicate::element_state.present",
    ] {
        assert!(all.contains(expected), "{expected} is not in {all:?}");
    }
    let unsaved: Vec<_> = all.difference(&used).collect();
    assert!(
        unsaved.is_empty(),
        "add a request to every-request.json that uses each of these: {unsaved:?}"
    );
}
