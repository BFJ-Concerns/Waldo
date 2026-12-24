//! The shipped desktop-control skill's literal JSON examples validate against
//! the shared wire types, and every action, predicate and desktop selector
//! variant the schema accepts has one.
//!
//! The skill is what a stock agent reads before its first Act, so an example
//! that the schema rejects, or a variant the skill never shows, is a defect
//! this test catches at the contract rather than in an agent's turn.
//!
//! The skill is its whole directory: `SKILL.md`, the body every session
//! loads, and the files under `references/` that the body sends the agent to
//! at the moment each applies. An example counts wherever in the directory
//! it is shown.

use std::{
    collections::BTreeSet,
    env, fs,
    path::{Path, PathBuf},
};

use serde_json::Value;
use waldo_protocol::{
    ActRequest, Action, DesktopSelector, ObserveRequest, Predicate, QueryRequest, SourceSelector,
    published_schema,
};

/// The directory the plugin ships the skill in.
fn skill_directory() -> PathBuf {
    // Cargo runs integration tests from the package directory.
    env::current_dir()
        .expect("the test has a working directory")
        .join("../../plugins/waldo/skills/desktop-control")
}

/// Every file of the skill, as its path from the skill's directory (the
/// path the body names it by) and its text, in path order.
fn skill_files() -> Vec<(String, String)> {
    fn collect(root: &Path, directory: &Path, files: &mut Vec<(String, String)>) {
        let entries = fs::read_dir(directory)
            .unwrap_or_else(|error| panic!("{} is readable: {error}", directory.display()));
        for entry in entries {
            let path = entry.expect("a directory entry is readable").path();
            if path.is_dir() {
                collect(root, &path, files);
                continue;
            }
            let name = path
                .strip_prefix(root)
                .expect("a skill file lies under the skill's directory")
                .to_str()
                .expect("a skill file's path is UTF-8")
                .to_owned();
            let text = fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("{} is UTF-8 text: {error}", path.display()));
            files.push((name, text));
        }
    }
    let root = skill_directory();
    let mut files = Vec::new();
    collect(&root, &root, &mut files);
    files.sort();
    assert!(
        files.iter().any(|(name, _)| name == "SKILL.md"),
        "the plugin ships the skill's body at {}",
        root.join("SKILL.md").display()
    );
    files
}

/// Every JSON object the skill shows, with the file and line it starts on.
fn skill_examples() -> Vec<(String, String)> {
    skill_files()
        .iter()
        .flat_map(|(name, text)| {
            json_examples(text)
                .into_iter()
                .map(move |(line, example)| (format!("{name}:{line}"), example))
        })
        .collect()
}

/// Every JSON object a text shows: an inline backtick span, or a fenced
/// `json` block, each with the line it starts on.
fn json_examples(text: &str) -> Vec<(usize, String)> {
    let mut examples = Vec::new();
    let mut fenced: Option<(usize, String)> = None;
    for (index, line) in text.lines().enumerate() {
        if let Some((start, body)) = fenced.as_mut() {
            if line.trim_start().starts_with("```") {
                examples.push((*start, body.clone()));
                fenced = None;
            } else {
                body.push_str(line);
                body.push('\n');
            }
            continue;
        }
        if line.trim_start().starts_with("```json") {
            fenced = Some((index + 1, String::new()));
            continue;
        }
        let mut rest = line;
        while let Some(start) = rest.find('`') {
            let after = &rest[start + 1..];
            let Some(length) = after.find('`') else {
                break;
            };
            let span = &after[..length];
            if span.starts_with('{') && span.ends_with('}') {
                examples.push((index + 1, span.to_owned()));
            }
            rest = &after[length + 1..];
        }
    }
    examples
}

fn client_schema() -> Value {
    serde_json::to_value(published_schema().client_messages).expect("the schema serialises")
}

/// The `type` tags of one tagged-enum definition in the client schema.
fn variant_tags(definition: &str) -> BTreeSet<String> {
    client_schema()["$defs"][definition]["oneOf"]
        .as_array()
        .unwrap_or_else(|| panic!("the {definition} definition is a oneOf over its variants"))
        .iter()
        .map(|variant| {
            variant["properties"]["type"]["const"]
                .as_str()
                .unwrap_or_else(|| panic!("each {definition} variant carries a constant type tag"))
                .to_owned()
        })
        .collect()
}

