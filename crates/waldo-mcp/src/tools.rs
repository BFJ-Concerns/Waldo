use schemars::{JsonSchema, schema_for};
use serde::Serialize;
use serde_json::{Value, json};
use waldo_protocol::{ActRequest, ObserveRequest, QueryRequest, StopRequest};

use crate::{guidance::PERMISSION_TOOL, jsonrpc::RpcFailure, permission::PermissionRequest};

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
        tool::<ObserveRequest>(
            "observe",
            "Observe desktop",
            r#"Capture an output, supported visible foreground window, or region of one desktop and return its screenshot with source and delivered-image coordinate mappings. desktop names the desktop: {"type":"existing","desktop_id":"ID"} for a desktop already started, by the desktop_id its results carry, which is how to name your private desktop after the request that started it; {"type":"private"} to start a private desktop, which fails with the reason where this installation cannot run one or the desktop does not start; or {"type":"live"} for the operator's live desktop, which needs their permission: where none stands, a request about that desktop, by whatever name, has the operator's app ask them while it waits, so send it without asking first. Without a yes it is refused permission_needed, with nothing done and a message that says what to do. continue_from must cite a retained observation of the same source and returns explicit continuity metadata. include_accessibility true adds the elements of the window that has focus, with the handles act takes. To read or work in a window that does not have focus, name it in accessibility_window instead of focusing it, above all on the operator's live desktop, where taking the focus interrupts them. The image comes back even where the elements could not be read, and accessibility_limitation then says why."#,
            true,
            false,
        ),
        tool::<ActRequest>(
            "act",
            "Act on desktop",
            "Execute one ordered desktop action batch grounded in a cited observation, on the desktop that observation was taken on, and return receipts plus the resulting screenshot. The desktop-control skill documents each action variant's exact shape with examples.",
            false,
            true,
        ),
        tool::<QueryRequest>(
            "query",
            "Query desktop state",
            r#"Inspect one desktop's outputs, workspaces, focus, capabilities, and optionally windows, and list every desktop Waldo serves, without changing anything on a desktop. desktop names the desktop as it does for observe, and a query of the live desktop needs the operator's permission, and has them asked for it, just as observing it does. {"type":"private"} starts a private desktop and the result carries its desktop_id: send it once, and name that desktop as existing in every later request, because private again can start another, empty desktop. capabilities.private_desktop says whether this installation can run a private desktop and, when it cannot, why."#,
            true,
            false,
        ),
        tool::<StopRequest>(
            "stop",
            "Stop desktop control",
            "Cancel the active Waldo batch, withdraw every act sent before this stop that has not begun, release held input state, and release the driving lease on every desktop this server is driving. A withdrawn act is answered with the error cancelled, marked not retryable, in a message that names the stop, and none of its actions runs; do not send it again as a retry. An act sent after the stop starts afresh: it takes the lease again, or is refused lease_held where another connection drives the desktop, another connection's batch is still running there, or a lease on it is still being released. Closes no application and ends no private desktop.",
            false,
            false,
        ),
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
        "inputSchema": schema_for!(T),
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
        assert!(
            tools[1]["description"]
                .as_str()
                .unwrap()
                .contains("desktop-control skill")
        );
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
