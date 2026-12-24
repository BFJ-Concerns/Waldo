//! Putting a permission question to the person through the client's app.
//!
//! MCP calls this elicitation, and each revision carries it in its own way.
//! Under 2026-07-28 a call that needs an answer is itself answered with the
//! question, and the client makes the call again with the reply. Under the
//! earlier revisions the server sends a request of its own while the call
//! waits. [`Channel`] is whichever of the two a call has, or neither.
//!
//! The app's answer is taken as the person's, whoever gave it: an app whose
//! approvals they have bypassed answers for them. It can do so only for a
//! question that needs nothing filled in, so an acceptance with nothing filled
//! in is a yes for this once, and "always" is an optional field. The Codex CLI
//! declines by itself any question with a field in it, required or not, and is
//! sent one with none ([`Form::Bare`]).

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex as StdMutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};

use serde_json::{Map, Value, json};
use tokio::sync::{Mutex, mpsc, oneshot};
use waldo_settings::Permission;

/// One question, for every permission a call still wants.
#[derive(Debug)]
pub(crate) struct Question {
    pub about: &'static [Permission],
}

/// Every question there is.
const QUESTIONS: [Question; 3] = [
    Question {
        about: &[Permission::LiveDesktop, Permission::Accounts],
    },
    Question {
        about: &[Permission::LiveDesktop],
    },
    Question {
        about: &[Permission::Accounts],
    },
];

/// What came back.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Reply {
    /// Yes: for good for the permissions named here, for this once for the
    /// rest.
    Accepted {
        always: Vec<Permission>,
    },
    Declined,
    /// Closed without an answer, as an app does with nobody at it.
    Dismissed,
    /// The app did not put the question, or answered with something that is
    /// no answer to it.
    Unusable,
}

/// What a client's question may hold.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Form {
    /// A yes or a no, and an optional "always" for each permission.
    WithAlways,
    /// A yes or a no.
    Bare,
}

impl Form {
    /// The form to send a client, by the capabilities and the identity it
    /// gives, or nothing where it does not say that it can show one. An empty
    /// `elicitation` means a form, which was once the only kind.
    pub(crate) fn for_client(capabilities: Option<&Value>, info: Option<&Value>) -> Option<Self> {
        let modes = capabilities?.get("elicitation")?.as_object()?;
        if !modes.is_empty() && !modes.contains_key("form") {
            return None;
        }
        let name = info
            .and_then(|info| info.get("name"))
            .and_then(Value::as_str);
        Some(if name.is_some_and(|name| name.starts_with("codex")) {
            Self::Bare
        } else {
            Self::WithAlways
        })
    }
}

impl Question {
    /// The question about these permissions, of which there is at least one.
    pub(crate) fn about(wanted: &[Permission]) -> &'static Self {
        QUESTIONS
            .iter()
            .find(|question| {
                question.about.len() == wanted.len()
                    && question.about.iter().all(|one| wanted.contains(one))
            })
            .expect("a question is about one or both permissions")
    }

    /// The name a 2026-07-28 result gives the question. It says what was
    /// asked, so that a reply is never taken for more than that.
    const fn key(&self) -> &'static str {
        match self.about {
            [Permission::LiveDesktop] => "live_desktop",
            [Permission::Accounts] => "accounts",
            _ => "live_desktop_and_accounts",
        }
    }

    const fn message(&self) -> &'static str {
        match self.about {
            [Permission::LiveDesktop] => {
                "Let the agent use your desktop? It can then see everything open there, windows you are signed in to included, and work in it with your pointer, keyboard and clipboard. Accepting allows this until the agent's session ends."
            }
            [Permission::Accounts] => {
                "Let the agent use your saved passwords and the accounts you are signed in to? Accepting allows this until the agent's session ends."
            }
            _ => {
                "Let the agent use your desktop, your saved passwords and the accounts you are signed in to? It can then see everything open on your desktop, work there with your pointer, keyboard and clipboard, and sign in as you. Accepting allows this until the agent's session ends."
            }
        }
    }

    /// The `elicitation/create` parameters. `mode` is left out: every
    /// revision reads its absence as a form, and the older ones have no such
    /// field.
    fn params(&self, form: Form) -> Value {
        if form == Form::Bare {
            return json!({
                "message": format!(
                    "{} To allow it always, tell the agent so.",
                    self.message()
                ),
                "requestedSchema": { "type": "object", "properties": {} },
            });
        }
        let properties: Map<String, Value> = self
            .about
            .iter()
            .map(|&permission| {
                let (title, take_back) = match permission {
                    Permission::LiveDesktop => (
                        "Always allow your desktop",
                        "waldo permission live-desktop ask",
                    ),
                    Permission::Accounts => (
                        "Always allow your passwords and accounts",
                        "waldo permission accounts ask",
                    ),
                };
                (
                    always_field(permission).to_owned(),
                    json!({
                        "type": "boolean",
                        "title": title,
                        "description": format!(
                            "Optional, and for every agent. Undo it with: {take_back}"
                        ),
                    }),
                )
            })
            .collect();
        json!({
            "message": self.message(),
            "requestedSchema": { "type": "object", "properties": properties },
        })
    }

    /// Reads the client's `elicitation/create` result.
    fn read(&self, result: &Value) -> Reply {
        match result.get("action").and_then(Value::as_str) {
            Some("accept") => Reply::Accepted {
                always: self
                    .about
                    .iter()
                    .copied()
                    .filter(|&permission| {
                        result
                            .get("content")
                            .and_then(|content| content.get(always_field(permission)))
                            == Some(&Value::Bool(true))
                    })
                    .collect(),
            },
            Some("decline") => Reply::Declined,
            Some("cancel") => Reply::Dismissed,
            _ => Reply::Unusable,
        }
    }

    /// The 2026-07-28 result that asks the client to put this question and
    /// make the call again.
    pub(crate) fn input_required(&self, form: Form) -> Value {
        json!({
            "resultType": "input_required",
            "inputRequests": {
                self.key(): { "method": "elicitation/create", "params": self.params(form) }
            },
        })
    }
}

