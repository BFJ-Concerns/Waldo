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
//! The one exception is a yes to a question that a Stop has overtaken: the
//! question went with the Act it was put for, whose withdrawal the person may
//! have asked for, so they are asked again.
//!
//! The app's answer is taken as the person's, whoever gave it: an app whose
//! approvals they have bypassed answers for them. It can do so only for a
//! question that needs nothing filled in, so an acceptance with nothing filled
//! in is a yes for this once, and "always" is optional. How a person can pick it
//! differs from app to app, and [`Form`] says how.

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

use crate::permission::{Outcome, Permissions, SoFar};

/// One question, for the permissions a call still wants.
#[derive(Debug, Eq, PartialEq)]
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

/// How a client's question offers an "always" beside the yes and the no.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Form {
    /// As an optional field for each permission.
    Fields,
    /// As a choice of the app's own for the whole question, "Always allow",
    /// which the Codex CLI shows where the question's `_meta` asks for it. The
    /// app keeps nothing itself. The question has no field, because with
    /// approvals bypassed the app declines one that has, and it then accepts
    /// without the choice.
    AppsChoice,
    /// Not at all: the Antigravity CLI puts a prompt of its own in place of the
    /// question. What that calls "always allow" comes back as a plain yes. The
    /// question has the fields all the same, for a version that shows them.
    Unseen,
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
        Some(match name {
            Some(name) if name.starts_with("codex") => Self::AppsChoice,
            Some(name) if name.starts_with("antigravity") => Self::Unseen,
            _ => Self::Fields,
        })
    }
}

impl Question {
    /// The question for all of these, of which there is at least one.
    pub(crate) fn about(wanted: &[Permission]) -> &'static Self {
        QUESTIONS
            .iter()
            .find(|question| {
                [Permission::LiveDesktop, Permission::Accounts]
                    .iter()
                    .all(|one| question.about.contains(one) == wanted.contains(one))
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
                "Let the agent use your saved passwords, sign in to anything as you, open programs with your own profile and use accounts of yours already signed in on a private desktop? This is apart from your desktop: if you allow that, the agent can use what is already signed in there, whatever you answer here. Accepting allows this until you quit the app the agent runs in, or tell the agent to stop."
            }
            _ => {
                "Let the agent use your desktop and your saved passwords, and sign in to anything as you? It can then see everything open on your desktop, windows you are signed in to included, work there with your pointer, keyboard and clipboard, open programs with your own profile, and use accounts of yours already signed in on a private desktop. Accepting allows this until you quit the app the agent runs in, or tell the agent to stop."
            }
        }
    }

    /// What a question says of the app's one choice for good, which has no words
    /// of Waldo's beside it. It is there to be told to the agent as well, since a
    /// version of the app may not show the choice.
    fn what_always_covers(&self) -> String {
        let commands: Vec<_> = self
            .about
            .iter()
            .map(|&permission| command_to_take_back(permission))
            .collect();
        format!(
            "Always allow, picked here or told to the agent, is for {}every agent that uses Waldo on this computer. Undo it with: {}",
            if self.about.len() > 1 {
                "both, and for "
            } else {
                ""
            },
            commands.join(" and "),
        )
    }

    /// The `elicitation/create` parameters. `mode` is left out: every
    /// revision reads its absence as a form, and the older ones have no such
    /// field.
    fn params(&self, form: Form) -> Value {
        if form == Form::AppsChoice {
            return json!({
                "message": format!("{} {}", self.message(), self.what_always_covers()),
                "requestedSchema": { "type": "object", "properties": {} },
                "_meta": { PERSIST: ALWAYS },
            });
        }
        let properties: Map<String, Value> = self
            .about
            .iter()
            .map(|&permission| {
                let title = match permission {
                    Permission::LiveDesktop => "Always allow your desktop",
                    Permission::Accounts => "Always allow your passwords and signing in as you",
                };
                let take_back = command_to_take_back(permission);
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
            Some("accept") => {
                let for_all = result["_meta"][PERSIST] == ALWAYS;
                Reply::Accepted {
                    always: self
                        .about
                        .iter()
                        .copied()
                        .filter(|&permission| {
                            for_all || result["content"][always_field(permission)] == true
                        })
                        .collect(),
                }
            }
            Some("decline") => Reply::Declined,
            Some("cancel") => Reply::Dismissed,
            _ => Reply::Unusable,
        }
    }
}

