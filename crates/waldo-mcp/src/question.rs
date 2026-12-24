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

use crate::permission::{Outcome, Permissions, SoFar, Want};

/// One question, for the permissions a call still wants.
#[derive(Debug, Eq, PartialEq)]
pub(crate) struct Question {
    pub about: &'static [Permission],
    /// Whether accepting is a yes for good. An agent that reports such a yes
    /// has this one put, which any app can: it has nothing to fill in.
    pub for_good: bool,
}

/// Every question there is.
const QUESTIONS: [Question; 6] = [
    Question::on(&[Permission::LiveDesktop, Permission::Accounts], false),
    Question::on(&[Permission::LiveDesktop], false),
    Question::on(&[Permission::Accounts], false),
    Question::on(&[Permission::LiveDesktop, Permission::Accounts], true),
    Question::on(&[Permission::LiveDesktop], true),
    Question::on(&[Permission::Accounts], true),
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
    const fn on(about: &'static [Permission], for_good: bool) -> Self {
        Self { about, for_good }
    }

    /// The question to put first where these are wanted, of which there is at
    /// least one: for those wanted for good, where there are any, and
    /// otherwise for all of them.
    pub(crate) fn first_of(wanted: &[Want]) -> &'static Self {
        let for_good = wanted.iter().any(|want| want.for_good);
        let about: Vec<_> = wanted
            .iter()
            .filter(|want| want.for_good == for_good)
            .map(|want| want.permission)
            .collect();
        QUESTIONS
            .iter()
            .find(|question| {
                question.for_good == for_good
                    && question.about.len() == about.len()
                    && question.about.iter().all(|one| about.contains(one))
            })
            .expect("a question is about one or both permissions")
    }

    /// The name a 2026-07-28 result gives the question. It says what was
    /// asked, so that a reply is never taken for more than that.
    const fn key(&self) -> &'static str {
        match (self.about, self.for_good) {
            ([Permission::LiveDesktop], false) => "live_desktop",
            ([Permission::Accounts], false) => "accounts",
            (_, false) => "live_desktop_and_accounts",
            ([Permission::LiveDesktop], true) => "always_live_desktop",
            ([Permission::Accounts], true) => "always_accounts",
            (_, true) => "always_live_desktop_and_accounts",
        }
    }

    const fn message(&self) -> &'static str {
        match (self.about, self.for_good) {
            ([Permission::LiveDesktop], false) => {
                "Let the agent use your desktop? It can then see everything open there, windows you are signed in to included, and work in it with your pointer, keyboard and clipboard. Accepting allows this until you quit the app the agent runs in, or tell the agent to stop."
            }
            ([Permission::Accounts], false) => {
                "Let the agent use your saved passwords, sign in to anything as you and open programs with your own profile? This is apart from your desktop: if you allow that, the agent can use what is already signed in there, whatever you answer here. Accepting allows this until you quit the app the agent runs in, or tell the agent to stop."
            }
            (_, false) => {
                "Let the agent use your desktop and your saved passwords, and sign in to anything as you? It can then see everything open on your desktop, windows you are signed in to included, work there with your pointer, keyboard and clipboard, and open programs with your own profile. Accepting allows this until you quit the app the agent runs in, or tell the agent to stop."
            }
            ([Permission::LiveDesktop], true) => {
                "Always let agents use your desktop? Every agent that uses Waldo on this computer can then see everything open there, windows you are signed in to included, and work in it with your pointer, keyboard and clipboard, without asking you first. Undo it with: waldo permission live-desktop ask"
            }
            ([Permission::Accounts], true) => {
                "Always let agents use your saved passwords, sign in to anything as you and open programs with your own profile? Every agent that uses Waldo on this computer can then do so without asking you first. This is apart from your desktop: an agent you allow there can use what is already signed in there, whatever you answer here. Undo it with: waldo permission accounts ask"
            }
            (_, true) => {
                "Always let agents use your desktop and your saved passwords, and sign in to anything as you? Every agent that uses Waldo on this computer can then see everything open on your desktop, windows you are signed in to included, work there with your pointer, keyboard and clipboard, and open programs with your own profile, without asking you first. Undo it with: waldo permission live-desktop ask, and waldo permission accounts ask"
            }
        }
    }

    /// The `elicitation/create` parameters. `mode` is left out: every
    /// revision reads its absence as a form, and the older ones have no such
    /// field.
    fn params(&self, form: Form) -> Value {
        if self.for_good || form == Form::Bare {
            let message = if self.for_good {
                self.message().to_owned()
            } else {
                format!("{} To allow it always, tell the agent so.", self.message())
            };
            return json!({
                "message": message,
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
    /// In a request of the server's own. For an Act it carries how many Stops
    /// had been read as the Act was, since a later one withdraws it.
    Session(Form, Arc<Questions>, Option<u64>),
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
    /// Whether an earlier question of this call's has been answered.
    asked_now: bool,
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
        asked_now: bool,
        stops_read: u64,
    ) -> Value {
        let number = self.next.fetch_add(1, Ordering::Relaxed);
        let mut waiting = self.waiting();
        waiting.insert(
            number,
            AnsweredCall {
                question,
                limitations,
                asked_now,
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
        so_far.limitations.splice(0..0, self.limitations);
        so_far.asked_now |= self.asked_now;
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
            Some(Reply::Accepted { .. }) => {
                permissions.note_app_asked(true);
                true
            }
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
            self.permissions.note_app_asked(true);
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
    use crate::permission::Want;

    #[test]
    fn no_question_has_a_required_field_and_each_offers_a_yes_for_good() {
        for question in QUESTIONS.iter().filter(|question| !question.for_good) {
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
            let questions: Vec<_> = QUESTIONS.iter().filter(|one| one.about == about).collect();
            assert_eq!(questions.len(), 2, "for once and for good");
            for question in questions {
                let message = question.message();
                assert!(message.contains(says), "{message}");
            }
        }
    }

    #[test]
    fn a_question_for_good_says_so_to_every_app_and_has_nothing_to_fill_in() {
        let mut keys: Vec<_> = QUESTIONS.iter().map(Question::key).collect();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), QUESTIONS.len(), "two questions share a name");

        for question in QUESTIONS.iter().filter(|question| question.for_good) {
            let params = question.params(Form::WithAlways);
            assert_eq!(params, question.params(Form::Bare));
            assert_eq!(
                params["requestedSchema"],
                json!({"type": "object", "properties": {}})
            );
            let message = params["message"].as_str().unwrap();
            assert!(message.starts_with("Always let agents"), "{message}");
            assert!(message.contains("without asking you first"), "{message}");
            for permission in question.about {
                let undo = match permission {
                    LiveDesktop => "waldo permission live-desktop ask",
                    Accounts => "waldo permission accounts ask",
                };
                assert!(message.contains(undo), "{message}");
            }
        }
    }

    #[test]
    fn what_is_wanted_for_good_is_asked_for_first_and_apart() {
        let always = Want {
            permission: LiveDesktop,
            for_good: true,
        };
        let question = Question::first_of(&[Want::any(Accounts), always]);
        assert_eq!(question.about, [LiveDesktop]);
        assert!(question.for_good);
    }

    #[test]
    fn an_acceptance_is_for_this_once_unless_it_says_always() {
        let both = Question::first_of(&[Want::any(Accounts), Want::any(LiveDesktop)]);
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