const fn always_field(permission: Permission) -> &'static str {
    match permission {
        Permission::LiveDesktop => "always_live_desktop",
        Permission::Accounts => "always_accounts",
    }
}

/// How a question from one call can reach the person.
pub(crate) enum Channel {
    /// The client has not said that it can put one.
    Unavailable,
    /// In the call's result; the call made again carries `inputResponses`.
    Retry(Form, Option<Value>),
    /// In a request of the server's own.
    Session(Form, Arc<Questions>),
}

impl Channel {
    /// The reply a call made again brings, and the question it answers,
    /// where that is about nothing the call does not want.
    pub(crate) fn brought(&self, wanted: &[Permission]) -> Option<(&'static Question, Reply)> {
        let Self::Retry(_, Some(replies)) = self else {
            return None;
        };
        QUESTIONS
            .iter()
            .filter(|question| question.about.iter().all(|one| wanted.contains(one)))
            .find_map(|question| {
                let reply = replies.get(question.key())?;
                Some((question, question.read(reply)))
            })
    }
}

/// The questions a server under the earlier revisions has put to its client.
pub(crate) struct Questions {
    outgoing: mpsc::UnboundedSender<Value>,
    waiting: StdMutex<HashMap<String, oneshot::Sender<Option<Value>>>>,
    next: AtomicU64,
    /// Held from putting a question until its answer is recorded, so that calls
    /// made together put one question and not one each.
    turn: Mutex<()>,
}

impl Questions {
    pub(crate) fn new(outgoing: mpsc::UnboundedSender<Value>) -> Self {
        Self {
            outgoing,
            waiting: StdMutex::default(),
            next: AtomicU64::new(1),
            turn: Mutex::default(),
        }
    }

    /// Waits until no other question is out or has its answer unrecorded.
    pub(crate) async fn turn(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.turn.lock().await
    }

    /// Puts the question and waits for the reply. Dropped before then, it
    /// withdraws the question from the client.
    pub(crate) async fn put(&self, question: &Question, form: Form) -> Reply {
        let id = format!(
            "waldo-question-{}",
            self.next.fetch_add(1, Ordering::Relaxed)
        );
        let (reply, replied) = oneshot::channel();
        self.waiting().insert(id.clone(), reply);
        let out = Out {
            questions: self,
            id,
        };
        self.send(json!({
            "jsonrpc": "2.0",
            "id": out.id,
            "method": "elicitation/create",
            "params": question.params(form),
        }));
        match replied.await {
            Ok(Some(result)) => question.read(&result),
            Ok(None) | Err(_) => Reply::Unusable,
        }
    }

