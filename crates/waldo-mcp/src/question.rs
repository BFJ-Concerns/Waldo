//! Putting a permission question to the person through the client's app.
//!
//! MCP calls this elicitation, and each revision carries it in its own way.
//! Under 2026-07-28 a call that needs an answer is itself answered with the
//! question, and the client makes the call again with the reply
//! ([`AnsweredCalls`]). Under the earlier revisions the server sends a request
//! of its own while the call waits ([`Questions`]). [`Channel`] is whichever of
//! the two a call has, or neither.
//!
//! Either way a reply is recorded as its line is read, and not by the call
//! that asked, so what the person said stands whatever becomes of that call.
//!
//! The app's answer is taken as the person's, whoever gave it: an app whose
//! approvals they have bypassed answers for them. It can do so only for a
//! question that needs nothing filled in, so an acceptance with nothing filled
//! in is a yes for this once, and "always" is an optional field. The Codex CLI
//! declines by itself any question with a field in it, required or not, and is
//! sent one with none ([`Form::Bare`]).

use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc, Mutex as StdMutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};

use serde_json::{Map, Value, json};
use tokio::sync::{Mutex, mpsc, oneshot};
use waldo_settings::Permission;

use crate::permission::{Permissions, SoFar};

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
                "Let the agent use your desktop? It can then see everything open there, windows you are signed in to included, and work in it with your pointer, keyboard and clipboard. Accepting allows this until you quit the app the agent runs in, or tell the agent to stop."
            }
            [Permission::Accounts] => {
                "Let the agent use your saved passwords, sign in to anything as you and open programs with your own profile? This is apart from your desktop: if you allow that, the agent can use what is already signed in there, whatever you answer here. Accepting allows this until you quit the app the agent runs in, or tell the agent to stop."
            }
            _ => {
                "Let the agent use your desktop and your saved passwords, and sign in to anything as you? It can then see everything open on your desktop, windows you are signed in to included, work there with your pointer, keyboard and clipboard, and open programs with your own profile. Accepting allows this until you quit the app the agent runs in, or tell the agent to stop."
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
                        "Always allow your passwords and signing in as you",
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
    /// In the call's result, for the client to make the call again.
    Retry(Form),
    /// In a request of the server's own.
    Session(Form, Arc<Questions>),
}

/// The calls answered with a question, until the client makes each again.
///
/// The result carries an identifier the client has to send back with the
/// reply (`requestState`), and everything it stands for is kept here, so
/// nothing a client sends can change it. Each serves once: a call that brings
/// one no longer out is [`Made::Repeated`], and its reply answers nothing.
#[derive(Default)]
pub(crate) struct AnsweredCalls {
    /// By a number that counts up, so the first is the oldest.
    waiting: StdMutex<BTreeMap<u64, AnsweredCall>>,
    next: AtomicU64,
}

/// How many calls may be out at once. A client may drop a question without a
/// word, so the oldest is given up for a new one past this.
const CALLS_OUT: usize = 64;

/// Whether a call was made before, by the identifier it brings.
pub(crate) enum Made {
    /// It brings none.
    Afresh,
    /// It is the call that was answered with a question, made again.
    Again(AnsweredCall),
    /// It brings an identifier that is not out: a second copy of a call made
    /// again already, or one from before this server started or given up
    /// since. What it asks for may have been done or withdrawn.
    Repeated,
}

/// A call answered with a question, as it stood then.
pub(crate) struct AnsweredCall {
    question: &'static Question,
    /// What of the person's earlier answers in this call could not be kept.
    limitations: Vec<String>,
    /// How many Stops had been read as the call was first made.
    pub stops_read: u64,
}

impl AnsweredCalls {
    /// The result that asks the client to put this question and make the
    /// call again.
    pub(crate) fn answer_with(
        &self,
        question: &'static Question,
        form: Form,
        limitations: Vec<String>,
        stops_read: u64,
    ) -> Value {
        let number = self.next.fetch_add(1, Ordering::Relaxed);
        let mut waiting = self.waiting();
        waiting.insert(
            number,
            AnsweredCall {
                question,
                limitations,
                stops_read,
            },
        );
        if waiting.len() > CALLS_OUT {
            waiting.pop_first();
        }
        drop(waiting);
        json!({
            "resultType": "input_required",
            "inputRequests": {
                question.key(): { "method": "elicitation/create", "params": question.params(form) }
            },
            "requestState": request_state(number),
        })
    }

