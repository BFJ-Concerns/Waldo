//! The MCP revisions the server speaks, and which one a request is under.
//!
//! A request whose `params._meta` names `io.modelcontextprotocol/protocolVersion`
//! is a 2026-07-28 request: it carries its own version and client
//! capabilities and is served on what it carries alone. Every other request
//! belongs to the earlier revisions, which open with an `initialize`
//! handshake: the process serves one only once `initialize` has been answered
//! and the client has sent `notifications/initialized`. The two are served
//! side by side, so a client of either kind can use the same process.

use serde_json::{Map, Value, json};

use crate::{
    guidance::SERVER_INSTRUCTIONS,
    jsonrpc::{INVALID_REQUEST, RpcFailure},
    question::Form,
};

/// The revision that carries version and capabilities on every request.
pub(crate) const MODERN_PROTOCOL_VERSION: &str = "2026-07-28";
/// The earlier revisions, each opened by `initialize`, oldest first.
/// 2025-03-26 is not among them: it requires a server to take JSON-RPC
/// batches, which this server refuses, so a client asking for it is offered
/// the latest of these instead.
const HANDSHAKE_PROTOCOL_VERSIONS: &[&str] = &["2024-11-05", "2025-06-18", "2025-11-25"];
const LATEST_HANDSHAKE_PROTOCOL_VERSION: &str = "2025-11-25";

const PROTOCOL_VERSION_KEY: &str = "io.modelcontextprotocol/protocolVersion";
const CLIENT_CAPABILITIES_KEY: &str = "io.modelcontextprotocol/clientCapabilities";
const CLIENT_INFO_KEY: &str = "io.modelcontextprotocol/clientInfo";
const SERVER_INFO_KEY: &str = "io.modelcontextprotocol/serverInfo";
const UNSUPPORTED_PROTOCOL_VERSION: i32 = -32022;

/// How long a client may keep the discovery result and the tool list: both
/// are fixed for the life of the binary, so an hour costs nothing.
const CACHE_TTL_MS: u64 = 60 * 60 * 1000;

/// The revision family a request is served under.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Era {
    /// 2026-07-28: per-request metadata, no handshake.
    Modern,
    /// 2025-11-25 and earlier: served after the `initialize` handshake.
    Handshake,
}

impl Era {
    /// Reads the era from a request's parameters: a 2026-07-28 request names
    /// its protocol version in `_meta`.
    pub(crate) fn of(params: Option<&Value>) -> Self {
        let named = params
            .and_then(|params| params.get("_meta"))
            .and_then(|meta| meta.get(PROTOCOL_VERSION_KEY))
            .is_some();
        if named { Self::Modern } else { Self::Handshake }
    }

    /// Completes a result for this era. A 2026-07-28 result says it is
    /// complete, unless it already says that it needs input, and names the
    /// server; an earlier revision's result is left as that revision defines
    /// it.
    pub(crate) fn complete(self, mut result: Value) -> Value {
        if self == Self::Modern
            && let Value::Object(result) = &mut result
        {
            result
                .entry("resultType")
                .or_insert_with(|| json!("complete"));
            let meta = result
                .entry("_meta")
                .or_insert_with(|| Value::Object(Map::new()));
            if let Value::Object(meta) = meta {
                meta.insert(SERVER_INFO_KEY.into(), server_info());
            }
        }
        result
    }

    /// Adds the caching hints 2026-07-28 requires on a listing; the earlier
    /// revisions have none.
    pub(crate) fn cacheable(self, mut result: Value) -> Value {
        if self == Self::Modern {
            result["ttlMs"] = json!(CACHE_TTL_MS);
            result["cacheScope"] = json!("public");
        }
        result
    }
}