    /// Hands on the client's response to a request of the server's: its
    /// result, or nothing where the client answered with an error. One that
    /// answers no question still out is ignored.
    pub(crate) fn answered(&self, id: &Value, result: Option<Value>) {
        if let Some(waiting) = id.as_str().and_then(|id| self.waiting().remove(id)) {
            // The call that asked may have ended meanwhile.
            let _ = waiting.send(result);
        }
    }

    fn send(&self, message: Value) {
        // Lost only once the writer has failed, which the run loop reports.
        let _ = self.outgoing.send(message);
    }

    fn waiting(&self) -> MutexGuard<'_, HashMap<String, oneshot::Sender<Option<Value>>>> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A question put and not yet answered.
struct Out<'a> {
    questions: &'a Questions,
    id: String,
}

impl Drop for Out<'_> {
    fn drop(&mut self) {
        if self.questions.waiting().remove(&self.id).is_some() {
            self.questions.send(json!({
                "jsonrpc": "2.0",
                "method": "notifications/cancelled",
                "params": {
                    "requestId": self.id,
                    "reason": "the call that needed the answer has ended",
                },
            }));
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use waldo_settings::Permission::{Accounts, LiveDesktop};

    use super::{Channel, Form, QUESTIONS, Question, Reply};

    #[test]
    fn no_question_has_a_required_field_and_each_offers_a_yes_for_good() {
        for question in &QUESTIONS {
            let params = question.params(Form::WithAlways);
            let schema = &params["requestedSchema"];
            assert!(schema.get("required").is_none(), "{params}");
            let fields = schema["properties"].as_object().unwrap();
            assert_eq!(fields.len(), question.about.len());
            assert!(fields.values().all(|field| field["type"] == "boolean"));

            // The Codex CLI passes a bypass through only for one with none.
            let bare = question.params(Form::Bare);
            assert_eq!(
                bare["requestedSchema"],
                json!({"type": "object", "properties": {}})
            );
            assert!(bare["message"].as_str().unwrap().contains("always"));
        }
    }

    #[test]
    fn an_acceptance_is_for_this_once_unless_it_says_always() {
        let both = Question::about(&[Accounts, LiveDesktop]);
        for (result, reply) in [
            (
                json!({"action": "accept"}),
                Reply::Accepted { always: vec![] },
            ),
            (
                json!({"action": "accept", "content": {}}),
                Reply::Accepted { always: vec![] },
            ),
            (
                json!({"action": "accept", "content": {"always_accounts": true, "always_live_desktop": false}}),
                Reply::Accepted {
                    always: vec![Accounts],
                },
            ),
            (json!({"action": "decline"}), Reply::Declined),
            (json!({"action": "cancel"}), Reply::Dismissed),
            (json!({"action": "yes"}), Reply::Unusable),
            (json!([]), Reply::Unusable),
        ] {
            assert_eq!(both.read(&result), reply, "{result}");
        }
    }

    #[test]
    fn a_reply_is_taken_only_for_what_was_asked() {
        let accepted = Channel::Retry(
            Form::WithAlways,
            Some(json!({"accounts": {"action": "accept"}})),
        );
        assert!(accepted.brought(&[LiveDesktop]).is_none());
        let (question, reply) = accepted.brought(&[LiveDesktop, Accounts]).unwrap();
        assert_eq!(question.about, [Accounts]);
        assert_eq!(reply, Reply::Accepted { always: vec![] });
        assert!(
            Channel::Retry(Form::Bare, None)
                .brought(&[LiveDesktop])
                .is_none()
        );
    }

    #[test]
    fn only_a_client_that_says_it_can_show_a_form_is_sent_one() {
        let other = json!({"name": "claude-code", "version": "1"});
        for (capabilities, form) in [
            (json!({"elicitation": {}}), Some(Form::WithAlways)),
            (
                json!({"elicitation": {"form": {}, "url": {}}}),
                Some(Form::WithAlways),
            ),
            (json!({"elicitation": {"url": {}}}), None),
            (json!({"roots": {}}), None),
        ] {
            for info in [None, Some(&other)] {
                assert_eq!(
                    Form::for_client(Some(&capabilities), info),
                    form,
                    "{capabilities}"
                );
            }
        }
        assert_eq!(Form::for_client(None, None), None);
        let codex = json!({"name": "codex-mcp-client", "version": "0.180.0"});
        assert_eq!(
            Form::for_client(Some(&json!({"elicitation": {}})), Some(&codex)),
            Some(Form::Bare)
        );
    }
}
