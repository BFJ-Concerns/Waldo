//! The MCP resources the server serves: every file of the desktop-control
//! skill, so that a client without the plugin can read the whole of the
//! driving guidance.

use serde_json::{Value, json};

use crate::{
    guidance::{SKILL_URI, SKILL_URI_PREFIX, read_resource, skill_resources},
    jsonrpc::RpcFailure,
    revision::Era,
};

/// The code the initialize revisions give a resource that does not exist;
/// 2026-07-28 reports it as invalid params instead.
const RESOURCE_NOT_FOUND: i32 = -32002;

/// The `resources/list` result.
pub(crate) fn list(era: Era) -> Value {
    era.complete(era.cacheable(json!({ "resources": skill_resources() })))
}

/// The `resources/templates/list` result: the server serves no templated
/// resource, so a client that asks finds the list empty rather than the
/// method missing.
pub(crate) fn templates(era: Era) -> Value {
    era.complete(era.cacheable(json!({ "resourceTemplates": [] })))
}

/// The `resources/read` result for the `uri` the request names.
pub(crate) fn read(era: Era, params: Option<&Value>) -> Result<Value, RpcFailure> {
    let Some(Value::Object(params)) = params else {
        return Err(RpcFailure::invalid_params(
            "resources/read params must be an object",
        ));
    };
    let Some(Value::String(uri)) = params.get("uri") else {
        return Err(RpcFailure::invalid_params(
            "resources/read params.uri must be a string",
        ));
    };
    let contents = read_resource(uri).ok_or_else(|| {
        let message = format!(
            "no resource at {uri}: this server serves the desktop-control skill, \
             {SKILL_URI} and the files it names under {SKILL_URI_PREFIX}"
        );
        match era {
            Era::Modern => RpcFailure::invalid_params(message),
            Era::Handshake => RpcFailure {
                code: RESOURCE_NOT_FOUND,
                message,
                data: Some(json!({ "uri": uri })),
            },
        }
    })?;
    Ok(era.complete(era.cacheable(json!({ "contents": contents }))))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{list, read};
    use crate::revision::Era;

    /// The skill as the repository holds it, read when the test runs.
    fn shipped_skill() -> String {
        let manifest = std::env::var("CARGO_MANIFEST_DIR").expect("cargo runs the tests");
        std::fs::read_to_string(
            std::path::Path::new(&manifest)
                .join("../../plugins/waldo/skills/desktop-control/SKILL.md"),
        )
        .expect("the plugin ships the desktop-control skill")
    }

    #[test]
    fn the_skill_is_served_byte_for_byte_as_the_plugin_ships_it() {
        let uri = json!({ "uri": "skill://desktop-control/SKILL.md" });
        for era in [Era::Modern, Era::Handshake] {
            let read = read(era, Some(&uri)).unwrap();
            assert_eq!(read["contents"][0]["text"], shipped_skill());
            assert_eq!(read["contents"][0]["mimeType"], "text/markdown");
            let listed = list(era);
            assert_eq!(listed["resources"][0]["uri"], uri["uri"]);
            assert_eq!(listed["resources"][0]["size"], shipped_skill().len());
        }
        assert_eq!(
            read(Era::Modern, Some(&uri)).unwrap()["resultType"],
            "complete"
        );
        assert!(
            read(Era::Handshake, Some(&uri))
                .unwrap()
                .get("resultType")
                .is_none()
        );
    }

    #[test]
    fn an_unknown_uri_is_refused_as_each_revision_says() {
        let unknown = json!({ "uri": "skill://desktop-control" });
        assert_eq!(read(Era::Modern, Some(&unknown)).unwrap_err().code, -32602);
        let refused = read(Era::Handshake, Some(&unknown)).unwrap_err();
        assert_eq!(refused.code, -32002);
        assert_eq!(
            refused.data,
            Some(json!({ "uri": "skill://desktop-control" }))
        );
        for params in [None, Some(json!({})), Some(json!({ "uri": 3 }))] {
            assert_eq!(read(Era::Modern, params.as_ref()).unwrap_err().code, -32602);
        }
    }
}
