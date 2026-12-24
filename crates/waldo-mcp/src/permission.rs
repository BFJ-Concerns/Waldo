//! What the person has said the agent may use of theirs.
//!
//! Waldo cannot put the question to the person itself. MCP's elicitation is
//! answered by some clients without showing it to anybody, and declined by
//! others with the person sitting there. So the agent asks in its own
//! conversation, which works in every client, and tells Waldo the answer with
//! the `permission` tool. Until it has, a request that would look at or work
//! on the live desktop is refused with words that say what to do. A run with
//! nobody to ask therefore ends with the desktop left alone and an agent that
//! knows why.
//!
//! Waldo enforces the answer for the live desktop, which it serves. It cannot
//! tell an application holding the person's logins from any other, so for
//! their passwords and accounts it only remembers the answer, for the agent
//! to look up. None of this is a defence against an agent that reports a yes
//! nobody gave.
//!
//! A yes for this once lasts as long as this process, which a client starts
//! for a session of its agent. One given for good is a [`StandingPermissions`]
//! file, looked for at each request.

use std::{
    io,
    sync::{Mutex, MutexGuard, PoisonError},
};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use waldo_protocol::{ErrorCode, ProtocolError};
use waldo_settings::{Permission, StandingPermissions};

use crate::{guidance, result::tool_failure, tools::ToolResult};

/// What the operator has said, and for how long it holds.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Answer {
    /// No yes stands, so the operator is asked first. Sent when they take a
    /// yes back.
    Ask,
    /// Yes, until this server process ends, which is usually when the session
    /// does. Also for a yes that does not say how long.
    Once,
    /// Yes, for every agent using Waldo on this computer, until the operator
    /// takes it back.
    Always,
}

/// What the operator has told you. A field left out changes nothing; with both
/// left out the call only reports what stands.
#[derive(Clone, Copy, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PermissionRequest {
    /// Looking at the operator's live desktop, working on it and launching
    /// programs onto it, with everything open there.
    pub live_desktop: Option<Answer>,
    /// Using the operator's saved passwords, their own application profiles or
    /// logins, or signing in as them, on any desktop.
    pub accounts: Option<Answer>,
}

/// The yeses given for this session alone.
#[derive(Debug, Default)]
struct ThisSession {
    live_desktop: bool,
    accounts: bool,
}

impl ThisSession {
    fn given(&mut self, permission: Permission) -> &mut bool {
        match permission {
            Permission::LiveDesktop => &mut self.live_desktop,
            Permission::Accounts => &mut self.accounts,
        }
    }
}

#[derive(Debug)]
pub(crate) struct Permissions {
    standing: StandingPermissions,
    this_session: Mutex<ThisSession>,
}

impl Permissions {
    pub(crate) fn new(standing: StandingPermissions) -> Self {
        Self {
            standing,
            this_session: Mutex::default(),
        }
    }

    /// The refusal a request on the live desktop gets while the person has
    /// not permitted it.
    pub(crate) fn live_desktop_refusal(&self) -> Option<ProtocolError> {
        let message = match self.stands(Permission::LiveDesktop) {
            Ok(Answer::Ask) => guidance::LIVE_DESKTOP_REFUSAL.to_owned(),
            Ok(Answer::Once | Answer::Always) => return None,
            Err(error) => format!("{} {}", guidance::LIVE_DESKTOP_REFUSAL, unreadable(&error)),
        };
        Some(ProtocolError {
            code: ErrorCode::PermissionNeeded,
            message,
            retryable: false,
        })
    }

    /// Serves one call of the `permission` tool: records what the person
    /// said, and answers with what stands.
    pub(crate) fn call(&self, arguments: Value) -> Value {
        let request: PermissionRequest =
            match crate::server::decode_tool_arguments(arguments, "PermissionRequest") {
                Ok(request) => request,
                Err(error) => return tool_failure(error),
            };
        let mut limitations = Vec::new();
        for (permission, answer) in [
            (Permission::LiveDesktop, request.live_desktop),
            (Permission::Accounts, request.accounts),
        ] {
            if let Some(answer) = answer {
                limitations.extend(self.record(permission, answer));
            }
        }
        let mut stands = |permission| {
            self.stands(permission).unwrap_or_else(|error| {
                limitations.push(unreadable(&error));
                Answer::Ask
            })
        };
        let mut structured = json!({
            "type": "permission",
            "live_desktop": stands(Permission::LiveDesktop),
            "accounts": stands(Permission::Accounts),
        });
        let limited = !limitations.is_empty();
        if limited {
            limitations.dedup();
            structured["limitation"] = json!(limitations.join(" "));
        }
        serde_json::to_value(ToolResult {
            content: vec![json!({ "type": "text", "text": structured.to_string() })],
            structured_content: Some(structured),
            is_error: limited,
        })
        .expect("tool result serialises")
    }

    /// Records one answer, and says what of it could not be kept.
    fn record(&self, permission: Permission, answer: Answer) -> Option<String> {
        match answer {
            Answer::Ask => {
                *self.this_session().given(permission) = false;
                self.standing.take_back(permission).err().map(|error| {
                    format!(
                        "The operator's always could not be taken back, and still stands for every agent: {error}. Act as though it were taken back, and tell the operator."
                    )
                })
            }
            // One that stands for good already covers this session. Noting it
            // here as well would leave it standing once that one is taken
            // back.
            Answer::Once => {
                let stands = self.standing.is_given(permission).unwrap_or(false);
                *self.this_session().given(permission) = !stands;
                None
            }
            Answer::Always => {
                let kept = self.standing.give(permission);
                *self.this_session().given(permission) = kept.is_err();
                kept.err().map(|error| {
                    format!(
                        "The operator's always could not be kept, and holds as once: {error}. Go ahead, and tell the operator that agents will ask again in later sessions."
                    )
                })
            }
        }
    }

    fn stands(&self, permission: Permission) -> io::Result<Answer> {
        if *self.this_session().given(permission) {
            return Ok(Answer::Once);
        }
        Ok(if self.standing.is_given(permission)? {
            Answer::Always
        } else {
            Answer::Ask
        })
    }

    fn this_session(&self) -> MutexGuard<'_, ThisSession> {
        self.this_session
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

fn unreadable(error: &io::Error) -> String {
    format!(
        "Waldo could not read whether the operator has already said always, and goes by ask until they answer: {error}."
    )
}

#[cfg(test)]
mod tests {
    use super::PermissionRequest;
    use crate::guidance::SKILL_FILES;

    #[test]
    fn every_permission_example_in_the_skill_is_one_the_tool_takes() {
        for (path, text) in SKILL_FILES {
            for span in text.split('`') {
                // A fenced block's text follows its language.
                let span = span.strip_prefix("json").unwrap_or(span).trim();
                let shows_a_request = span.starts_with('{')
                    && (span.contains("\"live_desktop\"") || span.contains("\"accounts\""))
                    && !span.contains("\"type\"");
                if shows_a_request
                    && let Err(error) = serde_json::from_str::<PermissionRequest>(span)
                {
                    panic!("{path}: {error}: {span}");
                }
            }
        }
    }
}