#[test]
fn every_json_example_in_the_skill_decodes_as_a_wire_type() {
    let actions = variant_tags("Action");
    let predicates = variant_tags("Predicate");
    let desktops = variant_tags("DesktopSelector");
    let mut failures = Vec::new();
    for (place, example) in skill_examples() {
        let value: Value = match serde_json::from_str(&example) {
            Ok(value) => value,
            Err(error) => {
                failures.push(format!("{place}: not JSON ({error}): {example}"));
                continue;
            }
        };
        let result = match value.get("type").and_then(Value::as_str) {
            Some(tag) if actions.contains(tag) => {
                // `window` names both an action and a source selector; an
                // object that is not the action may be the bare selector.
                match serde_json::from_value::<Action>(value.clone()) {
                    Ok(_) => Ok(()),
                    Err(as_action) => serde_json::from_value::<SourceSelector>(value)
                        .map(drop)
                        .map_err(|_| format!("as an action: {as_action}")),
                }
            }
            Some(tag) if predicates.contains(tag) => serde_json::from_value::<Predicate>(value)
                .map(drop)
                .map_err(|e| e.to_string()),
            Some(tag) if desktops.contains(tag) => serde_json::from_value::<DesktopSelector>(value)
                .map(drop)
                .map_err(|e| e.to_string()),
            Some(tag) => Err(format!(
                "{tag:?} is not an action, predicate or desktop selector tag"
            )),
            None if value.get("observation_id").is_some() => {
                serde_json::from_value::<ActRequest>(value)
                    .map(drop)
                    .map_err(|e| e.to_string())
            }
            None if value.get("source").is_some() => {
                serde_json::from_value::<ObserveRequest>(value)
                    .map(drop)
                    .map_err(|e| e.to_string())
            }
            None if value.get("include_windows").is_some() => {
                serde_json::from_value::<QueryRequest>(value)
                    .map(drop)
                    .map_err(|e| e.to_string())
            }
            // The `permission` tool's request is the MCP server's own and no
            // wire type; a test beside that tool decodes these. An empty one
            // asks what stands.
            None if ["live_desktop", "accounts", "needed"]
                .iter()
                .any(|field| value.get(field).is_some())
                || value.as_object().is_some_and(serde_json::Map::is_empty) =>
            {
                Ok(())
            }
            None => Err("no type tag and not a recognised request shape".to_owned()),
        };
        if let Err(reason) = result {
            failures.push(format!("{place}: {reason}: {example}"));
        }
    }
    assert!(
        failures.is_empty(),
        "skill examples the schema rejects:\n{}",
        failures.join("\n")
    );
}

/// The `type` tags the skill's examples show. A tag counts wherever it
/// appears: an action inside a request's `actions`, a predicate inside a
/// wait or a request's `verification`, a desktop selector inside a request's
/// `desktop`. A `source` subtree is a selector, and so is an example shown
/// bare that decodes as a selector and not as an action; their
/// `window`/`output` tags must not be credited as actions.
fn tags_shown_in_examples(examples: impl IntoIterator<Item = String>) -> BTreeSet<String> {
    fn collect_tags(value: &Value, shown: &mut BTreeSet<String>) {
        match value {
            Value::Object(fields) => {
                if let Some(tag) = fields.get("type").and_then(Value::as_str) {
                    shown.insert(tag.to_owned());
                }
                fields
                    .iter()
                    .filter(|(name, _)| name.as_str() != "source")
                    .for_each(|(_, field)| collect_tags(field, shown));
            }
            Value::Array(items) => items.iter().for_each(|item| collect_tags(item, shown)),
            _ => {}
        }
    }
    let mut shown = BTreeSet::new();
    for example in examples {
        if let Ok(value) = serde_json::from_str::<Value>(&example)
            && !is_bare_source_selector(&value)
        {
            collect_tags(&value, &mut shown);
        }
    }
    shown
}

/// Whether an example is a source selector on its own, such as
/// `{"type":"window","window_id":"16"}`, rather than the action whose tag it
/// shares.
fn is_bare_source_selector(value: &Value) -> bool {
    serde_json::from_value::<Action>(value.clone()).is_err()
        && serde_json::from_value::<SourceSelector>(value.clone()).is_ok()
}

#[test]
fn a_bare_window_selector_is_not_an_example_of_the_window_action() {
    let selector = r#"{"type":"window","window_id":"16"}"#;
    let observe = r#"{"source":{"type":"window","window_id":"16"},"include_accessibility":false}"#;
    let action = r#"{"type":"window","window_id":"8","operation":{"type":"focus"}}"#;

    for example in [selector, observe] {
        let shown = tags_shown_in_examples([example.to_owned()]);
        assert!(
            !shown.contains("window"),
            "credited {example} as a window action"
        );
    }
    let shown = tags_shown_in_examples([action.to_owned()]);
    assert!(shown.contains("window"));
}