    /// Whether these parameters make a call again.
    pub(crate) fn made(&self, params: Option<&Value>) -> Made {
        let Some(state) = params
            .and_then(|params| params.get("requestState"))
            .and_then(Value::as_str)
        else {
            return Made::Afresh;
        };
        let mut waiting = self.waiting();
        let number = waiting
            .keys()
            .copied()
            .find(|&number| request_state(number) == state);
        number
            .and_then(|number| waiting.remove(&number))
            .map_or(Made::Repeated, Made::Again)
    }

    fn waiting(&self) -> MutexGuard<'_, BTreeMap<u64, AnsweredCall>> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The identifier of a call answered with a question. It names this process,
/// so that a reply kept from before a restart is not taken for one to a
/// question put since.
fn request_state(number: u64) -> String {
    format!("{}-{number}", std::process::id())
}

impl AnsweredCall {
    /// Records the reply the call made again brings. With none to the
    /// question that was put, the person is still to be asked.
    pub(crate) fn settle(self, params: Option<&Value>, permissions: &Permissions) -> SoFar {
        let mut so_far = params
            .and_then(|params| params.get("inputResponses"))
            .and_then(|replies| replies.get(self.question.key()))
            .map(|reply| permissions.settle(self.question, self.question.read(reply)))
            .unwrap_or_default();
        so_far.limitations.splice(0..0, self.limitations);
        so_far
    }
}

/// The questions a server under the earlier revisions has put to its client.
pub(crate) struct Questions {
    outgoing: mpsc::UnboundedSender<Value>,
    permissions: Arc<Permissions>,
    waiting: StdMutex<HashMap<String, (&'static Question, oneshot::Sender<SoFar>)>>,
    next: AtomicU64,
    /// Held while a question is out, so that calls made together put one
    /// question and not one each.
    turn: Mutex<()>,
}

impl Questions {
    pub(crate) fn new(
        outgoing: mpsc::UnboundedSender<Value>,
        permissions: Arc<Permissions>,
    ) -> Self {
        Self {
            outgoing,
            permissions,
            waiting: StdMutex::default(),
            next: AtomicU64::new(1),
            turn: Mutex::default(),
        }
    }

    /// Waits until no other question is out.
    pub(crate) async fn turn(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.turn.lock().await
    }

    /// Puts the question and waits until its reply is recorded. Dropped
    /// before the reply arrives, it withdraws the question from the client.
    pub(crate) async fn put(&self, question: &'static Question, form: Form) -> SoFar {
        let id = format!(
            "waldo-question-{}",
            self.next.fetch_add(1, Ordering::Relaxed)
        );
        let (reply, replied) = oneshot::channel();
        self.waiting().insert(id.clone(), (question, reply));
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
        replied
            .await
            .expect("a question still out keeps its sender")
    }

    /// Records the client's response to a request of the server's: its
    /// result, or nothing where the client answered with an error. One that
    /// answers no question still out is ignored.
    pub(crate) fn answered(&self, id: &Value, result: Option<Value>) {
        let Some((question, waiting)) = id.as_str().and_then(|id| self.waiting().remove(id)) else {
            return;
        };
        let reply = result.map_or(Reply::Unusable, |result| question.read(&result));
        // The call that asked may have ended meanwhile, which leaves nobody
        // to tell what could not be kept.
        if let Err(untold) = waiting.send(self.permissions.settle(question, reply)) {
            for limitation in untold.limitations {
                eprintln!("waldo-mcp: {limitation}");
            }
        }
    }

    fn send(&self, message: Value) {
        // Lost only once the writer has failed, which the run loop reports.
        let _ = self.outgoing.send(message);
    }

    fn waiting(
        &self,
    ) -> MutexGuard<'_, HashMap<String, (&'static Question, oneshot::Sender<SoFar>)>> {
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

    use super::{Form, QUESTIONS, Question, Reply};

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

    /// A person who allows the desktop has allowed what is signed in there,
    /// so no question may leave them thinking that a no keeps an agent out.
    #[test]
    fn every_question_says_who_may_use_what_is_already_signed_in() {
        for (about, says) in [
            (
                &[LiveDesktop][..],
                "everything open there, windows you are signed in to included",
            ),
            (
                &[Accounts],
                "can use what is already signed in there, whatever you answer here",
            ),
            (
                &[LiveDesktop, Accounts],
                "everything open on your desktop, windows you are signed in to included",
            ),
        ] {
            let message = Question::about(about).message();
            assert!(message.contains(says), "{message}");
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