/// Checks the metadata a 2026-07-28 request must carry: a protocol version
/// this server speaks and the client's capabilities, with the client's
/// identity well formed where it is given.
pub(crate) fn check_modern_request(params: Option<&Value>) -> Result<(), RpcFailure> {
    let meta = params
        .and_then(|params| params.get("_meta"))
        .and_then(Value::as_object)
        .ok_or_else(|| RpcFailure::invalid_params("params._meta must be an object"))?;
    let Some(Value::String(version)) = meta.get(PROTOCOL_VERSION_KEY) else {
        return Err(RpcFailure::invalid_params(format!(
            "_meta.{PROTOCOL_VERSION_KEY} must be a string"
        )));
    };
    if version != MODERN_PROTOCOL_VERSION {
        return Err(RpcFailure {
            code: UNSUPPORTED_PROTOCOL_VERSION,
            message: format!(
                "Unsupported protocol version: this server serves {MODERN_PROTOCOL_VERSION} per request, and {} through initialize",
                HANDSHAKE_PROTOCOL_VERSIONS.join(", ")
            ),
            data: Some(json!({
                "supported": [MODERN_PROTOCOL_VERSION],
                "requested": version,
            })),
        });
    }
    check_capabilities(
        meta.get(CLIENT_CAPABILITIES_KEY),
        &format!("_meta.{CLIENT_CAPABILITIES_KEY}"),
    )?;
    if let Some(info) = meta.get(CLIENT_INFO_KEY) {
        check_implementation(info, &format!("_meta.{CLIENT_INFO_KEY}"))?;
    }
    Ok(())
}

/// The form of question the client of a 2026-07-28 request says it can put to
/// the person, if any.
pub(crate) fn modern_question_form(params: Option<&Value>) -> Option<Form> {
    let meta = params?.get("_meta")?;
    Form::for_client(meta.get(CLIENT_CAPABILITIES_KEY), meta.get(CLIENT_INFO_KEY))
}

/// The refusal for a request that names no 2026-07-28 version on a process
/// whose `initialize` handshake has not completed.
pub(crate) fn no_revision_established() -> RpcFailure {
    RpcFailure::invalid_params(format!(
        "no MCP revision is established for this request: name one in params._meta.{PROTOCOL_VERSION_KEY} with {CLIENT_CAPABILITIES_KEY} ({MODERN_PROTOCOL_VERSION}), or complete initialize and notifications/initialized first ({})",
        HANDSHAKE_PROTOCOL_VERSIONS.join(", ")
    ))
}

/// The refusal for `server/discover` without 2026-07-28 metadata: the
/// method exists only in that revision, so no handshake makes it valid.
pub(crate) fn discovery_needs_metadata() -> RpcFailure {
    RpcFailure::invalid_params(format!(
        "server/discover is a {MODERN_PROTOCOL_VERSION} request: name that version in params._meta.{PROTOCOL_VERSION_KEY}, with {CLIENT_CAPABILITIES_KEY}"
    ))
}

/// The `server/discover` result.
pub(crate) fn discover() -> Value {
    Era::Modern.complete(Era::Modern.cacheable(json!({
        "supportedVersions": [MODERN_PROTOCOL_VERSION],
        "capabilities": { "tools": {}, "resources": {} },
        "instructions": SERVER_INSTRUCTIONS,
    })))
}

/// Where the process stands in the earlier revisions' `initialize`
/// handshake. Transitions happen in input order.
#[derive(Debug, Default)]
pub(crate) enum Handshake {
    #[default]
    NotStarted,
    /// `initialize` has been answered; `notifications/initialized` has not
    /// arrived.
    Answered { question_form: Option<Form> },
    /// The client has confirmed initialisation, so its requests are served.
    Established { question_form: Option<Form> },
}

impl Handshake {
    pub(crate) fn is_established(&self) -> bool {
        matches!(self, Self::Established { .. })
    }

    /// The form of question the client said, as it initialised, that it can
    /// put to the person, if any.
    pub(crate) fn question_form(&self) -> Option<Form> {
        match self {
            Self::Established { question_form } => *question_form,
            _ => None,
        }
    }