#[test]
fn every_action_variant_has_a_literal_example_in_the_skill() {
    let shown = tags_shown_in_examples(skill_examples().into_iter().map(|(_, example)| example));
    let missing: Vec<_> = variant_tags("Action").difference(&shown).cloned().collect();
    assert!(
        missing.is_empty(),
        "action variants the schema accepts but the skill never shows: {missing:?}"
    );
    let missing: Vec<_> = variant_tags("Predicate")
        .difference(&shown)
        .cloned()
        .collect();
    assert!(
        missing.is_empty(),
        "predicate variants the schema accepts but the skill never shows: {missing:?}"
    );
}

#[test]
fn every_way_to_name_a_desktop_has_a_literal_example_in_the_skill() {
    let shown = tags_shown_in_examples(skill_examples().into_iter().map(|(_, example)| example));
    let missing: Vec<_> = variant_tags("DesktopSelector")
        .difference(&shown)
        .cloned()
        .collect();
    assert!(
        missing.is_empty(),
        "desktop selectors the schema accepts but the skill never shows: {missing:?}"
    );
}

/// The most of a skill's body, the text after its front matter, that the
/// Antigravity CLI loads; it drops the rest without telling the agent.
const ANTIGRAVITY_SKILL_BODY_BYTES: usize = 24_000;

/// The most the skill's body is let grow to, as the repository's `AGENTS.md`
/// sets it: far enough under [`ANTIGRAVITY_SKILL_BODY_BYTES`] that a fact can
/// be added without the body being rearranged to fit it.
const SKILL_BODY_CEILING_BYTES: usize = 20_000;

#[test]
fn the_skill_body_stays_within_its_ceiling() {
    const _: () = assert!(SKILL_BODY_CEILING_BYTES < ANTIGRAVITY_SKILL_BODY_BYTES);
    let files = skill_files();
    let (_, text) = files
        .iter()
        .find(|(name, _)| name == "SKILL.md")
        .expect("the skill has a body");
    let body = text
        .strip_prefix("---\n")
        .and_then(|rest| rest.split_once("\n---\n"))
        .map(|(_, body)| body)
        .expect("SKILL.md opens with front matter");
    assert!(
        body.len() <= SKILL_BODY_CEILING_BYTES,
        "the skill's body is {} bytes, over its ceiling of {} (the Antigravity CLI loads only \
         the first {}): move guidance only some moments need into a file under references/",
        body.len(),
        SKILL_BODY_CEILING_BYTES,
        ANTIGRAVITY_SKILL_BODY_BYTES
    );
}

/// The `references/...` paths a text names in backticks.
fn named_references(text: &str) -> BTreeSet<String> {
    let mut named = BTreeSet::new();
    let mut rest = text;
    while let Some(start) = rest.find("`references/") {
        let after = &rest[start + 1..];
        let Some(length) = after.find('`') else {
            break;
        };
        named.insert(after[..length].to_owned());
        rest = &after[length + 1..];
    }
    named
}

#[test]
fn every_reference_the_skill_names_is_shipped_and_the_body_names_every_shipped_one() {
    let files = skill_files();
    let shipped: BTreeSet<&str> = files
        .iter()
        .map(|(name, _)| name.as_str())
        .filter(|name| *name != "SKILL.md")
        .collect();
    let named_anywhere: BTreeSet<String> = files
        .iter()
        .flat_map(|(_, text)| named_references(text))
        .collect();
    let missing: Vec<_> = named_anywhere
        .iter()
        .filter(|name| !shipped.contains(name.as_str()))
        .collect();
    assert!(
        missing.is_empty(),
        "files the skill names but the plugin does not ship: {missing:?}"
    );
    // An agent reads the body and nothing else unless the body sends it on,
    // so a file named only in another reference may never be reached.
    let (_, body) = files
        .iter()
        .find(|(name, _)| name == "SKILL.md")
        .expect("the skill has a body");
    let named_by_body = named_references(body);
    let unnamed: Vec<_> = shipped
        .iter()
        .filter(|name| !named_by_body.contains(**name))
        .collect();
    assert!(
        unnamed.is_empty(),
        "files the plugin ships but SKILL.md does not name, so no agent is sent to them: {unnamed:?}"
    );
}
