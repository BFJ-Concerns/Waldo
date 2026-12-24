//! An MCP server that gives chosen answers, for tests of what a circuit asks
//! and of what it makes of a reply.

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use serde_json::{Value, json};

use crate::{outside_in::McpClient, owned_process::ChildGuard};

/// One way to spoil complete evidence, and what the verdict should then name.
pub(crate) type Shortfall<T> = (fn(&mut T), &'static str);

/// Answers each request with the next reply, once the request has arrived.
/// With no reply left it goes on taking requests and answers none of them.
const PEER: &str = r#"
exec 3<"$2"
while IFS= read -r request; do
    printf '%s\n' "$request" >>"$1"
    if IFS= read -r reply <&3; then printf '%s\n' "$reply"; fi
done
"#;

pub(crate) struct ScriptedPeer {
    pub(crate) mcp: McpClient,
    requests: PathBuf,
}

impl ScriptedPeer {
    /// Gives `replies` in order, each under the id of the request it answers.
    /// `directory` holds the script's files and must be the test's own.
    pub(crate) fn answering(directory: &Path, replies: &[Value]) -> Self {
        let requests = directory.join("peer-requests.jsonl");
        let answers = directory.join("peer-replies.jsonl");
        fs::write(&requests, "").unwrap();
        let mut lines = String::new();
        for (index, reply) in replies.iter().enumerate() {
            let mut reply = reply.clone();
            reply["id"] = json!(index + 1);
            lines.push_str(&reply.to_string());
            lines.push('\n');
        }
        fs::write(&answers, lines).unwrap();
        let child = ChildGuard::spawn(
            Command::new("sh")
                .args(["-c", PEER, "peer"])
                .arg(&requests)
                .arg(&answers)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped()),
        )
        .unwrap();
        Self {
            mcp: McpClient::connect(child).unwrap(),
            requests,
        }
    }

    /// The tools called so far, by name, in order. A call whose reply has
    /// been read is always among them.
    pub(crate) fn calls(&self) -> Vec<String> {
        fs::read_to_string(&self.requests)
            .unwrap()
            .lines()
            .map(|line| {
                let request: Value = serde_json::from_str(line).unwrap();
                request["params"]["name"].as_str().unwrap().to_owned()
            })
            .collect()
    }
}

/// The MCP server's reply to a Stop that released one session and left
/// nothing behind.
pub(crate) fn stopped_reply() -> Value {
    json!({
        "jsonrpc": "2.0",
        "result": {"isError": false, "structuredContent": {"type": "stopped", "result": {
            "released_sessions": [waldo_protocol::ReleasedSession {
                desktop_id: waldo_protocol::DesktopId::from_index(0).unwrap(),
                driving_session: waldo_protocol::DrivingSessionId::new(1),
            }]
        }}}
    })
}