    /// Answers `initialize`: validates the client's required metadata and
    /// selects the revision, offering the latest this server speaks where
    /// the client asked for one it does not.
    pub(crate) fn initialize(&mut self, params: Option<&Value>) -> Result<Value, RpcFailure> {
        if !matches!(self, Self::NotStarted) {
            return Err(RpcFailure::new(
                INVALID_REQUEST,
                "initialize was already answered for this process",
            ));
        }
        let params = params
            .and_then(Value::as_object)
            .ok_or_else(|| RpcFailure::invalid_params("initialize params must be an object"))?;
        let Some(Value::String(requested)) = params.get("protocolVersion") else {
            return Err(RpcFailure::invalid_params(
                "initialize params.protocolVersion must be a string",
            ));
        };
        check_capabilities(params.get("capabilities"), "initialize params.capabilities")?;
        check_implementation(
            params.get("clientInfo").ok_or_else(|| {
                RpcFailure::invalid_params("initialize params.clientInfo is required")
            })?,
            "initialize params.clientInfo",
        )?;
        let protocol_version = if HANDSHAKE_PROTOCOL_VERSIONS.contains(&requested.as_str()) {
            requested.as_str()
        } else {
            LATEST_HANDSHAKE_PROTOCOL_VERSION
        };
        *self = Self::Answered {
            question_form: Form::for_client(params.get("capabilities"), params.get("clientInfo")),
        };
        Ok(json!({
            "protocolVersion": protocol_version,
            "capabilities": { "tools": {}, "resources": {} },
            "serverInfo": server_info(),
            "instructions": SERVER_INSTRUCTIONS
        }))
    }

    /// Records `notifications/initialized`; before `initialize` has been
    /// answered it means nothing and is ignored.
    pub(crate) fn confirm(&mut self) {
        if let Self::Answered { question_form } = *self {
            *self = Self::Established { question_form };
        }
    }
}

fn server_info() -> Value {
    json!({
        "name": "waldo",
        "title": "Waldo desktop control",
        "version": env!("CARGO_PKG_VERSION")
    })
}

/// Client capabilities are an object whose every member is an object, in
/// each revision; members this server does not know are kept as extensions.
fn check_capabilities(capabilities: Option<&Value>, path: &str) -> Result<(), RpcFailure> {
    let Some(Value::Object(capabilities)) = capabilities else {
        return Err(RpcFailure::invalid_params(format!(
            "{path} must be an object"
        )));
    };
    if let Some((name, _)) = capabilities.iter().find(|(_, value)| !value.is_object()) {
        return Err(RpcFailure::invalid_params(format!(
            "{path}.{name} must be an object"
        )));
    }
    Ok(())
}

