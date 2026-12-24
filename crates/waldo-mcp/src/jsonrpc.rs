//! JSON-RPC 2.0 envelopes as MCP carries them over stdio: one message per
//! line, requests with a string or integer `id`, notifications with none.

use serde_json::{Value, json};

pub(crate) const PARSE_ERROR: i32 = -32700;
pub(crate) const INVALID_REQUEST: i32 = -32600;
pub(crate) const METHOD_NOT_FOUND: i32 = -32601;
pub(crate) const INVALID_PARAMS: i32 = -32602;

/// One line of input.
#[derive(Debug)]
pub(crate) enum Incoming {
    Message(JsonRpcMessage),
    /// The client's response to a request of the server's: its result, or
    /// nothing where it answered with an error.
    Response {
        id: Value,
        result: Option<Value>,
    },
}

/// One validated JSON-RPC 2.0 request or notification.
#[derive(Debug)]
pub(crate) struct JsonRpcMessage {
    /// Absent for a notification, which receives no response.
    pub id: Option<Value>,
    pub method: String,
    /// `None` when the message carries no `params` member. A request's
    /// `params`, when present, is an object or an array.
    pub params: Option<Value>,
}

/// Why a request is refused, as the JSON-RPC error object carries it.
#[derive(Debug)]
pub(crate) struct RpcFailure {
    pub code: i32,
    pub message: String,
    pub data: Option<Value>,
}

impl RpcFailure {
    pub(crate) fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub(crate) fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(INVALID_PARAMS, message)
    }

    pub(crate) fn into_response(self, id: Value) -> Value {
        let mut error = json!({ "code": self.code, "message": self.message });
        if let Some(data) = self.data {
            error["data"] = data;
        }
        json!({ "jsonrpc": "2.0", "id": id, "error": error })
    }
}

/// Parses and validates one line of input. A line that is not JSON is a
/// parse error (-32700); JSON that is not a valid request is an invalid
/// request (-32600). Either way the error is the response to send. A
/// response is never answered, so one is recognised before anything in it is
/// checked.
pub(crate) fn parse_message(line: &str) -> Result<Incoming, Value> {
    let value: Value = serde_json::from_str(line)
        .map_err(|error| rpc_error(Value::Null, PARSE_ERROR, error.to_string()))?;
    let Value::Object(mut message) = value else {
        return Err(rpc_error(
            Value::Null,
            INVALID_REQUEST,
            "a JSON-RPC request must be an object",
        ));
    };
    if !message.contains_key("method")
        && (message.contains_key("result") || message.contains_key("error"))
    {
        return Ok(Incoming::Response {
            id: message.remove("id").unwrap_or(Value::Null),
            result: message.remove("result"),
        });
    }
    let id = match message.remove("id") {
        None => None,
        Some(id @ Value::String(_)) => Some(id),
        Some(Value::Number(number)) if number.is_i64() || number.is_u64() => {
            Some(Value::Number(number))
        }
        Some(_) => {
            return Err(rpc_error(
                Value::Null,
                INVALID_REQUEST,
                "id must be a string or an integer",
            ));
        }
    };
    let reply_to = id.clone().unwrap_or(Value::Null);
    if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(rpc_error(
            reply_to,
            INVALID_REQUEST,
            "jsonrpc must be \"2.0\"",
        ));
    }
    let Some(Value::String(method)) = message.remove("method") else {
        return Err(rpc_error(
            reply_to,
            INVALID_REQUEST,
            "method must be a string",
        ));
    };
    let params = message.remove("params");
    // A notification is never answered, so its handler ignores parameters
    // it cannot use rather than having them refused here.
    if id.is_some() && matches!(&params, Some(params) if !params.is_object() && !params.is_array())
    {
        return Err(rpc_error(
            reply_to,
            INVALID_REQUEST,
            "params must be an object or an array",
        ));
    }
    Ok(Incoming::Message(JsonRpcMessage { id, method, params }))
}

pub(crate) fn rpc_error(id: Value, code: i32, message: impl Into<String>) -> Value {
    RpcFailure::new(code, message).into_response(id)
}
