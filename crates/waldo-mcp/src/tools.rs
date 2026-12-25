use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{Value, json};
use waldo_protocol::{ObserveRequest, QueryRequest, StopRequest};

use crate::{
    act::ActArguments,
    arguments,
    guidance::{ACT_TOOL, OBSERVE_TOOL, PERMISSION_TOOL, QUERY_TOOL, STOP_TOOL},
    jsonrpc::RpcFailure,
    permission::PermissionRequest,
};

/// A `tools/call` request's tool name and arguments.
#[derive(Debug)]
pub(crate) struct ToolCall {
    pub tool: Tool,
    pub arguments: Value,
}

/// The tools the model sees.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Tool {
    /// One the controller serves.
    Controller(ControllerTool),
    /// Records and reports what the person permits, which this server keeps.
    Permission,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ControllerTool {
    Observe,
    Act,
    Query,
    Stop,
}

impl Tool {
    fn named(name: &str) -> Option<Self> {
        match name {
            "observe" => Some(Self::Controller(ControllerTool::Observe)),
            "act" => Some(Self::Controller(ControllerTool::Act)),
            "query" => Some(Self::Controller(ControllerTool::Query)),
            "stop" => Some(Self::Controller(ControllerTool::Stop)),
            "permission" => Some(Self::Permission),
            _ => None,
        }
    }
}

impl ToolCall {
    /// Reads `name` and `arguments` as every revision defines them: a
    /// string, and an object that may be omitted. Arguments a tool's schema
    /// refuses are the tool's own error; a call that is not shaped like this
    /// is a protocol error.
    pub(crate) fn from_params(params: Option<&Value>) -> Result<Self, RpcFailure> {
        let Some(Value::Object(params)) = params else {
            return Err(RpcFailure::invalid_params(
                "tools/call params must be an object",
            ));
        };
        let Some(Value::String(name)) = params.get("name") else {
            return Err(RpcFailure::invalid_params(
                "tools/call params.name must be a string",
            ));
        };
        let arguments = match params.get("arguments") {
            None => json!({}),
            Some(arguments @ Value::Object(_)) => arguments.clone(),
            Some(_) => {
                return Err(RpcFailure::invalid_params(
                    "tools/call params.arguments must be an object",
                ));
            }
        };
        let tool = Tool::named(name)
            .ok_or_else(|| RpcFailure::invalid_params(format!("unknown Waldo tool: {name}")))?;
        Ok(Self { tool, arguments })
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct ToolResult {
    pub content: Vec<Value>,
    #[serde(rename = "structuredContent", skip_serializing_if = "Option::is_none")]
    pub structured_content: Option<Value>,
    #[serde(rename = "isError", skip_serializing_if = "is_false")]
    pub is_error: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

pub(crate) fn tools() -> Vec<Value> {
    vec![
        tool::<ObserveRequest>("observe", "Observe desktop", OBSERVE_TOOL, true, false),
        tool::<ActArguments>("act", "Act on desktop", ACT_TOOL, false, true),
        tool::<QueryRequest>("query", "Query desktop state", QUERY_TOOL, true, false),
        tool::<StopRequest>("stop", "Stop desktop control", STOP_TOOL, false, false),
        tool::<PermissionRequest>(
            "permission",
            "What you may use",
            PERMISSION_TOOL,
            false,
            false,
        ),
    ]
}

fn tool<T: JsonSchema>(
    name: &str,
    title: &str,
    description: &str,
    read_only: bool,
    destructive: bool,
) -> Value {
    json!({
        "name": name,
        "title": title,
        "description": description,
        "inputSchema": arguments::schema::<T>(),
        "annotations": {
            "title": title,
            "readOnlyHint": read_only,
            "destructiveHint": destructive,
            "idempotentHint": false,
            "openWorldHint": true
        }
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{ControllerTool, Tool, ToolCall, tools};

    /// The room a tool's schema is kept within, in bytes of JSON. The Codex CLI
    /// gives its model one of up to 5,000. From a larger one it drops every
    /// description, and then what the shared definitions say, so that the model
    /// learns neither the names of the actions nor their fields. It counts after
    /// changes of its own that can add a few bytes, such as a `const` written as
    /// an `enum`, and this leaves room for those. Measured on version 0.180.0.
    const SCHEMA_ROOM: usize = 4_900;

    #[test]
    fn every_tools_schema_fits_what_every_app_passes_on() {
        for tool in tools() {
            let bytes = tool["inputSchema"].to_string().len();
            assert!(
                bytes <= SCHEMA_ROOM,
                "the schema of {} is {bytes} bytes, more than {SCHEMA_ROOM}",
                tool["name"]
            );
        }
    }

    #[test]
    fn tool_list_exposes_every_operation_and_its_risk_hints() {
        let tools = tools();
        let names: Vec<_> = tools.iter().map(|tool| tool["name"].as_str()).collect();

        assert_eq!(
            names,
            [
                Some("observe"),
                Some("act"),
                Some("query"),
                Some("stop"),
                Some("permission")
            ]
        );
        assert_eq!(tools[0]["annotations"]["readOnlyHint"], true);
        assert_eq!(tools[1]["annotations"]["readOnlyHint"], false);
        assert_eq!(tools[1]["annotations"]["destructiveHint"], true);
        assert_eq!(tools[2]["annotations"]["readOnlyHint"], true);
        assert_eq!(tools[3]["annotations"]["readOnlyHint"], false);
        assert_eq!(tools[3]["annotations"]["destructiveHint"], false);
        assert_eq!(tools[1]["inputSchema"]["type"], "object");
        assert_eq!(tools[4]["annotations"]["readOnlyHint"], false);
        assert_eq!(tools[4]["annotations"]["destructiveHint"], false);
    }

    #[test]
    fn a_call_names_a_listed_tool_with_object_arguments() {
        let listed: Vec<_> = tools()
            .iter()
            .map(|tool| Tool::named(tool["name"].as_str().unwrap()))
            .collect();
        assert_eq!(
            listed,
            [
                Some(Tool::Controller(ControllerTool::Observe)),
                Some(Tool::Controller(ControllerTool::Act)),
                Some(Tool::Controller(ControllerTool::Query)),
                Some(Tool::Controller(ControllerTool::Stop)),
                Some(Tool::Permission)
            ]
        );

        let call = ToolCall::from_params(Some(&json!({"name": "stop"}))).unwrap();
        assert_eq!(call.arguments, json!({}));
        for params in [
            None,
            Some(json!([])),
            Some(json!({"name": 3})),
            Some(json!({"name": "click"})),
            Some(json!({"name": "stop", "arguments": "{}"})),
            Some(json!({"name": "stop", "arguments": null})),
        ] {
            assert_eq!(
                ToolCall::from_params(params.as_ref()).unwrap_err().code,
                -32602,
                "{params:?}"
            );
        }
    }
}