/// An implementation's identity needs a string `name` and `version`.
fn check_implementation(info: &Value, path: &str) -> Result<(), RpcFailure> {
    for field in ["name", "version"] {
        if !info.get(field).is_some_and(Value::is_string) {
            return Err(RpcFailure::invalid_params(format!(
                "{path}.{field} must be a string"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{Era, Handshake, check_modern_request, discover};

    fn modern(meta: serde_json::Value) -> serde_json::Value {
        json!({ "_meta": meta })
    }

    #[test]
    fn a_request_is_modern_only_when_its_meta_names_a_protocol_version() {
        assert_eq!(Era::of(None), Era::Handshake);
        assert_eq!(Era::of(Some(&json!({}))), Era::Handshake);
        assert_eq!(Era::of(Some(&json!({"_meta": {}}))), Era::Handshake);
        assert_eq!(
            Era::of(Some(&modern(
                json!({"io.modelcontextprotocol/protocolVersion": 7})
            ))),
            Era::Modern
        );
    }

    #[test]
    fn modern_requests_need_a_spoken_version_and_capabilities() {
        let good = json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {"elicitation": {}},
            "io.modelcontextprotocol/clientInfo": {"name": "client", "version": "1"}
        });
        assert!(check_modern_request(Some(&modern(good.clone()))).is_ok());

        let mut older = good.clone();
        older["io.modelcontextprotocol/protocolVersion"] = json!("2025-11-25");
        let refused = check_modern_request(Some(&modern(older))).unwrap_err();
        assert_eq!(refused.code, -32022);
        assert_eq!(
            refused.data,
            Some(json!({"supported": ["2026-07-28"], "requested": "2025-11-25"}))
        );

        for (key, value) in [
            ("io.modelcontextprotocol/protocolVersion", json!(20260728)),
            ("io.modelcontextprotocol/clientCapabilities", json!(17)),
            (
                "io.modelcontextprotocol/clientCapabilities",
                json!({"roots": true}),
            ),
            (
                "io.modelcontextprotocol/clientInfo",
                json!({"name": "client"}),
            ),
            ("io.modelcontextprotocol/clientInfo", json!(false)),
        ] {
            let mut bad = good.clone();
            bad[key] = value;
            assert_eq!(
                check_modern_request(Some(&modern(bad))).unwrap_err().code,
                -32602,
                "{key}"
            );
        }
        let mut missing = good.clone();
        missing
            .as_object_mut()
            .unwrap()
            .remove("io.modelcontextprotocol/clientCapabilities");
        assert_eq!(
            check_modern_request(Some(&modern(missing)))
                .unwrap_err()
                .code,
            -32602
        );
    }

    #[test]
    fn initialize_requires_client_metadata_and_is_answered_once() {
        let mut handshake = Handshake::default();
        for params in [
            None,
            Some(json!({"protocolVersion": "2025-11-25"})),
            Some(json!({"protocolVersion": "2025-11-25", "capabilities": 17, "clientInfo": false})),
            Some(
                json!({"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "c"}}),
            ),
            Some(
                json!({"protocolVersion": 3, "capabilities": {}, "clientInfo": {"name": "c", "version": "1"}}),
            ),
        ] {
            assert_eq!(
                handshake.initialize(params.as_ref()).unwrap_err().code,
                -32602,
                "{params:?}"
            );
        }
        assert!(matches!(handshake, Handshake::NotStarted));

        let params = json!({
            "protocolVersion": "2026-07-28",
            "capabilities": {"roots": {"listChanged": true}, "x.example/extra": {}},
            "clientInfo": {"name": "c", "version": "1", "title": "Client"}
        });
        let answered = handshake.initialize(Some(&params)).unwrap();
        assert_eq!(answered["protocolVersion"], "2025-11-25");
        assert!(answered.get("resultType").is_none());
        assert!(!handshake.is_established());
        assert_eq!(
            handshake.initialize(Some(&params)).unwrap_err().code,
            -32600
        );
        handshake.confirm();
        assert!(handshake.is_established());
    }

    #[test]
    fn a_client_asking_for_2025_03_26_is_offered_a_revision_without_batches() {
        for (requested, offered) in [
            ("2024-11-05", "2024-11-05"),
            ("2025-03-26", "2025-11-25"),
            ("2025-06-18", "2025-06-18"),
        ] {
            let mut handshake = Handshake::default();
            let params = json!({
                "protocolVersion": requested,
                "capabilities": {},
                "clientInfo": {"name": "c", "version": "1"}
            });
            let answered = handshake.initialize(Some(&params)).unwrap();
            assert_eq!(answered["protocolVersion"], offered, "{requested}");
        }
    }

    #[test]
    fn initialized_before_initialize_establishes_nothing() {
        let mut handshake = Handshake::default();
        handshake.confirm();
        assert!(!handshake.is_established());
    }

    #[test]
    fn discovery_names_the_revision_the_guidance_and_the_server() {
        let discovered = discover();
        assert_eq!(discovered["resultType"], "complete");
        assert_eq!(discovered["supportedVersions"], json!(["2026-07-28"]));
        assert_eq!(
            discovered["capabilities"],
            json!({"tools": {}, "resources": {}})
        );
        assert_eq!(discovered["cacheScope"], "public");
        assert!(discovered["ttlMs"].as_u64().is_some());
        assert_eq!(
            discovered["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
            "waldo"
        );
        assert!(
            discovered["instructions"]
                .as_str()
                .unwrap()
                .contains("desktop-control skill")
        );
    }
}