/// The key in a question's `_meta` that has the Codex CLI offer to keep the
/// answer, and in a reply's that says the person took the offer.
const PERSIST: &str = "persist";
const ALWAYS: &str = "always";

const fn command_to_take_back(permission: Permission) -> &'static str {
    match permission {
        Permission::LiveDesktop => "waldo permission live-desktop ask",
        Permission::Accounts => "waldo permission accounts ask",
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
    /// In a request of the server's own. For an Act it carries how many Stops
    /// had been read as the Act was, since a later one withdraws it.
    Session(Form, Arc<Questions>, Option<u64>),
}

impl Channel {
    /// Whether the app puts a prompt of its own in place of Waldo's question,
    /// and passes no "always" on.
    pub(crate) const fn hides_always(&self) -> bool {
        matches!(
            self,
            Self::Retry(Form::Unseen) | Self::Session(Form::Unseen, ..)
        )
    }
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
    /// What it had of the person's earlier answers.
    so_far: SoFar,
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
        so_far: SoFar,
        stops_read: u64,
    ) -> Value {
        let number = self.next.fetch_add(1, Ordering::Relaxed);
        let mut waiting = self.waiting();
        waiting.insert(
            number,
            AnsweredCall {
                question,
                so_far,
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
        let mut so_far = self
            .reply(params)
            .map(|reply| permissions.settle(self.question, reply))
            .unwrap_or_default();
        so_far.limitations.splice(0..0, self.so_far.limitations);
        so_far.asked_now |= self.so_far.asked_now;
        so_far.yes_now |= self.so_far.yes_now;
        so_far.taken_back = self.so_far.taken_back;
        so_far
    }

    /// Does the same for a call that a Stop has withdrawn meanwhile, except
    /// that a yes counts for nothing. Says whether there was one.
    pub(crate) fn settle_withdrawn(
        self,
        params: Option<&Value>,
        permissions: &Permissions,
    ) -> bool {
        match self.reply(params) {
            Some(Reply::Accepted { .. }) => true,
            Some(reply) => {
                permissions.settle(self.question, reply);
                false
            }
            None => false,
        }
    }

    /// The reply to the question that was put, where the call brings one.
    fn reply(&self, params: Option<&Value>) -> Option<Reply> {
        let replies = params?.get("inputResponses")?;
        Some(self.question.read(replies.get(self.question.key())?))
    }
}

/// A question put and not yet answered, as its reply is read.
struct Waiting {
    question: &'static Question,
    /// For an Act, how many Stops had been read as it was.
    act: Option<u64>,
    settled: oneshot::Sender<SoFar>,
}

/// The questions a server under the earlier revisions has put to its client.
pub(crate) struct Questions {
    outgoing: mpsc::UnboundedSender<Value>,
    permissions: Arc<Permissions>,
    waiting: StdMutex<HashMap<String, Waiting>>,
    /// How many Stops have been read from the client.
    stops_read: Arc<AtomicU64>,
    next: AtomicU64,
    /// Held while a question is out, so that calls made together put one
    /// question and not one each.
    turn: Mutex<()>,
}

impl Questions {
    pub(crate) fn new(
        outgoing: mpsc::UnboundedSender<Value>,
        permissions: Arc<Permissions>,
        stops_read: Arc<AtomicU64>,
    ) -> Self {
        Self {
            outgoing,
            permissions,
            stops_read,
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
    pub(crate) async fn put(
        &self,
        question: &'static Question,
        form: Form,
        act: Option<u64>,
    ) -> SoFar {
        let id = format!(
            "waldo-question-{}",
            self.next.fetch_add(1, Ordering::Relaxed)
        );
        let (settled, replied) = oneshot::channel();
        self.waiting().insert(
            id.clone(),
            Waiting {
                question,
                act,
                settled,
            },
        );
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
    /// answers no question still out is ignored. So is a yes for an Act that a
    /// Stop has withdrawn, which may be read before the Act has taken its
    /// question back.
    pub(crate) fn answered(&self, id: &Value, result: Option<Value>) {
        let Some(Waiting {
            question,
            act,
            settled,
        }) = id.as_str().and_then(|id| self.waiting().remove(id))
        else {
            return;
        };
        let reply = result.map_or(Reply::Unusable, |result| question.read(&result));
        let withdrawn = act.is_some_and(|read| read != self.stops_read.load(Ordering::SeqCst));
        let so_far = if withdrawn && matches!(reply, Reply::Accepted { .. }) {
            // The Act is answered as withdrawn, whatever this says.
            SoFar {
                outcome: Some(Outcome::Dismissed),
                ..SoFar::default()
            }
        } else {
            self.permissions.settle(question, reply)
        };
        // The call that asked may have ended meanwhile, which leaves nobody
        // to tell what could not be kept.
        if let Err(untold) = settled.send(so_far) {
            for limitation in untold.limitations {
                eprintln!("waldo-mcp: {limitation}");
            }
        }
    }

    fn send(&self, message: Value) {
        // Lost only once the writer has failed, which the run loop reports.
        let _ = self.outgoing.send(message);
    }

    fn waiting(&self) -> MutexGuard<'_, HashMap<String, Waiting>> {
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
            let params = question.params(Form::Fields);
            assert!(params.get("_meta").is_none(), "{params}");
            let schema = &params["requestedSchema"];
            assert!(schema.get("required").is_none(), "{params}");
            let fields = schema["properties"].as_object().unwrap();
            assert_eq!(fields.len(), question.about.len());
            assert!(fields.values().all(|field| field["type"] == "boolean"));

            // The Codex CLI passes a bypass through only for one with none, and
            // offers its one choice for good where the question asks for it.
            let params = question.params(Form::AppsChoice);
            assert_eq!(
                params["requestedSchema"],
                json!({"type": "object", "properties": {}})
            );
            assert_eq!(params["_meta"], json!({"persist": "always"}));
            let message = params["message"].as_str().unwrap();
            for &permission in question.about {
                let undone = super::command_to_take_back(permission);
                assert!(message.contains(undone), "{message}");
            }
            assert_eq!(message.contains("both"), question.about.len() > 1);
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

    /// Waldo cannot see such an account being used, so the yes that covers it
    /// has to say that it does.
    #[test]
    fn a_question_about_accounts_names_those_signed_in_on_a_private_desktop() {
        for about in [&[Accounts][..], &[LiveDesktop, Accounts]] {
            let message = Question::about(about).message();
            assert!(
                message.contains("accounts of yours already signed in on a private desktop"),
                "{message}"
            );
        }
    }

    #[test]
    fn a_question_is_about_what_is_wanted_however_it_was_named() {
        for (wanted, about) in [
            (&[LiveDesktop][..], &[LiveDesktop][..]),
            (&[Accounts, Accounts], &[Accounts]),
            (&[Accounts, LiveDesktop, Accounts], &[LiveDesktop, Accounts]),
        ] {
            assert_eq!(Question::about(wanted).about, about);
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
            // As the Codex CLI says that the person picked its "Always allow".
            (
                json!({"action": "accept", "content": {}, "_meta": {"persist": "always"}}),
                Reply::Accepted {
                    always: vec![LiveDesktop, Accounts],
                },
            ),
            (
                json!({"action": "accept", "content": null, "_meta": {"persist": "session"}}),
                Reply::Accepted { always: vec![] },
            ),
            (
                json!({"action": "decline", "_meta": {"persist": "always"}}),
                Reply::Declined,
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
            (json!({"elicitation": {}}), Some(Form::Fields)),
            (
                json!({"elicitation": {"form": {}, "url": {}}}),
                Some(Form::Fields),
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
        for (name, form) in [
            ("codex-mcp-client", Form::AppsChoice),
            ("antigravity-client", Form::Unseen),
        ] {
            assert_eq!(
                Form::for_client(
                    Some(&json!({"elicitation": {}})),
                    Some(&json!({"name": name, "version": "1"}))
                ),
                Some(form)
            );
        }
    }
}
